#![forbid(unsafe_code)]

use makepad_web_paged_store::{
    prefix_successor, Config, Direction, Durability, FaultInjectingFs, Op, PagedDb, Profile,
    Result, StoreError, PAGE_SIZE,
};
use std::collections::BTreeMap;
use std::ops::Bound::{Excluded, Included, Unbounded};
use std::sync::Arc;

fn database(fs: &Arc<FaultInjectingFs>, config: Config) -> Result<PagedDb> {
    Profile::open(fs.clone())?.create(b"origin", b"tree", config, |_| Ok(()))
}

fn random(seed: &mut u64) -> usize {
    *seed = seed.wrapping_add(0x9e3779b97f4a7c15);
    let mut x = *seed;
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    (x ^ (x >> 31)) as usize
}

fn key(i: usize) -> Vec<u8> {
    let group = i / 20;
    let len = [1, 479, 480, 481, 520, 4100][group % 6];
    let mut key = vec![group as u8; len];
    key.push(i as u8);
    key
}

#[test]
fn series6_differential_mutation_savepoint_and_four_directions() -> Result<()> {
    use Direction::*;
    let fs = Arc::new(FaultInjectingFs::new());
    let config = Config { cache_bytes: 64 * PAGE_SIZE, tx_dirty_budget: 128 * PAGE_SIZE };
    let db = database(&fs, config)?;
    let mut model = BTreeMap::new();
    let mut seed = 193;
    for round in 0..6 {
        let mut tx = db.write()?;
        for _ in 0..128 {
            let k = key(random(&mut seed) % 240);
            let len = [0, 1, 32, 479, 480, 481, 5167][random(&mut seed) % 7];
            let v = vec![random(&mut seed) as u8; len];
            match random(&mut seed) % 6 {
                0 => {
                    let result: Result<()> = tx.statement(|tx| {
                        tx.put(&k, &v)?;
                        tx.delete(&key(12))?;
                        Err(StoreError::Invalid("rollback"))
                    });
                    assert!(matches!(result, Err(StoreError::Invalid("rollback"))));
                }
                1 => assert_eq!(tx.delete(&k)?, model.remove(&k).is_some()),
                _ => {
                    tx.put(&k, &v)?;
                    model.insert(k.clone(), v);
                }
            }
            assert_eq!(tx.get(&k)?.as_ref(), model.get(&k));
        }
        tx.commit(Durability::Strict)?;
        if round % 2 == 1 {
            db.checkpoint()?;
        }
        let recovered = Profile::open(Arc::new(fs.power_cut()))?
            .open_db(b"origin", b"tree", config, None)?;
        recovered.verify()?;
        let snap = recovered.snapshot()?;
        assert_eq!(snap.count(Unbounded, Unbounded)?, model.len() as u64);
        assert_eq!(snap.live_kv_bytes(), model.iter().map(|(k, v)| (k.len() + v.len()) as u64).sum());
        let lo = key(random(&mut seed) % 90);
        let hi = key(120 + random(&mut seed) % 120);
        let range = (Excluded(lo.clone()), Included(hi.clone()));
        let records = model.range(range).collect::<Vec<_>>();
        assert_eq!(snap.count(Excluded(&lo), Included(&hi))?, records.len() as u64);
        for direction in [Next, Prev, NextUnique, PrevUnique] {
            let mut cursor = snap.scan(Excluded(&lo), Included(&hi), direction)?
                .with_group_prefix(|_| 1);
            let mut expected = records.clone();
            if matches!(direction, NextUnique | PrevUnique) {
                expected.dedup_by_key(|(k, _)| k[0]);
            }
            if matches!(direction, Prev | PrevUnique) {
                expected.reverse();
            }
            for (k, v) in expected {
                let (actual_key, actual_value) = cursor.next_row(&snap)?.unwrap();
                assert_eq!((&actual_key, &actual_value), (k, v));
            }
            assert_eq!(cursor.next_row(&snap)?, None);
        }
    }
    Ok(())
}

#[test]
fn series6_delete_redistributes_splits_parent_then_collapses_root() -> Result<()> {
    let fs = Arc::new(FaultInjectingFs::new());
    let config = Config { cache_bytes: 0, tx_dirty_budget: 32 * PAGE_SIZE };
    let db = database(&fs, config)?;
    let row = |i: u8| {
        let mut key = [0; 480];
        key[0] = u8::from(i >= 18);
        key[479] = i;
        key
    };
    let height = || -> Result<usize> {
        fs.clear_events();
        assert_eq!(db.snapshot()?.get(&row(0))?, Some(vec![1; 480]));
        Ok(fs.events().iter().filter(|e| e.op == Op::Read).count())
    };
    let mut tx = db.write()?;
    for i in 0..22 {
        tx.put(&row(i), &[1; 480])?;
    }
    tx.commit(Durability::Strict)?;
    // Ten leaves, eight 480-byte separators and one 1-byte separator.
    assert_eq!(height()?, 2);
    let before = db.snapshot()?;
    let mut tx = db.write()?;
    assert!(tx.delete(&row(17))?);
    tx.commit(Durability::Strict)?;
    // Redistribution replaces the short fence with a ninth long one.
    assert_eq!(height()?, 3);
    db.verify()?;
    let recovered = Profile::open(Arc::new(fs.power_cut()))?
        .open_db(b"origin", b"tree", config, None)?;
    recovered.verify()?;
    assert_eq!(recovered.snapshot()?.count(Unbounded, Unbounded)?, 21);
    let mut tx = db.write()?;
    for i in 1..22 {
        assert_eq!(tx.delete(&row(i))?, i != 17);
    }
    tx.commit(Durability::Strict)?;
    assert_eq!(height()?, 1);
    let mut tx = db.write()?;
    assert!(tx.delete(&row(0))?);
    tx.commit(Durability::Strict)?;
    db.checkpoint()?;
    assert_eq!(before.count(Unbounded, Unbounded)?, 22);
    assert_eq!(db.snapshot()?.count(Unbounded, Unbounded)?, 0);
    db.verify()?;
    Ok(())
}

#[test]
fn series6_key_above_sixteen_mib() -> Result<()> {
    let fs = Arc::new(FaultInjectingFs::new());
    let mut key = vec![0; (16 << 20) + 1];
    let db = Profile::open(fs)?.create(b"origin", b"tree", Config::default(), |tx| {
        tx.put(&key, b"large")
    })?;
    let snap = db.snapshot()?;
    assert_eq!(snap.get(&key)?, Some(b"large".to_vec()));
    *key.last_mut().unwrap() = 1;
    assert!(!snap.contains_key(&key)?);
    db.verify()?;
    Ok(())
}

#[test]
fn scan_boundaries_groups_and_mutation() -> Result<()> {
    use Direction::*;
    let fs = Arc::new(FaultInjectingFs::new());
    let db = database(&fs, Config::default())?;
    let mut tx = db.write()?;
    for k in [b"aa", b"ab", b"bb", b"bc", b"dd"] {
        tx.put(k, k)?;
    }
    assert_eq!(tx.seek_ge(b"ab")?.unwrap().0, b"ab");
    assert_eq!(tx.seek_gt(b"ab")?.unwrap().0, b"bb");
    assert_eq!(tx.seek_le(b"bb")?.unwrap().0, b"bb");
    assert_eq!(tx.seek_lt(b"bb")?.unwrap().0, b"ab");
    assert_eq!(tx.seek_lt(b"aa")?, None);
    assert_eq!(tx.seek_gt(b"dd")?, None);
    let mut next = tx.scan(Excluded(b"aa"), Included(b"bc"), NextUnique)?
        .with_group_prefix(|_| 1);
    assert_eq!(next.continue_to(&tx, b"a")?.unwrap().0, b"ab");
    tx.delete(b"ab")?;
    tx.put(b"ac", b"")?;
    assert_eq!(next.next_row(&tx)?.unwrap().0, b"bb");
    assert_eq!(next.next_row(&tx)?, None);
    let mut prev = tx.scan(Excluded(b"aa"), Unbounded, PrevUnique)?.with_group_prefix(|_| 1);
    assert_eq!(prev.continue_to(&tx, b"b")?.unwrap().0, b"bb");
    tx.delete(b"bb")?;
    assert_eq!(prev.next_row(&tx)?.unwrap().0, b"ac");
    assert_eq!(prev.next_row(&tx)?, None);
    for k in [&[0xfe][..], &[0xff][..]] {
        assert!(tx.put(k, b"private").is_err());
        assert!(tx.delete(k).is_err());
        assert!(tx.get(k).is_err());
        assert!(tx.scan(Included(k), Unbounded, Next).is_err());
    }
    assert_eq!(prefix_successor(&[4, 255, 255]), Some(vec![5]));
    assert_eq!(prefix_successor(&[255, 255]), None);
    Ok(())
}

#[test]
fn ten_thousand_keys_with_bounded_cache_spill_and_sidecars() -> Result<()> {
    let fs = Arc::new(FaultInjectingFs::new());
    let config = Config { cache_bytes: 16 * PAGE_SIZE, tx_dirty_budget: 32 * PAGE_SIZE };
    let db = database(&fs, config)?;
    let mut tx = db.write()?;
    for n in 0u32..10_000 {
        tx.put(&n.to_be_bytes(), &[n as u8; 32])?;
        assert!(tx.dirty_ram_bytes() <= config.tx_dirty_budget);
    }
    assert!(tx.spill_bytes() > 0);
    for n in 0..4 {
        tx.stage_blob(&vec![n; 256 << 10])?;
    }
    tx.commit(Durability::Strict)?;
    db.verify()?;
    let snap = db.snapshot()?;
    assert_eq!(snap.live_blob_bytes(), 1 << 20);
    assert_eq!(snap.count(Unbounded, Unbounded)?, 10_000);
    let mut cursor = snap.scan(Unbounded, Unbounded, Direction::Next)?;
    for n in 0u32..10_000 {
        let (key, value) = cursor.next_row(&snap)?.unwrap();
        assert_eq!(key, n.to_be_bytes());
        assert_eq!(value, [n as u8; 32]);
        assert_eq!(cursor.last_key(), Some(key.as_slice()));
        if n % 100 == 0 {
            assert!(db.cache_bytes() <= config.cache_bytes);
        }
    }
    assert_eq!(cursor.next_row(&snap)?, None);
    assert!(db.cache_bytes() > 0 && db.cache_bytes() <= config.cache_bytes);
    Ok(())
}

#[test]
fn count_and_contains_skip_overflow_values() -> Result<()> {
    let fs = Arc::new(FaultInjectingFs::new());
    let config = Config { cache_bytes: 0, tx_dirty_budget: 16 * PAGE_SIZE };
    let db = database(&fs, config)?;
    let mut tx = db.write()?;
    tx.put(b"k", &[7; 16384])?;
    tx.commit(Durability::Strict)?;
    let snapshot = db.snapshot()?;
    fs.clear_events();
    assert_eq!(snapshot.count(Unbounded, Unbounded)?, 1);
    assert!(snapshot.contains_key(b"k")?);
    assert_eq!(fs.events().iter().filter(|e| e.op == Op::Read).count(), 2);
    Ok(())
}

#[test]
fn series5_two_freelist_trunks_share_509_entries() -> Result<()> {
    let fs = Arc::new(FaultInjectingFs::new());
    let config = Config::default();
    let db = Profile::open(fs.clone())?.create(b"origin", b"tree", config, |tx| {
        // Retiring one leaf plus 510 overflow pages leaves 511 free IDs.
        // Two trunks account for themselves and must both have entries.
        tx.put(b"k", &vec![7; 4072 * 510])?;
        assert!(tx.delete(b"k")?);
        Ok(())
    })?;
    assert_eq!(db.frontiers()?.next_page_id, 2 + 511);
    db.verify()?;
    db.checkpoint()?;
    let reopened = Profile::open(Arc::new(fs.power_cut()))?
        .open_db(b"origin", b"tree", config, None)?;
    assert_eq!(reopened.frontiers()?.next_page_id, 2 + 511);
    assert_eq!(reopened.snapshot()?.count(Unbounded, Unbounded)?, 0);
    reopened.verify()?;
    Ok(())
}
