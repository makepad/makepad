#![forbid(unsafe_code)]

use makepad_web_paged_store::{
    Config, Durability, FaultInjectingFs, PagedDb, Profile, ProfileConfig, ProfilePageBudget,
    Result, StoreError, PAGE_SIZE,
};
use std::sync::Arc;

#[test]
fn fifty_open_databases_share_one_budget_across_delete_and_recreate() -> Result<()> {
    const CACHE: usize = 256 << 10;
    const DIRTY: usize = 64 << 10;
    const COUNT: u8 = 50;
    let budget = Arc::new(ProfilePageBudget::new(CACHE, DIRTY));
    let profile = Profile::open_with_config(Arc::new(FaultInjectingFs::new()),
        ProfileConfig { page_budget: budget.clone() })?;
    let create = |i: u8| profile.create(&[i / 10], &[i % 10], Config::default(), |_| Ok(()));
    let mut dbs = (0..COUNT).map(create).collect::<Result<Vec<_>>>()?;

    // Keep every writer open. Identical keys and page IDs must resolve to
    // different bytes in every database, including those forced to spill.
    let value = |i: u8| vec![i; PAGE_SIZE / 2];
    let mut writers = Vec::new();
    for (i, db) in dbs.iter().enumerate() {
        let mut tx = db.write()?;
        tx.put(b"k", &value(i as u8))?;
        writers.push(tx);
    }
    assert_eq!(writers.iter().map(|tx| tx.dirty_ram_bytes()).sum::<usize>(), DIRTY);
    assert_eq!(budget.dirty_bytes(), DIRTY);
    assert!(writers.last().unwrap().spill_bytes() > 0);
    for tx in writers { tx.commit(Durability::Relaxed)?; }
    assert_eq!(budget.dirty_bytes(), 0);

    let check = |db: &PagedDb, i: u8| -> Result<()> {
        assert_eq!(db.frontiers()?.next_page_id, 4); // One overflow page and one leaf.
        assert_eq!(db.snapshot()?.get(b"k")?, Some(value(i)));
        assert!(db.cache_bytes() > 0);
        Ok(())
    };
    for (i, db) in dbs.iter().enumerate() { check(db, i as u8)?; }
    assert_eq!(budget.cache_bytes(), CACHE);
    assert!(budget.evictions() > 0);

    let snapshot = dbs[0].snapshot()?;
    assert_eq!(snapshot.get(b"k")?, Some(value(0)));
    let charged = dbs[0].cache_bytes();
    assert!(charged > 0);
    dbs[0].delete_database()?;
    assert_eq!(budget.cache_bytes(), CACHE - charged);
    let old = std::mem::replace(&mut dbs[0], create(0)?);
    assert_ne!(old.uuid(), dbs[0].uuid());
    assert!(matches!(old.snapshot(), Err(StoreError::Deleted)));
    let mut tx = dbs[0].write()?;
    tx.put(b"k", &value(COUNT))?;
    tx.commit(Durability::Strict)?;
    for (i, db) in dbs.iter().enumerate().rev() {
        check(db, if i == 0 { COUNT } else { i as u8 })?;
    }
    assert_eq!(snapshot.get(b"k")?, Some(value(0)));
    assert_eq!(old.cache_bytes(), 0);
    assert_eq!(dbs.iter().map(PagedDb::cache_bytes).sum::<usize>(), budget.cache_bytes());
    assert!(budget.peak_cache_bytes() <= CACHE);
    assert!(budget.peak_dirty_bytes() <= DIRTY);
    drop((snapshot, old, dbs));
    assert_eq!(budget.cache_bytes(), 0);
    assert_eq!(budget.dirty_bytes(), 0);
    Ok(())
}

#[test]
fn separate_profile_roots_share_admission_but_never_page_identity() -> Result<()> {
    let owner = Profile::open_with_config(Arc::new(FaultInjectingFs::new()),
        ProfileConfig { page_budget: Arc::new(ProfilePageBudget::new(PAGE_SIZE, PAGE_SIZE)) })?;
    let sibling = Profile::open_with_config(Arc::new(FaultInjectingFs::new()),
        ProfileConfig { page_budget: owner.page_budget() })?;
    let db = |p: &Arc<Profile>| p.create(b"same", b"name", Config::default(), |_| Ok(()));
    let (a, b) = (db(&owner)?, db(&sibling)?);
    let mut first = a.write()?;
    let mut second = b.write()?;
    first.put(b"k", b"first")?;
    second.put(b"k", b"second")?;
    assert_eq!(owner.page_budget().dirty_bytes(), PAGE_SIZE);
    assert!(second.spill_bytes() > 0);
    first.commit(Durability::Strict)?;
    second.commit(Durability::Strict)?;
    for _ in 0..2 {
        assert_eq!(a.snapshot()?.get(b"k")?.as_deref(), Some(&b"first"[..]));
        assert_eq!(b.snapshot()?.get(b"k")?.as_deref(), Some(&b"second"[..]));
    }
    assert!(owner.page_budget().peak_cache_bytes() <= PAGE_SIZE);
    assert_eq!(sibling.page_budget().dirty_bytes(), 0);
    Ok(())
}
