//! Read index for the committed KV and extent tables.
#![forbid(unsafe_code)]

use alloc::vec::Vec;
use super::{
    check_key, fnv1a64, BlockDevice, ExtentEntry, HalError, KvRecord, Store, EXTENT_TABLE,
    KV_TABLE, STORE_MAX_KEY_LEN,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StoreIndexStats {
    pub builds: u64,
    pub build_failures: u64,
    pub hits: u64,
    pub walks: u64,
}

/// Live records of the committed generation, in the order visited by the table walk.
pub struct StoreIndex {
    generation: u64,
    kv_root: u64,
    extent_root: u64,
    kv: Vec<KvRecord>,
    /// Sorting by stored hash and then position preserves chain order among equal hashes.
    by_hash: Vec<(u64, u32)>,
    extents: Vec<ExtentEntry>,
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
        (self.generation, self.kv_root, self.extent_root) == (g, kr, er)
    }

    /// First record in chain order with the same stored hash, key length and bytes.
    pub fn get(&self, key: &[u8]) -> Option<&KvRecord> {
        if key.len() > STORE_MAX_KEY_LEN { return None; }
        let hash = fnv1a64(key);
        let first = self.by_hash.partition_point(|&(h, _)| h < hash);
        for &(h, i) in &self.by_hash[first..] {
            if h != hash { break; }
            let rec = &self.kv[i as usize];
            if rec.key_hash == hash && usize::from(rec.key_len) == key.len() && &rec.key[..key.len()] == key {
                return Some(rec);
            }
        }
        None
    }

    pub fn kv(&self) -> &[KvRecord] { &self.kv }
    pub fn extents(&self) -> &[ExtentEntry] { &self.extents }

    pub fn extent_by_id(&self, id: u64) -> Option<&ExtentEntry> {
        self.extents.iter().find(|e| e.id == id)
    }

    /// Last containing extent in chain order, including when records overlap.
    pub fn extent_containing(&self, block: u64) -> Option<&ExtentEntry> {
        self.extents.iter().rev().find(|e| block.checked_sub(e.start_block).is_some_and(|rel| rel < e.block_count))
    }
}

impl<'a, D: BlockDevice> Store<'a, D> {
    /// Build the committed generation's index on its first lookup.
    pub fn enable_index(&mut self) { self.index.on = true; }

    /// Drop the index and its failure marker after reconfiguring the device.
    pub fn forget_index(&mut self) {
        self.index.index = None;
        self.index.failed_generation = None;
    }

    pub fn index_stats(&self) -> StoreIndexStats { self.index.stats }

    pub(super) fn index_ready(&mut self) -> bool {
        if !self.index.on || self.dirty {
            self.index.stats.walks += 1;
            return false;
        }
        let g = self.sb.generation;
        if self.index.index.as_ref().is_some_and(|ix| ix.matches(g, self.kv_root, self.extent_root)) {
            self.index.stats.hits += 1;
            return true;
        }
        if self.index.failed_generation == Some(g) {
            self.index.stats.walks += 1;
            return false;
        }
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
                self.index.stats.walks += 1;
                false
            }
        }
    }

    fn build_index(&mut self) -> Result<StoreIndex, HalError> {
        let mut kv = Vec::new();
        // A visitor stops early only if it cannot append the record.
        let stopped = self.table_find(&KV_TABLE, self.kv_root, |rec| {
            if kv.len() >= u32::MAX as usize || kv.try_reserve(1).is_err() { return true; }
            kv.push(KvRecord::decode(rec));
            false
        })?;
        if stopped.is_some() { return Err(HalError::OutOfMemory); }

        let mut extents = Vec::new();
        let stopped = self.table_find(&EXTENT_TABLE, self.extent_root, |rec| {
            if extents.try_reserve(1).is_err() { return true; }
            extents.push(ExtentEntry::decode(rec));
            false
        })?;
        if stopped.is_some() { return Err(HalError::OutOfMemory); }

        let mut by_hash = Vec::new();
        by_hash.try_reserve_exact(kv.len()).map_err(|_| HalError::OutOfMemory)?;
        by_hash.extend(kv.iter().enumerate().map(|(i, rec)| (rec.key_hash, i as u32)));
        by_hash.sort_unstable();
        Ok(StoreIndex {
            generation: self.sb.generation, kv_root: self.kv_root, extent_root: self.extent_root,
            kv, by_hash, extents,
        })
    }

    pub(super) fn lookup_kv(&mut self, key: &[u8]) -> Result<Option<KvRecord>, HalError> {
        check_key(key)?;
        if self.index_ready() {
            return Ok(self.index.index.as_ref().unwrap().get(key).copied());
        }
        Ok(self.find_kv(key)?.map(|(_, rec)| rec))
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
    }

    #[test]
    fn index_is_not_used_inside_a_transaction() {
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
        assert_eq!(s.index_stats().walks - before.walks, 2);
        s.abort();
        assert_eq!(s.stat_kv(b"/k"), Ok(Some(committed)));
        assert_eq!(s.index_stats().builds, before.builds);
    }

    #[test]
    fn index_rebuilds_once_per_generation() {
        let mut ws = [0; WORKSPACE];
        let mut s = formatted(&mut ws);
        s.put_kv(b"/k", b"one").unwrap();
        s.enable_index();
        let first = s.stat_kv(b"/k").unwrap().unwrap();
        assert_eq!(s.index_stats().builds, 1);
        for _ in 0..100 { assert_eq!(s.stat_kv(b"/k"), Ok(Some(first))); }
        assert_eq!((s.index_stats().builds, s.index_stats().hits), (1, 100));
        s.put_kv(b"/k", b"second").unwrap();
        assert_eq!(s.stat_kv(b"/k").unwrap().unwrap().byte_len, 6);
        assert_eq!(s.index_stats().builds, 2);

        s.forget_index();
        s.device().fail_next_read = true;
        let before = s.index_stats();
        assert_eq!(s.extent_containing(0), Ok(None));
        assert_eq!(s.index_stats(), StoreIndexStats { walks: before.walks + 1, ..before });
        assert_eq!(s.stat_kv(b"/k").unwrap().unwrap().byte_len, 6);
        assert_eq!(s.index_stats().builds, 3, "transient I/O is retried");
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
