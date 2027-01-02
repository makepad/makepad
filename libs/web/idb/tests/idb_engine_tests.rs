#![forbid(unsafe_code)]

use makepad_web_idb::*;
use makepad_web_net::{DiskKvStore, KvOp, KvStore, Origin};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{SystemTime, UNIX_EPOCH};

fn origin(host: &str) -> Origin {
    Origin::Tuple { scheme: "https".into(), host: host.into(), port: 443 }
}

fn string(s: &str) -> IdbAtom {
    IdbAtom::String(s.encode_utf16().collect())
}
fn string_key(s: &str) -> IdbKey {
    IdbKey::String(s.encode_utf16().collect())
}
fn number(n: u32) -> IdbKey {
    IdbKey::Number(n as f64)
}
fn path(s: &str) -> KeyPath {
    KeyPath::Single(s.to_owned())
}

fn upgrade(engine: &IdbEngine, origin: &Origin, version: u64) -> (u64, TransactionState) {
    let ticket = engine.open(origin, "db", Some(version)).unwrap();
    match engine.poll_open(ticket).unwrap() {
        OpenResult::Upgrade { connection, tx, .. } => (connection, tx),
        _ => panic!("expected an upgrade to version {version}"),
    }
}

fn queue(engine: &IdbEngine, connection: u64, mode: TxMode) -> u64 {
    engine.queue_transaction(connection, vec!["items".into()], mode).unwrap()
}

fn transaction(engine: &IdbEngine, connection: u64, mode: TxMode) -> TransactionState {
    engine.poll_transaction(queue(engine, connection, mode)).unwrap().expect("uncontended transaction")
}

#[test]
fn idb_key_ordering_and_binary_encoding_bijection() {
    use IdbKey::{Array, Binary, Date, Number, String as Units};
    let ordered = vec![
        Number(f64::NEG_INFINITY),
        Number(-f64::MAX),
        Number(-1.0),
        Number(-f64::from_bits(1)),
        Number(0.0),
        Number(f64::from_bits(1)),
        Number(1.0),
        Number(f64::MAX),
        Number(f64::INFINITY),
        Date(-1.0),
        Date(0.0),
        Date(1.0),
        Units(vec![]),
        Units(vec![0]),
        Units(vec![0, 0]),
        Units(vec![1]),
        Units(vec![0xff]),
        Units(vec![0x100]),
        Units(vec![0xd800]),
        Units(vec![0xd800, 0xdc00]),
        Units(vec![0xe000]),
        Binary(vec![]),
        Binary(vec![0]),
        Binary(vec![0, 0]),
        Binary(vec![0, 255]),
        Binary(vec![1]),
        Array(vec![]),
        Array(vec![number(1)]),
        Array(vec![number(1), number(2)]),
        Array(vec![Binary(vec![])]),
        Array(vec![Array(vec![])]),
    ];
    let encoded: Vec<_> = ordered.iter().map(encode_key).collect();
    for (i, key) in ordered.iter().enumerate() {
        assert_eq!(decode_key(&encoded[i]).unwrap(), *key, "round trip at {key:?}");
        for end in 0..encoded[i].len() {
            assert!(decode_key(&encoded[i][..end]).is_err(), "truncated key at {i}/{end}");
        }
        let mut trailing = encoded[i].clone();
        trailing.push(0);
        assert!(decode_key(&trailing).is_err(), "trailing byte after {key:?}");
        for (j, other) in ordered.iter().enumerate() {
            assert_eq!(key.cmp(other), i.cmp(&j), "IDB order of {key:?} and {other:?}");
            assert_eq!(encoded[i].cmp(&encoded[j]), i.cmp(&j), "byte order of {key:?} and {other:?}");
        }
    }
    assert_eq!(Number(-0.0), Number(0.0));
    assert_eq!(encode_key(&Number(-0.0)), encode_key(&Number(0.0)));
    assert_eq!(encode_key(&Date(-0.0)), encode_key(&Date(0.0)));
    assert_eq!(Number(f64::NAN).validate(), Err(IdbError::DataError));
    assert!(decode_key(&encode_key(&Date(f64::NAN))).is_err());
    let nested = (0..64).fold(number(1), |key, _| Array(vec![key]));
    assert_eq!(decode_key(&encode_key(&nested)), Ok(nested.clone()));
    assert_eq!(decode_key(&encode_key(&Array(vec![nested]))), Err(IdbError::DataError));
    assert!(decode_key(&[0x40, 0, 1]).is_err(), "invalid escape");
    assert!(decode_key(&[0x30, 42, 0, 0]).is_err(), "partial UTF-16 code unit");

    let bounds = IdbKeyRange::bound(number(1), number(3), true, false).unwrap();
    assert!(!bounds.includes(&number(1)) && bounds.includes(&number(2)) && bounds.includes(&number(3)));
    assert!(IdbKeyRange::bound(number(1), number(1), false, true).is_err());
    assert!(IdbKeyRange::bound(number(2), number(1), false, false).is_err());
    assert!(IdbKeyRange::only(Number(-0.0)).includes(&Number(0.0)));
    assert!(IdbKeyRange::lower_bound(number(2), true).includes(&Date(0.0)));
    assert!(!IdbKeyRange::upper_bound(number(2), true).includes(&number(2)));

    let graph = IdbValue {
        root: IdbAtom::Ref(0),
        nodes: vec![
            IdbNode::Object(vec![
                ("self".into(), IdbAtom::Ref(0)),
                ("v".into(), IdbAtom::Ref(1)),
                ("alias".into(), IdbAtom::Ref(1)),
                ("cycle".into(), IdbAtom::Ref(3)),
            ]),
            IdbNode::View { kind: Some(4), buffer: 2, offset: 2, len: 1 },
            IdbNode::Buffer(vec![10, 20, 30, 40, 50]),
            IdbNode::Array { len: 1, entries: vec![(0, IdbAtom::Ref(3))], props: vec![] },
        ],
    };
    let bytes = encode_value(&graph).unwrap();
    assert_eq!(decode_value(&bytes), Ok(graph.clone()), "cycles, aliases and views survive storage");
    assert_eq!(graph.extract_key(&path("self.alias"), 1024), Ok(Some(Binary(vec![30, 40]))));
    assert_eq!(graph.extract_key(&path("cycle"), 1024), Err(IdbError::DataError));
    assert!(encode_value(&IdbValue::from(IdbAtom::Ref(1))).is_err(), "dangling reference");
    assert!(decode_value(&bytes[..bytes.len() - 1]).is_err(), "truncated graph");
    assert!(path("Δ.e\u{301}").validate().is_ok());
    assert_eq!(path("two..parts").validate(), Err(IdbError::SyntaxError));
}

#[test]
fn platform_value_references_are_checked_on_storage() {
    let mut graph = IdbValue { root: IdbAtom::Ref(0), nodes: vec![
        IdbNode::ImageData { width: 1, height: 1, space: "srgb".into(), pixels: 1 },
        IdbNode::View { kind: Some(2), buffer: 2, offset: 0, len: 4 },
        IdbNode::Buffer(vec![1, 2, 3, 4]),
        IdbNode::Geometry { kind: 1, values: vec![0., 2., 1., 1.] },
        IdbNode::FileList(vec![5]),
        IdbNode::Blob { mime: String::new(), bytes: vec![], name: Some("a".into()), last_modified: 1 },
    ] };
    assert_eq!(decode_value(&encode_value(&graph).unwrap()).unwrap(), graph);
    graph.nodes[0] = IdbNode::ImageData { width: 2, height: 1, space: "srgb".into(), pixels: 1 };
    assert!(encode_value(&graph).is_err());
    graph.nodes[0] = IdbNode::FileList(vec![0]);
    assert!(encode_value(&graph).is_err());
    graph.nodes[0] = IdbNode::Geometry { kind: 4, values: vec![] };
    assert!(encode_value(&graph).is_err());
}

#[test]
fn array_keys_track_identity_across_siblings_and_multi_entry_members() {
    let array = |items: &[u32]| IdbNode::Array {
        len: items.len() as u32,
        entries: items.iter().enumerate().map(|(i, &id)| (i as u32, IdbAtom::Ref(id))).collect(),
        props: vec![],
    };
    let mut value = IdbValue {
        root: IdbAtom::Ref(0),
        nodes: vec![array(&[1, 2]), array(&[]), array(&[1]), array(&[])],
    };
    let empty = IdbKey::Array(vec![]);
    assert_eq!(value.to_key(1024), Err(IdbError::DataError));
    assert_eq!(value.extract_key(&path(""), 1024), Err(IdbError::DataError));
    assert_eq!(value.index_keys(&path(""), true, 1024), Ok(vec![empty.clone()]));
    // Distinct arrays with equal contents are valid, even with many siblings.
    value.nodes[2] = array(&[3]);
    assert_eq!(value.to_key(1024), Ok(IdbKey::Array(vec![empty.clone(), IdbKey::Array(vec![empty])])));
    let ids: Vec<_> = (1..=80).collect();
    value.nodes = std::iter::once(array(&ids)).chain(ids.iter().map(|_| array(&[]))).collect();
    assert_eq!(value.to_key(1024), Ok(IdbKey::Array(vec![IdbKey::Array(vec![]); 80])));
}

#[test]
fn empty_databases_charge_origin_quota_and_respect_explicit_limits() {
    let site = origin("a.example");
    let create = |engine: &IdbEngine, name: &str| {
        let ticket = engine.open(&site, name, None).unwrap();
        let OpenResult::Upgrade { connection, tx, .. } = engine.poll_open(ticket).unwrap() else {
            panic!("new database");
        };
        engine.close_connection(connection);
        tx
    };
    let engine = IdbEngine::default();
    let storage = engine.store(&site).unwrap();
    let kv = storage.as_ref();
    for i in 0..100 {
        create(&engine, &format!("db{i}")).commit(kv, engine.limits.quota_bytes).unwrap();
    }
    let used = kv.snapshot().unwrap().bytes();
    assert!(used > 0);
    assert_eq!(create(&engine, "overflow").commit(kv, used), Err(IdbError::QuotaExceededError));
    assert_eq!(kv.snapshot().unwrap().bytes(), used);
    assert_eq!(engine.databases(&site).unwrap().len(), 100);

    let limits = IdbLimits { max_databases: 1, ..IdbLimits::default() };
    let engine = IdbEngine::new(IdbStorageProvider::memory(), limits);
    let storage = engine.store(&site).unwrap();
    let first = create(&engine, "first");
    let second = create(&engine, "second");
    first.commit(storage.as_ref(), limits.quota_bytes).unwrap();
    assert_eq!(second.commit(storage.as_ref(), limits.quota_bytes), Err(IdbError::QuotaExceededError));
    let ticket = engine.open(&site, "third", None).unwrap();
    assert!(matches!(engine.poll_open(ticket), Err(IdbError::QuotaExceededError)));
    assert_eq!(engine.databases(&site).unwrap(), vec![("first".into(), 1)]);
}

#[test]
fn schema_size_uses_the_byte_budget_unless_counts_are_configured() {
    let site = origin("a.example");
    let engine = IdbEngine::default();
    let storage = engine.store(&site).unwrap();
    let (connection, mut tx) = upgrade(&engine, &site, 1);
    for i in 0..1000 {
        tx.create_object_store(&i.to_string(), None, false).unwrap();
    }
    for i in 0..64 {
        tx.create_index(storage.as_ref(), "0", &i.to_string(), path("key"), false, false).unwrap();
    }
    tx.commit(storage.as_ref(), engine.limits.quota_bytes).unwrap();
    engine.close_connection(connection);
    let (_, tx) = upgrade(&engine, &site, 2);
    assert_eq!(tx.meta_snapshot.stores.len(), 1000);
    assert_eq!(tx.meta_snapshot.stores[&IdbName::from("0")].indexes.len(), 64);
    tx.abort();

    let limits = IdbLimits { max_stores: 1, max_indexes: 1, ..IdbLimits::default() };
    let engine = IdbEngine::new(IdbStorageProvider::memory(), limits);
    let storage = engine.store(&site).unwrap();
    let (_, mut tx) = upgrade(&engine, &site, 1);
    tx.create_object_store("items", None, false).unwrap();
    assert_eq!(tx.create_object_store("other", None, false), Err(IdbError::QuotaExceededError));
    tx.create_index(storage.as_ref(), "items", "a", path("key"), false, false).unwrap();
    assert_eq!(tx.create_index(storage.as_ref(), "items", "b", path("key"), false, false), Err(IdbError::QuotaExceededError));
}

#[test]
fn readers_retrying_after_a_writer_start_in_order_and_overlap() {
    let engine = IdbEngine::default();
    let site = origin("a.example");
    let storage = engine.store(&site).unwrap();
    let (connection, mut tx) = upgrade(&engine, &site, 1);
    tx.create_object_store("items", None, true).unwrap();
    tx.commit(storage.as_ref(), engine.limits.quota_bytes).unwrap();
    let writer = transaction(&engine, connection, TxMode::ReadWrite);
    let first = queue(&engine, connection, TxMode::ReadOnly);
    let second = queue(&engine, connection, TxMode::ReadOnly);
    assert!(engine.poll_transaction(first).unwrap().is_none());
    writer.abort();
    // The writer's acknowledgement overtakes delivery of the pending reply.
    assert!(engine.poll_transaction(second).unwrap().is_none());
    let (wake, ready) = mpsc::channel();
    let sub = engine.subscribe(Arc::new(move || wake.send(()).unwrap()));
    let a = engine.poll_transaction(first).unwrap().unwrap();
    ready.try_recv().expect("starting the older reader wakes its follower");
    engine.unsubscribe(sub);
    let b = engine.poll_transaction(second).unwrap().expect("readers may overlap");
    a.abort();
    b.abort();
}

#[test]
fn disjoint_readers_can_progress_while_a_writer_is_queued() {
    let engine = IdbEngine::default();
    let site = origin("a.example");
    let storage = engine.store(&site).unwrap();
    let (connection, mut tx) = upgrade(&engine, &site, 1);
    tx.create_object_store("items", None, true).unwrap();
    tx.create_object_store("other", None, true).unwrap();
    tx.commit(storage.as_ref(), engine.limits.quota_bytes).unwrap();

    let writer = transaction(&engine, connection, TxMode::ReadWrite);
    let pending = queue(&engine, connection, TxMode::ReadWrite);
    let overlapping = engine.queue_transaction(connection, vec!["other".into(), "items".into()], TxMode::ReadOnly).unwrap();
    let disjoint = engine.queue_transaction(connection, vec!["other".into()], TxMode::ReadOnly).unwrap();
    assert!(engine.poll_transaction(overlapping).unwrap().is_none());
    let reader = engine.poll_transaction(disjoint).unwrap().expect("unrelated store is readable");
    writer.abort();
    assert!(engine.poll_transaction(overlapping).unwrap().is_none());
    let second = engine.poll_transaction(pending).unwrap().expect("disjoint reader does not block a writer");
    second.abort();
    let shared = engine.poll_transaction(overlapping).unwrap().expect("readers can overlap");
    reader.abort();
    shared.abort();
}

struct Profile(PathBuf);
impl Profile {
    fn new() -> Self {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("makepad-idb-{}-{stamp}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
    fn root(&self, site: &Origin) -> PathBuf {
        self.0.join("idb").join(makepad_web_paged_store::Profile::origin_path(site.to_string().as_bytes()))
    }
    fn engine(&self) -> IdbEngine {
        IdbEngine::new(IdbStorageProvider::profile(self.0.clone()), IdbLimits::default())
    }
}
impl Drop for Profile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn idb_acid_rollback_and_disk_persistence() {
    let profile = Profile::new();
    let site = origin("a.example");
    let other = origin("b.example");
    let key = IdbKeyRange::only(number(1));
    let compound = KeyPath::Sequence(vec!["meta.id".into(), "subject".into()]);
    let mut original = IdbValue {
        root: IdbAtom::Ref(0),
        nodes: vec![IdbNode::Object(vec![("subject".into(), string("first")), ("self".into(), IdbAtom::Ref(0))])],
    };
    let log = {
        let engine = profile.engine();
        let kv = engine.store(&site).unwrap();
        let quota = engine.limits.quota_bytes;
        let staging = profile.root(&site).join("p");
        fs::remove_dir(&staging).unwrap();
        fs::write(&staging, b"").unwrap();
        let ticket = engine.open(&site, "db", None).unwrap();
        assert!(matches!(engine.poll_open(ticket), Err(IdbError::UnknownError)), "staging failure is reported");
        assert!(engine.databases(&site).unwrap().is_empty(), "failed bootstrap never published");
        fs::remove_file(&staging).unwrap();
        let (connection, mut tx) = upgrade(&engine, &site, 1);
        tx.create_object_store("items", Some(path("meta.id")), true).unwrap();
        tx.create_index(kv.as_ref(), "items", "pair", compound.clone(), false, false).unwrap();
        assert_eq!(tx.add(kv.as_ref(), "items", &mut original, None), Ok(number(1)));
        assert_eq!(original.extract_key(&path("self.meta.id"), 1024), Ok(Some(number(1))), "inline injection through alias");
        assert_eq!(original.extract_key(&compound, 1024), Ok(Some(IdbKey::Array(vec![number(1), string_key("first")]))));
        tx.commit(kv.as_ref(), quota).unwrap();

        let mut databases = fs::read_dir(profile.root(&site).join("d")).unwrap();
        let dir = databases.next().unwrap().unwrap().path();
        assert!(databases.next().is_none());
        let log = dir.join("m");
        let saved = fs::read(&log).unwrap();
        assert_eq!(&saved[..8], b"MKPIDB03");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &std::path::Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&profile.0.join("idb")), 0o700);
            assert_eq!(mode(&dir), 0o700);
            assert_eq!(mode(&log), 0o600);
            assert_eq!(mode(&profile.0.join("idb/lock")), 0o600);
        }
        let blank = || IdbValue { root: IdbAtom::Ref(0), nodes: vec![IdbNode::Object(vec![])] };
        // A directory in the first WAL's place forces a real failure at commit.
        let blocked = dir.join("w.2");
        fs::create_dir(&blocked).unwrap();
        let mut failed = transaction(&engine, connection, TxMode::ReadWrite);
        failed.add(kv.as_ref(), "items", &mut blank(), None).unwrap();
        assert_eq!(failed.commit(kv.as_ref(), quota), Err(IdbError::UnknownError));
        assert_eq!(fs::read(&log).unwrap(), saved, "failed batch never published");
        fs::remove_dir(blocked).unwrap();
        let mut edit = transaction(&engine, connection, TxMode::ReadWrite);
        assert_eq!(edit.add(kv.as_ref(), "items", &mut blank(), None), Ok(number(2)));
        edit.delete(kv.as_ref(), "items", &key).unwrap();
        assert_eq!(edit.get(kv.as_ref(), "items", &key), Ok(None));
        let reader = queue(&engine, connection, TxMode::ReadOnly);
        let writer = queue(&engine, connection, TxMode::ReadWrite);
        assert!(engine.poll_transaction(reader).unwrap().is_none(), "reader waits for active writer");
        assert!(engine.poll_transaction(writer).unwrap().is_none(), "second writer waits");
        edit.abort();
        assert_eq!(fs::read(&log).unwrap(), saved, "abort wrote no bytes");
        assert!(engine.poll_transaction(writer).unwrap().is_none(), "queued reader starts first");
        let read = engine.poll_transaction(reader).unwrap().unwrap();
        assert_eq!(read.get_all(kv.as_ref(), "items", None, None), Ok(vec![original.clone()]));
        assert_eq!(read.meta_snapshot.stores[&IdbName::from("items")].key_generator, 2, "aborted generator is reusable");
        assert!(engine.poll_transaction(writer).unwrap().is_none(), "reader retains a consistent view");
        read.commit(kv.as_ref(), quota).unwrap();

        let mut edit = engine.poll_transaction(writer).unwrap().unwrap();
        assert_eq!(edit.add(kv.as_ref(), "items", &mut blank(), None), Ok(number(2)));
        assert_eq!(edit.commit(kv.as_ref(), kv.snapshot().unwrap().bytes()), Err(IdbError::QuotaExceededError));
        assert_eq!(fs::read(&log).unwrap(), saved, "quota failure leaves the log intact");
        let read = transaction(&engine, connection, TxMode::ReadOnly);
        assert_eq!(read.get(kv.as_ref(), "items", &key), Ok(Some(original.clone())));
        read.commit(kv.as_ref(), quota).unwrap();
        engine.close_connection(connection);

        let (_, mut edit) = upgrade(&engine, &site, 2);
        edit.delete_object_store(kv.as_ref(), "items").unwrap();
        edit.create_object_store("replacement", None, false).unwrap();
        edit.abort();
        assert_eq!(engine.databases(&site).unwrap(), vec![("db".into(), 1)], "aborted version change rolled back");

        assert!(engine.databases(&other).unwrap().is_empty());
        let other_kv = engine.store(&other).unwrap();
        let (other_conn, mut edit) = upgrade(&engine, &other, 1);
        edit.create_object_store("other", None, false).unwrap();
        edit.commit(other_kv.as_ref(), quota).unwrap();
        engine.close_connection(other_conn);
        assert_eq!(engine.open(&Origin::opaque(), "db", None), Err(IdbError::SecurityError));
        log
    };

    {
        let engine = profile.engine();
        let kv = engine.store(&site).unwrap();
        let ticket = engine.open(&site, "db", None).unwrap();
        let OpenResult::Opened { connection, metadata } = engine.poll_open(ticket).unwrap() else {
            panic!("persisted schema")
        };
        assert_eq!(metadata.version, 1);
        let store = &metadata.stores[&IdbName::from("items")];
        assert_eq!((store.key_generator, &store.key_path), (2, &Some(path("meta.id"))));
        assert!(store.auto_increment && store.indexes[&IdbName::from("pair")].key_path == compound);
        let read = transaction(&engine, connection, TxMode::ReadOnly);
        assert_eq!(read.get_all(kv.as_ref(), "items", None, None), Ok(vec![original]));
        read.commit(kv.as_ref(), engine.limits.quota_bytes).unwrap();
        engine.close_connection(connection);
    }
    let mut corrupt = fs::read(&log).unwrap();
    corrupt[0] ^= 1;
    fs::write(&log, &corrupt).unwrap();
    let engine = profile.engine();
    assert_eq!(engine.databases(&site), Err(IdbError::UnknownError), "a damaged bootstrap must not appear empty");
    assert_eq!(engine.databases(&other).unwrap(), vec![("db".into(), 1)], "other origin survives corruption");
}

fn record(email: &str, tags: &[&str]) -> IdbValue {
    // Hole, null, and an unkeyable object exercise multiEntry's per-element conversion.
    let mut entries: Vec<_> = tags.iter().enumerate().map(|(i, s)| (i as u32, string(s))).collect();
    let n = entries.len() as u32;
    entries.extend([(n + 1, IdbAtom::Null), (n + 2, IdbAtom::Ref(0))]);
    IdbValue {
        root: IdbAtom::Ref(0),
        nodes: vec![
            IdbNode::Object(vec![("email".into(), string(email)), ("tags".into(), IdbAtom::Ref(1))]),
            IdbNode::Array { len: n + 3, entries, props: Vec::new() },
        ],
    }
}

fn cursor_rows(store: &dyn IdbKvBackend, tx: &TransactionState, direction: CursorDirection) -> Vec<CursorRow> {
    let mut cursor = Cursor::open(store, tx, "items", Some("tags"), None, direction).unwrap();
    let mut rows = Vec::new();
    while let Some(row) = cursor.current.clone() {
        rows.push(row);
        cursor.continue_to(store, tx, None).unwrap();
    }
    rows
}

fn row(tag: &str, id: u32) -> CursorRow {
    CursorRow { key: string_key(tag), primary_key: number(id) }
}

#[test]
fn idb_unique_and_multientry_indexes_and_cursors() {
    use CursorDirection::{Next, NextUnique, Prev, PrevUnique};
    let engine = IdbEngine::default();
    let site = origin("a.example");
    let storage = engine.store(&site).unwrap();
    let kv = storage.as_ref();
    let (connection, mut tx) = upgrade(&engine, &site, 1);
    tx.create_object_store("items", None, true).unwrap();
    let first = record("first", &["a", "b", "a"]);
    tx.add(kv, "items", &mut first.clone(), None).unwrap();
    // Existing records are included when building the indexes.
    tx.create_index(kv, "items", "email", path("email"), true, false).unwrap();
    tx.create_index(kv, "items", "tags", path("tags"), false, true).unwrap();
    assert_eq!(tx.add(kv, "items", &mut record("second", &["c", "a"]), None), Ok(number(2)));
    assert_eq!(tx.add(kv, "items", &mut record("first", &["x"]), None), Err(IdbError::ConstraintError));
    assert_eq!(
        tx.add(kv, "items", &mut record("third", &["b"]), None),
        Ok(number(3)),
        "failed add preserved generator"
    );
    assert_eq!(
        tx.put(kv, "items", &mut record("second", &["x"]), Some(number(1)), false),
        Err(IdbError::ConstraintError)
    );
    assert_eq!(
        tx.get(kv, "items", &IdbKeyRange::only(number(1))),
        Ok(Some(first)),
        "failed overwrite preserved record"
    );
    let next = vec![row("a", 1), row("a", 2), row("b", 1), row("b", 3), row("c", 2)];
    assert_eq!(cursor_rows(kv, &tx, Next), next, "merged overlay order");
    tx.commit(kv, engine.limits.quota_bytes).unwrap();

    let mut tx = transaction(&engine, connection, TxMode::ReadWrite);
    assert_eq!(cursor_rows(kv, &tx, Next), next, "persisted deduplicated multiEntry index");
    assert_eq!(cursor_rows(kv, &tx, Prev), next.iter().rev().cloned().collect::<Vec<_>>());
    assert_eq!(cursor_rows(kv, &tx, NextUnique), vec![row("a", 1), row("b", 1), row("c", 2)]);
    assert_eq!(cursor_rows(kv, &tx, PrevUnique), vec![row("c", 2), row("b", 1), row("a", 1)]);

    let mut cursor = Cursor::open(kv, &tx, "items", Some("tags"), None, Next).unwrap();
    assert_eq!(cursor.advance(kv, &tx, 0), Err(IdbError::TypeError));
    cursor.advance(kv, &tx, 2).unwrap();
    assert_eq!(cursor.current, Some(row("b", 1)));
    assert_eq!(cursor.continue_primary_key(kv, &tx, &string_key("b"), &number(1)), Err(IdbError::DataError));
    cursor.continue_primary_key(kv, &tx, &string_key("b"), &number(2)).unwrap();
    assert_eq!(cursor.current, Some(row("b", 3)), "seek to an absent primary key selects its successor");
    cursor.update(kv, &mut tx, &mut record("third", &["d"])).unwrap();
    cursor.continue_to(kv, &tx, None).unwrap();
    assert_eq!(cursor.current, Some(row("c", 2)), "cursor survives its old index entry being removed");
    cursor.delete(kv, &mut tx).unwrap();
    cursor.continue_to(kv, &tx, None).unwrap();
    assert_eq!(cursor.current, Some(row("d", 3)));
    assert_eq!(cursor_rows(kv, &tx, Next), vec![row("a", 1), row("b", 1), row("d", 3)]);
    let range = IdbKeyRange::bound(string_key("a"), string_key("d"), true, false).unwrap();
    let mut reverse = Cursor::open(kv, &tx, "items", Some("tags"), Some(range), Prev).unwrap();
    reverse.continue_to(kv, &tx, Some(&string_key("c"))).unwrap();
    assert_eq!(reverse.current, Some(row("b", 1)), "reverse key seek within bounds");
    reverse.advance(kv, &tx, 1).unwrap();
    assert_eq!(reverse.current, None, "open lower bound excludes the next row");
    tx.abort();
}

#[test]
fn a_profile_written_before_the_log_existed_still_opens() {
    let profile = Profile::new();
    let site = origin("a.example");
    let engine = profile.engine();
    let kv = engine.store(&site).unwrap();
    let (connection, mut tx) = upgrade(&engine, &site, 1);
    tx.create_object_store("items", None, false).unwrap();
    tx.put(kv.as_ref(), "items", &mut string("kept").into(), Some(number(1)), false).unwrap();
    tx.commit(kv.as_ref(), engine.limits.quota_bytes).unwrap();
    engine.close_connection(connection);
    let snapshot = kv.snapshot().unwrap().database(&"db".into()).unwrap().unwrap().snapshot().unwrap();
    let metadata = snapshot.get(&[1]).unwrap().unwrap();
    let (_, mut record) = snapshot.seek_ge(&[2]).unwrap().unwrap();
    record.splice(..7, b"IDBV01".iter().copied());
    let key: String = encode_key(&number(1)).iter().map(|b| format!("{b:02x}")).collect();
    let records = [KvOp::Put("m/6462".into(), metadata), KvOp::Put(format!("d/6462/1/{key}"), record)];
    drop((kv, engine));

    let old = Profile::new();
    DiskKvStore::open(&old.0, &site.to_string()).unwrap().apply_batch(&records).unwrap();
    for version in [1, 2] {
        // The second round recovers the paged bootstrap and subsequent WAL.
        let engine = old.engine();
        let kv = engine.store(&site).unwrap();
        assert_eq!(engine.databases(&site).unwrap(), vec![("db".into(), version)]);
        let (_, tx) = upgrade(&engine, &site, version + 1);
        assert_eq!(tx.get(kv.as_ref(), "items", &IdbKeyRange::only(number(1))), Ok(Some(string("kept").into())));
        tx.commit(kv.as_ref(), engine.limits.quota_bytes).unwrap();
    }
}

#[test]
fn embedded_content_gets_its_own_databases_under_each_top_level_site() {
    let widget = origin("widget.example");
    let own = StorageKey::from(&widget);
    assert_eq!(StorageKey::new("https://widget.example", &widget), own);
    assert_eq!(StorageKey::new("https://example.co.uk", &origin("shop.example.co.uk")), (&origin("shop.example.co.uk")).into());
    let insecure = StorageKey::new("http://widget.example", &widget);
    let (news, shop) = (StorageKey::new("https://news.test", &widget), StorageKey::new("https://shop.test", &widget));
    assert!(insecure.is_third_party() && news.is_third_party() && !own.is_third_party());

    let profile = Profile::new();
    let create = |engine: &IdbEngine, key: &StorageKey, name: &str| {
        let ticket = engine.open(key, name, None).unwrap();
        let OpenResult::Upgrade { connection, tx, .. } = engine.poll_open(ticket).unwrap() else { panic!("{name} exists") };
        tx.commit(engine.store(key).unwrap().as_ref(), engine.limits.quota_bytes).unwrap();
        connection
    };
    {
        let engine = profile.engine();
        let connections = [&own, &news, &shop].map(|key| create(&engine, key, "db"));
        create(&engine, &news, "only news");
        // Deleting one partition's database asks nothing of the others' connections.
        engine.close_connection(connections[2]);
        let delete = engine.delete_database(&shop, "db").unwrap();
        assert!(matches!(engine.poll_open(delete).unwrap(), OpenResult::Deleted { old_version: 1 }));
        assert!(connections.iter().all(|&connection| engine.take_versionchange(connection).is_none()));
    }
    let engine = profile.engine();
    let db = || (IdbName::from("db"), 1);
    assert_eq!(engine.databases(&widget).unwrap(), vec![db()]);
    assert_eq!(engine.databases(&news).unwrap(), vec![db(), ("only news".into(), 1)]);
    assert!(engine.databases(&shop).unwrap().is_empty() && engine.databases(&insecure).unwrap().is_empty());

    // The page's worker answers for the key a request was made with.
    let engine = Arc::new(engine);
    let (wake, woken) = mpsc::channel();
    let mut worker = IdbWorker::new(engine.clone(), news.clone(), Some(Arc::new(move || wake.send(()).unwrap_or_default())));
    worker.try_send(WorkerCmd::List(7)).ok().unwrap();
    woken.recv().unwrap();
    assert!(matches!(worker.receive(), Some(WorkerEvent::List(7, Ok(list))) if list.len() == 2));
    let ticket = engine.open(&news, "only news", None).unwrap();
    worker.try_send(WorkerCmd::Open { ticket, tx: 1 }).ok().unwrap();
    woken.recv().unwrap();
    let Some(WorkerEvent::Open(_, Ok(OpenReply::Opened { connection, metadata, upgrade_from: None }))) = worker.receive()
        else { panic!("open reply") };
    assert_eq!(metadata.name, "only news".into());
    let ticket = engine.open(&own, "only news", None).unwrap();
    worker.try_send(WorkerCmd::Open { ticket, tx: 2 }).unwrap();
    woken.recv().unwrap();
    assert!(matches!(worker.receive(), Some(WorkerEvent::Open(_, Err(IdbError::SecurityError)))));
    engine.cancel_open(ticket);
    worker.close(connection);
    drop(worker);
    drop(engine);
    assert_eq!(profile.engine().databases(&news).unwrap().len(), 2);
}

#[test]
fn a_close_after_the_versionchange_events_comes_too_late_to_spare_the_blocked_event() {
    let site = origin("a.example");
    for closes_in_handler in [false, true] {
        let engine = IdbEngine::default();
        let (first, tx) = upgrade(&engine, &site, 1);
        tx.commit(engine.store(&site).unwrap().as_ref(), engine.limits.quota_bytes).unwrap();
        let open = engine.open(&site, "db", None).unwrap();
        let OpenResult::Opened { connection: second, .. } = engine.poll_open(open).unwrap() else { panic!("opens") };
        let delete = engine.delete_database(&site, "db").unwrap();
        assert!(matches!(engine.poll_open(delete).unwrap(), OpenResult::Pending));
        for connection in [first, second] {
            assert_eq!(engine.take_versionchange(connection), Some((1, None)));
            if closes_in_handler || connection == second {
                engine.close_connection(connection);
            }
            engine.end_versionchange(connection);
            if connection == first {
                assert!(matches!(engine.poll_open(delete).unwrap(), OpenResult::Pending), "an event is not over");
            }
        }
        // A timer of the page, before the request is polled again.
        engine.close_connection(first);
        if !closes_in_handler {
            assert!(matches!(engine.poll_open(delete).unwrap(), OpenResult::Blocked { old_version: 1, new_version: None }));
        }
        assert!(matches!(engine.poll_open(delete).unwrap(), OpenResult::Deleted { old_version: 1 }));
    }
}

#[test]
fn a_waiting_transaction_starts_only_after_commit_ack_or_disconnect() {
    let engine = Arc::new(IdbEngine::default());
    let site = origin("a.example");
    let storage = engine.store(&site).unwrap();
    let (connection, mut tx) = upgrade(&engine, &site, 1);
    tx.create_object_store("items", None, true).unwrap();
    tx.commit(storage.as_ref(), engine.limits.quota_bytes).unwrap();
    for takes_reply in [true, false] {
        let first = queue(&engine, connection, TxMode::ReadWrite);
        let second = queue(&engine, connection, TxMode::ReadWrite);
        let (wake, woken) = mpsc::channel();
        let mut worker = IdbWorker::new(engine.clone(), (&site).into(), Some(Arc::new(move || wake.send(()).unwrap_or_default())));
        worker.try_send(WorkerCmd::Begin { tx: 1, ticket: first, strict: false }).unwrap();
        woken.recv().unwrap();
        assert!(matches!(worker.receive(), Some(WorkerEvent::Begun(1, Ok(true)))));
        worker.try_send(WorkerCmd::Commit(1)).unwrap();
        woken.recv().unwrap();
        assert!(engine.poll_transaction(second).unwrap().is_none(), "the page hasn't heard of the commit");
        let (send, released) = mpsc::channel();
        let sub = engine.subscribe(Arc::new(move || send.send(()).unwrap_or_default()));
        if takes_reply {
            assert!(matches!(worker.receive(), Some(WorkerEvent::Committed(1))));
            assert!(engine.poll_transaction(second).unwrap().is_none(), "complete is still running");
            worker.commit_reply_ack(1);
        } else {
            // A page that went away holds up nobody.
            drop(worker);
        }
        released.recv_timeout(std::time::Duration::from_secs(2)).expect("lease released");
        engine.unsubscribe(sub);
        engine.poll_transaction(second).unwrap().expect("starts").abort();
    }
}

#[test]
fn a_key_subscriber_hears_only_its_own_key() {
    let engine = IdbEngine::default();
    let count = || Arc::new(AtomicUsize::new(0));
    let (all, one) = (count(), count());
    let counter = |count: &Arc<AtomicUsize>| -> Arc<dyn Fn() + Send + Sync> {
        let count = count.clone();
        Arc::new(move || { count.fetch_add(1, Ordering::Relaxed); })
    };
    engine.subscribe(counter(&all));
    let id = engine.subscribe_key(&origin("a.example"), counter(&one));
    engine.open(&origin("b.example"), "db", None).unwrap();
    assert_eq!((all.load(Ordering::Relaxed), one.load(Ordering::Relaxed)), (1, 0));
    engine.open(&origin("a.example"), "db", None).unwrap();
    assert_eq!((all.load(Ordering::Relaxed), one.load(Ordering::Relaxed)), (2, 1));
    engine.unsubscribe(id);
    engine.open(&origin("a.example"), "db", None).unwrap();
    assert_eq!((all.load(Ordering::Relaxed), one.load(Ordering::Relaxed)), (3, 1));
}

/// Counts the waits for the device and can refuse them.
struct Device {
    kv: Arc<dyn IdbKvBackend>,
    syncs: AtomicUsize,
    broken: bool,
}
impl IdbKvBackend for Device {
    fn snapshot(&self) -> Result<IdbSnapshot, IdbError> { self.kv.snapshot() }
    fn commit(&self, ops: IdbCommit<'_>, durability: Durability) -> Result<(), IdbError> {
        if durability == Durability::Strict {
            self.syncs.fetch_add(1, Ordering::Relaxed);
            if self.broken { return Err(IdbError::UnknownError); }
        }
        self.kv.commit(ops, durability)
    }
}

#[test]
fn only_a_strict_transaction_waits_for_the_device_and_it_fails_whole() {
    let engine = IdbEngine::default();
    let site = origin("a.example");
    let mut device = Device { kv: engine.store(&site).unwrap(), syncs: AtomicUsize::new(0), broken: false };
    let quota = engine.limits.quota_bytes;
    let (connection, mut tx) = upgrade(&engine, &site, 1);
    tx.create_object_store("items", None, true).unwrap();
    tx.add(&device, "items", &mut string("first").into(), None).unwrap();
    tx.commit(&device, quota).unwrap();
    assert_eq!(device.syncs.load(Ordering::Relaxed), 0);

    let contents = |device: &Device| {
        let snapshot = device.snapshot().unwrap().database(&"db".into()).unwrap().unwrap().snapshot().unwrap();
        let (meta, data) = (snapshot.get(&[1]).unwrap().unwrap(), snapshot.seek_ge(&[2]).unwrap().unwrap());
        assert!(snapshot.seek_gt(&data.0).unwrap().is_none());
        (meta, data)
    };
    let before = contents(&device);
    for broken in [true, false] {
        device.broken = broken;
        let mut tx = transaction(&engine, connection, TxMode::ReadWrite);
        tx.durability = Durability::Strict;
        tx.delete(&device, "items", &IdbKeyRange::only(number(1))).unwrap();
        tx.add(&device, "items", &mut string("second").into(), None).unwrap();
        assert_eq!(tx.commit(&device, quota), if broken { Err(IdbError::UnknownError) } else { Ok(()) });
        assert_eq!(contents(&device) == before, broken);
    }
    assert_eq!(device.syncs.load(Ordering::Relaxed), 2);
}

#[test]
fn a_hostile_page_meets_the_limits_before_it_commits() {
    let site = origin("a.example");
    let engine = IdbEngine::default();
    let (_, mut tx) = upgrade(&engine, &site, 1);
    let limits = engine.limits;
    for i in 0..limits.max_stores {
        tx.create_object_store(&i.to_string(), None, false).unwrap();
    }
    assert_eq!(tx.create_object_store("one more", None, false), Err(IdbError::QuotaExceededError));
    tx.delete_object_store(engine.store(&site).unwrap().as_ref(), "0").unwrap();
    tx.create_object_store("one more", None, false).unwrap();
    tx.abort();

    let limits = IdbLimits { quota_bytes: 10_000, ..limits };
    let engine = IdbEngine::new(IdbStorageProvider::memory(), limits);
    let storage = engine.store(&site).unwrap();
    let kv = storage.as_ref();
    let (connection, mut tx) = upgrade(&engine, &site, 1);
    let long = "n".repeat(2000); // 4,000 bytes of UTF-16
    tx.create_object_store("items", None, true).unwrap();
    tx.create_object_store(&format!("{long}1"), None, true).unwrap();
    tx.create_object_store(&format!("{long}2"), None, true).unwrap();
    assert_eq!(tx.create_object_store(&format!("{long}3"), None, true), Err(IdbError::QuotaExceededError));
    assert_eq!(tx.create_index(kv, "items", &format!("{long}4"), path("k"), false, false), Err(IdbError::QuotaExceededError));
    tx.delete_object_store(kv, &format!("{long}1")).unwrap();
    tx.delete_object_store(kv, &format!("{long}2")).unwrap();
    tx.commit(kv, limits.quota_bytes).unwrap();

    // Data is refused by the request that would pass the quota. The transaction goes on.
    let mut tx = transaction(&engine, connection, TxMode::ReadWrite);
    let blob = |byte| IdbValue { root: IdbAtom::Ref(0), nodes: vec![IdbNode::Buffer(vec![byte; 4000])] };
    tx.add(kv, "items", &mut blob(1), None).unwrap();
    tx.add(kv, "items", &mut blob(2), None).unwrap();
    assert_eq!(tx.add(kv, "items", &mut blob(3), None), Err(IdbError::QuotaExceededError));
    tx.put(kv, "items", &mut blob(4), Some(number(2)), false).expect("replacing a record takes no more room");
    tx.delete(kv, "items", &IdbKeyRange::only(number(1))).unwrap();
    assert_eq!(tx.add(kv, "items", &mut blob(5), None), Ok(number(3)), "the refused request took no key");
    tx.commit(kv, limits.quota_bytes).unwrap();
}

#[test]
fn renames_keep_records_indexes_and_cursors_and_abort_restores_the_names() {
    use CursorDirection::Next;
    let engine = IdbEngine::default();
    let site = origin("a.example");
    let storage = engine.store(&site).unwrap();
    let kv = storage.as_ref();
    let (connection, mut tx) = upgrade(&engine, &site, 1);
    tx.create_object_store("items", None, true).unwrap();
    tx.create_object_store("other", None, true).unwrap();
    tx.create_index(kv, "items", "tags", path("tags"), false, true).unwrap();
    tx.create_index(kv, "items", "email", path("email"), true, false).unwrap();
    for (email, tag) in [("first", "a"), ("second", "b")] {
        tx.add(kv, "items", &mut record(email, &[tag]), None).unwrap();
    }
    tx.commit(kv, engine.limits.quota_bytes).unwrap();
    let mut read = transaction(&engine, connection, TxMode::ReadWrite);
    assert_eq!(read.rename_object_store("items", "books"), Err(IdbError::InvalidStateError));
    assert_eq!(read.rename_index("items", "tags", "labels"), Err(IdbError::InvalidStateError));
    read.abort();
    engine.close_connection(connection);

    for commits in [false, true] {
        let (connection, mut tx) = upgrade(&engine, &site, 2);
        assert_eq!(tx.rename_object_store("items", "other"), Err(IdbError::ConstraintError));
        assert_eq!(tx.rename_object_store("missing", "books"), Err(IdbError::NotFoundError));
        assert_eq!(tx.rename_index("items", "tags", "email"), Err(IdbError::ConstraintError));
        assert_eq!(tx.rename_index("items", "missing", "labels"), Err(IdbError::NotFoundError));
        let mut cursor = Cursor::open(kv, &tx, "items", Some("tags"), None, Next).unwrap();
        tx.rename_object_store("items", "items").unwrap();
        tx.rename_object_store("items", "books").unwrap();
        tx.rename_index("books", "tags", "labels").unwrap();
        assert_eq!(tx.get(kv, "items", &IdbKeyRange::only(number(1))), Err(IdbError::NotFoundError));
        assert_eq!(tx.add(kv, "books", &mut record("third", &["c"]), None), Ok(number(3)), "the key generator goes on");
        assert_eq!(tx.add(kv, "books", &mut record("first", &[]), None), Err(IdbError::ConstraintError));
        cursor.continue_to(kv, &tx, None).unwrap();
        cursor.delete(kv, &mut tx).unwrap();
        cursor.continue_to(kv, &tx, None).unwrap();
        assert_eq!(cursor.current, Some(row("c", 3)), "the cursor follows its renamed source");
        // The old name is free again.
        tx.create_object_store("items", None, false).unwrap();
        if commits { tx.commit(kv, engine.limits.quota_bytes).unwrap() } else { tx.abort() }
        engine.close_connection(connection);
    }
    let (_, tx) = upgrade(&engine, &site, 3);
    assert_eq!(tx.scope, ["books", "items", "other"].map(IdbName::from));
    assert_eq!(tx.meta_snapshot.stores[&IdbName::from("books")].indexes.keys().cloned().collect::<Vec<_>>(), ["email", "labels"].map(IdbName::from));
    assert_eq!(tx.rows(kv, "books", Some("labels"), None, Next, None), Ok(vec![row("a", 1), row("c", 3)]));
}

#[test]
fn rows_match_a_plain_filter_for_every_range_direction_and_count() {
    use CursorDirection::{Next, NextUnique, Prev, PrevUnique};
    let engine = IdbEngine::default();
    let site = origin("a.example");
    let storage = engine.store(&site).unwrap();
    let kv = storage.as_ref();
    let (connection, mut tx) = upgrade(&engine, &site, 1);
    tx.create_object_store("items", None, false).unwrap();
    tx.create_index(kv, "items", "tags", path("tags"), false, true).unwrap();
    let put = |tx: &mut TransactionState, id: u32, tags: &[&str]| {
        tx.put(kv, "items", &mut record("x", tags), Some(number(id)), false).unwrap();
    };
    for (id, tags) in [(2, &["b"][..]), (4, &["b", "c"]), (6, &["d"]), (8, &["a", "d"])] {
        put(&mut tx, id, tags);
    }
    tx.commit(kv, engine.limits.quota_bytes).unwrap();
    // Pending changes fall before, between and after the committed entries; some undo each other.
    let mut tx = transaction(&engine, connection, TxMode::ReadWrite);
    for (id, tags) in [(1, &["b"][..]), (3, &["c"]), (5, &["a", "e"]), (6, &["b"]), (9, &["d"])] {
        put(&mut tx, id, tags);
    }
    for id in [1, 4, 5, 8] {
        tx.delete(kv, "items", &IdbKeyRange::only(number(id))).unwrap();
    }
    put(&mut tx, 5, &["c", "d"]);
    let ids = [2, 3, 5, 6, 9];
    let tagged = [("b", 2), ("b", 6), ("c", 3), ("c", 5), ("d", 5), ("d", 9)];
    let by_id: Vec<_> = ids.map(|id| CursorRow { key: number(id), primary_key: number(id) }).into();
    let by_tag: Vec<_> = tagged.map(|(tag, id)| row(tag, id)).into();

    let id_keys: Vec<_> = (1..=9).map(number).collect();
    let tag_keys: Vec<_> = ["a", "b", "bb", "c", "d", "e"].map(string_key).into();
    for (index, all, keys) in [(None, by_id, id_keys), (Some("tags"), by_tag, tag_keys)] {
        let bounds: Vec<_> = std::iter::once(None).chain(keys.into_iter().map(Some)).collect();
        for (lower, upper, open) in bounds.iter().flat_map(|l| bounds.iter().flat_map(move |u| (0..4).map(move |o| (l, u, o)))) {
            let range = IdbKeyRange { lower: lower.clone(), upper: upper.clone(), lower_open: open & 1 != 0, upper_open: open & 2 != 0 };
            for direction in [Next, NextUnique, Prev, PrevUnique] {
                let mut expected: Vec<_> = all.iter().filter(|row| range.includes(&row.key)).cloned().collect();
                if matches!(direction, NextUnique | PrevUnique) { expected.dedup_by(|b, a| a.key == b.key); }
                if matches!(direction, Prev | PrevUnique) { expected.reverse(); }
                for count in [None, Some(0), Some(1), Some(2)] {
                    let expected = expected.iter().take(count.unwrap_or(usize::MAX)).cloned().collect::<Vec<_>>();
                    let rows = tx.rows(kv, "items", index, Some(&range), direction, count);
                    assert_eq!(rows, Ok(expected), "{index:?} {range:?} {direction:?} {count:?}");
                }
            }
        }
    }
}

#[test]
fn a_cursor_passes_over_deleted_rows_and_finds_new_ones() {
    use CursorDirection::{Next, NextUnique, Prev};
    let engine = IdbEngine::default();
    let site = origin("a.example");
    let storage = engine.store(&site).unwrap();
    let kv = storage.as_ref();
    let (connection, mut tx) = upgrade(&engine, &site, 1);
    tx.create_object_store("items", None, true).unwrap();
    tx.create_index(kv, "items", "tags", path("tags"), false, true).unwrap();
    for tag in ["a", "a", "b", "b", "c", "d"] {
        tx.add(kv, "items", &mut record("x", &[tag]), None).unwrap();
    }
    tx.commit(kv, engine.limits.quota_bytes).unwrap();
    let delete = |tx: &mut TransactionState, id| tx.delete(kv, "items", &IdbKeyRange::only(number(id))).unwrap();
    let at = |cursor: &Cursor| cursor.current.as_ref().map(|row| row.primary_key.clone());

    let mut tx = transaction(&engine, connection, TxMode::ReadWrite);
    let mut cursor = Cursor::open(kv, &tx, "items", None, None, Next).unwrap();
    delete(&mut tx, 1);
    delete(&mut tx, 3);
    cursor.advance(kv, &tx, 2).unwrap();
    assert_eq!(at(&cursor), Some(number(4)), "advance counts only rows that exist");
    cursor.update(kv, &mut tx, &mut record("x", &["z"])).unwrap();
    delete(&mut tx, 5);
    cursor.continue_to(kv, &tx, Some(&number(5))).unwrap();
    assert_eq!(at(&cursor), Some(number(6)), "continue(key) lands on the next row that exists");
    tx.add(kv, "items", &mut record("x", &["b"]), None).unwrap();
    cursor.delete(kv, &mut tx).unwrap();
    cursor.continue_to(kv, &tx, None).unwrap();
    assert_eq!(at(&cursor), Some(number(7)), "a row added behind the cursor is found");
    cursor.continue_to(kv, &tx, None).unwrap();
    assert_eq!(cursor.current, None);
    tx.abort();

    let mut tx = transaction(&engine, connection, TxMode::ReadWrite);
    let mut unique = Cursor::open(kv, &tx, "items", Some("tags"), None, NextUnique).unwrap();
    let mut reverse = Cursor::open(kv, &tx, "items", Some("tags"), None, Prev).unwrap();
    delete(&mut tx, 3);
    unique.continue_to(kv, &tx, None).unwrap();
    assert_eq!(unique.current, Some(row("b", 4)), "the next record with the same key takes the place");
    reverse.continue_primary_key(kv, &tx, &string_key("b"), &number(3)).unwrap();
    assert_eq!(reverse.current, Some(row("a", 2)));
    tx.abort();
}

#[test]
fn canonical_profile_shares_legacy_handles_scheduler_and_quota() {
    let dir = Profile::new();
    let site = origin("a.example");
    let limits = IdbLimits { max_databases: 1, ..IdbLimits::default() };
    let legacy = IdbEngine::new(IdbStorageProvider::profile(dir.0.clone()), limits);
    let engine = IdbEngine::open_profile(&dir.0, limits).unwrap();
    let other = IdbEngine::open_profile(dir.0.join("."), limits).unwrap();
    assert!(Arc::ptr_eq(&engine, &other));
    assert!(matches!(IdbEngine::open_profile(&dir.0, IdbLimits::default()), Err(IdbError::InvalidStateError)));
    let store = legacy.store(&site).unwrap();
    assert!(Arc::ptr_eq(&store, &other.store(&site).unwrap()));
    let (connection, mut tx) = upgrade(&legacy, &site, 1);
    let waiting = other.open(&site, "db", None).unwrap();
    assert!(matches!(engine.poll_open(waiting), Ok(OpenResult::Pending)));
    tx.create_object_store("items", None, false).unwrap();
    tx.commit(store.as_ref(), limits.quota_bytes).unwrap();
    let Ok(OpenResult::Opened { connection: second, .. }) = other.poll_open(waiting) else { panic!("shared schema") };
    let writer = transaction(&legacy, connection, TxMode::ReadWrite);
    let queued = queue(&other, second, TxMode::ReadWrite);
    assert!(engine.poll_transaction(queued).unwrap().is_none());
    writer.abort();
    engine.poll_transaction(queued).unwrap().unwrap().abort();
    let second_db = legacy.open(&site, "second", None).unwrap();
    assert!(matches!(other.poll_open(second_db), Err(IdbError::QuotaExceededError)));
    drop((engine, other));
    let again = IdbEngine::open_profile(&dir.0, limits).unwrap();
    assert!(Arc::ptr_eq(&store, &again.store(&site).unwrap()));
    again.close_connection(connection);
    again.close_connection(second);
}

#[test]
fn persistent_access_errors_cannot_create_a_volatile_database() {
    let dir = Profile::new();
    let site = origin("a.example");
    let file = dir.0.join("file");
    fs::write(&file, b"").unwrap();
    assert!(matches!(IdbEngine::open_profile(&file, IdbLimits::default()), Err(IdbError::UnknownError)));
    let failed = IdbEngine::new(IdbStorageProvider::profile(file), IdbLimits::default());
    assert_eq!(failed.open(&site, "db", None), Err(IdbError::UnknownError));

    dir.engine().databases(&site).unwrap();
    let lock = fs::OpenOptions::new().read(true).write(true).open(dir.0.join("idb/lock")).unwrap();
    lock.try_lock().unwrap();
    let engine = dir.engine();
    let ticket = engine.open(&site, "db", None).unwrap();
    assert!(matches!(engine.poll_open(ticket), Err(IdbError::UnknownError)));
    assert_eq!(engine.databases(&site), Err(IdbError::UnknownError));
    drop(lock);
    let (_, tx) = upgrade(&engine, &site, 1);
    tx.abort();
}

#[test]
fn mixed_metadata_and_disjoint_names_survive_recovery_and_erase() {
    let profile = Profile::new();
    let site = origin("a.example");
    // Legacy metadata for "AB", one store "s" and one index "i" on path "p".
    let mut legacy = b"IDBM01".to_vec();
    let text = |bytes: &mut Vec<u8>, s: &str| {
        bytes.extend((s.len() as u32).to_le_bytes());
        bytes.extend(s.as_bytes());
    };
    text(&mut legacy, "AB");
    legacy.extend(1u64.to_le_bytes());
    legacy.extend(2u64.to_le_bytes());
    legacy.extend(1u32.to_le_bytes());
    text(&mut legacy, "s");
    legacy.extend(1u64.to_le_bytes());
    legacy.extend([0, 0]);
    legacy.extend(1u64.to_le_bytes());
    legacy.extend(2u64.to_le_bytes());
    legacy.extend(1u32.to_le_bytes());
    text(&mut legacy, "i");
    legacy.extend(1u64.to_le_bytes());
    legacy.push(1);
    text(&mut legacy, "p");
    legacy.extend([0, 0]);
    let meta = decode_metadata(&legacy).unwrap();
    assert_eq!(meta.stores[&IdbName::from("s")].indexes[&IdbName::from("i")].key_path, path("p"));
    let converted = encode_metadata(&meta).unwrap();
    assert_eq!(&converted[..14], b"IDBM02\x02\0\0\0A\0B\0");
    assert_eq!(decode_metadata(&converted), Ok(meta));
    for n in 0..converted.len() {
        assert!(decode_metadata(&converted[..n]).is_err());
    }
    assert_eq!(decode_metadata(b"IDBM02\xff\xff\xff\xff"), Err(IdbError::DataError));
    let names = [
        IdbName::from("\u{4241}"), IdbName(vec![0xd800]), IdbName(vec![0xdc00]), IdbName::from("\u{fffd}"),
    ];
    DiskKvStore::open(&profile.0, &site.to_string()).unwrap()
        .apply_batch(&[KvOp::Put("m/4142".into(), legacy)]).unwrap();
    {
        let engine = profile.engine();
        let kv = engine.store(&site).unwrap();
        for name in &names {
            let ticket = engine.open(&site, name, None).unwrap();
            let Ok(OpenResult::Upgrade { mut tx, connection, .. }) = engine.poll_open(ticket) else { panic!("new name") };
            tx.create_object_store(name, None, true).unwrap();
            tx.create_index(kv.as_ref(), name, name, path(""), true, false).unwrap();
            tx.add(kv.as_ref(), name, &mut string("value").into(), None).unwrap();
            tx.commit(kv.as_ref(), engine.limits.quota_bytes).unwrap();
            engine.close_connection(connection);
            let image = kv.snapshot().unwrap();
            let snapshot = image.database(name).unwrap().unwrap().snapshot().unwrap();
            let bytes = snapshot.get(&[1]).unwrap().unwrap();
            let schema = decode_metadata(&bytes).unwrap();
            assert_eq!(schema.name, *name);
            assert!(schema.stores[name].indexes.contains_key(name));
            for tag in [2, 3] {
                use std::ops::Bound::{Included, Excluded};
                assert_eq!(snapshot.count(Included(&[tag]), Excluded(&[tag + 1])).unwrap(), 1);
            }
        }
    }
    let engine = profile.engine();
    let list = engine.databases(&site).unwrap();
    assert_eq!(list.len(), 5);
    assert!(list.contains(&("AB".into(), 1)));
    for name in &names {
        assert!(list.contains(&(name.clone(), 1)));
        let ticket = engine.delete_database(&site, name).unwrap();
        assert!(matches!(engine.poll_open(ticket), Ok(OpenResult::Deleted { old_version: 1 })));
        let image = engine.store(&site).unwrap().snapshot().unwrap();
        assert!(image.database(name).unwrap().is_none());
        image.reap().unwrap();
        assert_eq!(fs::read_dir(profile.root(&site).join("d")).unwrap().count(), engine.databases(&site).unwrap().len());
        assert_eq!(fs::read_dir(profile.root(&site).join("x")).unwrap().count(), 0);
    }
    assert_eq!(engine.databases(&site).unwrap(), vec![("AB".into(), 1)]);
}

#[test]
fn multi_entry_charges_escaped_aliases_before_deduplication_and_preserves_failed_statements() {
    let mut value = IdbValue {
        root: IdbAtom::Ref(0),
        nodes: vec![
            IdbNode::Array { len: 3, entries: vec![(0, IdbAtom::Ref(1)), (1, IdbAtom::Null), (2, IdbAtom::Ref(1))], props: vec![] },
            IdbNode::Buffer(vec![0; 320]),
        ],
    };
    let key = IdbKey::Binary(vec![0; 320]);
    let size = encode_key(&key).len();
    assert_eq!(value.index_keys(&path(""), true, size * 2), Ok(vec![key]));
    assert_eq!(value.index_keys(&path(""), true, size * 2 - 1), Err(IdbError::QuotaExceededError));
    let single = IdbValue::from(string("A\0"));
    assert_eq!(single.to_key(9), Err(IdbError::QuotaExceededError));
    assert_eq!(single.index_keys(&path(""), false, 9), Err(IdbError::QuotaExceededError));
    assert_eq!(single.extract_key(&KeyPath::Sequence(vec!["".into()]), 11), Err(IdbError::QuotaExceededError));
    assert!(IdbValue::from(IdbAtom::Null).index_keys(&path(""), false, 0).unwrap().is_empty());

    let limits = IdbLimits { quota_bytes: 1024, ..IdbLimits::default() };
    let engine = IdbEngine::new(IdbStorageProvider::memory(), limits);
    let site = origin("a.example");
    let storage = engine.store(&site).unwrap();
    let kv = storage.as_ref();
    let (_, mut tx) = upgrade(&engine, &site, 1);
    tx.create_object_store("items", None, true).unwrap();
    tx.add(kv, "items", &mut value, None).unwrap();
    let before = (tx.meta_snapshot.clone(), tx.get_all(kv, "items", None, None).unwrap());
    assert_eq!(tx.create_index(kv, "items", "i", path(""), true, true), Err(IdbError::QuotaExceededError));
    assert_eq!((tx.meta_snapshot.clone(), tx.get_all(kv, "items", None, None).unwrap()), before);
    tx.clear(kv, "items").unwrap();
    tx.create_index(kv, "items", "i", path(""), true, true).unwrap();
    let before = (tx.meta_snapshot.clone(), tx.get_all(kv, "items", None, None).unwrap());
    assert_eq!(tx.add(kv, "items", &mut value, None), Err(IdbError::QuotaExceededError));
    assert_eq!((tx.meta_snapshot.clone(), tx.get_all(kv, "items", None, None).unwrap()), before);
    assert_eq!(tx.count(kv, "items", Some("i"), None), Ok(0));
    assert_eq!(tx.add(kv, "items", &mut string("ok").into(), None), Ok(number(2)));
    tx.commit(kv, limits.quota_bytes).unwrap();
    kv.snapshot().unwrap().database(&"db".into()).unwrap().unwrap().verify().unwrap();
}

#[test]
fn cancel_open_unwinds_an_upgrade_even_after_its_reply_was_queued() {
    let site = origin("cancel.example");
    let engine = Arc::new(IdbEngine::default());
    let (wake, woken) = mpsc::channel();
    let mut worker = IdbWorker::new(engine.clone(), (&site).into(), Some(Arc::new(move || {
        let _ = wake.send(());
    })));
    let ticket = engine.open(&site, "db", None).unwrap();
    worker.try_send(WorkerCmd::Open { ticket, tx: 1 }).unwrap();
    let timeout = std::time::Duration::from_secs(2);
    woken.recv_timeout(timeout).expect("upgrade delivered");
    let next = engine.open(&site, "db", None).unwrap();
    assert!(matches!(engine.poll_open(next), Ok(OpenResult::Pending)));
    worker.cancel_open(ticket);
    worker.try_send(WorkerCmd::Open { ticket: next, tx: 2 }).unwrap();
    woken.recv_timeout(timeout).expect("next open released");
    assert!(matches!(worker.receive(), Some(WorkerEvent::Open(id,
        Ok(OpenReply::Opened { upgrade_from: Some(0), .. }))) if id == next));
    assert!(worker.receive().is_none(), "cancelled upgrade cannot reach script");
    worker.abort(2, None);
    woken.recv_timeout(timeout).expect("abort acknowledged");
    assert!(matches!(worker.receive(), Some(WorkerEvent::TxAbortedAck(2, None))));
    let (_, tx) = upgrade(&engine, &site, 1);
    tx.abort();
}

#[test]
fn paused_backfill_keeps_its_lease_but_not_its_shard_or_the_disconnecting_client() {
    struct Gated {
        store: Arc<dyn IdbKvBackend>,
        pause: std::sync::Mutex<Option<mpsc::Sender<mpsc::Sender<()>>>>,
    }
    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
    impl IdbKvBackend for Gated {
        fn snapshot(&self) -> Result<IdbSnapshot, IdbError> {
            let pause = self.pause.lock().unwrap().take();
            if let Some(entered) = pause {
                let (resume, wait) = mpsc::channel();
                entered.send(resume).unwrap();
                wait.recv_timeout(TIMEOUT).expect("shard or disconnect blocked on the backfill");
            }
            self.store.snapshot()
        }
        fn commit(&self, ops: IdbCommit<'_>, durability: Durability) -> Result<(), IdbError> {
            self.store.commit(ops, durability)
        }
    }

    let site = origin("backfill.example");
    let store = Arc::new(Gated { store: IdbEngine::default().store(&site).unwrap(), pause: Default::default() });
    let engine = Arc::new(IdbEngine::with_backend((&site).into(), store.clone()));
    let (wake, events) = mpsc::channel();
    let mut worker = IdbWorker::new(engine.clone(), (&site).into(), Some(Arc::new(move || { let _ = wake.send(()); })));
    let ticket = engine.open(&site, "db", None).unwrap();
    worker.try_send(WorkerCmd::Open { ticket, tx: 1 }).unwrap();
    events.recv_timeout(TIMEOUT).unwrap();
    assert!(matches!(worker.receive(), Some(WorkerEvent::Open(_, Ok(OpenReply::Opened { .. })))));
    worker.try_send(WorkerCmd::Schema { tx: 1, task: 1, change: SchemaChange::CreateStore {
        name: "items".into(), key_path: None, auto_increment: false,
    }}).unwrap();
    events.recv_timeout(TIMEOUT).unwrap();
    assert!(matches!(worker.receive(), Some(WorkerEvent::SchemaOk(1, 1))));

    let (pause, entered) = mpsc::channel();
    *store.pause.lock().unwrap() = Some(pause);
    worker.try_send(WorkerCmd::Schema { tx: 1, task: 2, change: SchemaChange::CreateIndex {
        store: "items".into(), name: "idx".into(), key_path: path("x"), unique: false, multi_entry: false,
    }}).unwrap();
    let resume = entered.recv_timeout(TIMEOUT).unwrap();
    let next = engine.open(&site, "db", None).unwrap();
    let (wake, peer_events) = mpsc::channel();
    let mut peer = IdbWorker::new(engine.clone(), (&site).into(), Some(Arc::new(move || { let _ = wake.send(()); })));
    peer.try_send(WorkerCmd::List(2)).unwrap();
    peer_events.recv_timeout(TIMEOUT).expect("other client on the same shard");
    assert!(matches!(peer.receive(), Some(WorkerEvent::List(2, Ok(list))) if list.is_empty()));
    drop(worker);
    assert!(matches!(engine.poll_open(next), Ok(OpenResult::Pending)));
    let (wake, released) = mpsc::channel();
    let sub = engine.subscribe(Arc::new(move || { let _ = wake.send(()); }));
    resume.send(()).unwrap();
    released.recv_timeout(TIMEOUT).expect("disconnect rolls back the upgrade");
    engine.unsubscribe(sub);
    assert!(matches!(engine.poll_open(next), Ok(OpenResult::Upgrade { old_version: 0, .. })));
}
