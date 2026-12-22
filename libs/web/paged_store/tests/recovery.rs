#![forbid(unsafe_code)]

//! WAL fault series 1, 4 and 10. Transaction n adds exactly key n.
//! Failed candidates use a distinct marker to detect resurrection after ID reuse.

use makepad_core_util::sha256::Sha256;
use makepad_web_paged_store::{
    Config, Durability, Fault, FaultInjectingFs, FsCaps, Op, PagedDb, Profile,
    Result, StorageFs, StoreError, PAGE_SIZE,
};
use std::sync::Arc;

const ORIGIN: &[u8] = b"origin";
const NAME: &[u8] = b"database";
const BLOCK: u64 = PAGE_SIZE as u64;
const FRAME_HEADER: u64 = 112;
const PAGE_RECORD: u64 = 8 + BLOCK;
const DIGEST: u64 = 32;

fn fresh() -> Result<(Arc<FaultInjectingFs>, PagedDb)> {
    fresh_with(FsCaps::default())
}

fn fresh_with(caps: FsCaps) -> Result<(Arc<FaultInjectingFs>, PagedDb)> {
    let fs = Arc::new(FaultInjectingFs::with_caps(caps, 1));
    let profile = Profile::open(fs.clone())?;
    let db = profile.create(ORIGIN, NAME, Config::default(), |_| Ok(()))?;
    Ok((fs, db))
}

fn reopen(fs: &FaultInjectingFs) -> Result<PagedDb> {
    Profile::open(Arc::new(fs.clone()))?.open_db(ORIGIN, NAME, Config::default(), None)
}

fn advance(db: &PagedDb, durability: Durability) -> Result<()> {
    let mut tx = db.write()?;
    let id = tx.tx_id().to_be_bytes();
    tx.put(&id, &id)?;
    tx.commit(durability)?;
    Ok(())
}

#[test]
fn acknowledged_revocation_survives_crashes_and_later_relaxed_writes() -> Result<()> {
    // The MakepadOS store commits every name change before it returns.
    for caps in [FsCaps::default(), FsCaps::makepad_store()] {
        revocation_survives_crashes(caps)?;
    }
    Ok(())
}

fn revocation_survives_crashes(caps: FsCaps) -> Result<()> {
    let (fs, db) = fresh_with(caps)?;
    let mut tx = db.write()?;
    tx.put(b"session", b"active")?;
    tx.put(b"permission", b"granted")?;
    tx.commit_with(Durability::Strict)?;
    let revoke = || {
        let mut tx = db.write()?;
        assert!(tx.delete(b"session")?);
        assert!(tx.delete(b"permission")?);
        tx.commit_with(Durability::Strict)
    };
    fs.inject(Op::Sync, "/w.", 0, Fault::AfterSync);
    assert!(matches!(revoke(), Err(StoreError::Io(_))));
    let before = reopen(&fs.power_cut())?.snapshot()?;
    assert_eq!(before.get(b"session")?, Some(b"active".to_vec()));
    assert_eq!(before.get(b"permission")?, Some(b"granted".to_vec()));
    let mut tx = db.write()?;
    tx.put(b"cache", b"ordinary")?;
    tx.commit_with(Durability::Relaxed)?;
    assert!(db.frontiers()?.durable_tx_id < db.frontiers()?.published_tx_id);
    revoke()?;
    let barrier = db.frontiers()?.published_tx_id;
    assert_eq!(db.frontiers()?.durable_tx_id, barrier);
    let check = || -> Result<()> {
        let disk = reopen(&fs.power_cut())?;
        disk.verify()?;
        let snap = disk.snapshot()?;
        assert!(snap.tx_id() >= barrier);
        assert_eq!(snap.get(b"session")?, None);
        assert_eq!(snap.get(b"permission")?, None);
        assert_eq!(snap.get(b"cache")?, Some(b"ordinary".to_vec()));
        Ok(())
    };
    check()?;
    advance(&db, Durability::Relaxed)?;
    check()?;
    fs.inject(Op::Sync, "/m", 0, Fault::Eio);
    assert!(matches!(db.checkpoint(), Err(StoreError::Io(_))));
    check()?;
    db.checkpoint()?;
    check()
}

#[test]
fn revocation_requires_verified_directory_ordering() -> Result<()> {
    let fs = Arc::new(FaultInjectingFs::with_caps(FsCaps::windows(), 111));
    let db = Profile::open(fs.clone())?.create(ORIGIN, NAME, Config::default(),
        |tx| tx.put(b"session", b"active"))?;
    let mut tx = db.write()?;
    assert!(tx.delete(b"session")?);
    fs.clear_events();
    assert!(matches!(tx.commit_with(Durability::Strict), Err(StoreError::StrictUnavailable)));
    assert!(fs.events().is_empty());
    assert_eq!(db.snapshot()?.get(b"session")?, Some(b"active".to_vec()));
    advance(&db, Durability::Relaxed)?;
    assert_eq!(db.frontiers()?.published_tx_id, 2);
    Ok(())
}

fn first_wal(fs: &FaultInjectingFs) -> String {
    fs.events().into_iter().find(|e| e.op == Op::Open && e.path.ends_with("/w.2")).unwrap().path
}

fn assert_history(db: &PagedDb, last_strict: u64, last_possible: u64) -> Result<()> {
    db.verify()?;
    let frontiers = db.frontiers()?;
    let snap = db.snapshot()?;
    let j = snap.tx_id();
    assert!((last_strict..=last_possible).contains(&j), "recovered transaction {j}");
    assert_eq!(frontiers.published_tx_id, j);
    assert!(frontiers.anchor_tx_id <= frontiers.durable_tx_id && frontiers.durable_tx_id <= j);
    for id in 2..=last_possible + 1 {
        let key = id.to_be_bytes();
        assert_eq!(snap.get(&key)?, (id <= j).then(|| key.to_vec()));
    }
    assert_eq!(snap.get(b"aborted")?, None);
    assert_eq!(snap.live_kv_bytes(), (j - 1) * 16);
    Ok(())
}

#[test]
fn series_1_partial_generation_headers() -> Result<()> {
    for cut in [0, 3, 32, 99, 127, 128, BLOCK - 1] {
        let (fs, db) = fresh()?;
        advance(&db, Durability::Relaxed)?;
        let path = first_wal(&fs);
        let file = fs.open_page_file(&path, false)?;
        file.set_len(cut)?;
        file.durable_sync()?;
        fs.sync_dir(path.rsplit_once('/').unwrap().0)?;
        let recovered = fs.power_cut();
        let db = reopen(&recovered)?;
        assert_history(&db, 1, 1)?;
        assert!(recovered.open_read_only(&path).is_err());
        advance(&db, Durability::Strict)?;
        assert_history(&reopen(&recovered.power_cut())?, 2, 2)?;
    }
    Ok(())
}

#[test]
fn series_1_unordered_sector_writeback() -> Result<()> {
    let (fs, db) = fresh()?;
    advance(&db, Durability::Strict)?;
    let path = first_wal(&fs);
    let wal = fs.open_read_only(&path)?;
    let start = wal.len()? as usize;
    advance(&db, Durability::Relaxed)?;
    assert_eq!(wal.len()? as usize, start + 2 * PAGE_SIZE);
    // Persist the length and a sector fragment before the frame header.
    fs.persist_len(&path)?;
    let trailer = start + (FRAME_HEADER + 8 + PAGE_RECORD) as usize;
    for range in [start + PAGE_SIZE..trailer, start..start + 47, start + 47..start + PAGE_SIZE,
        trailer..trailer + 9]
    {
        fs.persist_range(&path, range)?;
        let disk = fs.power_cut();
        assert_history(&reopen(&disk)?, 2, 2)?;
        assert_eq!(disk.open_read_only(&path)?.len()?, start as u64);
    }
    fs.persist_range(&path, trailer + 9..trailer + 32)?;
    assert_history(&reopen(&fs.power_cut())?, 2, 3)?;
    Ok(())
}

#[test]
fn series_1_truncated_frame_repair_then_append() -> Result<()> {
    let (fs, db) = fresh()?;
    advance(&db, Durability::Strict)?;
    let path = first_wal(&fs);
    let wal = fs.open_page_file(&path, false)?;
    let start = wal.len()?;
    let mut prefix = vec![0; start as usize];
    wal.read_exact_at(&mut prefix, 0)?;
    let mut tx = db.write()?;
    tx.put(b"aborted", b"tail")?;
    tx.commit(Durability::Relaxed)?;
    wal.durable_sync()?;
    let trailer = FRAME_HEADER + 8 + PAGE_RECORD;
    for bytes in [1, 63, FRAME_HEADER, 256, BLOCK, trailer + 13, trailer + DIGEST, 2 * BLOCK - 1] {
        let disk = fs.power_cut();
        let damaged = disk.open_page_file(&path, false)?;
        damaged.set_len(start + bytes)?;
        damaged.durable_sync()?;
        let db = reopen(&disk)?;
        assert_history(&db, 2, 2)?;
        assert_eq!(damaged.len()?, start);
        advance(&db, Durability::Strict)?;
        let mut retained = vec![0; prefix.len()];
        damaged.read_exact_at(&mut retained, 0)?;
        assert_eq!(retained, prefix);
        assert_history(&reopen(&disk.power_cut())?, 3, 3)?;
    }
    Ok(())
}

#[test]
fn series_1_durable_rollback_excludes_failed_writes() -> Result<()> {
    for (op, skip, fault) in [
        (Op::Write, 0, Fault::Short(13)),
        (Op::Write, 3, Fault::Short(2049)),
        (Op::Write, 4, Fault::Short(11)),
        (Op::Write, 5, Fault::NoSpace),
        (Op::Write, 1, Fault::Eio),
        (Op::Sync, 0, Fault::AfterSync),
    ] {
        let (fs, db) = fresh()?;
        advance(&db, Durability::Strict)?;
        let mut tx = db.write()?;
        tx.put(b"aborted", b"rollback")?;
        fs.inject(op, "/w.2", skip, fault);
        assert!(matches!(tx.commit(Durability::Strict), Err(StoreError::Io(_))));
        assert_history(&db, 2, 2)?;
        assert_history(&reopen(&fs.power_cut())?, 2, 2)?;
        advance(&db, Durability::Strict)?;
        assert_history(&reopen(&fs.power_cut())?, 3, 3)?;
    }
    Ok(())
}

#[test]
fn series_1_failed_invalidation_fences_writers_and_readers() -> Result<()> {
    for op in [Op::Sync, Op::Truncate] {
        let (fs, db) = fresh()?;
        advance(&db, Durability::Strict)?;
        let reader = db.snapshot()?;
        fs.inject(Op::Sync, "/w.2", 0, Fault::AfterSync);
        fs.inject(op, "/w.2", 0, Fault::Eio);
        assert!(matches!(advance(&db, Durability::Strict), Err(StoreError::Fenced)));
        assert!(matches!(reader.get(&2u64.to_be_bytes()), Err(StoreError::Fenced)));
        assert!(matches!(db.snapshot(), Err(StoreError::Fenced)));
        assert!(matches!(db.write(), Err(StoreError::Fenced)));
        let recovered = reopen(&fs.power_cut())?;
        assert_history(&recovered, 2, 3)?;
        assert_eq!(recovered.frontiers()?.published_tx_id, 3);
    }
    Ok(())
}

#[test]
fn series_4_interior_damage_never_discards_successors() -> Result<()> {
    let (fs, db) = fresh()?;
    advance(&db, Durability::Strict)?;
    advance(&db, Durability::Strict)?;
    let path = first_wal(&fs);
    for (offset, bytes) in [
        (BLOCK, b"wrong".as_slice()),
        (BLOCK + 64, &u32::MAX.to_le_bytes()),
        (BLOCK + 300, &[0x55]),
        (3 * BLOCK - 1, &[1]),
    ] {
        let disk = fs.power_cut();
        let file = disk.open_page_file(&path, false)?;
        let len = file.len()?;
        file.write_all_at(bytes, offset)?;
        file.durable_sync()?;
        assert!(matches!(reopen(&disk), Err(StoreError::Corrupt(_))));
        assert_eq!(file.len()?, len);
    }
    Ok(())
}

#[test]
fn series_4_stale_incarnation_with_valid_header_digest() -> Result<()> {
    let (fs, db) = fresh()?;
    advance(&db, Durability::Strict)?;
    let disk = fs.power_cut();
    let file = disk.open_page_file(&first_wal(&fs), false)?;
    let mut header = [0; 128];
    file.read_exact_at(&mut header, 0)?;
    header[8] ^= 1;
    let mut hash = Sha256::new();
    hash.update(b"MKPIDB-WH3\0");
    hash.update(&header[..96]);
    header[96..].copy_from_slice(&hash.finish());
    file.write_all_at(&header, 0)?;
    file.durable_sync()?;
    assert!(matches!(reopen(&disk), Err(StoreError::Corrupt(_))));
    Ok(())
}

#[test]
fn series_4_missing_or_damaged_generation_before_valid_successor() -> Result<()> {
    let (fs, db) = fresh()?;
    advance(&db, Durability::Relaxed)?;
    fs.inject(Op::Sync, "/m", 0, Fault::Eio);
    assert!(matches!(db.checkpoint(), Err(StoreError::Io(_))));
    advance(&db, Durability::Strict)?;
    let path = first_wal(&fs);
    let dir = path.rsplit_once('/').unwrap().0;
    assert!(fs.open_read_only(&format!("{dir}/w.3"))?.len()? > BLOCK);
    assert_history(&reopen(&fs.power_cut())?, 3, 3)?;
    for remove in [false, true] {
        let disk = fs.power_cut();
        if remove {
            disk.remove_file(&path)?;
            disk.sync_dir(dir)?;
        } else {
            let file = disk.open_page_file(&path, false)?;
            file.write_all_at(b"broken", BLOCK)?;
            file.durable_sync()?;
        }
        assert!(matches!(reopen(&disk), Err(StoreError::Corrupt(_))));
    }
    Ok(())
}

#[test]
fn series_4_read_errors_are_never_eof() -> Result<()> {
    let (fs, db) = fresh()?;
    advance(&db, Durability::Strict)?;
    let path = first_wal(&fs);
    for skip in [0, 1, 2, 3] {
        let disk = fs.power_cut();
        disk.inject(Op::Read, &path, skip, Fault::Eio);
        assert!(matches!(reopen(&disk), Err(StoreError::Io(_))));
        assert!(!disk.events().iter().any(|e| e.op == Op::Truncate || e.op == Op::RemoveFile));
        assert_history(&reopen(&disk.power_cut())?, 2, 2)?;
    }
    Ok(())
}

#[test]
fn series_10_repeated_crashes_during_tail_repair() -> Result<()> {
    let (fs, db) = fresh()?;
    advance(&db, Durability::Strict)?;
    let path = first_wal(&fs);
    let wal = fs.open_page_file(&path, false)?;
    let end = wal.len()?;
    wal.write_all_at(b"WALF0003", end)?;
    wal.durable_sync()?;
    let disk = fs.power_cut();
    for (op, fault) in [
        (Op::Truncate, Fault::NoSpace),
        (Op::Truncate, Fault::Eio),
        (Op::Sync, Fault::Eio),
        (Op::Sync, Fault::AfterSync),
    ] {
        disk.inject(op, &path, 0, fault);
        assert!(matches!(reopen(&disk), Err(StoreError::Io(_))));
        disk.crash();
        let expected = if fault == Fault::AfterSync { end } else { end + 8 };
        assert_eq!(disk.open_read_only(&path)?.len()?, expected);
    }
    let db = reopen(&disk)?;
    assert_history(&db, 2, 2)?;
    advance(&db, Durability::Strict)?;
    assert_history(&reopen(&disk.power_cut())?, 3, 3)?;
    Ok(())
}

#[test]
fn series_4_authenticated_duplicate_page_has_no_second_owner() -> Result<()> {
    let (fs, db) = fresh()?;
    let mut tx = db.write()?;
    tx.put(b"k", &[7; PAGE_SIZE])?;
    tx.commit(Durability::Strict)?;
    let disk = fs.power_cut();
    let file = disk.open_page_file(&first_wal(&fs), false)?;
    let mut frame = vec![0; (file.len()? - BLOCK) as usize];
    file.read_exact_at(&mut frame, BLOCK)?;
    let pages = u32::from_le_bytes(frame[64..68].try_into().unwrap()) as usize;
    assert!(pages >= 2);
    assert_eq!(frame[68..84], [0; 16]);
    let first = FRAME_HEADER as usize;
    let second = first + PAGE_RECORD as usize;
    frame.copy_within(first..second, second);
    let trailer = first + pages * PAGE_RECORD as usize;
    let mut hash = Sha256::new();
    hash.update(b"MKPIDB-WF3\0");
    hash.update(&db.uuid());
    hash.update(&2u64.to_le_bytes());
    hash.update(&frame[..trailer]);
    frame[trailer..trailer + 32].copy_from_slice(&hash.finish());
    file.write_all_at(&frame, BLOCK)?;
    file.durable_sync()?;
    assert!(matches!(reopen(&disk), Err(StoreError::Corrupt(_))));
    Ok(())
}

#[test]
fn series_1_new_segment_survives_candidate_sync_losing_dirty_header() -> Result<()> {
    let (fs, db) = fresh()?;
    let mut tx = db.write()?;
    tx.put(b"aborted", b"first in generation")?;
    fs.inject(Op::Sync, "/w.2", 0, Fault::LoseDirty);
    assert!(matches!(tx.commit(Durability::Strict), Err(StoreError::Io(_))));
    assert_history(&db, 1, 1)?;
    advance(&db, Durability::Strict)?;
    assert_history(&reopen(&fs.power_cut())?, 2, 2)?;
    Ok(())
}

#[test]
fn series_4_aligned_magic_in_torn_payload_is_not_a_successor() -> Result<()> {
    let (fs, db) = fresh()?;
    advance(&db, Durability::Strict)?;
    let path = first_wal(&fs);
    let wal = fs.open_read_only(&path)?;
    let start = wal.len()?;
    let mut payload = [0; PAGE_SIZE - 24];
    // The overflow page may precede or follow the leaf. Its data starts
    // after the frame header, one retired ID, a page ID and a 24-byte header.
    for index in 0..2 {
        let payload_start = FRAME_HEADER + 8 + index * PAGE_RECORD + 8 + 24;
        let aligned = ((index + 1) * BLOCK - payload_start) as usize;
        payload[aligned..aligned + 8].copy_from_slice(b"WALF0003");
    }
    let mut tx = db.write()?;
    tx.put(b"aborted", &payload)?;
    tx.commit(Durability::Relaxed)?;
    let trailer = start + FRAME_HEADER + 8 + 2 * PAGE_RECORD;
    fs.persist_len(&path)?;
    fs.persist_range(&path, start as usize..trailer as usize)?;
    let disk = fs.power_cut();
    let mut markers = [[0; 8]; 2];
    let file = disk.open_read_only(&path)?;
    file.read_exact_at(&mut markers[0], start + BLOCK)?;
    file.read_exact_at(&mut markers[1], start + 2 * BLOCK)?;
    assert!(markers.contains(b"WALF0003"));
    assert_history(&reopen(&disk)?, 2, 2)?;
    Ok(())
}
