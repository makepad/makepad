#![forbid(unsafe_code)]
//! Exercise the same scheduler, quota, metadata and commit path as a page.
use makepad_web_idb::*;
use makepad_web_net::Origin;
use makepad_web_paged_store::{
    base32, Fault, FaultInjectingFs, FsCaps, Op, Profile, ProfileConfig, ProfilePageBudget,
    StorageFs, MAX_REL_PATH_BYTES, PAGE_SIZE,
};
use std::sync::{mpsc, Arc};
use std::time::Duration;

fn site() -> Origin {
    Origin::Tuple { scheme: "https".into(), host: "recovery.example".into(), port: 443 }
}

fn engine(fs: Arc<FaultInjectingFs>) -> IdbEngine {
    IdbEngine::with_filesystem(fs, None, IdbLimits::default(), Default::default()).unwrap()
}

fn database(engine: &IdbEngine, name: &str) -> IdbDatabase {
    engine.store(&site()).unwrap().snapshot().unwrap().database(&name.into()).unwrap().unwrap()
}

fn connect(engine: &IdbEngine, name: &str) -> u64 {
    let ticket = engine.open(&site(), name, None).unwrap();
    match engine.poll_open(ticket).unwrap() {
        OpenResult::Upgrade { connection, mut tx, .. } => {
            tx.create_object_store("s", None, true).unwrap();
            let kv = engine.store(&site()).unwrap();
            tx.create_index(kv.as_ref(), "s", "i", KeyPath::Single(String::new()), true, false).unwrap();
            tx.commit(kv.as_ref(), engine.limits.quota_bytes).unwrap();
            connection
        }
        OpenResult::Opened { connection, .. } => connection,
        _ => panic!("unexpected open result"),
    }
}

fn transaction(engine: &IdbEngine, connection: u64, mode: TxMode) -> TransactionState {
    let ticket = engine.queue_transaction(connection, vec!["s".into()], mode).unwrap();
    engine.poll_transaction(ticket).unwrap().unwrap()
}

fn add(engine: &IdbEngine, connection: u64, ordinal: u64, durability: Durability) -> Result<(), IdbError> {
    let mut tx = transaction(engine, connection, TxMode::ReadWrite);
    let kv = engine.store(&site())?;
    tx.durability = durability;
    let key = tx.add(kv.as_ref(), "s", &mut IdbAtom::Number(ordinal as f64).into(), None)?;
    assert_eq!(key, IdbKey::Number(ordinal as f64));
    tx.commit(kv.as_ref(), engine.limits.quota_bytes)
}

fn oracle(fs: &FaultInjectingFs, strict: u64, possible: u64) {
    let recovered = engine(Arc::new(fs.power_cut()));
    assert_eq!(recovered.databases(&site()).unwrap(), [("db".into(), 1)]);
    let db = database(&recovered, "db");
    db.verify().unwrap();
    let frontiers = db.frontiers().unwrap();
    let tx = transaction(&recovered, connect(&recovered, "db"), TxMode::ReadOnly);
    let kv = recovered.store(&site()).unwrap();
    let n = tx.count(kv.as_ref(), "s", None, None).unwrap();
    assert!((strict..=possible).contains(&n), "recovered {n}, expected {strict}..={possible}");
    assert_eq!(frontiers.published_tx_id, n + 1);
    assert_eq!(tx.meta_snapshot.stores[&IdbName::from("s")].key_generator, n + 1);
    assert_eq!(tx.count(kv.as_ref(), "s", Some("i"), None), Ok(n));
    for id in 1..=possible+1 {
        let key = IdbKeyRange::only(IdbKey::Number(id as f64));
        let expected = (id <= n).then(|| IdbValue::from(IdbAtom::Number(id as f64)));
        assert_eq!(tx.get(kv.as_ref(), "s", &key).unwrap(), expected);
    }
}

#[test]
fn series1_torn_frame_and_failed_barrier_never_publish_the_candidate() {
    for (op, skip, fault) in [
        (Op::Write, 0, Fault::Short(9)), (Op::Write, 2, Fault::NoSpace),
        (Op::Write, 4, Fault::Short(3)), (Op::Sync, 0, Fault::AfterSync),
    ] {
        let fs = Arc::new(FaultInjectingFs::new());
        let engine = engine(fs.clone());
        let conn = connect(&engine, "db");
        add(&engine, conn, 1, Durability::Strict).unwrap();
        fs.clear_events();
        fs.inject(op, "/w.", skip, fault);
        assert!(add(&engine, conn, 2, Durability::Strict).is_err());
        assert!(fs.events().iter().any(|e| e.op == Op::Truncate && e.path.contains("/w.")));
        oracle(&fs, 1, 1);
        add(&engine, conn, 2, Durability::Strict).unwrap();
        oracle(&fs, 2, 2);
    }
}

#[test]
fn series2_and_5_readers_keep_the_retired_generation_until_release() {
    let fs = Arc::new(FaultInjectingFs::new());
    let engine = engine(fs.clone());
    let conn = connect(&engine, "db");
    let db = database(&engine, "db");
    add(&engine, conn, 1, Durability::Relaxed).unwrap();
    let start = db.frontiers().unwrap();
    assert!(start.durable_tx_id < start.published_tx_id);
    oracle(&fs, 0, 1);
    let first = db.snapshot().unwrap();
    let second = db.snapshot().unwrap();
    let pinned = db.wal_pressure();
    assert!(pinned.pinned_wal_bytes > 0 && pinned.active_snapshot_count == 2);
    // Pause copying the first generation, commit in the second, then allow the flip.
    let (ready, copying) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    fs.on_nth(Op::Write, "/m", 0, move || {
        ready.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let count = |s: &makepad_web_paged_store::ReadSnapshot| {
        use std::ops::Bound::{Included, Excluded};
        s.count(Included(&[2]), Excluded(&[3])).unwrap()
    };
    std::thread::scope(|scope| {
        let checkpoint = scope.spawn(|| db.checkpoint());
        copying.recv_timeout(Duration::from_secs(5)).unwrap();
        add(&engine, conn, 2, Durability::Strict).unwrap();
        assert_eq!((count(&first), count(&second)), (1, 1));
        oracle(&fs, 2, 2);
        resume.send(()).unwrap();
        checkpoint.join().unwrap().unwrap();
    });
    assert_eq!(db.wal_pressure().pinned_wal_bytes, pinned.pinned_wal_bytes);
    assert!(db.trim().is_err());
    assert_eq!(count(&db.snapshot().unwrap()), 2);
    assert_eq!((count(&first), count(&second)), (1, 1));
    oracle(&fs, 2, 2);
    drop(first);
    assert_eq!(db.wal_pressure().pinned_wal_bytes, pinned.pinned_wal_bytes);
    drop(second);
    assert_eq!(db.wal_pressure().pinned_wal_bytes, 0);
    assert!(fs.events().iter().any(|e| e.op == Op::RemoveFile && e.path.ends_with("/w.2")));
    db.trim().unwrap();
    db.verify().unwrap();
    oracle(&fs, 2, 2);
}

#[test]
fn series3_failed_predecessor_sync_reconstructs_or_fences_the_entire_origin() {
    for fault in [Fault::Eio, Fault::LoseDirty] {
        let fs = Arc::new(FaultInjectingFs::new());
        let engine = engine(fs.clone());
        let conn = connect(&engine, "db");
        let sibling = connect(&engine, "sibling");
        let kv = engine.store(&site()).unwrap();
        let reader = transaction(&engine, sibling, TxMode::ReadOnly);
        add(&engine, conn, 1, Durability::Relaxed).unwrap();
        fs.inject(Op::Sync, "/w.", 0, fault);
        assert_eq!(add(&engine, conn, 2, Durability::Strict), Err(IdbError::UnknownError));
        let result = reader.count(kv.as_ref(), "s", None, None);
        if fault == Fault::Eio {
            assert_eq!(result, Ok(0));
            assert_eq!(database(&engine, "db").frontiers().unwrap().anchor_tx_id, 2);
            add(&engine, conn, 2, Durability::Strict).unwrap();
        } else {
            assert_eq!(result, Err(IdbError::UnknownError));
            assert_eq!(engine.databases(&site()), Err(IdbError::UnknownError));
            assert_eq!(engine.queue_transaction(sibling, vec!["s".into()], TxMode::ReadWrite), Err(IdbError::UnknownError));
        }
        let recovered = self::engine(Arc::new(fs.power_cut()));
        assert_eq!(recovered.databases(&site()).unwrap().len(), 2);
        let db = database(&recovered, "db");
        db.verify().unwrap();
        database(&recovered, "sibling").verify().unwrap();
        assert_eq!(db.frontiers().unwrap().published_tx_id, if fault == Fault::Eio { 3 } else { 1 });
    }
}

#[test]
fn series3_indeterminate_rollback_fences_siblings_until_recovery() {
    let fs = Arc::new(FaultInjectingFs::new());
    let engine = engine(fs.clone());
    let conn = connect(&engine, "db");
    let sibling = connect(&engine, "other");
    let before = transaction(&engine, sibling, TxMode::ReadOnly);
    let kv = engine.store(&site()).unwrap();
    add(&engine, conn, 1, Durability::Strict).unwrap();
    fs.inject(Op::Sync, "/w.", 0, Fault::AfterSync);
    fs.inject(Op::Truncate, "/w.", 0, Fault::Eio);
    assert_eq!(add(&engine, conn, 2, Durability::Strict), Err(IdbError::UnknownError));
    assert_eq!(before.count(kv.as_ref(), "s", None, None), Err(IdbError::UnknownError));
    assert_eq!(engine.databases(&site()), Err(IdbError::UnknownError));
    // The failed sync actually persisted the frame, and the repair failed
    // before truncating it. Only a fresh owner can observe the candidate.
    let recovered = self::engine(Arc::new(fs.power_cut()));
    assert_eq!(recovered.databases(&site()).unwrap().len(), 2);
    let db = database(&recovered, "db");
    db.verify().unwrap();
    database(&recovered, "other").verify().unwrap();
    assert_eq!(db.frontiers().unwrap().published_tx_id, 3);
    let read = transaction(&recovered, connect(&recovered, "db"), TxMode::ReadOnly);
    let store = recovered.store(&site()).unwrap();
    assert_eq!(read.count(store.as_ref(), "s", Some("i"), None), Ok(2));
}

#[test]
fn series4_and_10_recovery_io_and_checkpoint_failures_preserve_strict_history() {
    for (op, skip, fault, fenced) in [
        (Op::Write, 0, Fault::NoSpace, false), (Op::Sync, 0, Fault::Eio, false),
        (Op::Sync, 1, Fault::AfterSync, true), (Op::Sync, 1, Fault::Eio, true),
    ] {
        let fs = Arc::new(FaultInjectingFs::new());
        let engine = engine(fs.clone());
        let conn = connect(&engine, "db");
        add(&engine, conn, 1, Durability::Strict).unwrap();
        let crash = Arc::new(fs.power_cut());
        crash.inject(Op::Read, "/w.", 0, Fault::Eio);
        assert_eq!(self::engine(crash.clone()).databases(&site()), Err(IdbError::UnknownError));
        oracle(&crash, 1, 1);
        fs.inject(op, "/m", skip, fault);
        assert!(database(&engine, "db").checkpoint().is_err());
        assert_eq!(engine.databases(&site()).is_err(), fenced);
        oracle(&fs, 1, 1);
    }
}

#[test]
fn series5_trim_crashes_keep_the_last_strict_delete() {
    // The first two barriers fold the rotated WAL, then two more install
    // the smaller freelist and anchor before physical truncation.
    for (op, skip, fault) in [
        (Op::Sync, 0, Fault::Eio), (Op::Sync, 1, Fault::AfterSync),
        (Op::Sync, 2, Fault::Eio), (Op::Sync, 3, Fault::AfterSync), (Op::Truncate, 0, Fault::Eio),
    ] {
        let fs = Arc::new(FaultInjectingFs::new());
        let engine = engine(fs.clone());
        let conn = connect(&engine, "db");
        let db = database(&engine, "db");
        let kv = engine.store(&site()).unwrap();
        let mut tx = transaction(&engine, conn, TxMode::ReadWrite);
        tx.add(kv.as_ref(), "s", &mut IdbValue {
            root: IdbAtom::Ref(0), nodes: vec![IdbNode::Buffer(vec![7; 128 * 1024])],
        }, None).unwrap();
        tx.commit(kv.as_ref(), engine.limits.quota_bytes).unwrap();
        db.checkpoint().unwrap();
        let mut tx = transaction(&engine, conn, TxMode::ReadWrite);
        tx.durability = Durability::Strict;
        tx.clear(kv.as_ref(), "s").unwrap();
        tx.commit(kv.as_ref(), engine.limits.quota_bytes).unwrap();
        db.checkpoint().unwrap();
        let before = db.frontiers().unwrap();
        fs.inject(op, "/m", skip, fault);
        assert!(db.trim().is_err());
        let recovered = self::engine(Arc::new(fs.power_cut()));
        let db = database(&recovered, "db");
        db.verify().unwrap();
        let after = db.frontiers().unwrap();
        assert_eq!(after.published_tx_id, before.published_tx_id);
        let trimmed = skip == 3 || op == Op::Truncate;
        assert_eq!(after.next_page_id < before.next_page_id, trimmed, "{op:?} {skip} {before:?} {after:?}");
        assert_eq!(after.ckpt_seq, before.ckpt_seq + u64::from(skip != 0 || trimmed) + u64::from(trimmed));
        let read = transaction(&recovered, connect(&recovered, "db"), TxMode::ReadOnly);
        assert_eq!(read.count(recovered.store(&site()).unwrap().as_ref(), "s", None, None), Ok(0));
    }
}

#[test]
fn series6_and_7_stream_overflow_records_with_bounded_profile_pages() {
    const CACHE: usize = 16 * PAGE_SIZE;
    const DIRTY: usize = 8 * PAGE_SIZE;
    const N: usize = 384;
    let fs = Arc::new(FaultInjectingFs::new());
    fs.trace(false);
    let budget = Arc::new(ProfilePageBudget::new(CACHE, DIRTY));
    let config = ProfileConfig { page_budget: budget.clone() };
    let engine = IdbEngine::with_filesystem(fs, None, IdbLimits::default(), config).unwrap();
    let kv = engine.store(&site()).unwrap();
    let kv = kv.as_ref();
    let make = |n: usize| IdbValue {
        root: IdbAtom::Ref(0),
        nodes: vec![IdbNode::Object(vec![("n".into(), IdbAtom::Number(n as f64)), ("data".into(), IdbAtom::Ref(1))]),
            IdbNode::Buffer(vec![n as u8; 8192])],
    };
    let mut written_records = 0;
    let mut verified_records = 0;
    for name in ["db", "other"] {
        let conn = connect(&engine, name);
        let mut write = transaction(&engine, conn, TxMode::ReadWrite);
        for n in 1..=N {
            write.add(kv, "s", &mut make(n), None).unwrap();
            written_records += 1;
        }
        write.commit(kv, engine.limits.quota_bytes).unwrap();
        let read = transaction(&engine, conn, TxMode::ReadOnly);
        let mut cursor = Cursor::open(kv, &read, "s", None, None, CursorDirection::Next).unwrap();
        for n in 1..=N {
            let pk = cursor.current.as_ref().unwrap().primary_key.clone();
            assert_eq!(pk, IdbKey::Number(n as f64));
            assert_eq!(read.get(kv, "s", &IdbKeyRange::only(pk)), Ok(Some(make(n))));
            verified_records += 1;
            cursor.advance(kv, &read, 1).unwrap();
        }
        assert!(cursor.current.is_none());
        read.abort();
        database(&engine, name).verify().unwrap();
    }
    assert!(written_records * 8192 >= 6 << 20 && verified_records == written_records);
    assert!(budget.evictions() > 0 && budget.peak_cache_bytes() <= CACHE);
    assert!(budget.peak_dirty_bytes() > 0 && budget.peak_dirty_bytes() <= DIRTY);
    assert_eq!(budget.dirty_bytes(), 0);
}

fn blob() -> IdbValue {
    IdbValue { root: IdbAtom::Ref(0), nodes: vec![IdbNode::Blob {
        mime: "application/octet-stream".into(), name: None, last_modified: 0, bytes: vec![7; 32768],
    }] }
}

#[test]
fn series8_and_9_rename_retry_and_relaxed_blob_delete_survive_power_loss() {
    let fs = Arc::new(FaultInjectingFs::new());
    let engine = engine(fs.clone());
    let conn = connect(&engine, "db");
    let store = engine.store(&site()).unwrap();
    let kv = store.as_ref();
    let root = Profile::origin_path(site().to_string().as_bytes());
    let dir = format!("{root}/b");
    let mut tx = transaction(&engine, conn, TxMode::ReadWrite);
    fs.inject(Op::SyncDir, &dir, 0, Fault::Eio);
    assert_eq!(tx.add(kv, "s", &mut blob(), None), Err(IdbError::UnknownError));
    assert_eq!(fs.list_dir(&dir).unwrap().len(), 1);
    fs.clear_events();
    let pk = tx.add(kv, "s", &mut blob(), None).unwrap();
    assert_eq!(pk, IdbKey::Number(1.0));
    tx.durability = Durability::Strict;
    tx.commit(kv, engine.limits.quota_bytes).unwrap();
    let trace = fs.events();
    let installed = trace.iter().position(|e| e.op == Op::SyncDir && e.path == dir).unwrap();
    let wal = trace.iter().position(|e| e.op == Op::Write && e.path.contains("/w.")).unwrap();
    assert!(trace[..installed].iter().any(|e| e.op == Op::Sync && e.path.starts_with(&dir)) && installed < wal);
    let mut tx = transaction(&engine, conn, TxMode::ReadWrite);
    tx.clear(kv, "s").unwrap();
    tx.commit(kv, engine.limits.quota_bytes).unwrap();
    let read = |disk: &FaultInjectingFs| {
        let recovered = self::engine(Arc::new(disk.power_cut()));
        let conn = connect(&recovered, "db");
        database(&recovered, "db").verify().unwrap();
        let tx = transaction(&recovered, conn, TxMode::ReadOnly);
        tx.get(recovered.store(&site()).unwrap().as_ref(), "s", &IdbKeyRange::only(pk.clone())).unwrap()
    };
    assert_eq!(read(&fs), Some(blob()));
    database(&engine, "db").checkpoint().unwrap();
    assert_eq!(read(&fs), None);
    assert!(fs.list_dir(&dir).unwrap().is_empty());
}

#[test]
fn series12_promotion_barriers_and_failed_bootstrap_recovery() {
    for fault in [None, Some(Fault::Eio), Some(Fault::AfterSync)] {
        let fs = Arc::new(FaultInjectingFs::new());
        let engine = engine(fs.clone());
        let kv = engine.store(&site()).unwrap();
        let ticket = engine.open(&site(), "db", None).unwrap();
        let OpenResult::Upgrade { mut tx, .. } = engine.poll_open(ticket).unwrap() else { panic!("upgrade") };
        tx.create_object_store("s", None, true).unwrap();
        tx.add(kv.as_ref(), "s", &mut blob(), None).unwrap();
        tx.durability = Durability::Strict;
        let root = Profile::origin_path(site().to_string().as_bytes());
        if let Some(fault) = fault { fs.inject(Op::SyncDir, &format!("{root}/d"), 0, fault); }
        assert_eq!(tx.commit(kv.as_ref(), engine.limits.quota_bytes).is_err(), fault.is_some());
        if fault.is_some() { assert!(engine.databases(&site()).is_err()); }
        let trace = fs.events();
        let promotion = trace.iter().position(|e| e.op == Op::RenameDir && e.path.contains("/p/")).unwrap();
        for dir in ["", "o", &root, &format!("{root}/b"), &format!("{root}/p"), &trace[promotion].path] {
            assert!(trace[..promotion].iter().any(|e| e.op == Op::SyncDir && e.path == dir), "{dir}");
        }
        let recovered = self::engine(Arc::new(fs.power_cut()));
        let visible = fault != Some(Fault::Eio);
        assert_eq!(recovered.databases(&site()).unwrap().len(), usize::from(visible));
        if visible {
            let db = database(&recovered, "db");
            db.verify().unwrap();
            assert_eq!(db.snapshot().unwrap().live_blob_bytes(), 32768);
        }
    }
}

#[test]
fn concurrent_bootstrap_reserves_bytes_and_database_slots_until_publication() {
    let stage = |engine: &IdbEngine, name: &str| {
        let open = engine.open(&site(), name, None).unwrap();
        let OpenResult::Upgrade { mut tx, .. } = engine.poll_open(open).unwrap() else { panic!("upgrade") };
        tx.durability = Durability::Strict;
        tx
    };
    let sample = IdbEngine::default();
    let store = sample.store(&site()).unwrap();
    stage(&sample, "a").commit(store.as_ref(), sample.limits.quota_bytes).unwrap();
    let bytes = store.snapshot().unwrap().bytes();
    for limits in [
        IdbLimits { quota_bytes: bytes, ..IdbLimits::default() },
        IdbLimits { max_databases: 1, ..IdbLimits::default() },
    ] {
        let fs = Arc::new(FaultInjectingFs::new());
        let engine = IdbEngine::with_filesystem(fs.clone(), None, limits, Default::default()).unwrap();
        let store = engine.store(&site()).unwrap();
        let (a, b) = (stage(&engine, "a"), stage(&engine, "b"));
        let (ready, paused) = mpsc::channel();
        let (resume, wait) = mpsc::channel();
        fs.on_nth(Op::Write, "/m", 0, move || {
            ready.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        fs.inject(Op::Sync, "/m", 0, Fault::Eio);
        std::thread::scope(|scope| {
            let first = scope.spawn(|| a.commit(store.as_ref(), limits.quota_bytes));
            paused.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(b.commit(store.as_ref(), limits.quota_bytes), Err(IdbError::QuotaExceededError));
            assert_eq!(store.snapshot().unwrap().bytes(), 0);
            assert!(engine.databases(&site()).unwrap().is_empty());
            resume.send(()).unwrap();
            assert_eq!(first.join().unwrap(), Err(IdbError::UnknownError));
        });
        stage(&engine, "b").commit(store.as_ref(), limits.quota_bytes).unwrap();
        assert_eq!(store.snapshot().unwrap().bytes(), bytes);
        let recovered = self::engine(Arc::new(fs.power_cut()));
        assert_eq!(recovered.databases(&site()).unwrap(), [("b".into(), 1)]);
        assert_eq!(recovered.store(&site()).unwrap().snapshot().unwrap().bytes(), bytes);
    }
}

#[test]
fn deletion_keeps_its_quota_until_durable_while_a_sibling_commits() {
    let fs = Arc::new(FaultInjectingFs::new());
    let engine = engine(fs.clone());
    let store = engine.store(&site()).unwrap();
    let a = connect(&engine, "a");
    let charge = store.snapshot().unwrap().bytes();
    let b = connect(&engine, "b");
    engine.close_connection(a);
    let delete = engine.delete_database(&site(), "a").unwrap();
    let (ready, paused) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    let root = Profile::origin_path(site().to_string().as_bytes());
    fs.on_nth(Op::SyncDir, &format!("{root}/d"), 0, move || {
        ready.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    std::thread::scope(|scope| {
        let removal = scope.spawn(|| engine.poll_open(delete));
        paused.recv_timeout(Duration::from_secs(5)).unwrap();
        add(&engine, b, 1, Durability::Strict).unwrap();
        let used = store.snapshot().unwrap().bytes();
        assert!(used > 2 * charge);
        resume.send(()).unwrap();
        assert!(matches!(removal.join().unwrap(), Ok(OpenResult::Deleted { old_version: 1 })));
        assert_eq!(store.snapshot().unwrap().bytes(), used - charge);
    });
    let recovered = self::engine(Arc::new(fs.power_cut()));
    assert_eq!(recovered.databases(&site()).unwrap(), [("b".into(), 1)]);
    assert_eq!(recovered.store(&site()).unwrap().snapshot().unwrap().bytes(), store.snapshot().unwrap().bytes());
    assert_eq!(database(&recovered, "b").frontiers().unwrap().published_tx_id, 2);
}

#[test]
fn series13_quota_reservations_release_on_abort_and_shrink_across_databases() {
    let limits = IdbLimits { quota_bytes: 50_000, ..IdbLimits::default() };
    let engine = IdbEngine::new(IdbStorageProvider::memory(), limits);
    let store = engine.store(&site()).unwrap();
    let kv = store.as_ref();
    let (a, b) = (connect(&engine, "a"), connect(&engine, "b"));
    let used = kv.snapshot().unwrap().bytes();
    assert!(used > 0);
    let mut first = transaction(&engine, a, TxMode::ReadWrite);
    let mut second = transaction(&engine, b, TxMode::ReadWrite);
    first.add(kv, "s", &mut blob(), None).unwrap();
    assert_eq!(second.add(kv, "s", &mut blob(), None), Err(IdbError::QuotaExceededError));
    assert_eq!(kv.snapshot().unwrap().bytes(), used);
    first.abort();
    assert_eq!(second.add(kv, "s", &mut blob(), None), Ok(IdbKey::Number(1.0)));
    second.commit(kv, limits.quota_bytes).unwrap();
    assert!(kv.snapshot().unwrap().bytes() > used + 32768);
    let mut delete = transaction(&engine, b, TxMode::ReadWrite);
    delete.clear(kv, "s").unwrap();
    let mut write = transaction(&engine, a, TxMode::ReadWrite);
    assert_eq!(write.add(kv, "s", &mut blob(), None), Err(IdbError::QuotaExceededError));
    delete.commit(kv, limits.quota_bytes).unwrap();
    write.add(kv, "s", &mut blob(), None).unwrap();
    write.commit(kv, limits.quota_bytes).unwrap();
    for db in ["a", "b"] { database(&engine, db).verify().unwrap(); }
}

#[test]
fn series13_makepad_root_utf8_boundaries_and_uncertified_strict() {
    let caps = FsCaps::makepad_store();
    for prefix in ["/", "/é/界/"] {
        let root = format!("{prefix}{}", "x".repeat(111 - prefix.len()));
        let new_fs = |path: &str| Arc::new(FaultInjectingFs::with_root(caps, std::path::Path::new(path)));
        let fs = new_fs(&root);
        assert_eq!(fs.abs_root_len() + 1 + MAX_REL_PATH_BYTES, caps.max_abs_path_bytes);
        let invalid = new_fs(&format!("{root}x"));
        assert!(IdbEngine::with_filesystem(invalid.clone(), None, Default::default(), Default::default()).is_err());
        assert!(invalid.events().is_empty());
        let engine = engine(fs.clone());
        let conn = connect(&engine, "db");
        add(&engine, conn, 1, Durability::Relaxed).unwrap();
        assert_eq!(add(&engine, conn, 2, Durability::Strict), Err(IdbError::StrictUnavailable));
        assert_eq!(database(&engine, "db").frontiers().unwrap().published_tx_id, 2);
        let origin = Profile::origin_path(site().to_string().as_bytes());
        let db = format!("{origin}/d/{}", fs.list_dir(&format!("{origin}/d")).unwrap()[0]);
        let tag = base32(&[255; 10]);
        let hash = base32(&[255; 16]);
        let tx = u64::MAX;
        for (path, length) in [
            (format!("{db}/w.{tx:x}"), 76), (format!("{db}/s.{tx:x}"), 76),
            (format!("{origin}/b/{tag}_{hash}"), 74),
            (format!("{origin}/b/t.{tag}.{tx:x}.{:x}", u32::MAX), 75),
            (format!("{origin}/x/{tag}/w.{tx:x}"), 66), (format!("p/mig_{hash}/b/{tag}_{hash}"), 78),
        ] {
            assert_eq!(path.len(), length);
            assert!(root.len() + 1 + path.len() <= caps.max_abs_path_bytes);
            fs.ensure_durable_dir_chain(path.rsplit_once('/').unwrap().0).unwrap();
            fs.open_page_file(&path, true).unwrap().sync_all().unwrap();
        }
    }
    for caps in [FsCaps::windows(), FsCaps::makepad_store()] {
        let fs = Arc::new(FaultInjectingFs::with_caps(caps, 111));
        let engine = engine(fs);
        let ticket = engine.open(&site(), "db", None).unwrap();
        let OpenResult::Upgrade { mut tx, .. } = engine.poll_open(ticket).unwrap() else { panic!("upgrade") };
        tx.durability = Durability::Strict;
        let kv = engine.store(&site()).unwrap();
        assert_eq!(tx.commit(kv.as_ref(), engine.limits.quota_bytes), Err(IdbError::StrictUnavailable));
        assert!(engine.databases(&site()).unwrap().is_empty());
        let conn = connect(&engine, "db");
        add(&engine, conn, 1, Durability::Relaxed).unwrap();
        assert_eq!(add(&engine, conn, 2, Durability::Strict), Err(IdbError::StrictUnavailable));
    }
}

#[test]
fn one_worker_commits_and_handles_controls_while_a_sibling_sync_is_paused() {
    let fs = Arc::new(FaultInjectingFs::new());
    let engine = Arc::new(engine(fs.clone()));
    let (wake, ready) = mpsc::channel();
    let mut worker = IdbWorker::new(engine.clone(), (&site()).into(), Some(Arc::new(move || {
        let _ = wake.send(());
    })));
    let receive = |worker: &mut IdbWorker| loop {
        if let Some(event) = worker.receive() { break event; }
        ready.recv_timeout(Duration::from_secs(2)).expect("worker progress");
    };
    let call = |worker: &mut IdbWorker, cmd| {
        worker.try_send(cmd).unwrap();
        receive(worker)
    };
    let write = |worker: &mut IdbWorker, name: &str, tx| {
        engine.close_connection(connect(&engine, name));
        let ticket = engine.open(&site(), name, None).unwrap();
        let open = call(worker, WorkerCmd::Open { ticket, tx: tx + 10 });
        let WorkerEvent::Open(_, Ok(OpenReply::Opened { connection, upgrade_from: None, .. })) = open
            else { panic!("opened {name}") };
        let ticket = engine.reserve_transaction(connection, vec!["s".into()], TxMode::ReadWrite).unwrap();
        let begun = call(worker, WorkerCmd::Begin { tx, ticket, strict: true });
        assert!(matches!(begun, WorkerEvent::Begun(id, Ok(true)) if id == tx));
        let op = RequestOp::Write { store: "s".into(), value: IdbAtom::Number(1.0).into(), key: None, add: true };
        let event = call(worker, WorkerCmd::Request { tx, task: tx, op });
        assert!(matches!(event, WorkerEvent::TaskOk(id, _, RequestResult::Key(IdbKey::Number(1.0))) if id == tx));
        connection
    };
    let a = write(&mut worker, "a", 1);
    let b = write(&mut worker, "b", 2);
    let c = write(&mut worker, "c", 3);
    let (entered, paused) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    fs.on_nth(Op::Sync, "/w.", 0, move || {
        entered.send(()).unwrap();
        let _ = wait.recv_timeout(Duration::from_secs(5));
    });
    worker.try_send(WorkerCmd::Commit(1)).unwrap();
    paused.recv_timeout(Duration::from_secs(2)).expect("A reached fsync");
    assert!(matches!(call(&mut worker, WorkerCmd::Commit(2)), WorkerEvent::Committed(2)));
    worker.commit_reply_ack(2);
    worker.abort(3, None);
    worker.close(c);
    assert!(matches!(receive(&mut worker), WorkerEvent::TxAbortedAck(3, None)));
    assert!(matches!(call(&mut worker, WorkerCmd::List(4)), WorkerEvent::List(4, Ok(list)) if list.len() == 3));

    // The acknowledgment released B's lease and C has neither a live writer nor a connection.
    let read = transaction(&engine, b, TxMode::ReadOnly);
    assert_eq!(read.count(engine.store(&site()).unwrap().as_ref(), "s", None, None), Ok(1));
    read.abort();
    let upgrade = engine.open(&site(), "c", Some(2)).unwrap();
    assert!(matches!(engine.poll_open(upgrade), Ok(OpenResult::Upgrade { old_version: 1, .. })));
    assert_eq!(database(&engine, "a").frontiers().unwrap().published_tx_id, 1);
    assert_eq!(database(&engine, "b").frontiers().unwrap().durable_tx_id, 2);
    assert_eq!(database(&engine, "c").frontiers().unwrap().published_tx_id, 1);
    resume.send(()).unwrap();
    assert!(matches!(receive(&mut worker), WorkerEvent::Committed(1)));
    worker.commit_reply_ack(1);
    worker.close(a);
    worker.close(b);
    assert_eq!(database(&engine, "a").frontiers().unwrap().durable_tx_id, 2);
}

#[test]
fn worker_commit_failure_and_background_wal_retirement() {
    let fs = Arc::new(FaultInjectingFs::new());
    let engine = Arc::new(engine(fs.clone()));
    let conn = connect(&engine, "db");
    let (wake, ready) = mpsc::channel();
    let mut worker = IdbWorker::new(engine.clone(), (&site()).into(), Some(Arc::new(move || {
        let _ = wake.send(());
    })));
    let send = |worker: &mut IdbWorker, cmd| {
        worker.try_send(cmd).unwrap();
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        worker.receive().unwrap()
    };
    let (retired, wait) = mpsc::channel();
    fs.on_nth(Op::RemoveFile, "/w.", 0, move || {
        retired.send(std::thread::current().name().unwrap_or("").to_string()).unwrap();
    });
    for tx in 1..=2 {
        let ticket = engine.queue_transaction(conn, vec!["s".into()], TxMode::ReadWrite).unwrap();
        let event = send(&mut worker, WorkerCmd::Begin { tx, ticket, strict: true });
        assert!(matches!(event, WorkerEvent::Begun(_, Ok(true))));
        let op = RequestOp::Write { store: "s".into(), value: IdbAtom::Number(1.0).into(), key: None, add: true };
        let request = send(&mut worker, WorkerCmd::Request { tx, task: tx, op });
        assert!(matches!(request, WorkerEvent::TaskOk(_, _, RequestResult::Key(IdbKey::Number(1.0)))));
        if tx == 1 { fs.inject(Op::Sync, "/w.", 0, Fault::AfterSync); }
        let result = send(&mut worker, WorkerCmd::Commit(tx));
        if tx == 1 {
            assert!(matches!(result, WorkerEvent::TxAbortedAck(1, Some(IdbError::UnknownError))));
            oracle(&fs, 0, 0);
        } else {
            assert!(matches!(result, WorkerEvent::Committed(2)));
            worker.commit_reply_ack(tx);
        }
    }
    assert_eq!(wait.recv_timeout(Duration::from_secs(5)).unwrap(), "idb-maintenance");
    assert_eq!(database(&engine, "db").wal_pressure().checkpoint_lag_bytes, 0);
    oracle(&fs, 1, 1);
}
