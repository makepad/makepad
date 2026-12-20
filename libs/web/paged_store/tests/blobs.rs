#![forbid(unsafe_code)]

use makepad_core_util::sha256::Sha256;
use makepad_web_paged_store::{
    base32, BlobInfo, Config, Durability::{Relaxed, Strict}, Fault, FaultInjectingFs,
    FsCaps, Op, PagedDb, Profile, Result, StorageFs, StoreError, MAX_REL_PATH_BYTES,
};
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

const PAYLOAD: &[u8] = &[0x5d; 32779];

fn create(fs: &Arc<FaultInjectingFs>) -> Result<(Arc<Profile>, PagedDb)> {
    let owner = Profile::open(fs.clone())?;
    let db = owner.create(b"site", b"store", Config::default(), |_| Ok(()))?;
    Ok((owner, db))
}

fn reopen(fs: Arc<FaultInjectingFs>) -> Result<PagedDb> {
    Profile::open(fs)?.open_db(b"site", b"store", Config::default(), None)
}

fn origin(fs: &FaultInjectingFs) -> Result<String> {
    Ok(format!("o/{}", fs.list_dir("o")?.first().unwrap()))
}

fn install(db: &PagedDb) -> Result<[u8; 32]> {
    let mut tx = db.write()?;
    let id = tx.stage_blob(PAYLOAD)?;
    assert_eq!(tx.commit(Strict)?.blobs, PAYLOAD.len() as i128);
    Ok(id)
}

#[test]
fn w10c_ranges_stop_at_eof_and_readers_keep_the_last_pin() -> Result<()> {
    let fs = Arc::new(FaultInjectingFs::new());
    let (owner, db) = create(&fs)?;
    let payload: Vec<u8> = (0..32779).map(|i| (i % 251) as u8).collect();
    let mut tx = db.write()?;
    let id = tx.stage_blob(&payload)?;
    let empty = tx.stage_blob(&[])?;
    tx.commit(Strict)?;
    let pin = db.snapshot()?.pin_blob(id)?;
    assert_eq!(pin.len(), payload.len() as u64);
    let zero = db.snapshot()?.pin_blob(empty)?;
    assert!(zero.is_empty());
    fs.clear_events();
    let mut reader = pin.open_reader();
    let mut dst = [0xff; 19];
    assert_eq!(zero.read_at(0, &mut dst)?, 0);
    assert_eq!(pin.read_at(7, &mut [])?, 0);
    assert_eq!(pin.read_at(pin.len(), &mut dst)?, 0);
    assert_eq!(pin.read_at(u64::MAX, &mut dst)?, 0);
    assert!(fs.events().is_empty());
    assert_eq!(pin.read_at(pin.len() - 3, &mut dst)?, 3);
    assert_eq!(&dst[..3], &payload[payload.len() - 3..]);
    assert_eq!(&dst[3..], &[0xff; 16]);
    assert_eq!(pin.read_at(16380, &mut dst)?, dst.len());
    assert_eq!(&dst, &payload[16380..16399]);
    let reads: Vec<_> = fs.events().iter().map(|e| (e.op, e.offset, e.len)).collect();
    assert_eq!(reads, [(Op::Read, pin.len() - 3, 3), (Op::Read, 16380, 19)]);
    drop((zero, pin));
    db.delete_database()?;
    drop(db);
    owner.reap()?;
    let dir = format!("{}/b", origin(&fs)?);
    assert_eq!(fs.list_dir(&dir)?.len(), 1);
    fs.inject(Op::Read, "/b/", 0, Fault::Short(2));
    assert_eq!(reader.read(&mut dst).unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof);
    for chunk in payload.chunks(dst.len()) {
        assert_eq!(reader.read(&mut dst)?, chunk.len());
        assert_eq!(&dst[..chunk.len()], chunk);
    }
    assert_eq!(reader.read(&mut dst)?, 0);
    drop(reader);
    owner.reap()?;
    assert!(fs.list_dir(&dir)?.is_empty());
    Ok(())
}

#[test]
fn w10c_corruption_fails_pin_and_truncation_is_not_logical_eof() -> Result<()> {
    let fs = Arc::new(FaultInjectingFs::new());
    let (_profile, db) = create(&fs)?;
    let id = install(&db)?;
    let snapshot = db.snapshot()?;
    let pin = snapshot.pin_blob(id)?;
    let dir = format!("{}/b", origin(&fs)?);
    let file = fs.open_page_file(&format!("{dir}/{}", fs.list_dir(&dir)?[0]), false)?;
    file.write_all_at(b"x", pin.len() - 1)?;
    assert!(matches!(snapshot.pin_blob(id), Err(StoreError::Corrupt("blob digest"))));
    file.set_len(pin.len() - 1)?;
    assert!(matches!(snapshot.pin_blob(id), Err(StoreError::Corrupt("blob length"))));
    assert!(matches!(pin.read_at(pin.len() - 2, &mut [0; 2]),
        Err(StoreError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof));
    Ok(())
}

#[cfg(all(unix, not(makepad_os)))]
#[test]
fn w10c_native_streams_32_mib_in_64_kib_chunks() -> Result<()> {
    use makepad_web_paged_store::StdFs;
    const SIZE: u64 = 32 << 20;
    let mut nonce = [0; 16];
    makepad_network::os_random(&mut nonce)?;
    let dir = std::env::temp_dir().join(format!("paged-blob-{}", base32(&nonce)));
    std::fs::create_dir(&dir)?;
    let result = (|| -> Result<()> {
        let profile = Profile::open(Arc::new(StdFs::new(&dir)?))?;
        let db = profile.create(b"site", b"store", Config::default(), |_| Ok(()))?;
        let mut buf = vec![0x5d; 64 << 10];
        let mut sha = Sha256::new();
        for _ in 0..SIZE / buf.len() as u64 { sha.update(&buf); }
        let id = sha.finish();
        let mut tx = db.write()?;
        tx.stage_blob_from(id, SIZE, std::io::repeat(0x5d))?;
        tx.commit(Strict)?;
        let pin = db.snapshot()?.pin_blob(id)?;
        let mut offset = 0;
        while offset < SIZE {
            buf.fill(0);
            assert_eq!(pin.read_at(offset, &mut buf)?, buf.len());
            assert!(buf.iter().all(|&b| b == 0x5d));
            offset += buf.len() as u64;
        }
        assert_eq!(pin.read_at(offset, &mut buf)?, 0);
        Ok(())
    })();
    std::fs::remove_dir_all(dir)?;
    result
}

#[test]
fn makepad_store_absolute_root_limit_counts_utf8_bytes() -> Result<()> {
    let caps = FsCaps::makepad_store();
    for root in [format!("/{}", "a".repeat(110)), format!("/{}", "é".repeat(55))] {
        let fs = Arc::new(FaultInjectingFs::with_root(caps, Path::new(&root)));
        assert_eq!(fs.abs_root_len(), 111);
        let _owner = Profile::open(fs.clone())?;
        let longest = "f".repeat(MAX_REL_PATH_BYTES);
        assert_eq!(format!("{root}/{longest}").len(), 192);
        fs.open_page_file(&longest, true)?.write_all_at(b"x", 0)?;
        assert_eq!(fs.open_read_only(&longest)?.len()?, 1);

        let over = format!("{root}a");
        let fs = Arc::new(FaultInjectingFs::with_root(caps, Path::new(&over)));
        assert_eq!(fs.abs_root_len(), 112);
        assert!(matches!(Profile::open(fs.clone()),
            Err(StoreError::Io(e)) if e.kind() == std::io::ErrorKind::InvalidInput));
        assert!(fs.events().is_empty(), "rejected root must not touch storage");
    }
    Ok(())
}

#[test]
fn makepad_store_longest_names_across_journaled_delete() -> Result<()> {
    let root = format!("/{}", "é".repeat(55));
    let fs = Arc::new(FaultInjectingFs::with_root(FsCaps::makepad_store(), Path::new(&root)));
    let owner = Profile::open(fs.clone())?;
    let config = Config { tx_dirty_budget: 0, ..Config::default() };
    let db = owner.create(b"site", b"store", config, |_| Ok(()))?;
    let origin = origin(&fs)?;
    let dir = format!("{origin}/d/{}", fs.list_dir(&format!("{origin}/d"))?[0]);
    let tag = base32(&db.uuid()[..10]);
    let marker = format!("{origin}/x/{tag}");
    let mut tx = db.write()?;
    let id = tx.stage_blob(PAYLOAD)?;
    assert!(tx.spill_bytes() > 0);
    tx.commit(Relaxed)?;
    let blob = format!("{origin}/b/{tag}_{}", base32(&id[..16]));
    assert_eq!(fs.open_read_only(&blob)?.len()?, PAYLOAD.len() as u64);
    let events = fs.events();
    for prefix in [format!("{dir}/s."), format!("{dir}/w."), format!("{origin}/b/t.{tag}.")] {
        assert!(events.iter().any(|e| e.op == Op::Write && e.path.starts_with(&prefix)));
    }
    db.checkpoint()?;
    fs.inject(Op::RenameDir, &marker, 0, Fault::Eio);
    assert!(matches!(db.delete_database(), Err(StoreError::Io(_))));
    reopen(Arc::new(fs.power_cut()))?.snapshot()?.pin_blob(id)?;

    // Leave full-width counter names for recovery to remove after the rename.
    let tmp = format!("{origin}/b/t.{tag}.{:x}.{:x}", u64::MAX, u32::MAX);
    let wal = format!("w.{:x}", u64::MAX);
    let spill = format!("s.{:x}", u64::MAX);
    for path in [tmp.clone(), format!("{dir}/{wal}"), format!("{dir}/{spill}")] {
        fs.open_page_file(&path, true)?.write_all_at(b"x", 0)?;
    }
    db.delete_database()?;
    let cold = Arc::new(fs.power_cut());
    assert!(cold.list_dir(&format!("{origin}/d"))?.is_empty());
    let _owner = Profile::open(cold.clone())?;
    let removed = cold.events();
    for path in [tmp, blob, format!("{marker}/{wal}"), format!("{marker}/{spill}")] {
        assert!(removed.iter().any(|e| e.op == Op::RemoveFile && e.path == path));
    }
    assert!(cold.list_dir(&format!("{origin}/x"))?.is_empty());
    assert!(cold.list_dir(&format!("{origin}/b"))?.is_empty());
    Ok(())
}

#[test]
fn series8_directory_failure_retries_both_barriers_before_any_wal_reference() -> Result<()> {
    for mode in [Relaxed, Strict] {
        let fs = Arc::new(FaultInjectingFs::new());
        let (_profile, db) = create(&fs)?;
        let dir = format!("{}/b", origin(&fs)?);
        let tag = base32(&db.uuid()[..10]);
        let mut tx = db.write()?;
        let tmp = format!("{dir}/t.{tag}.{:x}.0", tx.tx_id());
        fs.clear_events();
        fs.inject(Op::SyncDir, &dir, 0, Fault::Eio);
        assert!(tx.stage_blob(PAYLOAD).is_err());
        assert_eq!(tx.byte_delta().blobs, 0);
        let trace = fs.events();
        let event = |op, path: &str| trace.iter().position(|e| e.op == op && e.path == path).unwrap();
        assert!(event(Op::Write, &tmp) < event(Op::Sync, &tmp));
        assert!(event(Op::Sync, &tmp) < event(Op::RenameFile, &tmp));
        assert!(event(Op::RenameFile, &tmp) < event(Op::SyncDir, &dir));
        assert_eq!(fs.list_dir(&dir)?.len(), 1);
        assert!(fs.power_cut().list_dir(&dir)?.is_empty());

        fs.clear_events();
        let id = tx.stage_blob(PAYLOAD)?;
        let final_name = format!("{tag}_{}", base32(&id[..16]));
        let final_path = format!("{dir}/{final_name}");
        assert_eq!(fs.power_cut().list_dir(&dir)?, [final_name]);
        let next = tx.tx_id();
        tx.commit(mode)?;
        let retry = fs.events();
        let position = |op, path: &str| retry.iter()
            .position(|e| e.op == op && e.path.contains(path)).unwrap();
        assert!(retry.iter().all(|e| e.op != Op::RenameFile));
        assert!(position(Op::Read, &final_path) < position(Op::Sync, &final_path));
        assert!(position(Op::Sync, &final_path) < position(Op::SyncDir, &dir));
        assert!(position(Op::SyncDir, &dir) < position(Op::Write, "/w."));
        let cold = reopen(Arc::new(fs.power_cut()))?;
        let view = cold.snapshot()?;
        let lower = if mode == Strict { next } else { next - 1 };
        assert!((lower..=next).contains(&view.tx_id()));
        assert_eq!(view.blob_info(id)?.is_some(), view.tx_id() == next);
        cold.verify()?;
    }
    Ok(())
}

#[test]
fn series8_existing_adoption_requires_full_digest_and_exact_length() -> Result<()> {
    let fs = Arc::new(FaultInjectingFs::new());
    let (_profile, db) = create(&fs)?;
    let mut sha = Sha256::new();
    sha.update(PAYLOAD);
    let id = sha.finish();
    let dir = format!("{}/b", origin(&fs)?);
    let name = format!("{dir}/{}_{}", base32(&db.uuid()[..10]), base32(&id[..16]));
    let file = fs.open_page_file(&name, true)?;
    let mut tx = db.write()?;
    file.write_all_at(&PAYLOAD[..11], 0)?;
    assert!(matches!(tx.stage_blob(PAYLOAD), Err(StoreError::Corrupt(_))));
    file.set_len(PAYLOAD.len() as u64)?;
    assert!(matches!(tx.stage_blob(PAYLOAD), Err(StoreError::Corrupt(_))));
    assert_eq!(tx.blob_info(id)?, None);
    file.write_all_at(PAYLOAD, 0)?;
    tx.stage_blob_from(id, PAYLOAD.len() as u64, std::io::empty())?;
    tx.inc_blob_ref(id)?;
    tx.stage_blob(PAYLOAD)?;
    tx.dec_blob_ref(id)?;
    assert_eq!(tx.blob_info(id)?, Some(BlobInfo { refcount: 2, byte_len: PAYLOAD.len() as u64 }));
    assert_eq!(tx.commit(Strict)?.blobs, PAYLOAD.len() as i128);
    db.verify()?;
    // The disk name holds a prefix. A failed adoption of another digest
    // cannot grant permission to unlink the file with the same prefix.
    let mut alias = id;
    alias[31] ^= 0x80;
    let mut tx = db.write()?;
    assert!(matches!(tx.stage_blob_from(alias, PAYLOAD.len() as u64, PAYLOAD),
        Err(StoreError::Corrupt(_))));
    tx.abort();
    assert_eq!(db.collect_blobs()?, 0);
    db.verify()?;
    file.write_all_at(b"x", 12)?;
    assert!(db.verify().is_err());
    assert!(db.snapshot()?.pin_blob(id).is_err());
    Ok(())
}

#[test]
fn series8_verified_hit_reserves_before_gc_and_rollback_releases_it() -> Result<()> {
    let fs = Arc::new(FaultInjectingFs::new());
    let (_profile, db) = create(&fs)?;
    let id = install(&db)?;
    let mut tx = db.write()?;
    tx.dec_blob_ref(id)?;
    tx.commit(Strict)?;
    assert_eq!(db.collect_blobs()?, 0);
    db.checkpoint()?;
    fs.clear_events();
    let mut tx = db.write()?;
    let aborted: Result<()> = tx.statement(|tx| {
        assert_eq!(tx.stage_blob(PAYLOAD)?, id);
        assert_eq!(db.collect_blobs()?, 0);
        Err(StoreError::Invalid("cancel statement"))
    });
    assert!(matches!(aborted, Err(StoreError::Invalid("cancel statement"))));
    assert!(fs.events().iter().all(|e| !e.path.contains("/b/")));
    assert_eq!(tx.blob_info(id)?, None);
    assert_eq!(db.collect_blobs()?, 1);
    fs.clear_events();
    assert_eq!(tx.stage_blob(PAYLOAD)?, id);
    assert!(fs.events().iter().any(|e| e.op == Op::RenameFile));
    tx.commit(Strict)?;
    db.verify()?;
    Ok(())
}

#[test]
fn series9_reader_pin_and_resurrection_protect_one_immutable_file() -> Result<()> {
    let fs = Arc::new(FaultInjectingFs::new());
    let (_profile, db) = create(&fs)?;
    let id = install(&db)?;
    let old = db.snapshot()?;
    let mut tx = db.write()?;
    tx.dec_blob_ref(id)?;
    assert_eq!(tx.commit(Strict)?.blobs, -(PAYLOAD.len() as i128));
    db.checkpoint()?;
    assert_eq!(db.collect_blobs()?, 0);
    let pin = old.pin_blob(id)?;
    drop(old);
    assert_eq!(db.collect_blobs()?, 0);
    fs.clear_events();
    drop(pin);
    assert!(fs.events().is_empty());
    assert!(db.blob_gc_pending());
    assert_eq!(install(&db)?, id);
    assert_eq!(db.collect_blobs()?, 0);
    assert!(!db.blob_gc_pending());
    assert!(fs.events().iter().all(|e| e.op != Op::RenameFile));
    db.verify()?;
    Ok(())
}

#[test]
fn series9_process_restart_stabilizes_relaxed_delete_before_orphan_unlink() -> Result<()> {
    let fs = Arc::new(FaultInjectingFs::new());
    let (owner, db) = create(&fs)?;
    let id = install(&db)?;
    let mut tx = db.write()?;
    tx.dec_blob_ref(id)?;
    let deleted = tx.tx_id();
    tx.commit(Relaxed)?;
    drop(db);
    drop(owner);
    fs.clear_events();

    let restarted = reopen(fs.clone())?;
    let f = restarted.frontiers()?;
    assert_eq!(f.durable_tx_id, deleted);
    let trace = fs.events();
    let unlink = trace.iter().position(|e| e.op == Op::RemoveFile && e.path.contains("/b/")).unwrap();
    assert!(trace[..unlink].iter().any(|e| e.op == Op::Sync && e.path.contains("/w.")));
    assert!(trace[..unlink].iter().any(|e| e.op == Op::SyncDir && e.path.contains("/d/")));
    let cold = reopen(Arc::new(fs.power_cut()))?;
    assert_eq!(cold.snapshot()?.tx_id(), deleted);
    assert_eq!(cold.snapshot()?.blob_info(id)?, None);
    cold.verify()?;
    Ok(())
}

#[test]
fn series9_delete_recreate_abort_pin_and_crash_during_marker_reaping() -> Result<()> {
    let fs = Arc::new(FaultInjectingFs::new());
    let (profile, db) = create(&fs)?;
    let origin = origin(&fs)?;
    let x = format!("{origin}/x");
    let b = format!("{origin}/b");
    let tag = base32(&db.uuid()[..10]);
    let marker = format!("{x}/{tag}");
    let id = install(&db)?;
    let mut tx = db.write()?;
    let aborted = tx.stage_blob(&[0x11; 19000])?;
    let pin = tx.pin_blob(aborted)?;
    tx.abort();
    assert_eq!(db.snapshot()?.blob_info(aborted)?, None);
    let reader = db.snapshot()?;
    db.delete_database()?;
    let fresh = profile.create(b"site", b"store", Config::default(), |_| Ok(()))?;
    assert_ne!(fresh.uuid(), pin.db_uuid());
    assert_eq!(install(&fresh)?, id);
    profile.reap()?;
    assert!(fs.list_dir(&marker)?.iter().any(|f| f == "m"));
    drop(reader);
    drop(db);
    profile.reap()?;
    assert!(fs.list_dir(&marker)?.is_empty());
    assert_eq!(fs.list_dir(&b)?.len(), 2);
    let mut bytes = [0; 31];
    pin.read_exact_at(&mut bytes, 18000)?;
    assert_eq!(bytes, [0x11; 31]);
    assert!(pin.read_exact_at(&mut bytes, u64::MAX).is_err());

    for op in [Op::RemoveFile, Op::RemoveDir] {
        let crash = Arc::new(fs.power_cut());
        crash.inject(op, if op == Op::RemoveFile { &b } else { &marker }, 0, Fault::Eio);
        assert!(reopen(crash.clone()).is_err());
        crash.crash();
        let recovered = reopen(crash.clone())?;
        recovered.verify()?;
        assert_eq!(recovered.uuid(), fresh.uuid());
        assert!(recovered.snapshot()?.blob_info(id)?.is_some());
        assert!(crash.list_dir(&x)?.is_empty());
        assert_eq!(crash.list_dir(&b)?.len(), 1);
    }
    drop(pin);
    profile.reap()?;
    assert!(fs.power_cut().list_dir(&x)?.is_empty());
    assert_eq!(fs.power_cut().list_dir(&b)?.len(), 1);
    fresh.verify()?;
    Ok(())
}

#[test]
fn series8_reopening_a_sibling_preserves_an_inflight_installation() -> Result<()> {
    let fs = Arc::new(FaultInjectingFs::new());
    let (owner, db) = create(&fs)?;
    let sibling = owner.create(b"site", b"sibling", Config::default(), |_| Ok(()))?;
    let tag = base32(&sibling.uuid()[..10]);
    drop(sibling);
    let stale = format!("{}/b/t.{tag}.2.0", origin(&fs)?);
    fs.open_page_file(&stale, true)?;
    fs.on_nth(Op::Sync, "/b/t.", 0, move || {
        owner.open_db(b"site", b"sibling", Config::default(), None).unwrap();
    });
    let id = install(&db)?;
    assert!(matches!(fs.open_read_only(&stale), Err(e) if e.kind() == std::io::ErrorKind::NotFound));
    db.snapshot()?.pin_blob(id)?;
    db.verify()?;
    Ok(())
}

#[test]
fn series9_publish_during_gc_invalidates_the_tombstone_snapshot() -> Result<()> {
    let fs = Arc::new(FaultInjectingFs::new());
    let owner = Profile::open(fs.clone())?;
    let config = Config { cache_bytes: 0, ..Config::default() };
    let db = owner.create(b"site", b"store", config, |_| Ok(()))?;
    let id = install(&db)?;
    let mut tx = db.write()?;
    tx.dec_blob_ref(id)?;
    tx.commit(Strict)?;
    db.checkpoint()?;
    // The GC reader is pinned to the tombstone while a new frame publishes.
    let writer = db.clone();
    fs.on_nth(Op::Read, "/m", 0, move || {
        assert_eq!(install(&writer).unwrap(), id);
    });
    assert_eq!(db.collect_blobs()?, 0);
    assert!(db.snapshot()?.blob_info(id)?.is_some());
    assert_eq!(db.collect_blobs()?, 0);
    let cold = reopen(Arc::new(fs.power_cut()))?;
    cold.snapshot()?.pin_blob(id)?;
    cold.verify()?;
    Ok(())
}

#[test]
fn series10_orphan_cleanup_after_repeated_recovery_crashes() -> Result<()> {
    let fs = Arc::new(FaultInjectingFs::new());
    let (owner, db) = create(&fs)?;
    let dir = format!("{}/b", origin(&fs)?);
    let before = db.snapshot()?.tx_id();
    let mut tx = db.write()?;
    let id = tx.stage_blob(PAYLOAD)?;
    tx.abort();
    drop(db);
    drop(owner);
    for fault in [Fault::NoSpace, Fault::Eio] {
        fs.crash();
        assert_eq!(fs.list_dir(&dir)?.len(), 1);
        fs.inject(Op::RemoveFile, &dir, 0, fault);
        assert!(matches!(reopen(fs.clone()), Err(StoreError::Io(_))));
    }
    fs.crash();
    let recovered = reopen(fs.clone())?;
    assert_eq!(recovered.snapshot()?.tx_id(), before);
    assert_eq!(recovered.snapshot()?.blob_info(id)?, None);
    assert!(fs.power_cut().list_dir(&dir)?.is_empty());
    recovered.verify()?;
    Ok(())
}
