#![forbid(unsafe_code)]
//! Messaging between the site processes of one browser context: BroadcastChannel topics,
//! entangled MessagePorts, the service worker registrations of an origin and the per-origin
//! worker quota. The host keys every topic by the asking document's storage partition and
//! stamps every broadcast with that document's origin, so a site reaches only its own
//! partition and never speaks for another origin. Message bodies stay opaque bytes: the
//! structured-clone graph belongs to the sites.
use crate::process_transport::{invalid, Caller, Replier, WireIn, WireOut};
use crate::{HostServiceBundle, OriginWorkerQuota, SiteError, WorkerQuotaLease};
use makepad_web_net::{origin::StorageKey, Url};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

pub(crate) const SW_OP: u8 = 51;
pub(crate) const HUB_OP: u8 = 52;
pub(crate) const QUOTA_OP: u8 = 53;

const JOIN: u8 = 0;
const LEAVE: u8 = 1;
const BROADCAST: u8 = 2;
const PAIR: u8 = 3;
const POST: u8 = 4;
const CLOSE: u8 = 5;
const SEND_AWAY: u8 = 6;
const ADOPT: u8 = 7;
const POLL: u8 = 8;

const LOOKUP: u8 = 0;
const UNREGISTER: u8 = 1;

const ACQUIRE: u8 = 0;
const RELEASE: u8 = 1;

const BROADCAST_MESSAGE: u8 = 0;
const PORT_MESSAGE: u8 = 1;
const PORT_CLOSED: u8 = 2;

// Room a delivery needs beyond its body, so every accepted post fits one poll answer.
const DELIVERY_HEADER: usize = 64;
const MAILBOX_WARNING: usize = 4096;
const MAX_PACKET: usize = crate::site_wire::codec::MAX_WIRE_MESSAGE_BYTES;

type Result<T> = std::result::Result<T, SiteError>;
type Process = u64;
type Exchange = Arc<dyn Fn(u8, Vec<u8>) -> Result<Vec<u8>> + Send + Sync>;

enum Delivery {
    Broadcast { subscription: u64, origin: Arc<str>, bytes: Arc<[u8]> },
    Message { port: u64, bytes: Arc<[u8]> },
    Closed { port: u64 },
}

impl Delivery {
    fn size(&self) -> usize {
        DELIVERY_HEADER + match self {
            Self::Broadcast { origin, bytes, .. } => origin.len() + bytes.len(),
            Self::Message { bytes, .. } => bytes.len(),
            Self::Closed { .. } => 0,
        }
    }
}

struct Subscriber {
    process: Process,
    wire: u64,
    topic: (StorageKey, String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Holder {
    Wire { process: Process, wire: u64 },
    // Between SEND_AWAY and ADOPT; messages wait in the port.
    Transit,
}

struct Port {
    holder: Holder,
    // None once the other end closed.
    peer: Option<u64>,
    pending: VecDeque<Delivery>,
}

#[derive(Default)]
struct Mailbox {
    queue: VecDeque<Delivery>,
    // The process's waiting POLL, answered by the next delivery.
    parked: Option<Replier>,
}

type Answers = Vec<(Replier, Result<Vec<u8>>)>;

#[derive(Default)]
struct HubState {
    next_id: u64,
    topics: HashMap<(StorageKey, String), Vec<u64>>,
    subscribers: HashMap<u64, Subscriber>,
    ports: HashMap<u64, Port>,
    tickets: HashMap<u64, u64>,
    mailboxes: HashMap<Process, Mailbox>,
    leases: HashMap<u64, (Process, WorkerQuotaLease)>,
    dead: HashSet<Process>,
}

/// The host side of the messaging hubs. One instance serves every site process of a
/// browser context; what it holds is keyed by process and dropped when the process dies.
#[derive(Default)]
pub(crate) struct HubBroker {
    state: Mutex<HubState>,
    // Counts workers when the context brings no quota of its own.
    quota: Arc<OriginWorkerQuota>,
}

impl HubBroker {
    /// Answers one request, now or, for an empty POLL, when the next delivery arrives.
    pub(crate) fn call(&self, services: &HostServiceBundle, caller: &Caller, kind: u8, bytes: &[u8], reply: Replier) {
        let process = caller.peer.process_incarnation.0;
        if kind == SW_OP {
            // The registry has its own lock; the hub's is only asked whether the process lives.
            let dead = self.state.lock().unwrap().dead.contains(&process);
            return reply.send(if dead { Err(SiteError::Disconnected) } else { service_workers(services, caller, bytes) });
        }
        let mut answers = Answers::new();
        let mut state = self.state.lock().unwrap();
        let result = if state.dead.contains(&process) {
            Err(SiteError::Disconnected)
        } else {
            match kind {
                HUB_OP => state.hub(caller, bytes, &mut answers),
                QUOTA_OP => self.quota(&mut state, services, caller, bytes).map(Some),
                _ => Err(invalid()),
            }
        };
        match result {
            Ok(Some(bytes)) => answers.push((reply, Ok(bytes))),
            Ok(None) => {
                let mailbox = state.mailboxes.entry(process).or_default();
                if mailbox.queue.is_empty() {
                    if let Some(older) = mailbox.parked.replace(reply) { answers.push((older, Ok(empty()))); }
                } else {
                    answers.push((reply, drain(&mut mailbox.queue)));
                }
            }
            Err(e) => answers.push((reply, Err(e))),
        }
        drop(state);
        for (reply, result) in answers { reply.send(result); }
    }

    /// Drops what one closed document held: its subscriptions and the ports it owns.
    pub(crate) fn retire_wire(&self, process: Process, wire: u64) {
        let mut answers = Answers::new();
        let mut state = self.state.lock().unwrap();
        state.retire(|holder| holder == Holder::Wire { process, wire }, |s| s.process == process && s.wire == wire, &mut answers);
        drop(state);
        for (reply, result) in answers { reply.send(result); }
    }

    /// Ends a dead process at once: its topics, ports, worker leases and waiting poll go,
    /// and later requests from it are refused.
    pub(crate) fn retire_process(&self, process: Process) {
        let mut answers = Answers::new();
        let mut state = self.state.lock().unwrap();
        state.dead.insert(process);
        state.retire(|holder| matches!(holder, Holder::Wire { process: p, .. } if p == process), |s| s.process == process, &mut answers);
        let mailbox = state.mailboxes.remove(&process);
        let leases: Vec<_> = state.leases.extract_if(|_, (p, _)| *p == process).collect();
        drop(state);
        drop((mailbox, leases));
        for (reply, result) in answers { reply.send(result); }
    }

    fn quota(&self, state: &mut HubState, services: &HostServiceBundle, caller: &Caller, bytes: &[u8]) -> Result<Vec<u8>> {
        let process = caller.peer.process_incarnation.0;
        let mut input = WireIn::new(bytes);
        let op = input.u8()?;
        let mut out = WireOut::default();
        match op {
            ACQUIRE => {
                input.end()?;
                let quota = services.worker_quota.as_ref().unwrap_or(&self.quota);
                match quota.try_acquire(&caller.origin.to_string()) {
                    Some(lease) => {
                        let id = state.issue();
                        state.leases.insert(id, (process, lease));
                        out.bool(true).u64(id);
                    }
                    None => { out.bool(false); }
                }
            }
            RELEASE => {
                let id = input.u64()?;
                input.end()?;
                if !state.leases.get(&id).is_some_and(|(owner, _)| *owner == process) { return Err(SiteError::Disconnected); }
                state.leases.remove(&id);
            }
            _ => return Err(invalid()),
        }
        out.finish()
    }
}

impl HubState {
    fn issue(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    // Tickets name a port in transit to whichever document adopts it, so they are unguessable.
    fn ticket(&self) -> Result<u64> {
        loop {
            let mut bytes = [0; 8];
            crate::web_apis::system_random(&mut bytes).map_err(|e| SiteError::Crashed(e.to_string()))?;
            let ticket = u64::from_le_bytes(bytes);
            if ticket != 0 && !self.tickets.contains_key(&ticket) { return Ok(ticket); }
        }
    }

    fn hub(&mut self, caller: &Caller, bytes: &[u8], answers: &mut Answers) -> Result<Option<Vec<u8>>> {
        let process = caller.peer.process_incarnation.0;
        let here = Holder::Wire { process, wire: caller.wire };
        let mut input = WireIn::new(bytes);
        let op = input.u8()?;
        let mut out = WireOut::default();
        match op {
            JOIN => {
                let name = input.str()?;
                input.end()?;
                let id = self.issue();
                let topic = (caller.partition.clone(), name.to_owned());
                self.topics.entry(topic.clone()).or_default().push(id);
                self.subscribers.insert(id, Subscriber { process, wire: caller.wire, topic });
                out.u64(id);
            }
            LEAVE => {
                let id = input.u64()?;
                input.end()?;
                self.subscription(id, caller)?;
                self.leave(id);
            }
            BROADCAST => {
                let id = input.u64()?;
                let body = input.bytes()?;
                input.end()?;
                let origin: Arc<str> = caller.origin.to_string().into();
                if body.len() + origin.len() + DELIVERY_HEADER > MAX_PACKET { return Err(invalid()); }
                let topic = &self.subscription(id, caller)?.topic;
                let bytes: Arc<[u8]> = body.into();
                let others: Vec<_> = self.topics.get(topic).into_iter().flatten().filter(|&&other| other != id)
                    .filter_map(|&other| Some((other, self.subscribers.get(&other)?.process))).collect();
                for (subscription, process) in others {
                    self.deliver(process, Delivery::Broadcast { subscription, origin: origin.clone(), bytes: bytes.clone() }, answers);
                }
            }
            PAIR => {
                input.end()?;
                let (a, b) = (self.issue(), self.issue());
                self.ports.insert(a, Port { holder: here, peer: Some(b), pending: VecDeque::new() });
                self.ports.insert(b, Port { holder: here, peer: Some(a), pending: VecDeque::new() });
                out.u64(a).u64(b);
            }
            POST => {
                let port = input.u64()?;
                let body = input.bytes()?;
                input.end()?;
                if body.len() + DELIVERY_HEADER > MAX_PACKET { return Err(invalid()); }
                // A message to a closed port is dropped, as on one disentangled in-process.
                let peer = self.port(port, here)?.peer;
                if let Some(peer) = peer {
                    self.to_port(peer, Delivery::Message { port: peer, bytes: body.into() }, answers);
                }
            }
            CLOSE => {
                let port = input.u64()?;
                input.end()?;
                self.port(port, here)?;
                self.close(port, answers);
            }
            SEND_AWAY => {
                let port = input.u64()?;
                input.end()?;
                self.port(port, here)?;
                let ticket = self.ticket()?;
                self.ports.get_mut(&port).unwrap().holder = Holder::Transit;
                self.tickets.insert(ticket, port);
                out.u64(ticket);
            }
            ADOPT => {
                let ticket = input.u64()?;
                input.end()?;
                let port = self.tickets.remove(&ticket).ok_or(SiteError::Disconnected)?;
                let entry = self.ports.get_mut(&port).ok_or(SiteError::Disconnected)?;
                entry.holder = here;
                for delivery in std::mem::take(&mut entry.pending) { self.deliver(process, delivery, answers); }
                out.u64(port);
            }
            POLL => {
                input.end()?;
                return Ok(None);
            }
            _ => return Err(invalid()),
        }
        out.finish().map(Some)
    }

    fn subscription(&self, id: u64, caller: &Caller) -> Result<&Subscriber> {
        self.subscribers.get(&id)
            .filter(|s| s.process == caller.peer.process_incarnation.0 && s.wire == caller.wire)
            .ok_or(SiteError::Disconnected)
    }

    fn port(&self, id: u64, holder: Holder) -> Result<&Port> {
        self.ports.get(&id).filter(|port| port.holder == holder).ok_or(SiteError::Disconnected)
    }

    fn leave(&mut self, id: u64) {
        let Some(subscriber) = self.subscribers.remove(&id) else { return };
        if let Some(list) = self.topics.get_mut(&subscriber.topic) {
            list.retain(|&other| other != id);
            if list.is_empty() { self.topics.remove(&subscriber.topic); }
        }
    }

    fn close(&mut self, port: u64, answers: &mut Answers) {
        // Only a held port closes, so no ticket names it.
        let Some(closed) = self.ports.remove(&port) else { return };
        let Some(peer) = closed.peer else { return };
        if let Some(entry) = self.ports.get_mut(&peer) { entry.peer = None; }
        self.to_port(peer, Delivery::Closed { port: peer }, answers);
    }

    fn retire(&mut self, port: impl Fn(Holder) -> bool, subscriber: impl Fn(&Subscriber) -> bool, answers: &mut Answers) {
        let subscriptions: Vec<_> = self.subscribers.iter().filter(|(_, s)| subscriber(s)).map(|(&id, _)| id).collect();
        for id in subscriptions { self.leave(id); }
        let ports: Vec<_> = self.ports.iter().filter(|(_, p)| port(p.holder)).map(|(&id, _)| id).collect();
        for id in ports { self.close(id, answers); }
    }

    fn to_port(&mut self, port: u64, delivery: Delivery, answers: &mut Answers) {
        let Some(entry) = self.ports.get_mut(&port) else { return };
        match entry.holder {
            Holder::Wire { process, .. } => self.deliver(process, delivery, answers),
            Holder::Transit => entry.pending.push_back(delivery),
        }
    }

    fn deliver(&mut self, process: Process, delivery: Delivery, answers: &mut Answers) {
        let mailbox = self.mailboxes.entry(process).or_default();
        mailbox.queue.push_back(delivery);
        if mailbox.queue.len() == MAILBOX_WARNING {
            eprintln!("site process has {MAILBOX_WARNING} undelivered hub messages, continuing to queue");
        }
        if let Some(parked) = mailbox.parked.take() { answers.push((parked, drain(&mut mailbox.queue))); }
    }
}

fn empty() -> Vec<u8> { 0u32.to_le_bytes().to_vec() }

// As many deliveries as fit one packet; the rest wait for the next poll.
fn drain(queue: &mut VecDeque<Delivery>) -> Result<Vec<u8>> {
    let mut size = 4;
    let count = queue.iter().take_while(|d| { size += d.size(); size <= MAX_PACKET }).count();
    let mut out = WireOut::default();
    out.u32(count as u32);
    for delivery in queue.drain(..count) {
        match delivery {
            Delivery::Broadcast { subscription, origin, bytes } => { out.u8(BROADCAST_MESSAGE).u64(subscription).str(&origin).bytes(&bytes); }
            Delivery::Message { port, bytes } => { out.u8(PORT_MESSAGE).u64(port).bytes(&bytes); }
            Delivery::Closed { port } => { out.u8(PORT_CLOSED).u64(port); }
        }
    }
    out.finish()
}

fn service_workers(services: &HostServiceBundle, caller: &Caller, bytes: &[u8]) -> Result<Vec<u8>> {
    let registry = &services.shared_sw_registry.shared;
    let mut input = WireIn::new(bytes);
    let op = input.u8()?;
    // Registrations are keyed by origin alone, so a partitioned document sees none of the
    // first-party ones.
    let own = |url: Option<&Url>| if caller.partition.is_third_party() { Vec::new() } else { registry.lookup(&caller.origin, url) };
    let mut out = WireOut::default();
    match op {
        LOOKUP => {
            let url = if input.bool()? { Some(Url::parse(input.str()?).map_err(|_| invalid())?) } else { None };
            input.end()?;
            let found: Vec<_> = own(url.as_ref()).into_iter().filter_map(|id| Some((id, registry.info(id)?))).collect();
            out.u32(found.len() as u32);
            for (id, info) in found {
                out.u64(id).str(&info.scope);
                for version in [&info.installing, &info.waiting, &info.active] {
                    out.bool(version.is_some());
                    if let Some(version) = version { out.u64(version.id).str(&version.script_url).str(version.state.as_str()); }
                }
            }
        }
        UNREGISTER => {
            let id = input.u64()?;
            input.end()?;
            out.bool(own(None).contains(&id) && registry.unregister(id));
        }
        _ => return Err(invalid()),
    }
    out.finish()
}

/// One message the host delivered to this site process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HubDelivery {
    /// A broadcast on `subscription`'s channel; `origin` is the sender's, as the host knows it.
    Broadcast { subscription: u64, origin: String, bytes: Vec<u8> },
    Message { port: u64, bytes: Vec<u8> },
    /// The other end of `port` closed or its process died.
    Closed { port: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwVersion {
    pub id: u64,
    pub script_url: String,
    pub state: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwRegistration {
    pub id: u64,
    pub scope: String,
    pub installing: Option<SwVersion>,
    pub waiting: Option<SwVersion>,
    pub active: Option<SwVersion>,
}

/// A site document's messaging through its broker channel.
pub struct HubClient {
    exchange: Exchange,
}

impl HubClient {
    pub fn new(exchange: Exchange) -> Self { Self { exchange } }

    fn ask(&self, kind: u8, write: impl FnOnce(&mut WireOut)) -> Result<Vec<u8>> {
        let mut out = WireOut::default();
        write(&mut out);
        (self.exchange)(kind, out.finish()?)
    }

    fn read<T>(bytes: &[u8], read: impl FnOnce(&mut WireIn) -> Result<T>) -> Result<T> {
        let mut input = WireIn::new(bytes);
        let value = read(&mut input)?;
        input.end()?;
        Ok(value)
    }

    /// Subscribes to `name` in the document's partition.
    pub fn join(&self, name: &str) -> Result<u64> {
        self.ask(HUB_OP, |out| { out.u8(JOIN).str(name); }).and_then(|b| Self::read(&b, |i| i.u64()))
    }

    pub fn leave(&self, subscription: u64) -> Result<()> {
        self.ask(HUB_OP, |out| { out.u8(LEAVE).u64(subscription); }).and_then(|b| Self::read(&b, |_| Ok(())))
    }

    pub fn broadcast(&self, subscription: u64, bytes: &[u8]) -> Result<()> {
        self.ask(HUB_OP, |out| { out.u8(BROADCAST).u64(subscription).bytes(bytes); }).and_then(|b| Self::read(&b, |_| Ok(())))
    }

    /// A new entangled pair of ports, both held by this document.
    pub fn pair(&self) -> Result<(u64, u64)> {
        self.ask(HUB_OP, |out| { out.u8(PAIR); }).and_then(|b| Self::read(&b, |i| Ok((i.u64()?, i.u64()?))))
    }

    pub fn post(&self, port: u64, bytes: &[u8]) -> Result<()> {
        self.ask(HUB_OP, |out| { out.u8(POST).u64(port).bytes(bytes); }).and_then(|b| Self::read(&b, |_| Ok(())))
    }

    pub fn close(&self, port: u64) -> Result<()> {
        self.ask(HUB_OP, |out| { out.u8(CLOSE).u64(port); }).and_then(|b| Self::read(&b, |_| Ok(())))
    }

    /// Lets `port` go with a transferred message; the ticket travels with it.
    pub fn send_away(&self, port: u64) -> Result<u64> {
        self.ask(HUB_OP, |out| { out.u8(SEND_AWAY).u64(port); }).and_then(|b| Self::read(&b, |i| i.u64()))
    }

    /// Takes the port a ticket names, with the messages that waited for it.
    pub fn adopt(&self, ticket: u64) -> Result<u64> {
        self.ask(HUB_OP, |out| { out.u8(ADOPT).u64(ticket); }).and_then(|b| Self::read(&b, |i| i.u64()))
    }

    /// Waits for the next deliveries to this process. One long-lived thread per process polls.
    pub fn poll(&self) -> Result<Vec<HubDelivery>> {
        let bytes = self.ask(HUB_OP, |out| { out.u8(POLL); })?;
        Self::read(&bytes, |input| (0..input.count(9)?).map(|_| -> Result<HubDelivery> {
            Ok(match input.u8()? {
                BROADCAST_MESSAGE => HubDelivery::Broadcast { subscription: input.u64()?, origin: input.str()?.into(), bytes: input.bytes()?.into() },
                PORT_MESSAGE => HubDelivery::Message { port: input.u64()?, bytes: input.bytes()?.into() },
                PORT_CLOSED => HubDelivery::Closed { port: input.u64()? },
                _ => return Err(invalid()),
            })
        }).collect())
    }

    /// `getRegistration(url)` with a URL, `getRegistrations()` without.
    pub fn registrations(&self, url: Option<&Url>) -> Result<Vec<SwRegistration>> {
        let bytes = self.ask(SW_OP, |out| {
            out.u8(LOOKUP).bool(url.is_some());
            if let Some(url) = url { out.str(&url.as_str()); }
        })?;
        Self::read(&bytes, |input| (0..input.count(15)?).map(|_| -> Result<SwRegistration> {
            let (id, scope) = (input.u64()?, input.str()?.to_owned());
            let mut version = || -> Result<Option<SwVersion>> {
                if !input.bool()? { return Ok(None); }
                Ok(Some(SwVersion { id: input.u64()?, script_url: input.str()?.into(), state: input.str()?.into() }))
            };
            Ok(SwRegistration { id, scope, installing: version()?, waiting: version()?, active: version()? })
        }).collect())
    }

    pub fn unregister(&self, registration: u64) -> Result<bool> {
        self.ask(SW_OP, |out| { out.u8(UNREGISTER).u64(registration); }).and_then(|b| Self::read(&b, |i| i.bool()))
    }

    /// A worker slot of the document's origin, or `None` when the origin has its quota.
    pub fn acquire_worker(&self) -> Result<Option<u64>> {
        self.ask(QUOTA_OP, |out| { out.u8(ACQUIRE); })
            .and_then(|b| Self::read(&b, |i| if i.bool()? { i.u64().map(Some) } else { Ok(None) }))
    }

    pub fn release_worker(&self, lease: u64) -> Result<()> {
        self.ask(QUOTA_OP, |out| { out.u8(RELEASE).u64(lease); }).and_then(|b| Self::read(&b, |_| Ok(())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AuthenticatedPeer, BrowserContextId, ProcessIncarnation, ServiceWorkerRegistry};
    use std::sync::mpsc;
    use std::time::Duration;

    struct Context {
        hub: Arc<HubBroker>,
        services: Arc<HostServiceBundle>,
    }

    fn caller(process: u64, wire: u64, url: &str, top: Option<&str>) -> Caller {
        let origin = Url::parse(url).unwrap().origin();
        let partition = top.and_then(|top| StorageKey::from_origins(&Url::parse(top).unwrap().origin(), &origin))
            .unwrap_or_else(|| StorageKey::from(&origin));
        Caller { peer: AuthenticatedPeer { context_id: BrowserContextId(1), process_incarnation: ProcessIncarnation(process) },
            wire, origin, partition, activation: None }
    }

    impl Context {
        fn new(services: HostServiceBundle) -> Self { Self { hub: Arc::default(), services: Arc::new(services) } }

        fn send(&self, caller: &Caller, kind: u8, bytes: Vec<u8>) -> mpsc::Receiver<Result<Vec<u8>>> {
            let (tx, rx) = mpsc::channel();
            self.hub.call(&self.services, caller, kind, &bytes, Replier::new(move |result| { let _ = tx.send(result); }));
            rx
        }

        fn client(&self, caller: Caller) -> HubClient {
            let (hub, services) = (self.hub.clone(), self.services.clone());
            HubClient::new(Arc::new(move |kind, bytes| {
                let (tx, rx) = mpsc::channel();
                hub.call(&services, &caller, kind, &bytes, Replier::new(move |result| { let _ = tx.send(result); }));
                rx.recv_timeout(Duration::from_secs(1)).unwrap()
            }))
        }

        // Deliveries waiting for `caller`'s process, without parking a poll.
        fn waiting(&self, caller: &Caller) -> Vec<HubDelivery> {
            let parked = self.send(caller, HUB_OP, vec![POLL]);
            match parked.try_recv() {
                Ok(result) => HubClient::new(Arc::new(move |_, _| result.clone())).poll().unwrap(),
                Err(_) => {
                    // Release the parked poll so the next check starts clean.
                    self.hub.state.lock().unwrap().mailboxes.get_mut(&caller.peer.process_incarnation.0).unwrap().parked.take();
                    Vec::new()
                }
            }
        }
    }

    #[test]
    fn broadcasts_cross_processes_within_one_partition_and_carry_the_host_known_origin() {
        let context = Context::new(HostServiceBundle::default());
        let (a, b) = (caller(5, 1, "https://a.test/", None), caller(6, 2, "https://a.test/other", None));
        let framed = caller(7, 3, "https://a.test/", Some("https://b.test/"));
        let foreign = caller(8, 4, "https://b.test/", None);
        let [sa, sb, sf, so] = [&a, &b, &framed, &foreign].map(|c| context.client(c.clone()).join("chat").unwrap());
        context.client(a.clone()).broadcast(sa, b"hello").unwrap();
        assert_eq!(context.waiting(&b), [HubDelivery::Broadcast { subscription: sb, origin: "https://a.test".into(), bytes: b"hello".to_vec() }]);
        assert!(context.waiting(&a).is_empty(), "a sender never hears its own broadcast");
        assert!(context.waiting(&framed).is_empty(), "a.test under b.test is another partition");
        assert!(context.waiting(&foreign).is_empty());
        context.client(framed.clone()).broadcast(sf, b"x").unwrap();
        assert!(context.waiting(&a).is_empty() && context.waiting(&b).is_empty());

        // Another document cannot post, leave or listen through a subscription it does not hold.
        let b_other_wire = caller(6, 9, "https://a.test/", None);
        assert!(context.client(b_other_wire).broadcast(sb, b"forged").is_err());
        assert!(context.client(foreign.clone()).broadcast(sa, b"forged").is_err());
        assert!(context.client(foreign.clone()).leave(sa).is_err());
        assert!(context.client(foreign).leave(so).is_ok());

        // A waiting poll is answered by the next broadcast.
        let parked = context.send(&b, HUB_OP, vec![POLL]);
        assert!(parked.try_recv().is_err(), "an empty poll waits");
        context.client(a.clone()).broadcast(sa, b"later").unwrap();
        let answer = parked.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(HubClient::new(Arc::new(move |_, _| answer.clone())).poll().unwrap().len(), 1);

        // A closed document's subscriptions go with it.
        context.hub.retire_wire(6, 2);
        context.client(a).broadcast(sa, b"gone").unwrap();
        assert!(context.waiting(&b).is_empty());
    }

    #[test]
    fn ports_travel_between_processes_and_close_when_their_holder_dies() {
        let context = Context::new(HostServiceBundle::default());
        let (a, b) = (caller(5, 1, "https://a.test/", None), caller(6, 2, "https://b.test/", None));
        let (site_a, site_b) = (context.client(a.clone()), context.client(b.clone()));
        let (p, q) = site_a.pair().unwrap();
        let ticket = site_a.send_away(q).unwrap();
        assert!(site_a.post(q, b"no").is_err(), "a port in transit has no holder");
        site_a.post(p, b"early").unwrap();
        assert!(site_b.adopt(ticket ^ 1).is_err(), "only the issued ticket adopts");
        assert_eq!(site_b.adopt(ticket).unwrap(), q);
        assert!(site_b.adopt(ticket).is_err(), "a ticket adopts once");
        assert_eq!(context.waiting(&b), [HubDelivery::Message { port: q, bytes: b"early".to_vec() }]);
        site_b.post(q, b"reply").unwrap();
        assert_eq!(context.waiting(&a), [HubDelivery::Message { port: p, bytes: b"reply".to_vec() }]);
        assert!(site_b.post(p, b"forged").is_err() && site_b.close(p).is_err(), "b holds only q");

        // b's process dies while it waits: its poll fails, a's port hears the close, b is refused.
        let parked = context.send(&b, HUB_OP, vec![POLL]);
        context.hub.retire_process(6);
        assert!(matches!(parked.recv_timeout(Duration::from_secs(1)).unwrap(), Err(SiteError::Disconnected)));
        assert_eq!(context.waiting(&a), [HubDelivery::Closed { port: p }]);
        site_a.post(p, b"into the void").unwrap();
        assert!(context.waiting(&a).is_empty());
        assert!(site_b.pair().is_err() && site_b.join("chat").is_err());
    }

    #[test]
    fn service_worker_directory_and_worker_quota_stay_with_their_origin() {
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("makepad-hub-sw-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("sw_registrations.json"),
            br#"[{"scope":"https://a.test/app/","script":"https://a.test/app/sw.js","source":"0;"}]"#).unwrap();
        let services = HostServiceBundle {
            shared_sw_registry: Arc::new(ServiceWorkerRegistry::profile(dir.clone())),
            worker_quota: Some(OriginWorkerQuota::new(1)),
            ..HostServiceBundle::default()
        };
        let context = Context::new(services);
        let (a, b) = (caller(5, 1, "https://a.test/", None), caller(6, 2, "https://a.test/", None));
        let (framed, foreign) = (caller(7, 3, "https://a.test/", Some("https://b.test/")), caller(8, 4, "https://b.test/", None));
        let found = context.client(a.clone()).registrations(None).unwrap();
        assert_eq!((found.len(), found[0].scope.as_str()), (1, "https://a.test/app/"));
        assert_eq!(found[0].active.as_ref().map(|v| (v.script_url.as_str(), v.state.as_str())), Some(("https://a.test/app/sw.js", "activated")));
        let page = Url::parse("https://a.test/app/page").unwrap();
        assert_eq!(context.client(b.clone()).registrations(Some(&page)).unwrap(), found);
        assert!(context.client(b.clone()).registrations(Some(&Url::parse("https://a.test/elsewhere").unwrap())).unwrap().is_empty());
        assert!(context.client(framed.clone()).registrations(None).unwrap().is_empty(), "a partitioned frame sees no first-party registration");
        assert!(context.client(foreign.clone()).registrations(None).unwrap().is_empty());
        assert!(!context.client(foreign.clone()).unregister(found[0].id).unwrap());
        assert!(!context.client(framed).unregister(found[0].id).unwrap());

        // One worker per origin across processes; a dead process gives its slot back.
        let lease = context.client(a.clone()).acquire_worker().unwrap();
        assert!(lease.is_some());
        assert_eq!(context.client(b.clone()).acquire_worker().unwrap(), None);
        assert!(context.client(foreign.clone()).acquire_worker().unwrap().is_some(), "b.test counts apart");
        assert!(context.client(b.clone()).release_worker(lease.unwrap()).is_err(), "only the holder releases");
        context.hub.retire_process(5);
        assert!(context.client(b.clone()).acquire_worker().unwrap().is_some());

        assert!(context.client(b.clone()).unregister(found[0].id).unwrap());
        assert!(context.client(b).registrations(None).unwrap().is_empty());
        drop(context);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
