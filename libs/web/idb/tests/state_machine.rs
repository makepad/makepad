#![forbid(unsafe_code)]
//! Deterministic interleavings of real engine calls and an independent committed-state model.
use makepad_web_idb::*;
use makepad_web_net::{origin::StorageNamespace, Origin};
use std::collections::BTreeMap;
use std::sync::{mpsc, Arc};
use std::time::Duration;
use makepad_web_paged_store::{Fault, FaultInjectingFs, Op};

struct SplitMix64(u64);
impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }
}

fn origin(host: &str) -> Origin {
    Origin::Tuple { scheme: "https".into(), host: host.into(), port: 443 }
}

#[derive(Default)]
struct OracleWorld {
    // Version zero denotes an absent database. Records are consecutive integer keys.
    databases: BTreeMap<(usize, IdbName), (u64, u64)>,
}

struct Client {
    site: usize,
    name: IdbName,
    connections: Vec<u64>,
    pending: Option<Pending>,
}

enum Pending {
    Upgrade { connection: u64, tx: TransactionState },
    Write { tx: TransactionState, reader: u64 },
    Notice { ticket: u64, delivered: u64, delete: bool, cancelled: bool },
}

fn enqueue(engine: &IdbEngine, site: &Origin, name: &IdbName, version: u64, delete: bool) -> u64 {
    if delete { engine.delete_database(site, name).unwrap() }
    else { engine.open(site, name, Some(version + 1)).unwrap() }
}

fn pending(engine: &IdbEngine, ticket: u64) {
    assert!(matches!(engine.poll_open(ticket), Ok(OpenResult::Pending)));
}

fn queue(engine: &IdbEngine, connection: u64, mode: TxMode) -> u64 {
    engine.queue_transaction(connection, vec!["s".into()], mode).unwrap()
}

impl Client {
    fn transition(&mut self, world: &mut OracleWorld, engine: &IdbEngine, site: &Origin, bits: u64) {
        let (version, count) = world.databases.entry((self.site, self.name.clone())).or_default();
        let storage = engine.store(site).unwrap();
        let kv = storage.as_ref();
        let quota = engine.limits.quota_bytes;
        let mut delete = false;
        let ticket = match self.pending.take() {
            Some(Pending::Upgrade { connection, mut tx }) => {
                let close = bits & 1 != 0;
                if close { engine.close_connection(connection); }
                let later = engine.open(site, &self.name, None).unwrap();
                pending(engine, later);
                if bits & 6 == 0 {
                    tx.abort();
                } else {
                    if *version == 0 { tx.create_object_store("s", None, true).unwrap(); }
                    tx.commit(kv, quota).unwrap();
                    *version += 1;
                    if !close { self.connections.push(connection); }
                }
                engine.cancel_open(later);
                return;
            }
            Some(Pending::Write { mut tx, reader }) => {
                // Commit intent is a host decision. Model the engine calls resulting from
                // abort after queued success, throw after commit, and failed requests
                // with and without a prevented default action.
                let outcome = bits % 4;
                if outcome >= 2 {
                    let duplicate = Some(IdbKey::Number((*count + 1) as f64));
                    assert_eq!(tx.add(kv, "s", &mut IdbAtom::Null.into(), duplicate), Err(IdbError::ConstraintError));
                }
                assert!(engine.poll_transaction(reader).unwrap().is_none());
                if outcome == 1 || outcome == 3 {
                    tx.commit(kv, quota).unwrap();
                    *count += 1;
                } else {
                    tx.abort();
                }
                let read = engine.poll_transaction(reader).unwrap().unwrap();
                assert_eq!(read.count(kv, "s", None, None), Ok(*count));
                read.commit(kv, quota).unwrap();
                return;
            }
            Some(Pending::Notice { ticket, delivered, delete: removing, cancelled }) => {
                delete = removing;
                let later = enqueue(engine, site, &self.name, *version, !delete);
                pending(engine, ticket);
                pending(engine, later);
                // Closing in a handler or its microtask does not acknowledge the notice.
                // A failed turn also needs to settle this exact delivery.
                if bits & 1 == 0 { engine.end_versionchange(delivered); }
                else { engine.ack_versionchange(delivered); }
                if cancelled {
                    assert!(matches!(engine.poll_open(ticket), Err(IdbError::InvalidStateError)));
                    delete = !delete;
                    later
                } else {
                    pending(engine, later);
                    engine.cancel_open(later);
                    ticket
                }
            }
            None if *version == 0 => enqueue(engine, site, &self.name, 0, false),
            None if self.connections.is_empty() || bits % 5 == 0 => {
                let open = engine.open(site, &self.name, None).unwrap();
                let Ok(OpenResult::Opened { connection, metadata }) = engine.poll_open(open) else { panic!("expected open") };
                assert_eq!(metadata.version, *version);
                assert_eq!(metadata.name, self.name);
                assert_eq!(metadata.stores[&IdbName::from("s")].key_generator, *count + 1);
                self.connections.push(connection);
                return;
            }
            None if bits % 5 <= 2 => {
                let connection = self.connections[0];
                let write = queue(engine, connection, TxMode::ReadWrite);
                let mut tx = engine.poll_transaction(write).unwrap().unwrap();
                let key = tx.add(kv, "s", &mut IdbAtom::Null.into(), None).unwrap();
                assert_eq!(key, IdbKey::Number((*count + 1) as f64));
                let reader = queue(engine, *self.connections.last().unwrap(), TxMode::ReadOnly);
                assert!(engine.poll_transaction(reader).unwrap().is_none());
                self.pending = Some(Pending::Write { tx, reader });
                return;
            }
            None => {
                delete = bits & 1 == 0;
                let ticket = enqueue(engine, site, &self.name, *version, delete);
                pending(engine, ticket);
                let delivered = self.connections.pop().unwrap();
                let target = (!delete).then_some(*version + 1);
                assert_eq!(engine.take_versionchange(delivered), Some((*version, target)));
                assert_eq!(engine.take_versionchange(delivered), None);
                let cancelled = bits & 2 != 0;
                if cancelled { engine.cancel_open(ticket); }
                for peer in self.connections.drain(..) {
                    if cancelled { assert_eq!(engine.take_versionchange(peer), None); }
                    engine.close_connection(peer);
                }
                if bits & 4 != 0 && !cancelled {
                    engine.end_versionchange(delivered);
                    engine.close_connection(delivered);
                    assert!(matches!(engine.poll_open(ticket), Ok(OpenResult::Blocked { old_version, new_version })
                        if old_version == *version && new_version == target));
                    ticket
                } else {
                    engine.close_connection(delivered);
                    pending(engine, ticket);
                    self.pending = Some(Pending::Notice { ticket, delivered, delete, cancelled });
                    return;
                }
            }
        };
        match engine.poll_open(ticket).unwrap() {
            OpenResult::Deleted { old_version } if delete => {
                assert_eq!(old_version, *version);
                *version = 0;
                *count = 0;
            }
            OpenResult::Upgrade { connection, old_version, tx } if !delete => {
                assert_eq!(old_version, *version);
                assert_eq!(tx.meta_snapshot.version, *version + 1);
                self.pending = Some(Pending::Upgrade { connection, tx });
            }
            _ => panic!("unexpected open transition"),
        }
    }
}

fn interleave(seed: u64) {
    let mut random = SplitMix64(seed);
    let engine = IdbEngine::default();
    let mut world = OracleWorld::default();
    let sites = [origin("a.example"), origin("b.example")];
    let mut clients = Vec::new();
    for site in 0..sites.len() {
        for name in [IdbName(vec![0xd800]), IdbName(vec![0xfffd])] {
            clients.push(Client { site, name, connections: vec![], pending: None });
        }
    }
    for turn in 0..96 {
        let i = random.next() as usize % clients.len();
        let client = &mut clients[i];
        client.transition(&mut world, &engine, &sites[client.site], random.next());
        for (site, origin) in sites.iter().enumerate() {
            let committed = world.databases.iter().filter(|((id, _), (version, _))| *id == site && *version != 0)
                .map(|((_, name), (version, _))| (name.clone(), *version)).collect::<BTreeMap<_, _>>();
            let listed = engine.databases(origin).unwrap().into_iter().collect::<BTreeMap<_, _>>();
            assert_eq!(listed, committed, "seed {seed}, turn {turn}");
        }
    }
    for client in &mut clients {
        while client.pending.is_some() {
            client.transition(&mut world, &engine, &sites[client.site], random.next());
        }
        let site = &sites[client.site];
        let (version, count) = world.databases[&(client.site, client.name.clone())];
        if version != 0 {
            let open = engine.open(site, &client.name, None).unwrap();
            let Ok(OpenResult::Opened { connection, metadata }) = engine.poll_open(open) else { panic!("unsettled") };
            assert_eq!(metadata.version, version);
            let read = engine.poll_transaction(queue(&engine, connection, TxMode::ReadOnly)).unwrap().unwrap();
            assert_eq!(read.count(engine.store(site).unwrap().as_ref(), "s", None, None), Ok(count));
            read.abort();
            engine.close_connection(connection);
        }
        for connection in client.connections.drain(..) { engine.close_connection(connection); }
    }
}

#[test]
fn sides_agree_when_settled() {
    for seed in [0, 1, 23, u64::MAX] { interleave(seed); }
}

struct Peer {
    grant: IdbGrant,
    engine: Arc<IdbEngine>,
    worker: IdbWorker,
    wake: mpsc::Receiver<()>,
}

impl Peer {
    fn new(grant: IdbGrant, site: &Origin) -> Self {
        let engine = grant.client().unwrap();
        let (send, wake) = mpsc::sync_channel(1);
        let worker = IdbWorker::new(engine.clone(), site.into(), Some(Arc::new(move || { let _ = send.try_send(()); })));
        Self { grant, engine, worker, wake }
    }

    fn receive(&mut self) -> WorkerEvent {
        loop {
            if let Some(event) = self.worker.receive() { return event; }
            self.wake.recv_timeout(Duration::from_secs(2)).expect("broker reply");
        }
    }

    fn call(&mut self, cmd: WorkerCmd) -> WorkerEvent {
        self.worker.try_send(cmd).unwrap();
        self.receive()
    }

    fn poll(&mut self, ticket: u64) -> OpenReply {
        match self.call(WorkerCmd::Open { ticket, tx: ticket }) {
            WorkerEvent::Open(t, Ok(reply)) if t == ticket => reply,
            event => panic!("expected open {ticket}, got {event:?}"),
        }
    }

    fn opened(&mut self, ticket: u64, name: &IdbName, version: u64, from: Option<u64>) -> u64 {
        let reply = self.poll(ticket);
        let OpenReply::Opened { connection, metadata, upgrade_from } = reply else { panic!("{reply:?}") };
        assert_eq!(&metadata.name, name);
        assert_eq!((metadata.version, upgrade_from), (version, from));
        // Each committed upgrade adds its version number as a store. A failed
        // candidate must leave neither its version nor its schema behind.
        let prior = from.unwrap_or(version);
        assert_eq!(metadata.stores.len(), prior as usize);
        for n in 1..=prior { assert!(metadata.stores.contains_key(&IdbName::from(n.to_string()))); }
        if from.is_some() {
            let change = SchemaChange::CreateStore {
                name: version.to_string().into(), key_path: None, auto_increment: false,
            };
            assert!(matches!(self.call(WorkerCmd::Schema { tx: ticket, task: 1, change }),
                WorkerEvent::SchemaOk(t, 1) if t == ticket));
        }
        connection
    }

    fn list(&mut self) -> BTreeMap<IdbName, u64> {
        let WorkerEvent::List(0, Ok(list)) = self.call(WorkerCmd::List(0)) else { panic!("list") };
        list.into_iter().collect()
    }

    fn committed(&mut self, tx: u64, connection: u64) {
        let event = self.receive();
        assert!(matches!(event, WorkerEvent::Committed(t) if t == tx), "{event:?}");
        self.worker.commit_reply_ack(tx);
        self.worker.close(connection);
        self.list();
    }
}

#[test]
fn seeded_broker_peers_agree_on_publication_and_cleanup() {
    let site = origin("tabs.example");
    let fs = Arc::new(FaultInjectingFs::new());
    let owner = Arc::new(IdbEngine::with_filesystem(fs.clone(), None, Default::default(), Default::default()).unwrap());
    let broker = IdbBroker::default();
    let space = StorageNamespace::transient();
    let partition = space.storage_partition(&site, &site).unwrap();
    broker.attach(space, owner.clone()).unwrap();
    let peer = || Peer::new(broker.grant(&partition).unwrap(), &site);
    let mut peers = [peer(), peer(), peer()];
    let [a, b, c] = &mut peers;
    let names = [IdbName::from("a"), IdbName::from("b")];
    let first = a.engine.open(&site, &names[0], None).unwrap();
    let second = b.engine.open(&site, &names[1], None).unwrap();
    let left = a.opened(first, &names[0], 1, Some(0));
    let right = b.opened(second, &names[1], 1, Some(0));
    let behind = c.engine.open(&site, &names[0], None).unwrap();
    assert!(matches!(c.poll(behind), OpenReply::Pending));

    // At a's first durable barrier b can publish and c sees only b.
    let (ready, paused) = mpsc::sync_channel(1);
    let (resume, wait) = mpsc::sync_channel(1);
    fs.on_nth(Op::Sync, "/m", 0, move || {
        ready.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    a.worker.try_send(WorkerCmd::Commit(first)).unwrap();
    paused.recv_timeout(Duration::from_secs(2)).unwrap();
    b.worker.try_send(WorkerCmd::Commit(second)).unwrap();
    b.committed(second, right);
    assert_eq!(c.list(), BTreeMap::from([(names[1].clone(), 1)]));
    c.worker.cancel_open(behind);
    resume.send(()).unwrap();
    a.committed(first, left);
    let mut published = BTreeMap::from([(names[0].clone(), 1), (names[1].clone(), 1)]);
    assert_eq!(c.list(), published);

    // Abort can still carry the reservation if Begin promoted it just
    // before script processed its reply. The next writer must be eligible.
    let open = c.engine.open(&site, &names[0], None).unwrap();
    let connection = c.opened(open, &names[0], 1, None);
    for promoted in [true, false] {
        let ticket = c.engine.reserve_transaction(connection, vec!["1".into()], TxMode::ReadWrite).unwrap();
        assert!(matches!(c.call(WorkerCmd::Begin { tx: ticket, ticket, strict: false }),
            WorkerEvent::Begun(tx, Ok(true)) if tx == ticket));
        c.worker.abort(ticket, promoted.then_some(ticket));
        assert!(matches!(c.receive(), WorkerEvent::TxAbortedAck(tx, None) if tx == ticket));
    }
    c.worker.close(connection);
    assert_eq!(c.list(), published);

    // Shuffle the roles, the outcome and which of two queued requests gets cancelled.
    // Exercise every exit from an upgrade on each database, regardless of the seed.
    #[derive(Clone, Copy, Debug)]
    enum Exit { Commit, Abort, FailSync, Disconnect, Revoke, Delete }
    let mut random = SplitMix64(0x6a09e667f3bcc909);
    let mut steps = Vec::new();
    for name in &names {
        for exit in [Exit::Commit, Exit::Abort, Exit::FailSync, Exit::Disconnect, Exit::Revoke, Exit::Delete] {
            steps.push((name, exit));
        }
    }
    while !steps.is_empty() {
        let (name, exit) = steps.swap_remove(random.next() as usize % steps.len());
        peers.swap(0, random.next() as usize % 3);
        peers.swap(1, 1 + random.next() as usize % 2);
        let [a, b, c] = &mut peers;
        if !published.contains_key(name) {
            let ticket = a.engine.open(&site, name, None).unwrap();
            let conn = a.opened(ticket, name, 1, Some(0));
            a.worker.try_send(WorkerCmd::Commit(ticket)).unwrap();
            a.committed(ticket, conn);
            published.insert(name.clone(), 1);
        }
        let old = published[name];
        let one = a.engine.open(&site, name, None).unwrap();
        let two = b.engine.open(&site, name, None).unwrap();
        assert!(matches!(b.poll(two), OpenReply::Pending));
        let left = a.opened(one, name, old, None);
        let right = b.opened(two, name, old, None);
        let delete = matches!(exit, Exit::Delete);
        let target = (!delete).then_some(old + 1);
        let cancel_first = random.next() & 1 == 0;
        let first = enqueue(&c.engine, &site, name, old, delete != cancel_first);
        let second = enqueue(&c.engine, &site, name, old, delete == cancel_first);
        assert!(matches!(c.poll(first), OpenReply::Pending));
        assert!(matches!(c.poll(second), OpenReply::Pending));
        let ticket = if cancel_first {
            assert_eq!(a.engine.take_versionchange(left), Some((old, delete.then_some(old + 1))));
            c.worker.cancel_open(first);
            assert_eq!(b.engine.take_versionchange(right), None);
            assert!(matches!(c.poll(second), OpenReply::Pending));
            a.worker.end_versionchange(left);
            a.list();
            assert!(matches!(c.poll(second), OpenReply::Pending));
            second
        } else {
            c.worker.cancel_open(second);
            first
        };
        assert_eq!(a.engine.take_versionchange(left), Some((old, target)));
        assert_eq!(a.engine.take_versionchange(left), None);
        assert_eq!(b.engine.take_versionchange(right), Some((old, target)));
        a.worker.close(left);
        a.worker.end_versionchange(left);
        a.list();
        assert!(matches!(c.poll(ticket), OpenReply::Pending));
        b.worker.end_versionchange(right);
        b.list();
        assert!(matches!(c.poll(ticket), OpenReply::Blocked { old_version, new_version }
            if (old_version, new_version) == (old, target)));
        assert!(matches!(c.poll(ticket), OpenReply::Pending), "blocked must fire once");
        b.worker.close(right);
        b.list();

        if delete {
            assert!(matches!(c.poll(ticket), OpenReply::Deleted { old_version } if old_version == old));
            published.remove(name);
        } else {
            let conn = c.opened(ticket, name, old + 1, Some(old));
            match exit {
                Exit::Commit => {
                    c.worker.try_send(WorkerCmd::Commit(ticket)).unwrap();
                    c.committed(ticket, conn);
                    published.insert(name.clone(), old + 1);
                }
                Exit::Abort => {
                    c.worker.abort(ticket, None);
                    assert!(matches!(c.receive(), WorkerEvent::TxAbortedAck(t, None) if t == ticket));
                    c.worker.close(conn);
                }
                Exit::FailSync => {
                    fs.inject(Op::Sync, "/w.", 0, Fault::AfterSync);
                    assert!(matches!(c.call(WorkerCmd::Commit(ticket)),
                        WorkerEvent::TxAbortedAck(t, Some(IdbError::UnknownError)) if t == ticket));
                    c.worker.close(conn);
                }
                Exit::Disconnect | Exit::Revoke => {
                    let gone = std::mem::replace(c, peer());
                    let (send, wake) = mpsc::sync_channel(1);
                    let sub = owner.subscribe_key(&site, Arc::new(move || { let _ = send.try_send(()); }));
                    if matches!(exit, Exit::Disconnect) {
                        // Keep the grant alive. Disconnect must release the upgrade even
                        // with an unread inbox and a full data queue.
                        let mut worker = gone.worker;
                        assert!((0..u16::MAX).any(|n| worker.try_send(WorkerCmd::List(n.into())).is_err()));
                        drop(worker);
                    } else {
                        drop(gone.grant);
                        assert_eq!(gone.engine.open(&site, name, None), Err(IdbError::SecurityError));
                    }
                    wake.recv_timeout(Duration::from_secs(2)).expect("lease release");
                    owner.unsubscribe(sub);
                    assert_eq!(owner.reserve_transaction(conn, vec!["1".into()], TxMode::ReadOnly),
                        Err(IdbError::InvalidStateError));
                }
                Exit::Delete => unreachable!(),
            }
        }
        for p in peers.iter_mut() { assert_eq!(p.list(), published, "{name:?} {exit:?}"); }
        assert_eq!(owner.databases(&site).unwrap().into_iter().collect::<BTreeMap<_, _>>(), published);
    }
    let recovered = IdbEngine::with_filesystem(Arc::new(fs.power_cut()), None, Default::default(), Default::default()).unwrap();
    assert_eq!(recovered.databases(&site).unwrap().into_iter().collect::<BTreeMap<_, _>>(), published);
    assert_eq!(broker.close_namespace(space).open_handles_after, 0);
}

#[test]
fn strict_publication_is_invisible_to_concurrent_listings_and_quota() {
    let site = origin("a.example");
    let fs = Arc::new(FaultInjectingFs::new());
    let engine = IdbEngine::with_filesystem(fs.clone(), None, Default::default(), Default::default()).unwrap();
    let quota = engine.limits.quota_bytes;
    let device = engine.store(&site).unwrap();
    for version in 1..=2 {
        let ticket = engine.open(&site, "db", Some(version)).unwrap();
        let Ok(OpenResult::Upgrade { mut tx, connection, .. }) = engine.poll_open(ticket) else { panic!("upgrade") };
        tx.durability = Durability::Strict;
        tx.create_object_store(version.to_string(), None, false).unwrap();
        let schema = |s: &IdbSnapshot| s.database(&"db".into()).unwrap().map(|db| {
            let snapshot = db.snapshot().unwrap();
            assert!(snapshot.seek_gt(&[1]).unwrap().is_none());
            snapshot.get(&[1]).unwrap().unwrap()
        });
        let before = device.snapshot().unwrap();
        let original = schema(&before);
        let published = engine.databases(&site).unwrap();
        let (ready, reached) = mpsc::channel();
        let (resume, wait) = mpsc::channel();
        fs.on_nth(Op::Sync, if version == 1 { "/m" } else { "/w." }, 0, move || {
            ready.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| tx.commit(device.as_ref(), quota));
            reached.recv_timeout(Duration::from_secs(5)).unwrap();
            let listed = engine.databases(&site);
            let observed = device.snapshot().unwrap();
            let observed_schema = schema(&observed);
            resume.send(()).unwrap();
            writer.join().unwrap().unwrap();
            assert_eq!(listed, Ok(published));
            assert_eq!(observed.bytes(), before.bytes());
            assert_eq!(observed_schema, original);
        });
        let committed = device.snapshot().unwrap();
        assert!(committed.bytes() > before.bytes());
        let frontiers = committed.database(&"db".into()).unwrap().unwrap().frontiers().unwrap();
        assert_eq!(frontiers.durable_tx_id, version);
        assert_eq!(frontiers.published_tx_id, version);
        assert_eq!(engine.databases(&site).unwrap(), vec![("db".into(), version)]);
        engine.close_connection(connection);
    }
}
