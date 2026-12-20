use crate::*;
use format::*;
use wal::Fold;

pub(crate) fn read_freelist(db: &PagedDb, anchor: &Meta) -> Result<Fold> {
    let hwm = anchor.next_page_id;
    let mut trunks = BTreeSet::new();
    let mut reusable = BTreeSet::new();
    let mut id = anchor.freelist_root;
    let available = |id| valid(id, hwm) && id != anchor.data_root && id != anchor.tag_head;
    while id != 0 {
        check(available(id) && trunks.insert(id) && !reusable.contains(&id), "freelist trunk")?;
        let mut p = [0; PAGE_SIZE];
        db.main.read_exact_at(&mut p, id * BLOCK)?;
        validate(&p, &anchor.uuid, id, anchor.tx_id, hwm)?;
        let n = get16(&p, 2) as usize;
        check(p[0] == 4 && (n > 0 || trunks.len() == 1), "freelist type or empty trunk")?;
        for i in 0..n {
            let free = get64(&p, 24 + i*8);
            check(available(free) && !trunks.contains(&free) && reusable.insert(free), "freelist entry")?;
        }
        id = get64(&p, 16);
    }
    Ok(Fold { hwm, reusable, trunks, retired: BTreeSet::new() })
}

fn write_trunks(db: &PagedDb, m: &mut Meta, ids: &[u64], free: &BTreeSet<u64>) -> Result<()> {
    check(free.len() <= ids.len() * TRUNK_CAP, "freelist capacity")?;
    m.freelist_root = ids.first().copied().unwrap_or(0);
    let mut entries = free.iter();
    for (i, &id) in ids.iter().enumerate() {
        let mut p = [0; PAGE_SIZE];
        p[0] = 4;
        put64(&mut p, 16, ids.get(i+1).copied().unwrap_or(0));
        let count = entries.len().div_ceil(ids.len()-i);
        put16(&mut p, 2, count as u16);
        for (j, &entry) in entries.by_ref().take(count).enumerate() {
            put64(&mut p, 24+j*8, entry);
        }
        seal(&mut p, &m.uuid, id, m.tx_id);
        db.main.write_all_at(&p, id*BLOCK)?;
    }
    Ok(())
}

pub(crate) fn bootstrap(tx: &WriteTx<'_>) -> Result<()> {
    let db = &*tx.db;
    let mut m = tx.meta.clone();
    m.ckpt_seq = 1;
    m.wal_gen = 1;
    m.tip = hash(&[b"MKPIDB-GENESIS3\0", &m.uuid, &1u64.to_le_bytes(), &m.data_root.to_le_bytes()]);
    db.main.reserve_main(m.next_page_id * BLOCK)?;
    for id in tx.pages() { db.main.write_all_at(tx.page(id)?.as_slice(), id*BLOCK)?; }
    let count = tx.freed.len().div_ceil(TRUNK_CAP+1);
    let free = tx.freed[count..].iter().copied().collect();
    write_trunks(db, &mut m, &tx.freed[..count], &free)?;
    db.main.write_all_at(&MetaPage::encode(&m, 0).0, 0)?;
    db.main.durable_sync()?;
    Ok(())
}

struct Plan {
    base: Arc<Published>,
    anchor: Meta,
    slot: u8,
    generation: u64,
    reserved: Arc<[u64]>,
    from_free: usize,
    popped: usize,
    pending: usize,
    exact: usize,
}
struct Prepared {
    meta: Meta,
    trunks: usize,
    free_count: usize,
    old_trunks: BTreeSet<u64>,
}

impl Plan {
    // Requires write_lock. Readers register under the same coordination
    // mutex used to take IDs out of circulation.
    fn reserve(db: &PagedDb, rotate: bool) -> Result<Self> {
        let plan = {
            let mut c = db.coord.lock().unwrap();
            c.available()?;
            let base = c.published.clone();
            let generation = c.max_gen.checked_add(1).ok_or(StoreError::Overflow)?;
            let alloc = &mut c.allocator;
            let exact = alloc.durable_count - alloc.popped + alloc.pending_count + alloc.trunk_count;
            let max = exact.div_ceil(TRUNK_CAP);
            let from_free = max.min(alloc.reusable.len());
            let hwm = base.meta.next_page_id;
            let end = hwm.checked_add((max-from_free) as u64).ok_or(StoreError::Overflow)?;
            if end > u64::MAX / BLOCK { return Err(StoreError::Overflow) }
            let mut ids = Vec::with_capacity(max);
            for _ in 0..from_free { ids.push(alloc.reusable.pop_first().unwrap()); }
            ids.extend(hwm..end);
            for &id in &ids { db.cache.invalidate(id); }
            let reserved: Arc<[u64]> = ids.into();
            alloc.reserved = Some(reserved.clone());
            let (popped, pending) = (alloc.popped, alloc.pending_count);
            Self {
                base, generation, anchor: c.anchor.clone(), slot: 1 - c.anchor_slot,
                reserved, from_free, popped, pending, exact,
            }
        };
        if rotate {
            if let Err(e) = wal::rotate(db, plan.hwm()) {
                plan.rollback(db, false);
                return Err(e)
            }
        }
        Ok(plan)
    }

    fn hwm(&self) -> u64 {
        self.base.meta.next_page_id + (self.reserved.len() - self.from_free) as u64
    }

    fn rollback(&self, db: &PagedDb, rotated: bool) {
        let mut c = db.coord.lock().unwrap();
        let a = &mut c.allocator;
        a.reserved = None;
        a.reusable.extend(&self.reserved[..self.from_free]);
        if rotated {
            a.retire(self.base.meta.tx_id, self.reserved[self.from_free..].to_vec());
        }
    }

    fn prepare(&self, db: &PagedDb) -> Result<Prepared> {
        let mut fold = read_freelist(db, &self.anchor)?;
        for seg in self.base.wal_chain.iter() {
            fold.gap(seg.base_next)?;
            for d in &seg.index.read().unwrap().frames { fold.fold_wal_freelist(d)?; }
        }
        check(fold.hwm == self.base.meta.next_page_id, "checkpoint high-water mark")?;
        let mut pool = fold.reusable;
        pool.extend(fold.retired);
        pool.extend(&fold.trunks);
        check(pool.len() == self.exact, "checkpoint free count")?;
        pool.extend(&self.reserved[self.from_free..]);
        let trunks = pool.len().div_ceil(TRUNK_CAP + 1);
        check(trunks <= self.reserved.len(), "checkpoint trunk bound")?;
        let ids = &self.reserved[..trunks];
        for id in ids { check(pool.remove(id), "missing trunk reservation")?; }
        let mut meta = self.base.meta.clone();
        meta.next_page_id = self.hwm();
        meta.wal_gen = self.generation;
        meta.ckpt_seq = self.anchor.ckpt_seq.checked_add(1).ok_or(StoreError::Overflow)?;
        for seg in self.base.wal_chain.iter() {
            for (&id, &(offset, tx)) in &seg.index.read().unwrap().pages {
                if pool.contains(&id) { continue }
                let mut p = [0; PAGE_SIZE];
                seg.file.read_exact_at(&mut p, offset)?;
                validate(&p, &meta.uuid, id, tx, meta.next_page_id)?;
                check(get64(&p, 8) == tx, "damaged predecessor")?;
                db.main.write_all_at(&p, id*BLOCK)?;
            }
        }
        write_trunks(db, &mut meta, ids, &pool)?;
        db.main.durable_sync()?;
        Ok(Prepared { meta, trunks, free_count: pool.len(), old_trunks: fold.trunks })
    }

    fn finish(&self, db: &PagedDb, prepared: Prepared) -> Result<()> {
        let Prepared { meta, trunks, free_count, old_trunks } = prepared;
        db.coord.lock().unwrap().available()?;
        flip(db, &meta, self.slot)?;
        {
            let mut c = db.coord.lock().unwrap();
            let min = c.min_reader();
            let a = &mut c.allocator;
            a.durable_count = free_count;
            a.trunk_count = trunks;
            a.popped -= self.popped;
            a.pending_count -= self.pending;
            a.reserved = None;
            while a.pending.first_key_value().is_some_and(|(&tx,_)| tx <= meta.tx_id) {
                let (tx, ids) = a.pending.pop_first().unwrap();
                a.pinned.entry(tx).or_default().extend(ids);
            }
            a.reclaim(min);
            a.reusable.extend(old_trunks);
            a.reusable.extend(&self.reserved[trunks..]);
            c.max_gen = c.max_gen.max(meta.wal_gen);
            c.anchor_slot = self.slot;
            c.anchor_tx_id = meta.tx_id;
            c.durable_tx_id = c.durable_tx_id.max(meta.tx_id);
            let mut published = (*c.published).clone();
            published.meta.freelist_root = meta.freelist_root;
            published.meta.ckpt_seq = meta.ckpt_seq;
            published.meta.wal_gen = meta.wal_gen;
            published.meta.next_page_id = published.meta.next_page_id.max(meta.next_page_id);
            published.wal_chain = published.wal_chain[self.base.wal_chain.len()..].to_vec().into();
            c.published = Arc::new(published);
            c.anchor = meta;
        }
        for seg in self.base.wal_chain.iter() { seg.retire(); }
        Ok(())
    }
}

fn flip(db: &PagedDb, m: &Meta, slot: u8) -> Result<()> {
    let p = MetaPage::encode(m, slot);
    db.main.write_all_at(&p.0, u64::from(slot)*BLOCK)
        .and_then(|_| db.main.durable_sync()).map_err(|e| db.fence(&e.into()))
}

/// B2 already owns the writer. Never wait for a checkpointer that might
/// itself be waiting for this writer to finish.
pub(crate) fn reconstruct(db: &PagedDb) -> Result<()> {
    let _only = db.checkpointer.try_lock().map_err(|_| StoreError::Busy)?;
    let plan = Plan::reserve(db, false)?;
    let prepared = plan.prepare(db)?;
    plan.finish(db, prepared)
}

// Keep snapshot admission closed without holding DbCoord across file I/O.
struct Quiescent<'a>(&'a PagedDb);
impl Drop for Quiescent<'_> {
    fn drop(&mut self) {
        self.0.coord.lock().unwrap().trimming = false;
    }
}

impl PagedDb {
    pub fn checkpoint(&self) -> Result<()> { self.checkpoint_inner(true) }

    /// Maintenance sharing a worker with application statements must never
    /// wait for a writer that might need that worker to make progress.
    pub fn try_checkpoint(&self) -> Result<()> { self.checkpoint_inner(false) }

    fn checkpoint_inner(&self, wait: bool) -> Result<()> {
        let _only = if wait { self.checkpointer.lock().unwrap() }
            else { self.checkpointer.try_lock().map_err(|_| StoreError::Busy)? };
        let plan = {
            let _writer = self.writer(wait)?;
            Plan::reserve(self, true)?
        };
        let prepared = match plan.prepare(self) {
            Ok(p) => p,
            Err(e) => { plan.rollback(self, true); return Err(e) }
        };
        let _writer = self.writer(wait).inspect_err(|_| plan.rollback(self, true))?;
        plan.finish(self, prepared)
    }

    /// Quiescent replacement of the anchor. No sector is truncated before
    /// the replacement metadata and its new freelist are both durable.
    pub fn trim(&self) -> Result<()> {
        let _only = self.checkpointer.lock().unwrap();
        let _writer = self.writer(true)?;
        let pending = {
            let mut c = self.coord.lock().unwrap();
            c.available()?;
            if !c.active_readers.is_empty() { return Err(StoreError::Busy) }
            c.trimming = true;
            !c.published.wal_chain.is_empty()
        };
        let _quiet = Quiescent(self);
        if pending {
            let plan = Plan::reserve(self, false)?;
            let prepared = plan.prepare(self).inspect_err(|_| plan.rollback(self, false))?;
            plan.finish(self, prepared)?;
        }
        let (mut meta, generation, slot) = {
            let c = self.coord.lock().unwrap();
            (c.published.meta.clone(), c.max_gen.checked_add(1).ok_or(StoreError::Overflow)?, 1-c.anchor_slot)
        };
        let fold = read_freelist(self, &meta)?;
        let mut pool = fold.reusable;
        pool.extend(fold.trunks.iter().copied());
        let mut end = meta.next_page_id;
        while pool.contains(&(end-1)) { end -= 1; }
        // Old trunks cannot be overwritten before the flip. Keep just
        // enough low free IDs for the replacement if the suffix is needed.
        let mut ids = Vec::new();
        for &id in pool.difference(&fold.trunks) {
            if ids.len() >= (pool.len() - (meta.next_page_id-end) as usize).div_ceil(TRUNK_CAP+1) {
                break
            }
            end = end.max(id+1);
            ids.push(id);
        }
        if end == meta.next_page_id { return Ok(()) }
        pool.split_off(&end);
        check(ids.len() == pool.len().div_ceil(TRUNK_CAP+1), "trim reservation")?;
        for id in &ids { pool.remove(id); self.cache.invalidate(*id); }
        meta.next_page_id = end;
        meta.wal_gen = generation;
        meta.ckpt_seq = meta.ckpt_seq.checked_add(1).ok_or(StoreError::Overflow)?;
        write_trunks(self, &mut meta, &ids, &pool)?;
        self.main.durable_sync()?;
        flip(self, &meta, slot)?;
        {
            let mut c = self.coord.lock().unwrap();
            c.allocator.reusable = pool;
            c.allocator.durable_count = c.allocator.reusable.len();
            c.allocator.trunk_count = ids.len();
            c.anchor_slot = slot;
            c.max_gen = generation;
            c.anchor = meta.clone();
            c.published = Arc::new(Published { meta, wal_chain: Arc::from([]) });
        }
        self.main.set_len(end * BLOCK)?;
        Ok(())
    }
}
