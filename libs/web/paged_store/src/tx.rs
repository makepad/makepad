use crate::*;
use format::{seal, TAG_CAP};
use std::collections::HashMap;
use std::borrow::Cow;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PageOrigin { PreTx, BorrowedFree, FreshHwm }

enum Location { Ram(Arc<Page>), Spilled(u64) }
struct DirtyEntry {
    epoch: u64,
    loc: Location,
}

struct Savepoint {
    meta: Meta,
    staged_len: usize,
    allocated: Vec<u64>,
    superseded: Vec<u64>,
    failed: bool,
}

// The permit can follow a transaction between workers. No thread-affine
// mutex guard survives a request or a callback into the embedding application.
pub(crate) struct Writer<'a>(Cow<'a, PagedDb>);

impl std::ops::Deref for Writer<'_> {
    type Target = PagedDb;
    fn deref(&self) -> &PagedDb { &self.0 }
}

impl Drop for Writer<'_> {
    fn drop(&mut self) {
        *self.writing.lock().unwrap() = false;
        self.writable.notify_one();
    }
}

pub struct WriteTx<'a> {
    pub(crate) db: Writer<'a>,
    pub(crate) meta: Meta,
    pub(crate) base: Arc<Published>,
    epoch: u64,
    save: Option<Savepoint>,
    dirty: HashMap<u64, DirtyEntry>,
    resident: BTreeSet<(u64, u64)>,
    spill: Option<Arc<dyn PageFile>>,
    spill_tail: u64,
    free_spill_offsets: Vec<u64>,
    origin: HashMap<u64, PageOrigin>,
    borrowed_free: Vec<u64>,
    local_reuse: Vec<u64>,
    pub(crate) freed: Vec<u64>,
    pub(crate) staged_blobs: Vec<BlobId>,
    pub(crate) blob_seq: u32,
    committed: bool,
}

impl PagedDb {
    pub(crate) fn writer(&self, wait: bool) -> Result<Writer<'_>> {
        Self::acquire(Cow::Borrowed(self), wait)
    }

    fn acquire(db: Cow<'_, PagedDb>, wait: bool) -> Result<Writer<'_>> {
        let mut busy = db.writing.lock().unwrap();
        if !wait && *busy { return Err(StoreError::Busy) }
        while *busy { busy = db.writable.wait(busy).unwrap(); }
        *busy = true;
        drop(busy);
        Ok(Writer(db))
    }

    pub fn write(&self) -> Result<WriteTx<'static>> {
        let db = Self::acquire(Cow::Owned(self.clone()), true)?;
        let c = self.coord.lock().unwrap();
        c.available()?;
        let base = c.published.clone();
        let mut meta = base.meta.clone();
        meta.tx_id = meta.tx_id.checked_add(1).ok_or(StoreError::Overflow)?;
        Ok(WriteTx {
            db, meta, base, epoch: 1, save: None,
            dirty: HashMap::new(), resident: BTreeSet::new(), spill: None,
            spill_tail: 0, free_spill_offsets: Vec::new(), origin: HashMap::new(),
            borrowed_free: Vec::new(), local_reuse: Vec::new(), freed: Vec::new(),
            staged_blobs: Vec::new(), blob_seq: 0, committed: false,
        })
    }
}

impl Pages for WriteTx<'_> {
    fn ensure_readable(&self) -> Result<()> {
        if self.db.coord.lock().unwrap().fenced { Err(StoreError::Fenced) } else { Ok(()) }
    }
    fn root(&self) -> u64 { self.meta.data_root }
    fn hwm(&self) -> u64 { self.meta.next_page_id }
    fn page(&self, id: u64) -> Result<Arc<Page>> {
        let Some(entry) = self.dirty.get(&id) else { return self.base.page(&self.db, id) };
        match &entry.loc {
            Location::Ram(page) => Ok(page.clone()),
            Location::Spilled(off) => {
                let mut p = [0; PAGE_SIZE];
                self.spill.as_ref().unwrap().read_exact_at(&mut p, *off)?;
                format::validate(&p, &self.meta.uuid, id, self.meta.tx_id, self.hwm())?;
                check(format::get64(&p, 8) == self.meta.tx_id, "stale spill")?;
                Ok(Arc::new(p))
            }
        }
    }
}

impl WriteTx<'_> {
    pub fn dirty_ram_bytes(&self) -> usize { self.resident.len() * PAGE_SIZE }
    pub fn spill_bytes(&self) -> u64 { self.spill_tail }
    pub fn tx_id(&self) -> u64 { self.meta.tx_id }
    pub fn app_header(&self) -> &AppMetaHeader { &self.meta.app }
    pub fn byte_delta(&self) -> CommitByteDelta {
        CommitByteDelta {
            kv: self.meta.live_kv_bytes as i128 - self.base.meta.live_kv_bytes as i128,
            blobs: self.meta.live_blob_bytes as i128 - self.base.meta.live_blob_bytes as i128,
        }
    }
    pub fn set_app_header(&mut self, header: AppMetaHeader) -> Result<()> {
        self.statement(|tx| {
            let len = header.app_tag.len();
            let total = u32::try_from(len).map_err(|_| StoreError::Overflow)?;
            if tx.meta.tag_head != 0 {
                btree::retire_overflow(tx, tx.meta.tag_head, tx.meta.tag_len as usize)?;
            }
            tx.meta.tag_head = if len > TAG_CAP { btree::write_overflow(tx, &header.app_tag)? } else { 0 };
            tx.meta.tag_len = total;
            tx.meta.app = Arc::new(header);
            Ok(())
        })
    }

    /// Nested operations participate in the outer request. A caught inner
    /// mutation error must still roll back the entire request.
    pub fn statement<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if self.save.is_some() {
            let result = f(self);
            if result.is_err() { self.save.as_mut().unwrap().failed = true }
            return result
        }
        self.epoch = self.epoch.checked_add(1).ok_or(StoreError::Overflow)?;
        self.save = Some(Savepoint {
            meta: self.meta.clone(), staged_len: self.staged_blobs.len(),
            allocated: Vec::new(), superseded: Vec::new(), failed: false,
        });
        let result = f(self);
        let save = self.save.take().unwrap();
        if result.is_err() || save.failed {
            for id in save.allocated.into_iter().rev() {
                self.discard(id);
                match self.origin[&id] {
                    PageOrigin::BorrowedFree => self.borrowed_free.push(id),
                    PageOrigin::FreshHwm if id < save.meta.next_page_id => self.local_reuse.push(id),
                    _ => { self.origin.remove(&id); }
                }
            }
            self.meta = save.meta;
            blob_store::release(&self.db, &self.staged_blobs[save.staged_len..]);
            self.staged_blobs.truncate(save.staged_len);
            return result.and(Err(StoreError::Invalid("failed nested mutation")))
        }
        for id in save.superseded {
            match self.provenance(id) {
                PageOrigin::PreTx => self.freed.push(id),
                PageOrigin::BorrowedFree => { self.discard(id); self.borrowed_free.push(id); }
                PageOrigin::FreshHwm => { self.discard(id); self.local_reuse.push(id); }
            }
        }
        result
    }

    fn provenance(&self, id: u64) -> PageOrigin {
        self.origin.get(&id).copied().unwrap_or(PageOrigin::PreTx)
    }
    pub(crate) fn popped(&self) -> Vec<u64> {
        self.dirty.keys().copied().filter(|&id| self.provenance(id) == PageOrigin::BorrowedFree).collect()
    }
    pub(crate) fn pages(&self) -> impl ExactSizeIterator<Item=u64> + '_ {
        self.dirty.keys().copied()
    }

    fn discard(&mut self, id: u64) {
        if let Some(old) = self.dirty.remove(&id) {
            match old.loc {
                Location::Ram(page) => {
                    self.resident.remove(&(old.epoch, id));
                    drop(page);
                    self.db.profile.page_budget.release_dirty(1);
                }
                Location::Spilled(off) => self.free_spill_offsets.push(off),
            }
        }
    }
    pub(crate) fn retire(&mut self, id: u64) -> Result<()> {
        check(valid(id, self.hwm()), "retired page")?;
        self.save.as_mut().unwrap().superseded.push(id);
        Ok(())
    }
    pub(crate) fn store_page(&mut self, mut page: Page) -> Result<u64> {
        let id = if let Some(id) = self.local_reuse.pop().or_else(|| self.borrowed_free.pop()) {
            id
        } else {
            let free = self.db.coord.lock().unwrap().allocator.reusable.pop_first();
            let (id, source) = if let Some(id) = free {
                (id, PageOrigin::BorrowedFree)
            } else {
                let id = self.hwm();
                if id >= u64::MAX / BLOCK { return Err(StoreError::Overflow) }
                self.meta.next_page_id += 1;
                (id, PageOrigin::FreshHwm)
            };
            self.db.cache.invalidate(id);
            self.origin.insert(id, source);
            id
        };
        self.save.as_mut().unwrap().allocated.push(id);
        seal(&mut page, &self.meta.uuid, id, self.meta.tx_id);
        let admitted = self.resident.len() < self.db.config.tx_dirty_budget / PAGE_SIZE
            && self.db.profile.page_budget.reserve_dirty();
        let loc = if !admitted && self.resident.is_empty() {
            Location::Spilled(self.spill_page(&page)?)
        } else {
            if !admitted {
                // Transfer a charge only after the previous image is safely spilled.
                let &(epoch, old) = self.resident.first().unwrap();
                let Location::Ram(bytes) = &self.dirty[&old].loc else { unreachable!() };
                let off = self.spill_page(&bytes.clone())?;
                self.dirty.get_mut(&old).unwrap().loc = Location::Spilled(off);
                self.resident.remove(&(epoch, old));
            }
            self.resident.insert((self.epoch, id));
            Location::Ram(Arc::new(page))
        };
        self.dirty.insert(id, DirtyEntry { epoch: self.epoch, loc });
        Ok(id)
    }

    fn spill_path(&self) -> String { format!("{}/s.{:x}", self.db.dir, self.meta.tx_id) }
    fn spill_page(&mut self, page: &Page) -> Result<u64> {
        if self.spill.is_none() {
            self.spill = Some(self.db.create_segment(&format!("s.{:x}", self.meta.tx_id))?);
        }
        let off = self.free_spill_offsets.last().copied().unwrap_or(self.spill_tail);
        self.spill.as_ref().unwrap().write_all_at(page.as_slice(), off)?;
        if self.free_spill_offsets.pop().is_none() {
            self.spill_tail = off.checked_add(BLOCK).ok_or(StoreError::Overflow)?;
        }
        Ok(off)
    }

    pub(crate) fn return_borrowed(&mut self) {
        let mut c = self.db.coord.lock().unwrap();
        c.allocator.reusable.extend(self.origin.drain().filter_map(|(id, origin)|
            (origin == PageOrigin::BorrowedFree).then_some(id)));
        self.borrowed_free.clear();
    }
    pub fn abort(self) {}
    /// Publish this transaction with the requested [Durability]. An unsupported
    /// strict barrier aborts with [StoreError::StrictUnavailable] before publication.
    pub fn commit(self, durability: Durability) -> Result<CommitByteDelta> {
        self.commit_with(durability)
    }

    /// Use Strict for a deletion or revocation and acknowledge it only on
    /// success. The barrier covers preceding Relaxed writes in this database.
    pub fn commit_with(mut self, durability: Durability) -> Result<CommitByteDelta> {
        if self.save.is_some() { return Err(StoreError::Invalid("unfinished statement")) }
        if durability == Durability::Strict && !self.db.fs.caps().strict_dir_ordering_verified {
            return Err(StoreError::StrictUnavailable)
        }
        self.freed.append(&mut self.local_reuse);
        if self.meta.tx_id == 1 {
            checkpoint::bootstrap(&self)?;
        } else {
            wal::commit(&mut self, durability)?;
        }
        self.committed = true;
        Ok(self.byte_delta())
    }
}

impl Drop for WriteTx<'_> {
    fn drop(&mut self) {
        self.dirty.clear();
        self.db.profile.page_budget.release_dirty(self.resident.len());
        if self.committed {
            self.db.coord.lock().unwrap().allocator.reusable.extend(self.borrowed_free.drain(..));
        } else {
            self.return_borrowed();
        }
        blob_store::release(&self.db, &self.staged_blobs);
        if self.spill.take().is_some() {
            if let Err(e) = self.db.fs.remove_file(&self.spill_path()) {
                eprintln!("spill cleanup deferred: {e}");
            }
        }
    }
}
