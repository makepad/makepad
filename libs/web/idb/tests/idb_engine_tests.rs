#![forbid(unsafe_code)]

use makepad_web_idb::*;
use makepad_web_net::{KvStore, Origin};
use std::fs;
use std::path::PathBuf;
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
    assert_eq!(graph.extract_key(&path("self.alias")), Ok(Some(Binary(vec![30, 40]))));
    assert_eq!(graph.extract_key(&path("cycle")), Err(IdbError::DataError));
    assert!(encode_value(&IdbValue::from(IdbAtom::Ref(1))).is_err(), "dangling reference");
    assert!(decode_value(&bytes[..bytes.len() - 1]).is_err(), "truncated graph");
    assert!(path("Δ.e\u{301}").validate().is_ok());
    assert_eq!(path("two..parts").validate(), Err(IdbError::SyntaxError));
}

struct Profile(PathBuf);
impl Profile {
    fn new() -> Self {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("makepad-idb-{}-{stamp}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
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
    let snapshot = {
        let engine = profile.engine();
        let kv = engine.store(&site).unwrap();
        let quota = engine.limits.quota_bytes;
        let (connection, mut tx) = upgrade(&engine, &site, 1);
        tx.create_object_store("items", Some(path("meta.id")), true).unwrap();
        tx.create_index(kv.as_ref(), "items", "pair", compound.clone(), false, false).unwrap();
        assert_eq!(tx.add(kv.as_ref(), "items", &mut original, None), Ok(number(1)));
        assert_eq!(original.extract_key(&path("self.meta.id")), Ok(Some(number(1))), "inline injection through alias");
        assert_eq!(original.extract_key(&compound), Ok(Some(IdbKey::Array(vec![number(1), string_key("first")]))));
        tx.commit(kv.as_ref(), quota).unwrap();

        let dir = profile.0.join("indexeddb");
        let files = fs::read_dir(&dir).unwrap().map(|f| f.unwrap().path()).collect::<Vec<_>>();
        assert_eq!(files.len(), 1);
        let snapshot = files[0].clone();
        let saved = fs::read(&snapshot).unwrap();
        assert_eq!(&saved[..8], b"MKPIDB01");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&snapshot).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let blank = || IdbValue { root: IdbAtom::Ref(0), nodes: vec![IdbNode::Object(vec![])] };
        let mut edit = transaction(&engine, connection, TxMode::ReadWrite);
        assert_eq!(edit.add(kv.as_ref(), "items", &mut blank(), None), Ok(number(2)));
        edit.delete(kv.as_ref(), "items", &key).unwrap();
        assert_eq!(edit.get(kv.as_ref(), "items", &key), Ok(None));
        let reader = queue(&engine, connection, TxMode::ReadOnly);
        let writer = queue(&engine, connection, TxMode::ReadWrite);
        assert!(engine.poll_transaction(reader).unwrap().is_none(), "reader waits for active writer");
        assert!(engine.poll_transaction(writer).unwrap().is_none(), "second writer waits");
        edit.abort();
        assert_eq!(fs::read(&snapshot).unwrap(), saved, "abort wrote no bytes");
        assert!(engine.poll_transaction(writer).unwrap().is_none(), "queued reader starts first");
        let read = engine.poll_transaction(reader).unwrap().unwrap();
        assert_eq!(read.get_all(kv.as_ref(), "items", None, None), Ok(vec![original.clone()]));
        assert_eq!(read.meta_snapshot.stores["items"].key_generator, 2, "aborted generator is reusable");
        assert!(engine.poll_transaction(writer).unwrap().is_none(), "reader retains a consistent view");
        read.commit(kv.as_ref(), quota).unwrap();

        let mut edit = engine.poll_transaction(writer).unwrap().unwrap();
        assert_eq!(edit.add(kv.as_ref(), "items", &mut blank(), None), Ok(number(2)));
        assert_eq!(edit.commit(kv.as_ref(), kv.approx_bytes()), Err(IdbError::QuotaExceededError));
        assert_eq!(fs::read(&snapshot).unwrap(), saved, "quota failure leaves snapshot intact");

        let mut edit = transaction(&engine, connection, TxMode::ReadWrite);
        edit.clear(kv.as_ref(), "items").unwrap();
        // Keep the durable snapshot aside and force a real filesystem error creating the sibling temp.
        let backup = profile.0.join("saved");
        fs::rename(&dir, &backup).unwrap();
        fs::write(&dir, b"blocked").unwrap();
        let commit = edit.commit(kv.as_ref(), quota);
        fs::remove_file(&dir).unwrap();
        fs::rename(backup, &dir).unwrap();
        assert_eq!(commit, Err(IdbError::UnknownError), "filesystem failure is reported");
        assert_eq!(fs::read(&snapshot).unwrap(), saved);
        let read = transaction(&engine, connection, TxMode::ReadOnly);
        assert_eq!(read.get(kv.as_ref(), "items", &key), Ok(Some(original.clone())), "failed batch never published");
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
        snapshot
    };

    {
        let engine = profile.engine();
        let kv = engine.store(&site).unwrap();
        let ticket = engine.open(&site, "db", None).unwrap();
        let OpenResult::Opened { connection, metadata } = engine.poll_open(ticket).unwrap() else {
            panic!("persisted schema")
        };
        assert_eq!(metadata.version, 1);
        let store = &metadata.stores["items"];
        assert_eq!((store.key_generator, &store.key_path), (2, &Some(path("meta.id"))));
        assert!(store.auto_increment && store.indexes["pair"].key_path == compound);
        let read = transaction(&engine, connection, TxMode::ReadOnly);
        assert_eq!(read.get_all(kv.as_ref(), "items", None, None), Ok(vec![original]));
        read.commit(kv.as_ref(), engine.limits.quota_bytes).unwrap();
        engine.close_connection(connection);
    }
    let mut corrupt = fs::read(&snapshot).unwrap();
    *corrupt.last_mut().unwrap() ^= 1;
    fs::write(&snapshot, &corrupt).unwrap();
    let engine = profile.engine();
    assert!(engine.databases(&site).unwrap().is_empty(), "digest failure opens an empty shard");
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

fn cursor_rows(store: &dyn KvStore, tx: &TransactionState, direction: CursorDirection) -> Vec<CursorRow> {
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
