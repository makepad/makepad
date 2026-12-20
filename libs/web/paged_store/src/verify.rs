//! Expensive, explicit physical verifier. Ownership is checked independently
//! from the live allocator, including pages still held by earlier readers.
use crate::*;
use format::{get16, get64, OVERFLOW_CAP, OVERFLOW_HEADER};

impl PagedDb {
    pub fn verify(&self) -> Result<()> {
        let _only = self.checkpointer.lock().unwrap();
        let _writer = self.writer(true)?;
        let snapshot = self.snapshot()?;
        let (anchor, slot) = profile::anchor(&*self.main)?;
        {
            let c = self.coord.lock().unwrap();
            check(slot == c.anchor_slot && c.anchor_tx_id == anchor.tx_id
                && c.anchor.ckpt_seq == anchor.ckpt_seq && c.anchor.tip == anchor.tip,
                "anchor mismatch")?;
        }
        let mut fold = checkpoint::read_freelist(self, &anchor)?;
        wal::verify_chain(&snapshot.view, &anchor, &mut fold)?;
        let m = &snapshot.view.meta;
        check(fold.hwm == m.next_page_id, "allocator high-water mark")?;
        {
            let c = self.coord.lock().unwrap();
            let a = &c.allocator;
            let mut free = a.reusable.clone();
            for id in a.pinned.values().flatten() {
                check(free.insert(*id), "duplicate pinned page")?;
            }
            let mut retired = BTreeSet::new();
            for id in a.pending.values().flatten() {
                check(retired.insert(*id), "duplicate retired page")?;
            }
            check(free == fold.reusable && retired == fold.retired
                && a.pending_count == retired.len() && a.trunk_count == fold.trunks.len()
                && a.durable_count.checked_sub(a.popped) == Some(free.len()), "allocator disagreement")?;
        }
        let mut seen = fold.trunks;
        seen.extend(fold.reusable);
        seen.extend(fold.retired);
        // Force physical reads so a previously cached clean copy cannot
        // conceal damage to the current durable image.
        self.cache.clear();
        check(m.app.app_tag.len() == m.tag_len as usize, "app tag length")?;
        let mut id = m.tag_head;
        if id != 0 {
            for chunk in m.app.app_tag.chunks(OVERFLOW_CAP) {
                check(seen.insert(id), "shared tag overflow")?;
                let p = snapshot.page(id)?;
                check(p[0] == 3 && get16(&*p, 2) as usize == chunk.len()
                    && &p[OVERFLOW_HEADER..OVERFLOW_HEADER + chunk.len()] == chunk, "tag overflow payload")?;
                id = get64(&*p, 16);
            }
            check(id == 0, "tag chain length")?;
        }
        check(btree::verify_tree(&snapshot, &mut seen)? == m.live_kv_bytes, "logical byte count")?;
        check(seen.len() as u64 == m.next_page_id-2, "unowned page")?;
        check(blob_store::verify(&snapshot)? == m.live_blob_bytes, "external byte count")
    }
}
