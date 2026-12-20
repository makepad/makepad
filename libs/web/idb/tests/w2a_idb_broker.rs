#![forbid(unsafe_code)]

use makepad_web_idb::*;
use makepad_web_net::{Origin, Url, origin::{StorageNamespace, StoragePartition}};
use paged_store::FaultInjectingFs;
use std::sync::{Arc, mpsc};
use std::time::Duration;

struct Client {
    engine: Arc<IdbEngine>,
    worker: IdbWorker,
    wake: mpsc::Receiver<()>,
}

impl Client {
    fn new(grant: &IdbGrant, origin: &Origin) -> Self {
        let engine = grant.client().unwrap();
        let (send, wake) = mpsc::channel();
        let worker = IdbWorker::new(engine.clone(), origin.into(), Some(Arc::new(move || { let _ = send.send(()); })));
        Self { engine, worker, wake }
    }

    fn call(&mut self, cmd: WorkerCmd) -> WorkerEvent {
        self.worker.try_send(cmd).unwrap();
        loop {
            if let Some(event) = self.worker.receive() { return event; }
            self.wake.recv_timeout(Duration::from_secs(2)).expect("broker wake");
        }
    }

    fn open(&mut self, ticket: u64) -> OpenReply {
        let WorkerEvent::Open(t, Ok(reply)) = self.call(WorkerCmd::Open { ticket, tx: 1 }) else { panic!("open") };
        assert_eq!(t, ticket);
        reply
    }

    fn commit(&mut self, version: u64) {
        assert!(matches!(self.call(WorkerCmd::Commit(1)), WorkerEvent::Committed(1)));
        self.worker.commit_reply_ack(1);
        let WorkerEvent::List(2, Ok(list)) = self.call(WorkerCmd::List(2)) else { panic!("list") };
        assert_eq!(list, [("app".into(), version)]);
    }

    fn add(&mut self, n: u64) {
        let op = RequestOp::Write {
            store: "items".into(), key: Some(IdbKey::Number(n as f64)), add: true,
            value: IdbValue { root: IdbAtom::Ref(0), nodes: vec![IdbNode::Blob {
                mime: "text/plain".into(), name: None, last_modified: 0, bytes: vec![n as u8; 20_000],
            }] },
        };
        let event = self.call(WorkerCmd::Request { tx: 1, task: 3, op });
        assert!(matches!(event, WorkerEvent::TaskOk(1, 3, RequestResult::Key(IdbKey::Number(x))) if x == n as f64),
            "{event:?}");
    }
}

fn first_party(space: StorageNamespace, origin: &Origin) -> StoragePartition {
    space.storage_partition(origin, origin).unwrap()
}

fn keys(engine: &IdbEngine, origin: &Origin, conn: u64) -> Vec<IdbKey> {
    let store = engine.store(origin).unwrap();
    let ticket = engine.queue_transaction(conn, vec!["items".into()], TxMode::ReadOnly).unwrap();
    let tx = engine.poll_transaction(ticket).unwrap().unwrap();
    tx.rows(store.as_ref(), "items", None, None, CursorDirection::Next, None).unwrap()
        .into_iter().map(|row| row.key).collect()
}

#[test]
fn w2a_idb_broker_multiprocess_versionchange_and_fork() {
    let origin = Url::parse("https://a.test/").unwrap().origin();
    let namespace = StorageNamespace::transient();
    let partition = first_party(namespace, &origin);
    let fs = Arc::new(FaultInjectingFs::new());
    let owner = Arc::new(IdbEngine::with_filesystem(fs.clone(), None, Default::default(), Default::default()).unwrap());
    let broker = IdbBroker::default();
    broker.attach(namespace, owner.clone()).unwrap();
    let grant_a = broker.grant(&partition).unwrap();
    let grant_b = broker.grant(&partition).unwrap();
    let mut a = Client::new(&grant_a, &origin);
    let mut b = Client::new(&grant_b, &origin);
    let foreign = Url::parse("https://b.test/").unwrap().origin();
    assert_eq!(a.engine.open(&foreign, "app", None), Err(IdbError::SecurityError));
    assert!(a.engine.store(&origin).is_err());
    let ticket = a.engine.open(&origin, "app", Some(1)).unwrap();
    let OpenReply::Opened { connection, upgrade_from: Some(0), .. } = a.open(ticket) else { panic!("v1") };
    let change = SchemaChange::CreateStore { name: "items".into(), key_path: None, auto_increment: false };
    assert!(matches!(a.call(WorkerCmd::Schema { tx: 1, task: 1, change }), WorkerEvent::SchemaOk(1, 1)));
    a.add(1);
    a.commit(1);
    assert_eq!(b.engine.reserve_transaction(connection, vec!["items".into()], TxMode::ReadWrite),
        Err(IdbError::SecurityError));

    let ticket = b.engine.open(&origin, "app", Some(2)).unwrap();
    assert!(matches!(b.open(ticket), OpenReply::Pending));
    assert_eq!(a.engine.take_versionchange(connection), Some((1, Some(2))));
    a.worker.end_versionchange(connection);
    assert!(matches!(a.call(WorkerCmd::List(1)), WorkerEvent::List(1, Ok(_))));
    assert!(matches!(b.open(ticket), OpenReply::Blocked { old_version: 1, new_version: Some(2) }));
    a.worker.close(connection);
    assert!(matches!(a.call(WorkerCmd::List(1)), WorkerEvent::List(1, Ok(_))));
    let OpenReply::Opened { connection: parent, upgrade_from: Some(1), .. } = b.open(ticket) else { panic!("v2") };
    b.add(2);
    b.commit(2);
    let recovered = IdbEngine::with_filesystem(Arc::new(fs.power_cut()), None, Default::default(), Default::default()).unwrap();
    assert_eq!(recovered.databases(&origin).unwrap(), [("app".into(), 2)]);
    let database = owner.store(&origin).unwrap().snapshot().unwrap().database(&"app".into()).unwrap().unwrap();
    let before = database.wal_pressure().active_snapshot_count;
    let pin = broker.pin_snapshot(namespace).unwrap();
    assert_eq!(database.wal_pressure().active_snapshot_count, before + 1);

    let child = StorageNamespace::transient();
    let fork = broker.fork_namespace(pin, child).unwrap();
    let grant = broker.grant(&first_party(child, &origin)).unwrap();
    let mut c = Client::new(&grant, &origin);
    let ticket = c.engine.open(&origin, "app", Some(3)).unwrap();
    let OpenReply::Opened { connection: fork_conn, upgrade_from: Some(2), .. } = c.open(ticket) else { panic!("fork") };
    c.add(3);
    c.commit(3);
    let ticket = c.engine.reserve_transaction(fork_conn, vec!["items".into()], TxMode::ReadOnly).unwrap();
    assert!(matches!(c.call(WorkerCmd::Begin { tx: 1, ticket, strict: false }), WorkerEvent::Begun(1, Ok(true))));
    let op = RequestOp::Read { store: "items".into(), index: None, range: None, direction: CursorDirection::Next,
        count: None, kind: ReadKind::GetAll };
    let WorkerEvent::TaskOk(1, 4, RequestResult::Rows(ReadKind::GetAll, rows)) =
        c.call(WorkerCmd::Request { tx: 1, task: 4, op }) else { panic!("brokered reads") };
    assert_eq!(rows.len(), 3);
    for (i, (_, value)) in rows.into_iter().enumerate() {
        let value = value.unwrap();
        let IdbNode::Blob { bytes: IdbBlob::Inline(bytes), .. } = &value.nodes[0] else { panic!("IPC sidecar") };
        assert_eq!(bytes, &vec![(i + 1) as u8; 20_000]);
    }
    c.commit(3);
    let parent_keys = [IdbKey::Number(1.), IdbKey::Number(2.)];
    assert_eq!(keys(&owner, &origin, parent), parent_keys);
    assert_eq!(keys(&fork, &origin, fork_conn), [IdbKey::Number(1.), IdbKey::Number(2.), IdbKey::Number(3.)]);
    fork.store(&origin).unwrap().snapshot().unwrap().database(&"app".into()).unwrap().unwrap().verify().unwrap();
    let delete = c.engine.delete_database(&origin, "app").unwrap();
    assert!(matches!(c.open(delete), OpenReply::Pending));
    assert_eq!(c.engine.take_versionchange(fork_conn), Some((3, None)));
    c.worker.close(fork_conn);
    c.worker.end_versionchange(fork_conn);
    assert!(matches!(c.open(delete), OpenReply::Deleted { old_version: 3 }));
    let report = broker.close_namespace(child);
    assert_eq!(report.released_pins, 1);
    assert_eq!(report.open_handles_after, 0);
    assert_eq!(database.wal_pressure().active_snapshot_count, before);
    assert_eq!(c.engine.open(&origin, "app", None), Err(IdbError::SecurityError));
    assert_eq!(keys(&owner, &origin, parent), parent_keys);
    let watch = grant_b.watch_peer(Arc::new(|| {})).unwrap();
    drop(watch);
    assert_eq!(b.engine.open(&origin, "app", None), Err(IdbError::SecurityError));
    let reopen = a.engine.open(&origin, "app", Some(3)).unwrap();
    assert!(matches!(a.open(reopen), OpenReply::Opened { upgrade_from: Some(2), .. }));
    a.worker.abort(1, None);
    assert_eq!(broker.close_namespace(namespace).open_handles_after, 0);
}
