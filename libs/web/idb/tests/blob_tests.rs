#![forbid(unsafe_code)]

use makepad_network::digest::sha256_hash;
use makepad_web_idb::*;
use makepad_web_net::Origin;
use makepad_web_paged_store::{base32, FaultInjectingFs, ProfileConfig, StorageFs};
use std::sync::Arc;

const SIZE: usize = (16 << 10) + 1;

fn site() -> Origin {
    Origin::Tuple { scheme: "https".into(), host: "blob.example".into(), port: 443 }
}

fn value(size: usize) -> IdbValue {
    IdbValue {
        root: IdbAtom::Ref(0),
        nodes: vec![
            IdbNode::Object(vec![("a".into(), IdbAtom::Ref(1)), ("alias".into(), IdbAtom::Ref(1)), ("b".into(), IdbAtom::Ref(2))]),
            IdbNode::Blob { mime: "text/plain".into(), bytes: vec![42; size], name: Some("a".into()), last_modified: -9 },
            IdbNode::Blob { mime: "image/png".into(), bytes: vec![42; size], name: None, last_modified: 0 },
        ],
    }
}

fn upgrade(engine: &IdbEngine, version: u64) -> Result<(u64, TransactionState), IdbError> {
    let ticket = engine.open(&site(), "db", Some(version))?;
    let OpenResult::Upgrade { connection, tx, .. } = engine.poll_open(ticket)? else { panic!("expected upgrade") };
    Ok((connection, tx))
}

#[test]
fn w10c_pinned_decode_checks_each_reference_and_survives_record_deletion() -> Result<(), IdbError> {
    use paged_store::Op;

    let fs = Arc::new(FaultInjectingFs::new());
    let engine = IdbEngine::with_filesystem(fs.clone(), None, IdbLimits::default(), ProfileConfig::default())?;
    let kv = engine.store(&site())?;
    let (connection, mut tx) = upgrade(&engine, 1)?;
    tx.create_object_store("s", None, true)?;
    let mut graph = value(SIZE);
    let IdbNode::Object(props) = &mut graph.nodes[0] else { unreachable!() };
    props.push(("inline".into(), IdbAtom::Ref(3)));
    graph.nodes.push(IdbNode::Blob { mime: String::new(), bytes: vec![7], name: None, last_modified: 0 });
    let key = tx.add(kv.as_ref(), "s", &mut graph, None)?;
    tx.commit(kv.as_ref(), engine.limits.quota_bytes)?;

    let db = kv.snapshot()?.database(&"db".into())?.unwrap();
    let snapshot = db.snapshot()?;
    let (_, record) = snapshot.seek_ge(&[2])?.unwrap();
    let id: BlobId = sha256_hash(&vec![42; SIZE]);
    let dir = format!("o/{}/b", fs.list_dir("o")?[0]);
    let path = format!("{dir}/{}", fs.list_dir(&dir)?[0]);
    let file = fs.open_page_file(&path, false)?;
    file.write_all_at(&[0], 5)?;
    assert!(matches!(decode_pinned_value(&record, &snapshot), Err(IdbError::UnknownError)));
    file.write_all_at(&[42], 5)?;
    drop(file);
    // Both nodes share a digest. The second length must still match its pin.
    let mut bad = record.clone();
    let len = bad.windows(id.len()).rposition(|w| w == id).unwrap() + id.len();
    bad[len..len + 8].copy_from_slice(&(SIZE as u64 + 1).to_le_bytes());
    assert!(matches!(decode_pinned_value(&bad, &snapshot), Err(IdbError::UnknownError)));

    fs.clear_events();
    let decoded = decode_pinned_value(&record, &snapshot)?;
    assert_eq!(fs.events().iter().filter(|e| e.op == Op::Open && e.path == path).count(), 1);
    assert_eq!(fs.events().iter().filter(|e| e.op == Op::Read && e.path == path).map(|e| e.len).sum::<u64>(), SIZE as u64);
    let [
        IdbNode::Object(props),
        IdbNode::Blob { bytes: IdbBlob::Paged(pin), mime, name, last_modified: -9 },
        IdbNode::Blob { bytes: IdbBlob::Paged(other), .. },
        IdbNode::Blob { bytes: IdbBlob::Inline(inline), .. },
    ] = decoded.nodes.as_slice() else { panic!("expected two sidecars and one inline blob") };
    assert_eq!(props[0].1, props[1].1);
    assert_eq!((mime.as_str(), name.as_deref()), ("text/plain", Some("a")));
    assert_eq!((pin.id(), other.id(), pin.len()), (id, id, SIZE as u64));
    assert_eq!(inline, &[7]);
    let held = pin.clone();
    drop((snapshot, decoded));

    let ticket = engine.queue_transaction(connection, vec!["s".into()], TxMode::ReadWrite)?;
    let mut tx = engine.poll_transaction(ticket)?.unwrap();
    tx.delete(kv.as_ref(), "s", &IdbKeyRange::only(key))?;
    tx.commit(kv.as_ref(), engine.limits.quota_bytes)?;
    db.checkpoint()?;
    assert_eq!(db.snapshot()?.blob_info(id)?, None);
    assert_eq!(fs.list_dir(&dir)?.len(), 1);
    let mut tail = [0; 5];
    assert_eq!(held.read_at(held.len() - 3, &mut tail)?, 3);
    assert_eq!(tail, [42, 42, 42, 0, 0]);
    assert_eq!(held.read_at(u64::MAX, &mut tail)?, 0);
    drop(held);
    db.checkpoint()?;
    assert!(fs.list_dir(&dir)?.is_empty());
    engine.close_connection(connection);
    Ok(())
}

#[test]
fn series12_pinned_sidecars_survive_delete_recreate_until_last_release() -> Result<(), IdbError> {
    let fs = Arc::new(FaultInjectingFs::new());
    let engine = IdbEngine::with_filesystem(fs.clone(), None, IdbLimits::default(), ProfileConfig::default())?;
    let storage = engine.store(&site())?;
    let kv = storage.as_ref();
    let payload = vec![42; SIZE];
    let id = sha256_hash(&payload);
    let create = || -> Result<_, IdbError> {
        let (connection, mut tx) = upgrade(&engine, 1)?;
        tx.create_object_store("s", None, true)?;
        tx.add(kv, "s", &mut value(SIZE), None)?;
        tx.commit(kv, engine.limits.quota_bytes)?;
        engine.close_connection(connection);
        let db = kv.snapshot()?.database(&"db".into())?.unwrap();
        db.verify()?;
        let snapshot = db.snapshot()?;
        assert_eq!(snapshot.blob_info(id)?, Some(BlobInfo { refcount: 2, byte_len: SIZE as u64 }));
        assert_eq!(snapshot.live_blob_bytes(), SIZE as u64);
        Ok(snapshot.pin_blob(id)?)
    };
    let old = create()?;
    let delete = engine.delete_database(&site(), "db")?;
    assert!(matches!(engine.poll_open(delete)?, OpenResult::Deleted { old_version: 1 }));
    let new = create()?;
    assert_ne!(old.db_uuid(), new.db_uuid());
    kv.snapshot()?.reap()?;
    let origin = format!("o/{}", fs.list_dir("o")?[0]);
    let dir = format!("{origin}/b");
    let trash = format!("{origin}/x");
    assert_eq!(fs.list_dir(&trash)?, [base32(&old.db_uuid()[..10])]);
    assert_eq!(fs.list_dir(&dir)?.len(), 2);
    let (mut verified_blobs, mut corrupt_reads) = (0, 0);
    for pin in [&old, &new] {
        let mut bytes = vec![0; SIZE];
        pin.read_exact_at(&mut bytes, 0)?;
        if bytes == payload { verified_blobs += 1; } else { corrupt_reads += 1; }
    }
    assert_eq!((verified_blobs, corrupt_reads), (2, 0));
    drop(old);
    kv.snapshot()?.reap()?;
    assert!(fs.list_dir(&trash)?.is_empty());
    assert_eq!(fs.list_dir(&dir)?, [format!("{}_{}", base32(&new.db_uuid()[..10]), base32(&id[..16]))]);
    Ok(())
}

#[test]
fn series12_blob_aliases_backfill_rollback_and_removal() -> Result<(), IdbError> {
    let limits = IdbLimits { max_record_bytes: encode_value(&value(SIZE))?.len(), ..IdbLimits::default() };
    let engine = IdbEngine::new(IdbStorageProvider::memory(), limits);
    let storage = engine.store(&site())?;
    let kv = storage.as_ref();
    let (connection, mut tx) = upgrade(&engine, 1)?;
    tx.create_object_store("s", None, true)?;
    let first = tx.add(kv, "s", &mut value(SIZE), None)?;
    let path = KeyPath::Sequence(["alias.size", "b.type", "a.name", "a.lastModified"].map(String::from).to_vec());
    tx.create_index(kv, "s", "i", path.clone(), false, false)?;
    let rows = tx.rows(kv, "s", Some("i"), None, CursorDirection::Next, None)?;
    assert_eq!(rows, [CursorRow { key: value(SIZE).extract_key(&path, limits.quota_bytes)?.unwrap(), primary_key: first.clone() }]);
    assert_eq!(tx.put(kv, "s", &mut value(SIZE + 1), Some(first.clone()), false), Err(IdbError::QuotaExceededError));
    assert_eq!(tx.get(kv, "s", &IdbKeyRange::only(first.clone()))?, Some(value(SIZE)));
    tx.put(kv, "s", &mut value(SIZE), Some(first.clone()), false)?;
    let second = tx.add(kv, "s", &mut value(SIZE - 1), None)?;
    tx.commit(kv, limits.quota_bytes)?;
    let db = kv.snapshot()?.database(&"db".into())?.unwrap();
    db.verify()?;
    let id = sha256_hash(&vec![42; SIZE]);
    let info = Some(BlobInfo { refcount: 2, byte_len: SIZE as u64 });
    assert_eq!(db.snapshot()?.blob_info(id)?, info);
    assert_eq!(db.snapshot()?.live_blob_bytes(), SIZE as u64);
    let write = || {
        let ticket = engine.queue_transaction(connection, vec!["s".into()], TxMode::ReadWrite)?;
        engine.poll_transaction(ticket)?.ok_or(IdbError::InvalidStateError)
    };
    let mut tx = write()?;
    tx.clear(kv, "s")?;
    tx.abort();
    assert_eq!(db.snapshot()?.blob_info(id)?, info);
    let mut tx = write()?;
    tx.delete(kv, "s", &IdbKeyRange::only(first))?;
    tx.commit(kv, limits.quota_bytes)?;
    db.verify()?;
    assert_eq!(db.snapshot()?.blob_info(id)?, None);
    let mut tx = write()?;
    tx.put(kv, "s", &mut value(SIZE), Some(second), false)?;
    tx.clear(kv, "s")?;
    tx.commit(kv, limits.quota_bytes)?;
    db.verify()?;
    assert_eq!(db.snapshot()?.blob_info(id)?, None);
    let mut tx = write()?;
    tx.add(kv, "s", &mut value(SIZE), None)?;
    tx.commit(kv, limits.quota_bytes)?;
    assert_eq!(db.snapshot()?.blob_info(id)?, info);
    engine.close_connection(connection);
    let (_, mut tx) = upgrade(&engine, 2)?;
    tx.delete_object_store(kv, "s")?;
    tx.commit(kv, limits.quota_bytes)?;
    db.verify()?;
    assert_eq!(db.snapshot()?.blob_info(id)?, None);
    Ok(())
}

#[test]
fn series12_verifier_rejects_logical_damage_in_a_valid_tree() -> Result<(), IdbError> {
    use makepad_web_paged_store::Durability::Relaxed;
    let fs = Arc::new(FaultInjectingFs::new());
    let engine = IdbEngine::with_filesystem(fs.clone(), None, IdbLimits::default(), ProfileConfig::default())?;
    let storage = engine.store(&site())?;
    let kv = storage.as_ref();
    let (connection, mut tx) = upgrade(&engine, 1)?;
    tx.create_object_store("s", None, true)?;
    tx.create_index(kv, "s", "i", KeyPath::Single("a.size".into()), true, false)?;
    tx.add(kv, "s", &mut value(SIZE), None)?;
    tx.commit(kv, engine.limits.quota_bytes)?;
    engine.close_connection(connection);
    drop((storage, engine));
    let profile = makepad_web_paged_store::Profile::open(fs)?;
    let db = profile.open_db(site().to_string().as_bytes(), b"d\0b\0", Default::default(), None)?;
    verify_database(&db)?;
    let (key, mut record) = db.snapshot()?.seek_ge(&[2])?.unwrap();
    let (index, _) = db.snapshot()?.seek_ge(&[3])?.unwrap();
    let id = sha256_hash(&vec![42; SIZE]);
    assert!(record.starts_with(b"IDBV02\x01") && record.len() < SIZE);
    // Introduce each independent inconsistency below the IDB layer.
    let mut tx = db.write()?;
    tx.delete(&index)?;
    tx.commit(Relaxed)?;
    db.verify()?;
    assert!(verify_database(&db).is_err());
    let mut tx = db.write()?;
    tx.put(&index, &[])?;
    tx.inc_blob_ref(id)?;
    tx.commit(Relaxed)?;
    db.verify()?;
    assert!(verify_database(&db).is_err());
    let mut tx = db.write()?;
    tx.dec_blob_ref(id)?;
    record[6] = 0;
    tx.put(&key, &record)?;
    tx.commit(Relaxed)?;
    db.verify()?;
    assert!(verify_database(&db).is_err());
    Ok(())
}

#[test]
fn series12_final_pin_release_wakes_the_reaper_without_another_commit() -> Result<(), IdbError> {
    use std::{sync::mpsc, time::Duration};
    use makepad_web_paged_store::Op;

    let fs = Arc::new(FaultInjectingFs::new());
    let engine = Arc::new(IdbEngine::with_filesystem(fs.clone(), None, IdbLimits::default(), Default::default())?);
    let kv = engine.store(&site())?;
    let (connection, mut tx) = upgrade(&engine, 1)?;
    tx.create_object_store("s", None, true)?;
    tx.add(kv.as_ref(), "s", &mut value(SIZE), None)?;
    tx.commit(kv.as_ref(), engine.limits.quota_bytes)?;
    engine.close_connection(connection);
    let db = kv.snapshot()?.database(&"db".into())?.unwrap();
    let pin = db.snapshot()?.pin_blob(sha256_hash(&vec![42; SIZE]))?;
    let _worker = IdbWorker::new(engine.clone(), (&site()).into(), None);
    let origin = format!("o/{}", fs.list_dir("o")?[0]);
    let dir = format!("{origin}/b");
    let (checked, first) = mpsc::channel();
    fs.on_nth(Op::SyncDir, &dir, 0, move || checked.send(()).unwrap());
    let ticket = engine.delete_database(&site(), "db")?;
    assert!(matches!(engine.poll_open(ticket)?, OpenResult::Deleted { old_version: 1 }));
    first.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(fs.list_dir(&dir)?.len(), 1);
    let (cleaned, last) = mpsc::channel();
    fs.on_nth(Op::RemoveDir, "/x/", 0, move || {
        cleaned.send(std::thread::current().name().unwrap_or("").to_string()).unwrap();
    });
    drop(pin);
    assert_eq!(last.recv_timeout(Duration::from_secs(5)).unwrap(), "idb-maintenance");
    assert!(fs.list_dir(&dir)?.is_empty());
    Ok(())
}
