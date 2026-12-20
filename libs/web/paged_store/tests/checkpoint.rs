#![forbid(unsafe_code)]

use makepad_web_paged_store::{
    AppMetaHeader, Config, Durability::{self, Relaxed, Strict}, Fault, FaultInjectingFs, FsCaps,
    Op, PagedDb, Profile, ProfileConfig, ProfilePageBudget, Result, StorageFs, StoreError, PAGE_SIZE,
};
use std::sync::{Arc, Mutex};

fn fresh() -> Result<(Arc<FaultInjectingFs>, PagedDb)> {
    let fs = Arc::new(FaultInjectingFs::new());
    let owner = Profile::open(fs.clone())?;
    let db = owner.create(b"s", b"d", Config::default(), |_| Ok(()))?;
    Ok((fs, db))
}

fn reopen(fs: FaultInjectingFs) -> Result<PagedDb> {
    let owner = Profile::open(Arc::new(fs))?;
    let db = owner.open_db(b"s", b"d", Config::default(), None)?;
    db.verify()?;
    Ok(db)
}

fn update(db: &PagedDb, value: u8, durability: Durability) -> Result<()> {
    let mut tx = db.write()?;
    tx.put(b"k", &[value])?;
    tx.commit(durability)?;
    Ok(())
}

#[test]
fn profile_clock_isolates_overlapping_pages_and_recreated_databases() -> Result<()> {
    let fs = Arc::new(FaultInjectingFs::new());
    let limit = 2 * PAGE_SIZE;
    let budget = Arc::new(ProfilePageBudget::new(limit, PAGE_SIZE));
    let owner = Profile::open_with_config(fs.clone(), ProfileConfig { page_budget: budget.clone() })?;
    let create = |name: &[u8], byte| owner.create(b"s", name, Config::default(), |tx| tx.put(b"k", &[byte]));
    let a = create(b"a", 1)?;
    let b = create(b"b", 2)?;
    assert_ne!(a.uuid(), b.uuid());
    let first = [a.snapshot()?, b.snapshot()?];
    let check_budget = || {
        assert_eq!(a.cache_bytes() + b.cache_bytes(), budget.cache_bytes());
        assert!(budget.cache_bytes() <= limit);
    };
    for (i, db) in [&a, &b].into_iter().enumerate() {
        // Both main files have their sole leaf at page 2 (0 and 1 are meta).
        fs.clear_events();
        assert_eq!(first[i].get(b"k")?, Some(vec![1 + i as u8]));
        assert!(fs.events().iter().any(|e| e.op == Op::Read && e.offset == 2 * PAGE_SIZE as u64));
        assert_eq!(db.cache_bytes(), PAGE_SIZE);
        check_budget();
    }
    assert_eq!(budget.cache_bytes(), limit);
    for n in 1..=16 {
        for (i, db) in [&a, &b].into_iter().enumerate() {
            let value = 2 * n + i as u8;
            update(db, value, Relaxed)?;
            assert_eq!(db.frontiers()?.next_page_id, 3 + u64::from(n));
            let snap = db.snapshot()?;
            fs.clear_events();
            assert_eq!(snap.get(b"k")?, Some(vec![value]));
            assert!(fs.events().iter().any(|e| e.op == Op::Read));
            assert!(db.cache_bytes() >= PAGE_SIZE);
            check_budget();
            fs.clear_events();
            assert_eq!(snap.get(b"k")?, Some(vec![value]));
            assert!(fs.events().is_empty(), "second read should hit the local CLOCK");
        }
    }
    for (i, snap) in first.iter().enumerate() {
        fs.clear_events();
        assert_eq!(snap.get(b"k")?, Some(vec![1 + i as u8]));
        assert!(fs.events().iter().any(|e| e.op == Op::Read && e.offset == 2 * PAGE_SIZE as u64),
            "both original leaves must have been evicted");
        check_budget();
    }
    a.delete_database()?;
    let new = create(b"a", 99)?;
    assert_ne!(a.uuid(), new.uuid());
    assert_eq!(new.snapshot()?.get(b"k")?, Some(vec![99]));
    assert_eq!(first[0].get(b"k")?, Some(vec![1]));
    assert_eq!(a.cache_bytes() + b.cache_bytes() + new.cache_bytes(), limit);
    drop((first, new, a, b));
    assert_eq!(budget.cache_bytes(), 0);
    Ok(())
}

#[test]
fn profile_dirty_admission_spills_and_returns_charges_on_every_exit() -> Result<()> {
    let fs = Arc::new(FaultInjectingFs::new());
    let budget = Arc::new(ProfilePageBudget::new(0, 2 * PAGE_SIZE - 1));
    let owner = Profile::open_with_config(fs.clone(), ProfileConfig { page_budget: budget.clone() })?;
    let a = owner.create(b"s", b"a", Config::default(), |_| Ok(()))?;
    let b = owner.create(b"s", b"b", Config::default(), |_| Ok(()))?;
    let mut x = a.write()?;
    let mut y = b.write()?;
    x.put(b"k", b"first")?;
    assert_eq!(x.dirty_ram_bytes(), PAGE_SIZE);
    fs.inject(Op::Write, "/s.", 0, Fault::NoSpace);
    assert!(matches!(x.put(b"k", b"failed"), Err(StoreError::Io(_))));
    assert_eq!(x.get(b"k")?, Some(b"first".to_vec()));
    y.put(b"k", &[8; PAGE_SIZE])?;
    assert!(y.spill_bytes() > 0);
    assert_eq!(y.dirty_ram_bytes(), 0);
    assert_eq!(budget.dirty_bytes(), x.dirty_ram_bytes() + y.dirty_ram_bytes());
    x.abort();
    assert_eq!(budget.dirty_bytes(), 0);
    let rolled_back: Result<()> = y.statement(|tx| {
        tx.put(b"k", b"temporary")?;
        assert_eq!(budget.dirty_bytes(), PAGE_SIZE);
        Err(StoreError::Invalid("rollback"))
    });
    assert!(matches!(rolled_back, Err(StoreError::Invalid("rollback"))));
    assert_eq!(budget.dirty_bytes(), 0);
    y.put(b"other", b"second")?;
    assert_eq!(budget.dirty_bytes(), PAGE_SIZE);
    y.commit_with(Strict)?;
    assert_eq!(budget.dirty_bytes(), 0);
    assert_eq!(b.snapshot()?.get(b"k")?, Some(vec![8; PAGE_SIZE]));
    assert_eq!(b.snapshot()?.get(b"other")?, Some(b"second".to_vec()));
    assert_eq!(budget.cache_bytes(), 0);
    let mut x = a.write()?;
    x.put(b"k", b"failure")?;
    assert_eq!(budget.dirty_bytes(), PAGE_SIZE);
    fs.inject(Op::Sync, "/w.", 0, Fault::Eio);
    assert!(matches!(x.commit_with(Strict), Err(StoreError::Io(_))));
    assert_eq!(budget.dirty_bytes(), 0);
    Ok(())
}

#[test]
fn wal_pressure_counts_shared_and_retired_segments_once() -> Result<()> {
    let (fs, db) = fresh()?;
    update(&db, 2, Relaxed)?;
    let old = db.snapshot()?;
    let also_old = db.snapshot()?;
    let path = fs.events().into_iter().find(|e| e.path.ends_with("/w.2")).unwrap().path;
    let wal = fs.open_read_only(&path)?;
    assert_eq!(db.wal_pressure().active_snapshot_count, 2);
    assert_eq!(db.wal_pressure().pinned_wal_bytes, wal.len()?);
    drop(also_old);
    update(&db, 3, Relaxed)?;
    update(&db, 4, Strict)?;
    let bytes = wal.len()?;
    fs.clear_events();
    let p = db.wal_pressure();
    assert!(fs.events().is_empty());
    assert_eq!(p.active_snapshot_count, 1);
    assert!(p.pinned_wal_bytes > PAGE_SIZE as u64);
    assert_eq!(p.pinned_wal_bytes, bytes);
    assert_eq!(p.checkpoint_lag_bytes, bytes - PAGE_SIZE as u64);
    db.checkpoint()?;
    assert_eq!(db.wal_pressure().checkpoint_lag_bytes, 0);
    assert_eq!(db.wal_pressure().pinned_wal_bytes, bytes);
    assert_eq!(old.get(b"k")?, Some(vec![2]));
    update(&db, 5, Relaxed)?;
    assert!(db.wal_pressure().checkpoint_lag_bytes > 0);
    assert_eq!(db.wal_pressure().pinned_wal_bytes, bytes);
    drop(old);
    assert_eq!(db.wal_pressure().active_snapshot_count, 0);
    assert_eq!(db.wal_pressure().pinned_wal_bytes, 0);
    db.checkpoint()?;
    assert_eq!(db.wal_pressure(), Default::default());
    Ok(())
}

fn oracle(fs: &FaultInjectingFs, lo: u64, hi: u64) -> Result<()> {
    let db = reopen(fs.power_cut())?;
    let snap = db.snapshot()?;
    let j = snap.tx_id();
    assert!((lo..=hi).contains(&j));
    assert_eq!(snap.get(b"k")?, (j > 1).then_some(vec![j as u8]));
    assert_eq!(snap.get(b"failed")?, None);
    Ok(())
}

#[test]
fn series2_exact_tip_before_flip_after_flip_and_after_unlink() -> Result<()> {
    let (fs, db) = fresh()?;
    update(&db, 2, Relaxed)?;
    let old = db.snapshot()?;
    let concurrent = db.clone();
    let disk = fs.clone();
    fs.on_nth(Op::Sync, "/m", 0, move || {
        update(&concurrent, 3, Strict).unwrap();
        let f = concurrent.frontiers().unwrap();
        assert_eq!((f.anchor_tx_id, f.durable_tx_id, f.published_tx_id), (1, 3, 3));
        oracle(&disk, 3, 3).unwrap();
    });
    db.checkpoint()?;
    let f = db.frontiers()?;
    assert_eq!((f.anchor_tx_id, f.published_tx_id), (2, 3));
    let wal = fs.events().into_iter().find(|e| e.path.ends_with("/w.2")).unwrap().path;
    let dir = wal.rsplit_once('/').unwrap().0;
    let mut header = [0; 128];
    fs.open_read_only(&format!("{dir}/w.3"))?.read_exact_at(&mut header, 0)?;
    let mut tip = [0; 32];
    fs.open_read_only(&format!("{dir}/m"))?.read_exact_at(&mut tip, 4096+3960)?;
    assert_eq!(header[48..80], tip);
    assert_eq!(old.get(b"k")?, Some(vec![2]));
    assert!(fs.open_read_only(&wal).is_ok());
    oracle(&fs, 3, 3)?;
    drop(old);
    assert!(fs.open_read_only(&wal).is_err());
    fs.persist_dir(dir)?;
    oracle(&fs, 3, 3)?;
    db.verify()
}

#[test]
fn series3_strict_invisible_until_all_dependencies_are_synced() -> Result<()> {
    let (fs, db) = fresh()?;
    update(&db, 2, Relaxed)?;
    let before = db.clone();
    fs.on_nth(Op::SyncDir, "/d/", 0, move || {
        let f = before.frontiers().unwrap();
        assert_eq!((f.durable_tx_id, f.published_tx_id), (1, 2));
        assert_eq!(before.snapshot().unwrap().get(b"k").unwrap(), Some(vec![2]));
    });
    update(&db, 3, Strict)?;
    oracle(&fs, 3, 3)?;
    fs.clear_events();
    update(&db, 4, Strict)?;
    let events = fs.events();
    assert_eq!(events.iter().filter(|e| e.op == Op::Sync).count(), 1);
    assert!(!events.iter().any(|e| e.op == Op::SyncDir));
    oracle(&fs, 4, 4)
}

#[test]
fn series3_b2_reconstructs_or_fences_on_lost_predecessor() -> Result<()> {
    for fault in [Fault::Eio, Fault::LoseDirty] {
        let (fs, db) = fresh()?;
        update(&db, 2, Relaxed)?;
        let mut tx = db.write()?;
        tx.put(b"failed", b"never visible")?;
        fs.inject(Op::Sync, "/w.2", 0, fault);
        let err = tx.commit(Strict).unwrap_err();
        if fault == Fault::Eio {
            assert!(matches!(err, StoreError::Io(_)));
            assert_eq!(db.frontiers()?.anchor_tx_id, 2);
            oracle(&fs, 2, 2)?;
            update(&db, 3, Strict)?;
            oracle(&fs, 3, 3)?;
        } else {
            assert!(matches!(err, StoreError::Fenced));
            assert!(matches!(db.write(), Err(StoreError::Fenced)));
            oracle(&fs, 1, 2)?;
        }
    }
    Ok(())
}

#[test]
fn series3_failures_before_and_during_flip() -> Result<()> {
    for (op, skip, fault, fenced) in [
        (Op::Write, 0, Fault::NoSpace, false),
        (Op::Sync, 0, Fault::AfterSync, false),
        (Op::Write, 2, Fault::Short(150), true),
        (Op::Sync, 1, Fault::Eio, true),
        (Op::Sync, 1, Fault::AfterSync, true),
    ] {
        let (fs, db) = fresh()?;
        update(&db, 2, Strict)?;
        update(&db, 3, Strict)?;
        fs.inject(op, "/m", skip, fault);
        let err = db.checkpoint().unwrap_err();
        assert_eq!(matches!(err, StoreError::Fenced), fenced);
        oracle(&fs, 3, 3)?;
        if fenced {
            assert!(matches!(db.write(), Err(StoreError::Fenced)));
            assert!(matches!(db.snapshot(), Err(StoreError::Fenced)));
        } else {
            db.verify()?;
            update(&db, 4, Strict)?;
            oracle(&fs, 4, 4)?;
            db.checkpoint()?;
            db.verify()?;
        }
    }
    Ok(())
}

#[test]
fn series4_unflipped_tail_trunks_and_successor_populations() -> Result<()> {
    let (fs, db) = fresh()?;
    update(&db, 2, Relaxed)?;
    update(&db, 3, Relaxed)?;
    let hwm = db.frontiers()?.next_page_id;
    let concurrent = db.clone();
    fs.on_nth(Op::Write, "/m", 0, move || {
        assert_eq!(concurrent.frontiers().unwrap().next_page_id, hwm + 1);
        update(&concurrent, 4, Strict).unwrap();
    });
    fs.inject(Op::Sync, "/m", 0, Fault::Eio);
    assert!(matches!(db.checkpoint(), Err(StoreError::Io(_))));
    assert_eq!(db.frontiers()?.next_page_id, hwm+2);
    db.verify()?;
    let restored = reopen(fs.power_cut())?;
    assert_eq!(restored.snapshot()?.get(b"k")?, Some(vec![4]));
    restored.checkpoint()?;
    restored.verify()?;
    db.checkpoint()?;
    oracle(&fs, 4, 4)
}

#[test]
fn series5_reader_registration_reuse_and_equal_tx_anchor() -> Result<()> {
    let (fs, db) = fresh()?;
    update(&db, 2, Strict)?;
    db.checkpoint()?;
    let captured = Arc::new(Mutex::new(None));
    let slot = captured.clone();
    let read = db.clone();
    fs.on_nth(Op::Sync, "/w.", 0, move || {
        *slot.lock().unwrap() = Some(read.snapshot().unwrap());
    });
    update(&db, 3, Strict)?;
    let reader = captured.lock().unwrap().take().unwrap();
    assert_eq!(reader.tx_id(), 2);
    assert_eq!(reader.get(b"k")?, Some(vec![2]));
    db.checkpoint()?;
    let first = db.frontiers()?;
    update(&db, 4, Strict)?;
    assert!(db.frontiers()?.next_page_id > first.next_page_id);
    db.checkpoint()?;
    oracle(&fs, 4, 4)?;
    assert_eq!(reader.get(b"k")?, Some(vec![2]));
    drop(reader);
    let seq = db.frontiers()?.ckpt_seq;
    db.checkpoint()?;
    let recovered = reopen(fs.power_cut())?;
    assert_eq!(recovered.frontiers()?.ckpt_seq, seq+1);
    let hwm = db.frontiers()?.next_page_id;
    update(&db, 5, Strict)?;
    assert_eq!(db.frontiers()?.next_page_id, hwm);
    assert_eq!(db.snapshot()?.get(b"k")?, Some(vec![5]));
    oracle(&fs, 5, 5)?;
    db.verify()
}

#[test]
fn series5_single_empty_trunk_and_atomic_trim() -> Result<()> {
    for fault in [None, Some(Fault::AfterSync)] {
        let fs = Arc::new(FaultInjectingFs::new());
        let owner = Profile::open(fs.clone())?;
        let db = owner.create(b"s", b"d", Config::default(), |tx| {
            tx.put(b"k", b"x")?;
            tx.delete(b"k")?;
            Ok(())
        })?;
        let path = fs.events().into_iter().rev()
            .find(|e| e.op == Op::Open && e.path.ends_with("/m")).unwrap().path;
        let m = fs.open_read_only(&path)?;
        let mut header = [0; 4];
        m.read_exact_at(&mut header, 8192)?;
        assert_eq!(header, [4,0,0,0]);
        db.verify()?;
        if let Some(fault) = fault {
            fs.inject(Op::Sync, "/m", 1, fault);
            assert!(matches!(db.trim(), Err(StoreError::Fenced)));
            assert_eq!(m.len()?, 12288);
        } else {
            db.trim()?;
            assert_eq!(m.len()?, 8192);
        }
        let restored = reopen(fs.power_cut())?;
        assert_eq!(restored.frontiers()?.next_page_id, 2);
        assert_eq!(restored.frontiers()?.ckpt_seq, 2);
        restored.verify()?;
    }
    Ok(())
}

#[test]
fn series7_prior_epoch_spill_and_allocation_provenance() -> Result<()> {
    let fs = Arc::new(FaultInjectingFs::new());
    let owner = Profile::open(fs.clone())?;
    let db = owner.create(b"s", b"d", Config { cache_bytes: 4096, tx_dirty_budget: PAGE_SIZE },
        |tx| { tx.put(b"seed", &[8;9000])?; tx.delete(b"seed")?; Ok(()) })?;
    let mut tx = db.write()?;
    tx.put(b"k", b"old")?;
    assert_eq!(tx.spill_bytes(), 0);
    let result: Result<()> = tx.statement(|tx| {
        tx.put(b"k", &[9; 20000])?;
        assert!(tx.spill_bytes() > 0);
        tx.stage_blob(&[5;20000])?;
        tx.set_app_header(AppMetaHeader { app_version: 14, app_tag: vec![7; 4800] })?;
        Err(StoreError::Invalid("rollback request"))
    });
    assert!(matches!(result, Err(StoreError::Invalid(_))));
    assert_eq!(tx.get(b"k")?, Some(b"old".to_vec()));
    assert_eq!(tx.app_header().app_version, 0);
    assert_eq!(tx.byte_delta().blobs, 0);
    let tail = tx.spill_bytes();
    tx.put(b"k", &[3;15000])?;
    tx.put(b"k", b"new")?;
    assert!(tx.spill_bytes() <= tail);
    tx.commit(Strict)?;
    db.verify()?;
    let restored = reopen(fs.power_cut())?;
    assert_eq!(restored.snapshot()?.get(b"k")?, Some(b"new".to_vec()));
    assert_eq!(db.collect_blobs()?, 1);
    restored.checkpoint()?;
    restored.verify()
}

#[test]
fn series10_failed_retirement_is_swept_on_next_open() -> Result<()> {
    let (fs, db) = fresh()?;
    update(&db, 2, Strict)?;
    fs.inject(Op::RemoveFile, "/w.2", 0, Fault::Eio);
    db.checkpoint()?;
    let disk = fs.power_cut();
    disk.inject(Op::RemoveFile, "/w.2", 0, Fault::NoSpace);
    assert!(matches!(reopen(disk.clone()), Err(StoreError::Io(_))));
    oracle(&disk, 2, 2)
}

#[test]
fn header_projection_overflow_and_uncertified_namespaces() -> Result<()> {
    for caps in [FsCaps::default(), FsCaps::makepad_store(), FsCaps::windows()] {
        let fs = Arc::new(FaultInjectingFs::with_caps(caps, 111));
        let owner = Profile::open(fs.clone())?;
        let db = owner.create(b"s", b"d", Config::default(), |tx| {
            tx.set_app_header(AppMetaHeader { app_version: 3, app_tag: vec![7; 4000] })
        })?;
        db.verify()?;
        if !caps.strict_dir_ordering_verified {
            assert!(matches!(update(&db, 2, Strict), Err(StoreError::StrictUnavailable)));
        }
        let mut tx = db.write()?;
        tx.set_app_header(AppMetaHeader { app_version: 4, app_tag: vec![9; 9000] })?;
        tx.put(b"k", b"v")?;
        tx.commit(if caps.strict_dir_ordering_verified { Strict } else { Relaxed })?;
        drop(db);
        let db = owner.open_db(b"s", b"d", Config::default(), Some(&|header, snap| {
            assert_eq!(header.app_version, 4);
            assert_eq!(header.app_tag, vec![9; 9000]);
            assert_eq!(snap.get(b"k")?, Some(vec![b'v']));
            Ok(())
        }))?;
        db.checkpoint()?;
        db.verify()?;
        if caps.namespace_durability == makepad_web_paged_store::NamespaceDurability::WindowsWriteThrough {
            // File flushes alone cannot guarantee a persisted Windows namespace.
            assert!(fs.power_cut().list_dir("o").is_err());
            let mut dirs = vec![String::new()];
            for event in fs.events() {
                if event.op == Op::SyncDir && fs.list_dir(&event.path).is_ok() { dirs.push(event.path); }
            }
            for dir in dirs { fs.persist_dir(&dir)?; }
        }
        assert_eq!(reopen(fs.power_cut())?.snapshot()?.app_header().app_version, 4);
    }
    Ok(())
}

#[cfg(all(unix, not(makepad_os)))]
#[test]
fn native_bootstrap_commit_checkpoint_and_reopen() -> Result<()> {
    use makepad_web_paged_store::{base32, StdFs};
    let mut nonce = [0;16];
    makepad_network::os_random(&mut nonce)?;
    let dir = std::env::temp_dir().join(format!("paged-db-{}", base32(&nonce)));
    std::fs::create_dir(&dir)?;
    let fs = Arc::new(StdFs::new(&dir)?);
    let config = Config { cache_bytes: PAGE_SIZE, tx_dirty_budget: PAGE_SIZE };
    let id;
    {
        let owner = Profile::open(fs.clone())?;
        let db = owner.create(b"s", b"d", config, |tx| tx.put(b"k", b"first"))?;
        let mut tx = db.write()?;
        tx.put(b"k", &[7; 9000])?;
        id = tx.stage_blob(&[5; 20000])?;
        tx.commit(Strict)?;
        assert!(Profile::open(fs.clone()).is_err());
    }
    {
        let db = PagedDb::open(&Profile::open(fs.clone())?, b"s", b"d", config, None)?;
        assert_eq!(db.snapshot()?.get(b"k")?, Some(vec![7; 9000]));
        db.checkpoint()?;
        db.verify()?;
    }
    {
        let owner = Profile::open(fs)?;
        let db = owner.open_db(b"s", b"d", config, None)?;
        let pin = db.snapshot()?.pin_blob(id)?;
        db.delete_database()?;
        owner.reap()?;
        let mut bytes = [0; 31];
        pin.read_exact_at(&mut bytes, 18000)?;
        assert_eq!(bytes, [5;31]);
        drop(pin);
        owner.reap()?;
    }
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn failed_creation_reclaims_unpublished_sidecars_and_retries_promotion_barrier() -> Result<()> {
    let fs = Arc::new(FaultInjectingFs::new());
    let owner = Profile::open(fs.clone())?;
    let result = owner.create(b"s", b"d", Config::default(), |tx| {
        tx.stage_blob(&[0; 19000])?;
        Err(StoreError::Invalid("reject creation"))
    });
    assert!(matches!(result, Err(StoreError::Invalid(_))));
    owner.reap()?;
    let origin = format!("o/{}", fs.list_dir("o")?.pop().unwrap());
    for name in ["d", "x", "p", "b"] {
        assert!(fs.list_dir(&format!("{origin}/{name}"))?.is_empty());
    }
    let disk = fs.clone();
    fs.on_nth(Op::RenameDir, "/p/", 0, move || {
        disk.inject(Op::SyncDir, &format!("{origin}/d"), 0, Fault::Eio);
    });
    assert!(matches!(owner.create(b"s", b"d", Config::default(), |_| Ok(())), Err(StoreError::Io(_))));
    let db = owner.open_db(b"s", b"d", Config::default(), None)?;
    update(&db, 2, Strict)?;
    oracle(&fs, 2, 2)
}

#[test]
fn series5_same_transaction_trim_preserves_overflow_projection() -> Result<()> {
    let fs = Arc::new(FaultInjectingFs::new());
    let owner = Profile::open(fs.clone())?;
    let db = owner.create(b"s", b"d", Config::default(), |tx| {
        tx.set_app_header(AppMetaHeader { app_version: 2, app_tag: vec![3; 6000] })?;
        tx.put(b"k", &[1; 9000])?;
        tx.delete(b"k")?;
        Ok(())
    })?;
    drop(db);
    let db = reopen(fs.power_cut())?;
    db.trim()?;
    assert_eq!(db.frontiers()?.next_page_id, 4);
    assert_eq!(db.snapshot()?.app_header().app_tag, vec![3; 6000]);
    db.verify()
}
