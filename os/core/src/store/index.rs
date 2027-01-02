//! Read index for the KV and extent tables.
#![forbid(unsafe_code)]

use alloc::vec::Vec;
use super::{
    check_key, fnv1a64, rd64, BlockDevice, ExtentEntry, HalError, Hit, KvRecord, Store, Table,
    TableKind, EXTENT_TABLE, KV_TABLE, STORE_MAX_KEY_LEN,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StoreIndexStats {
    pub builds: u64,
    pub build_failures: u64,
    pub hits: u64,
    pub walks: u64,
}

fn reserve<T>(v: &mut Vec<T>, more: usize) -> Result<(), HalError> {
    v.try_reserve(more).map_err(|_| HalError::OutOfMemory)
}

fn copied<T: Copy>(from: &[T]) -> Result<Vec<T>, HalError> {
    let mut v = Vec::new();
    v.try_reserve_exact(from.len()).map_err(|_| HalError::OutOfMemory)?;
    v.extend_from_slice(from);
    Ok(v)
}

/// A table block on disk and the page of `Chain::slots` that mirrors it.
#[derive(Clone, Copy)]
struct Link {
    block: u64,
    page: u32,
}

/// One table chain in RAM, slot for slot.
pub(super) struct Chain<R> {
    per_block: usize,
    /// From the tail to the head, so a new head block is a push.
    links: Vec<Link>,
    /// `per_block` records a page. A record keeps its position while the blocks around it are
    /// copied, chained and unlinked.
    slots: Vec<Option<R>>,
    /// Pages no link uses.
    spare: Vec<u32>,
    undo: Option<Undo<R>>,
}

/// What takes a chain back to the committed generation.
struct Undo<R> {
    links: Vec<Link>,
    spare: Vec<u32>,
    slots_len: usize,
    /// What each changed slot held before, oldest change first.
    slots: Vec<(u32, Option<R>)>,
}

impl<R: Copy> Chain<R> {
    fn new(t: &Table) -> Self {
        Self { per_block: t.per_block, links: Vec::new(), slots: Vec::new(), spare: Vec::new(), undo: None }
    }

    fn head(&self) -> u64 { self.links.last().map_or(0, |link| link.block) }

    /// The records in chain order.
    pub(super) fn iter(&self) -> impl DoubleEndedIterator<Item = &R> {
        self.links.iter().rev().flat_map(move |link| self.slots[link.page as usize * self.per_block..][..self.per_block].iter().flatten())
    }

    fn depth(&self, pos: u32) -> usize {
        let page = pos / self.per_block as u32;
        self.links.iter().rev().position(|link| link.page == page).expect("a record in use is on a linked page")
    }

    /// Where the record at `pos` is on disk.
    fn hit(&self, pos: u32) -> Hit {
        let depth = self.depth(pos);
        let at = self.links.len() - 1 - depth;
        Hit {
            depth: depth as u64, block: self.links[at].block, slot: pos as usize % self.per_block,
            next: at.checked_sub(1).map_or(0, |next| self.links[next].block),
        }
    }

    fn pos(&self, depth: u64, slot: usize) -> u32 {
        self.links[self.links.len() - 1 - depth as usize].page * self.per_block as u32 + slot as u32
    }

    fn begin(&mut self) -> Result<(), HalError> {
        self.undo = Some(Undo { links: copied(&self.links)?, spare: copied(&self.spare)?, slots_len: self.slots.len(), slots: Vec::new() });
        Ok(())
    }

    fn set(&mut self, pos: u32, rec: Option<R>) -> Result<(), HalError> {
        let old = core::mem::replace(&mut self.slots[pos as usize], rec);
        if let Some(undo) = &mut self.undo {
            reserve(&mut undo.slots, 1)?;
            undo.slots.push((pos, old));
        }
        Ok(())
    }

    /// Follows `table_insert`: block `block` is the new head, chained before the old one or a
    /// copy of it.
    fn new_head(&mut self, block: u64, chained: bool) -> Result<(), HalError> {
        if !chained {
            self.moved(0, block);
            return Ok(());
        }
        reserve(&mut self.links, 1)?;
        let page = match self.spare.pop() {
            Some(page) => page,
            None => {
                let page = self.slots.len() / self.per_block;
                if (page + 1) * self.per_block > u32::MAX as usize { return Err(HalError::OutOfMemory); }
                reserve(&mut self.slots, self.per_block)?;
                self.slots.resize((page + 1) * self.per_block, None);
                page as u32
            }
        };
        self.links.push(Link { block, page });
        Ok(())
    }

    fn moved(&mut self, depth: u64, block: u64) {
        let at = self.links.len() - 1 - depth as usize;
        self.links[at].block = block;
    }

    fn unlink(&mut self, depth: u64) -> Result<(), HalError> {
        reserve(&mut self.spare, 1)?;
        let link = self.links.remove(self.links.len() - 1 - depth as usize);
        self.spare.push(link.page);
        Ok(())
    }

    /// Takes back every change since `begin`. `restore` sees each record put back.
    fn revert(&mut self, mut restore: impl FnMut(&mut [Option<R>], u32, Option<R>)) {
        let Some(mut undo) = self.undo.take() else { return };
        while let Some((pos, old)) = undo.slots.pop() { restore(&mut self.slots, pos, old); }
        (self.links, self.spare) = (undo.links, undo.spare);
        self.slots.truncate(undo.slots_len);
    }
}

/// Positions of the KV records by stored hash: open addressing, at most half full. An entry is
/// a position plus one, 0 is empty.
#[derive(Default)]
struct ByHash {
    table: Vec<u32>,
    len: usize,
}

type KvSlots = [Option<KvRecord>];

impl ByHash {
    fn home(&self, hash: u64) -> usize { (hash ^ (hash >> 32)) as usize & (self.table.len() - 1) }

    fn hash(slots: &KvSlots, entry: u32) -> u64 { slots[entry as usize - 1].as_ref().map_or(0, |rec| rec.key_hash) }

    /// Every position whose record may have `hash`.
    fn probe(&self, hash: u64) -> impl Iterator<Item = u32> + '_ {
        let mut at = if self.table.is_empty() { 0 } else { self.home(hash) };
        core::iter::from_fn(move || {
            let pos = self.table.get(at)?.checked_sub(1)?;
            at = (at + 1) & (self.table.len() - 1);
            Some(pos)
        })
    }

    /// Makes room for one more record.
    fn grow(&mut self, slots: &KvSlots) -> Result<(), HalError> {
        if (self.len + 1) * 2 <= self.table.len() { return Ok(()); }
        let size = (self.table.len() * 2).max(16);
        let mut table = Vec::new();
        table.try_reserve_exact(size).map_err(|_| HalError::OutOfMemory)?;
        table.resize(size, 0);
        for entry in core::mem::replace(&mut self.table, table) {
            if entry != 0 { self.place(slots, entry); }
        }
        Ok(())
    }

    fn place(&mut self, slots: &KvSlots, entry: u32) {
        let mut at = self.home(Self::hash(slots, entry));
        while self.table[at] != 0 { at = (at + 1) & (self.table.len() - 1); }
        self.table[at] = entry;
    }

    fn insert(&mut self, slots: &KvSlots, pos: u32) {
        self.place(slots, pos + 1);
        self.len += 1;
    }

    /// Takes out `pos`, whose record is still in `slots`. Later entries of the probe run close
    /// the hole, so no marker stays behind.
    fn remove(&mut self, slots: &KvSlots, pos: u32) {
        let mask = self.table.len() - 1;
        let mut hole = self.home(Self::hash(slots, pos + 1));
        while self.table[hole] != pos + 1 { hole = (hole + 1) & mask; }
        let mut at = hole;
        loop {
            at = (at + 1) & mask;
            let entry = self.table[at];
            if entry == 0 { break; }
            let home = self.home(Self::hash(slots, entry));
            if at.wrapping_sub(home) & mask >= at.wrapping_sub(hole) & mask {
                self.table[hole] = entry;
                hole = at;
            }
        }
        self.table[hole] = 0;
        self.len -= 1;
    }
}

/// The records in use of one generation and of the transaction open on it.
pub struct StoreIndex {
    generation: u64,
    pub(super) kv: Chain<KvRecord>,
    by_hash: ByHash,
    pub(super) extents: Chain<ExtentEntry>,
}

#[derive(Default)]
pub(super) struct IndexState {
    on: bool,
    pub(super) index: Option<StoreIndex>,
    failed_generation: Option<u64>,
    stats: StoreIndexStats,
}

impl StoreIndex {
    fn matches(&self, g: u64, kr: u64, er: u64) -> bool {
        (self.generation, self.kv.head(), self.extents.head()) == (g, kr, er)
    }

    /// First record in chain order with the same stored hash, key length and bytes.
    fn position(&self, key: &[u8]) -> Option<u32> {
        if key.len() > STORE_MAX_KEY_LEN { return None; }
        let hash = fnv1a64(key);
        let order = |pos: u32| (self.kv.depth(pos), pos as usize % self.kv.per_block);
        self.by_hash.probe(hash).filter(|&pos| {
            let rec = self.kv.slots[pos as usize].as_ref();
            rec.is_some_and(|rec| rec.key_hash == hash && usize::from(rec.key_len) == key.len() && &rec.key[..key.len()] == key)
        }).reduce(|a, b| if order(a) < order(b) { a } else { b })
    }

    pub fn get(&self, key: &[u8]) -> Option<&KvRecord> {
        self.kv.slots[self.position(key)? as usize].as_ref()
    }

    pub(super) fn find_kv(&self, key: &[u8]) -> Option<(Hit, KvRecord)> {
        let pos = self.position(key)?;
        Some((self.kv.hit(pos), self.kv.slots[pos as usize]?))
    }

    pub(super) fn find_extent(&self, id: u64) -> Option<(Hit, ExtentEntry)> {
        self.extents.links.iter().rev().flat_map(|link| {
            let first = link.page as usize * self.extents.per_block;
            first..first + self.extents.per_block
        }).find_map(|pos| {
            let extent = self.extents.slots[pos].filter(|e| e.id == id)?;
            Some((self.extents.hit(pos as u32), extent))
        })
    }

    /// Last containing extent in chain order, including when records overlap.
    pub fn extent_containing(&self, block: u64) -> Option<&ExtentEntry> {
        self.extents.iter().rev().find(|e| block.checked_sub(e.start_block).is_some_and(|rel| rel < e.block_count))
    }

    fn begin(&mut self) -> Result<(), HalError> {
        self.kv.begin()?;
        self.extents.begin()
    }

    fn commit(&mut self, generation: u64) {
        self.generation = generation;
        self.kv.undo = None;
        self.extents.undo = None;
    }

    fn abort(&mut self) {
        let by_hash = &mut self.by_hash;
        self.kv.revert(|slots, pos, old| {
            if slots[pos as usize].is_some() { by_hash.remove(slots, pos); }
            slots[pos as usize] = old;
            if old.is_some() { by_hash.insert(slots, pos); }
        });
        self.extents.revert(|slots, pos, old| slots[pos as usize] = old);
    }

    fn set_kv(&mut self, pos: u32, rec: Option<KvRecord>) -> Result<(), HalError> {
        if self.kv.slots[pos as usize].is_some() { self.by_hash.remove(&self.kv.slots, pos); }
        self.kv.set(pos, rec)?;
        if rec.is_some() {
            self.by_hash.grow(&self.kv.slots)?;
            self.by_hash.insert(&self.kv.slots, pos);
        }
        Ok(())
    }

    /// Puts the table record `rec` at `slot` of the `depth`th block. A free-form record, or
    /// none, empties the slot.
    fn set(&mut self, kind: TableKind, depth: u64, slot: usize, rec: Option<&[u8]>) -> Result<(), HalError> {
        match kind {
            TableKind::Kv => self.set_kv(self.kv.pos(depth, slot), rec.filter(|rec| !(KV_TABLE.is_free)(rec)).map(KvRecord::decode)),
            TableKind::Extent => self.extents.set(self.extents.pos(depth, slot), rec.filter(|rec| !(EXTENT_TABLE.is_free)(rec)).map(ExtentEntry::decode)),
        }
    }
}

impl<'a, D: BlockDevice> Store<'a, D> {
    /// Build the index on the next lookup or change. Commits then keep it current.
    pub fn enable_index(&mut self) { self.index.on = true; }

    /// Drop the index and its failure marker after reconfiguring the device.
    pub fn forget_index(&mut self) {
        self.index.index = None;
        self.index.failed_generation = None;
    }

    pub fn index_stats(&self) -> StoreIndexStats { self.index.stats }

    pub(super) fn index_ready(&mut self) -> bool {
        let builds = self.index.stats.builds;
        let live = self.index_live();
        let stats = &mut self.index.stats;
        // A lookup that builds the index is neither a hit nor a walk.
        if !live { stats.walks += 1; } else if stats.builds == builds { stats.hits += 1; }
        live
    }

    /// Whether the index describes the tables as they are now. Outside a transaction it is
    /// built if it does not.
    fn index_live(&mut self) -> bool {
        if !self.index.on { return false; }
        let g = self.sb.generation;
        if self.index.index.as_ref().is_some_and(|ix| ix.matches(g, self.kv_root, self.extent_root)) { return true; }
        if self.dirty || self.index.failed_generation == Some(g) { return false; }
        self.index.index = None;
        match self.build_index() {
            Ok(ix) => {
                self.index.index = Some(ix);
                self.index.stats.builds += 1;
                true
            }
            Err(err) => {
                if matches!(err, HalError::Corrupt | HalError::OutOfMemory) {
                    self.index.failed_generation = Some(g);
                    self.index.stats.build_failures += 1;
                }
                false
            }
        }
    }

    fn build_index(&mut self) -> Result<StoreIndex, HalError> {
        let kv = self.load_chain(&KV_TABLE, self.kv_root, KvRecord::decode)?;
        let extents = self.load_chain(&EXTENT_TABLE, self.extent_root, ExtentEntry::decode)?;
        let mut by_hash = ByHash::default();
        for pos in 0..kv.slots.len() {
            if kv.slots[pos].is_none() { continue; }
            by_hash.grow(&kv.slots)?;
            by_hash.insert(&kv.slots, pos as u32);
        }
        Ok(StoreIndex { generation: self.sb.generation, kv, by_hash, extents })
    }

    fn load_chain<R: Copy>(&mut self, t: &Table, root: u64, decode: fn(&[u8]) -> R) -> Result<Chain<R>, HalError> {
        let mut chain = Chain::new(t);
        let mut block = root;
        while block != 0 {
            if chain.links.len() as u64 > self.sb.total_blocks { return Err(HalError::Corrupt); }
            self.load_table(block)?;
            chain.new_head(block, true)?;
            let page = chain.slots.len() - t.per_block;
            for slot in 0..t.per_block {
                let rec = self.record(t, slot);
                if !(t.is_free)(rec) { chain.slots[page + slot] = Some(decode(rec)); }
            }
            block = rd64(self.scratch, 0);
        }
        // The walk went from the head to the tail.
        chain.links.reverse();
        Ok(chain)
    }

    /// Applies one step of a table change. An index that cannot follow is dropped, and lookups
    /// walk the tables until the transaction ends.
    fn index_step(&mut self, step: impl FnOnce(&mut StoreIndex) -> Result<(), HalError>) {
        if self.index.index.as_mut().is_some_and(|ix| step(ix).is_err()) { self.index.index = None; }
    }

    pub(super) fn index_begin(&mut self) {
        if self.index_live() { self.index_step(StoreIndex::begin); } else { self.index.index = None; }
    }

    pub(super) fn index_committed(&mut self) {
        let generation = self.sb.generation;
        if let Some(ix) = &mut self.index.index { ix.commit(generation); }
    }

    pub(super) fn index_aborted(&mut self) {
        if let Some(ix) = &mut self.index.index { ix.abort(); }
    }

    pub(super) fn index_inserted(&mut self, kind: TableKind, head: u64, chained: bool, slot: usize, rec: &[u8]) {
        self.index_step(|ix| {
            match kind {
                TableKind::Kv => ix.kv.new_head(head, chained)?,
                TableKind::Extent => ix.extents.new_head(head, chained)?,
            }
            ix.set(kind, 0, slot, Some(rec))
        });
    }

    pub(super) fn index_moved(&mut self, kind: TableKind, depth: u64, block: u64) {
        self.index_step(|ix| {
            match kind {
                TableKind::Kv => ix.kv.moved(depth, block),
                TableKind::Extent => ix.extents.moved(depth, block),
            }
            Ok(())
        });
    }

    /// `rec` replaced the record at `hit`; `None` unlinked its block.
    pub(super) fn index_rewritten(&mut self, kind: TableKind, hit: Hit, rec: Option<&[u8]>) {
        self.index_step(|ix| {
            ix.set(kind, hit.depth, hit.slot, rec)?;
            match (rec, kind) {
                (Some(_), _) => Ok(()),
                (None, TableKind::Kv) => ix.kv.unlink(hit.depth),
                (None, TableKind::Extent) => ix.extents.unlink(hit.depth),
            }
        });
    }

    pub(super) fn lookup_kv(&mut self, key: &[u8]) -> Result<Option<KvRecord>, HalError> {
        check_key(key)?;
        if self.index_ready() {
            let found = self.index.index.as_ref().unwrap().get(key).copied();
            return found.map(|rec| self.checked_kv(rec)).transpose();
        }
        Ok(self.walk_kv(key)?.map(|(_, rec)| rec))
    }

    pub fn extent_containing(&mut self, block: u64) -> Result<Option<ExtentEntry>, HalError> {
        if self.index_ready() {
            return Ok(self.index.index.as_ref().unwrap().extent_containing(block).copied());
        }
        self.walk_extent_containing(block)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::crc32_ieee;
    use crate::store::{
        rd64, workspace_len, wr16, wr32, wr64, B, EXTENT_KIND_JIT_CACHE, EXTENT_LEN, KV_LEN,
        TABLE_CRC_AT, TABLE_HDR_LEN,
    };
    use alloc::{format, vec};

    const BLOCKS: usize = 320;
    const WORKSPACE: usize = workspace_len(BLOCKS as u64);

    #[derive(Clone)]
    struct Disk {
        bytes: Vec<u8>,
        writes_before_failure: Option<usize>,
        fail_next_read: bool,
    }

    impl BlockDevice for Disk {
        fn block_count(&self) -> u64 { (self.bytes.len() / B) as u64 }

        fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
            if core::mem::take(&mut self.fail_next_read) { return Err(HalError::Io); }
            buf.copy_from_slice(&self.bytes[start as usize * B..][..buf.len()]);
            Ok(())
        }

        fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), HalError> {
            if let Some(left) = self.writes_before_failure.take() {
                if left == 0 { return Err(HalError::Io); }
                self.writes_before_failure = Some(left - 1);
            }
            self.bytes[start as usize * B..][..buf.len()].copy_from_slice(buf);
            Ok(())
        }

        fn flush(&mut self) -> Result<(), HalError> { Ok(()) }
    }

    fn formatted(ws: &mut [u8]) -> Store<'_, Disk> {
        let disk = Disk { bytes: vec![0; BLOCKS * B], writes_before_failure: None, fail_next_read: false };
        Store::format(disk, ws).unwrap()
    }

    fn mount_twins<'a>(disk: Disk, a: &'a mut [u8], b: &'a mut [u8]) -> (Store<'a, Disk>, Store<'a, Disk>) {
        let mut indexed = Store::mount(disk.clone(), a).unwrap();
        indexed.enable_index();
        (indexed, Store::mount(disk, b).unwrap())
    }

    fn listing(s: &mut Store<'_, Disk>, prefix: &[u8]) -> (Result<(), HalError>, Vec<KvRecord>) {
        let mut items = Vec::new();
        let result = s.for_each_kv(prefix, |rec| items.push(*rec));
        (result, items)
    }

    fn extent_list(s: &mut Store<'_, Disk>) -> (Result<(), HalError>, Vec<ExtentEntry>) {
        let mut items = Vec::new();
        let result = s.for_each_extent(|e| items.push(*e));
        (result, items)
    }

    #[test]
    fn index_lookups_match_unindexed_store_over_random_ops() {
        let (mut wa, mut wb) = ([0; WORKSPACE], [0; WORKSPACE]);
        let (mut a, mut b) = (formatted(&mut wa), formatted(&mut wb));
        a.enable_index();
        let prefixes: [&[u8]; 4] = [b"", b"/a", b"/a/b", b"/zz"];
        let keys: Vec<_> = (0..40).map(|i| {
            let prefix = ["/c", "/a", "/a/b", "/zz"][i % 4];
            format!("{prefix}/{i}").into_bytes()
        }).collect();
        let mut seed = 0xACED_1055u32;
        let mut random = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as usize
        };
        let mut payload = vec![0; 20 << 10];
        let (mut out_a, mut out_b) = (payload.clone(), payload.clone());
        let mut injected_errors = 0;
        for step in 0..1000 {
            let key = &keys[random() % keys.len()];
            let len = match step % 31 {
                0 => 0,
                1 => payload.len(),
                _ => random() % (payload.len() + 1),
            };
            let data = &mut payload[..len];
            data.fill(random() as u8);
            let id = (random() % 16) as u64;
            let op = random() % 8;
            let fail_after = random() % 2;
            let apply = |s: &mut Store<'_, Disk>| match op {
                0 | 1 => s.put_kv(key, data),
                2 => s.delete_kv(key),
                3 => s.stage_put_kv(key, data).map(|()| s.abort()),
                4 => s.stage_put_kv(key, data).and_then(|()| s.commit()),
                5 => s.alloc_extent(id, len as u64, false, EXTENT_KIND_JIT_CACHE).map(|_| ()),
                6 => s.free_extent(id),
                _ => {
                    // Fail either the payload write or a table write, before commit.
                    s.device().writes_before_failure = Some(fail_after);
                    let result = s.stage_put_kv(key, if data.is_empty() { b"x" } else { data });
                    s.device().writes_before_failure = None;
                    result
                }
            };
            let result = apply(&mut a);
            assert_eq!(result, apply(&mut b), "operation {op} at step {step}");
            if op == 7 && result == Err(HalError::Io) { injected_errors += 1; }
            assert_eq!(a.superblock(), b.superblock());
            assert_eq!(a.stat_kv(key), b.stat_kv(key));
            let value = a.get_kv(key, &mut out_a);
            assert_eq!(value, b.get_kv(key, &mut out_b));
            if let Ok(n) = value { assert_eq!(out_a[..n], out_b[..n]); }
            for prefix in prefixes { assert_eq!(listing(&mut a, prefix), listing(&mut b, prefix)); }
            assert_eq!(a.find_extent(id), b.find_extent(id));
            let extents = extent_list(&mut a);
            assert_eq!(extents, extent_list(&mut b));
            let block = if step % 2 == 0 && !extents.1.is_empty() {
                let e = &extents.1[random() % extents.1.len()];
                e.start_block + random() as u64 % e.block_count
            } else {
                (random() % BLOCKS) as u64
            };
            assert_eq!(a.extent_containing(block), b.extent_containing(block));
        }
        assert!(injected_errors > 0);
        assert_eq!(a.index_stats().builds, 1);
        assert!(a.into_device().bytes == b.into_device().bytes);
    }

    /// The index against a fresh one of the same tables: records, order, places and hash entries.
    fn assert_current(s: &mut Store<'_, Disk>) {
        let fresh = s.build_index().unwrap();
        let ix = s.index.index.as_ref().unwrap();
        assert!(ix.matches(fresh.generation, s.kv_root, s.extent_root));
        assert_eq!(ix.by_hash.len, ix.kv.iter().count());
        assert_eq!(ix.kv.iter().count(), fresh.kv.iter().count());
        for (got, want) in ix.kv.iter().zip(fresh.kv.iter()) {
            assert_eq!(got, want);
            let place = |ix: &StoreIndex| ix.find_kv(want.key()).map(|(hit, _)| (hit.depth, hit.block, hit.slot, hit.next));
            assert!(place(ix).is_some() && place(ix) == place(&fresh));
        }
        assert!(ix.extents.iter().eq(fresh.extents.iter()));
        for e in fresh.extents.iter() {
            let place = |ix: &StoreIndex| ix.find_extent(e.id).map(|(hit, _)| (hit.depth, hit.block, hit.slot, hit.next));
            assert!(place(ix).is_some() && place(ix) == place(&fresh));
        }
    }

    #[test]
    fn staged_groups_keep_the_index_of_a_long_chain_current() {
        let (mut wa, mut wb) = ([0; WORKSPACE], [0; WORKSPACE]);
        let (mut a, mut b) = (formatted(&mut wa), formatted(&mut wb));
        a.enable_index();
        let mut seed = 0x51ED_270Bu32;
        let mut random = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as usize % n
        };
        let (mut longest, mut aborted) = (0, 0);
        for group in 0..480 {
            // Alternate growing and shrinking, so blocks are chained, emptied and unlinked.
            let deletes = if group / 120 % 2 == 0 { 2 } else { 17 };
            for _ in 0..1 + random(5) {
                let (key, op, id) = (format!("/k/{}", random(110)).into_bytes(), random(20), random(6) as u64);
                let apply = |s: &mut Store<'_, Disk>| match op {
                    19 => s.stage_alloc_extent(id, 1, false, EXTENT_KIND_JIT_CACHE).map(|_| ()),
                    18 => s.stage_free_extent(id),
                    op if op < deletes => s.stage_delete_kv(&key),
                    op => s.stage_put_kv(&key, &key[..op % 2]),
                };
                let result = apply(&mut a);
                assert_eq!(result, apply(&mut b));
                if result.is_err() { aborted += 1; }
                assert_current(&mut a);
            }
            if random(4) == 0 {
                a.abort();
                b.abort();
            } else {
                assert_eq!(a.commit(), b.commit());
            }
            assert_current(&mut a);
            assert_eq!(listing(&mut a, b""), listing(&mut b, b""));
            longest = longest.max(a.index.index.as_ref().unwrap().kv.links.len());
        }
        assert!(longest >= 5 && aborted > 0, "{longest} blocks, {aborted} rolled back");
        assert_eq!((a.index_stats().builds, a.index_stats().walks), (1, 0));
        assert!(a.into_device().bytes == b.into_device().bytes, "the index changes no write");
    }

    #[test]
    fn index_serves_a_transaction_and_reverts_on_abort() {
        let mut ws = [0; WORKSPACE];
        let mut s = formatted(&mut ws);
        s.put_kv(b"/k", b"v1").unwrap();
        s.enable_index();
        let committed = s.stat_kv(b"/k").unwrap().unwrap();
        let before = s.index_stats();
        s.stage_put_kv(b"/k", b"value two").unwrap();
        let staged = s.stat_kv(b"/k").unwrap().unwrap();
        assert_eq!(staged.byte_len, 9);
        assert_eq!(listing(&mut s, b"/k"), (Ok(()), vec![staged]));
        s.abort();
        assert_eq!(s.stat_kv(b"/k"), Ok(Some(committed)));
        assert_eq!(listing(&mut s, b""), (Ok(()), vec![committed]));
        // The stage's own lookup, two in the transaction and two after it.
        assert_eq!(s.index_stats(), StoreIndexStats { hits: before.hits + 5, ..before });
    }

    #[test]
    fn index_is_built_once_and_follows_commits() {
        let mut ws = [0; WORKSPACE];
        let mut s = formatted(&mut ws);
        s.put_kv(b"/k", b"one").unwrap();
        s.enable_index();
        let first = s.stat_kv(b"/k").unwrap().unwrap();
        assert_eq!(s.index_stats().builds, 1);
        for _ in 0..100 { assert_eq!(s.stat_kv(b"/k"), Ok(Some(first))); }
        assert_eq!((s.index_stats().builds, s.index_stats().hits), (1, 100));
        s.put_kv(b"/k", b"second").unwrap();
        s.put_kv(b"/other", b"key").unwrap();
        assert_eq!(s.stat_kv(b"/k").unwrap().unwrap().byte_len, 6);
        assert_eq!(s.stat_kv(b"/other").unwrap().unwrap().byte_len, 3);
        // The only walk is the put from before the index was on.
        assert_eq!(s.index_stats(), StoreIndexStats { builds: 1, hits: 104, walks: 1, build_failures: 0 });

        s.forget_index();
        s.device().fail_next_read = true;
        let before = s.index_stats();
        assert_eq!(s.extent_containing(0), Ok(None));
        assert_eq!(s.index_stats(), StoreIndexStats { walks: before.walks + 1, ..before });
        assert_eq!(s.stat_kv(b"/k").unwrap().unwrap().byte_len, 6);
        assert_eq!(s.index_stats().builds, 2, "transient I/O is retried");
    }

    #[test]
    fn index_corrupt_chain_falls_back_with_same_errors() {
        let (mut wa, mut wb) = ([0; WORKSPACE], [0; WORKSPACE]);
        let mut s = formatted(&mut wa);
        let keys: Vec<_> = (0..40).map(|i| format!("/key/{i}").into_bytes()).collect();
        for key in &keys { s.stage_put_kv(key, b"v").unwrap(); }
        s.commit().unwrap();
        let root = s.kv_root as usize * B;
        let mut disk = s.into_device();
        let second = rd64(&disk.bytes, root) as usize;
        assert_ne!(second, 0);
        disk.bytes[second * B + TABLE_HDR_LEN] ^= 1;
        let (mut a, mut b) = mount_twins(disk, &mut wa, &mut wb);
        let (mut good, mut corrupt) = (0, 0);
        for key in keys.iter().cycle().take(200) {
            let result = a.stat_kv(key);
            assert_eq!(result, b.stat_kv(key));
            match result {
                Ok(Some(_)) => good += 1,
                Err(HalError::Corrupt) => corrupt += 1,
                other => panic!("unexpected lookup {other:?}"),
            }
        }
        assert!(good > 0 && corrupt > 0);
        assert_eq!(a.index_stats(), StoreIndexStats { walks: 200, build_failures: 1, ..Default::default() });
        assert_eq!(listing(&mut a, b""), listing(&mut b, b""), "partial listing and error");
        a.forget_index();
        assert_eq!(a.stat_kv(&keys[0]), Err(HalError::Corrupt));
        assert_eq!(a.index_stats().build_failures, 2);
    }

    #[test]
    fn index_survives_failed_superblock_write() {
        let (mut wa, mut wb) = ([0; WORKSPACE], [0; WORKSPACE]);
        let mut s = formatted(&mut wa);
        s.put_kv(b"/k", b"committed").unwrap();
        let (mut a, mut b) = mount_twins(s.into_device(), &mut wa, &mut wb);
        let generation = a.superblock().generation;
        let committed = a.stat_kv(b"/k").unwrap();
        for s in [&mut a, &mut b] {
            s.stage_put_kv(b"/k", b"new").unwrap();
            s.device().writes_before_failure = Some(1); // bitmap succeeds, superblock fails
            assert_eq!(s.commit(), Err(HalError::Io));
            assert_eq!(s.superblock().generation, generation);
            assert_eq!(s.stat_kv(b"/k"), Ok(committed));
            let mut out = [0; 9];
            assert_eq!(s.get_kv(b"/k", &mut out), Ok(out.len()));
            assert_eq!(&out, b"committed");
        }
        assert_eq!(a.index_stats().builds, 1);
    }

    fn seal_table(table: &mut [u8]) {
        wr32(table, TABLE_CRC_AT, 0);
        let crc = crc32_ieee(table);
        wr32(table, TABLE_CRC_AT, crc);
    }

    #[test]
    fn extent_containing_takes_last_match_in_chain_order() {
        let (mut wa, mut wb) = ([0; WORKSPACE], [0; WORKSPACE]);
        let mut s = formatted(&mut wa);
        for id in 1..=3 {
            s.alloc_extent(id, (3 * B) as u64, false, EXTENT_KIND_JIT_CACHE).unwrap();
            s.put_kv(&[id as u8], b"gap").unwrap();
        }
        s.enable_index();
        let (result, extents) = extent_list(&mut s);
        result.unwrap();
        assert_eq!(extents.len(), 3);
        for e in &extents {
            for offset in [0, e.block_count / 2, e.block_count - 1] {
                assert_eq!(s.extent_containing(e.start_block + offset), Ok(Some(*e)));
            }
            assert_eq!(s.extent_containing(e.start_block + e.block_count), Ok(None));
        }
        // Make a CRC-valid overlapping entry to distinguish first and last match.
        let root = s.extent_root as usize * B;
        let mut disk = s.into_device();
        let table = &mut disk.bytes[root..root + B];
        let start = extents[0].start_block;
        wr64(table, TABLE_HDR_LEN + 2 * EXTENT_LEN + 8, start);
        seal_table(table);
        let (mut a, mut b) = mount_twins(disk, &mut wa, &mut wb);
        let last = ExtentEntry { start_block: start, ..extents[2] };
        for s in [&mut a, &mut b] {
            assert_eq!(s.extent_containing(start), Ok(Some(last)));
            assert_eq!(s.extent_containing(u64::MAX), Ok(None));
        }
    }

    #[test]
    fn index_matches_stored_key_lengths_and_equal_hashes_in_chain_order() {
        let (mut wa, mut wb) = ([0; WORKSPACE], [0; WORKSPACE]);
        let mut s = formatted(&mut wa);
        let key = [b'k'; STORE_MAX_KEY_LEN];
        for (i, k) in [key.as_slice(), b"collision", b"first", b"duplicate"].into_iter().enumerate() {
            s.stage_put_kv(k, &[i as u8]).unwrap();
        }
        s.commit().unwrap();
        let root = s.kv_root as usize * B;
        let mut disk = s.into_device();
        let table = &mut disk.bytes[root..root + B];
        for i in 0..4 {
            let rec = &mut table[TABLE_HDR_LEN + i * KV_LEN..][..KV_LEN];
            wr64(rec, 0, fnv1a64(&key));
            wr16(rec, 8, (key.len() + usize::from(i == 0)) as u16);
            if i != 1 { rec[32..].copy_from_slice(&key); }
        }
        seal_table(table);
        let (mut a, mut b) = mount_twins(disk, &mut wa, &mut wb);
        for s in [&mut a, &mut b] {
            let mut out = [0];
            assert_eq!(s.get_kv(&key, &mut out), Ok(1));
            assert_eq!(out, [2], "skip bad length and colliding bytes, take first exact match");
            assert_eq!(s.stat_kv(b""), Err(HalError::InvalidArg));
            assert_eq!(s.stat_kv(&[b'k'; STORE_MAX_KEY_LEN + 1]), Err(HalError::InvalidArg));
        }
        let listed = listing(&mut a, &key);
        assert_eq!(listed, listing(&mut b, &key));
        assert_eq!(listed.1.len(), 3, "prefix listing uses the clamped key");
    }
}
