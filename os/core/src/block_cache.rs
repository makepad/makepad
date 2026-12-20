//! Segmented write-through cache for store metadata and small reads.
#![forbid(unsafe_code)]

use alloc::{boxed::Box, vec::Vec};
use crate::hal::HalError;
use crate::store::{BlockDevice, STORE_BLOCK_SIZE as B};

pub const CACHE_SLAB_BYTES: usize = 1 << 20;
pub const CACHE_WAYS: usize = 8;
pub const CACHE_INSERT_MAX_BYTES: usize = 64 << 10;
const EMPTY: u64 = u64::MAX;
const BLOCKS_PER_SLAB: usize = CACHE_SLAB_BYTES / B;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub bypass_reads: u64,
    pub write_throughs: u64,
    /// Number of resident blocks discarded by invalidation.
    pub invalidations: u64,
    pub capacity_blocks: usize,
}

pub struct CachedBlockDevice<D: BlockDevice> {
    dev: D,
    slabs: Vec<Option<Box<[u8]>>>,
    #[cfg(test)]
    fail_slab_alloc: bool,
    tag: Box<[u64]>,
    stamp: Box<[u64]>,
    sets: usize,
    insert_max: usize,
    drop_all_on_error: bool,
    stats: CacheStats,
}

fn filled<T: Copy>(len: usize, value: T) -> Option<Box<[T]>> {
    let mut v = Vec::new();
    v.try_reserve_exact(len).ok()?;
    v.resize(len, value);
    Some(v.into_boxed_slice())
}

impl<D: BlockDevice> CachedBlockDevice<D> {
    pub fn new(dev: D, budget_bytes: usize, drop_all_on_error: bool) -> Self {
        let num_slabs = budget_bytes / CACHE_SLAB_BYTES;
        let blocks = num_slabs * BLOCKS_PER_SLAB;
        let metadata = (|| {
            let mut slabs = Vec::new();
            slabs.try_reserve_exact(num_slabs).ok()?;
            slabs.resize_with(num_slabs, || None);
            Some((slabs, filled(blocks, EMPTY)?, filled(blocks, 0)?))
        })();
        let (slabs, tag, stamp) = metadata.unwrap_or_default();
        let capacity_blocks = tag.len();
        Self { dev, slabs, tag, stamp, sets: capacity_blocks / CACHE_WAYS, drop_all_on_error,
            #[cfg(test)]
            fail_slab_alloc: false,
            insert_max: CACHE_INSERT_MAX_BYTES, stats: CacheStats { capacity_blocks, ..Default::default() } }
    }

    pub fn inner(&self) -> &D { &self.dev }
    /// Borrow the underlying device for out-of-band controller operations (e.g. boot-control
    /// partitions outside the store). Callers that mutate blocks cached here must invalidate.
    pub fn inner_mut(&mut self) -> &mut D { &mut self.dev }
    pub fn into_inner(self) -> D { self.dev }
    pub fn stats(&self) -> CacheStats { self.stats }
    pub fn capacity_bytes(&self) -> usize { self.stats.capacity_blocks * B }
    pub fn allocated_slabs(&self) -> usize { self.slabs.iter().filter(|s| s.is_some()).count() }

    /// Cache transfers up to this size. Larger reads bypass the cache, and larger writes
    /// invalidate only the blocks they overwrite.
    pub fn with_insert_max_bytes(mut self, bytes: usize) -> Self {
        self.insert_max = bytes;
        self
    }

    pub fn insert_max_bytes(&self) -> usize { self.insert_max }

    /// Runs `f` on the inner device to change its transfer mode, then drops every cached block.
    pub fn reconfigure_inner<R>(&mut self, f: impl FnOnce(&mut D) -> R) -> R {
        let result = f(&mut self.dev);
        self.invalidate_all();
        result
    }

    pub fn invalidate_all(&mut self) {
        self.stats.invalidations += self.tag.iter().filter(|&&t| t != EMPTY).count() as u64;
        self.tag.fill(EMPTY);
        self.stamp.fill(0);
    }

    fn validate(&self, start: u64, len: usize) -> Result<(), HalError> {
        if len % B != 0 || start.checked_add((len / B) as u64).is_none_or(|end| end > self.dev.block_count()) {
            return Err(HalError::InvalidArg);
        }
        Ok(())
    }

    fn ways(&self, block: u64) -> core::ops::Range<usize> {
        let base = (block % self.sets as u64) as usize * CACHE_WAYS;
        base..base + CACHE_WAYS
    }

    fn lookup(&self, block: u64) -> Option<usize> {
        self.ways(block).find(|&slot| self.tag[slot] == block)
    }

    // Within each set, ranks run from 1 (oldest) to CACHE_WAYS (newest).
    // Only the relative ordering matters. Ranks never wrap.
    fn touch(&mut self, slot: usize) {
        let previous = self.stamp[slot];
        let base = slot / CACHE_WAYS * CACHE_WAYS;
        for rank in &mut self.stamp[base..base + CACHE_WAYS] {
            if *rank > previous { *rank -= 1; }
        }
        self.stamp[slot] = CACHE_WAYS as u64;
    }

    fn bytes(&mut self, slot: usize) -> &mut [u8] {
        let off = slot % BLOCKS_PER_SLAB * B;
        let slab = self.slabs[slot / BLOCKS_PER_SLAB].as_mut().expect("a tagged block owns a slab");
        &mut slab[off..off + B]
    }

    fn allocate_slab(&self) -> Option<Box<[u8]>> {
        #[cfg(test)]
        if self.fail_slab_alloc { return None; }
        filled(CACHE_SLAB_BYTES, 0)
    }

    fn insert(&mut self, block: u64, bytes: &[u8]) {
        let slot = self.ways(block).min_by_key(|&s| (self.tag[s] != EMPTY, self.stamp[s])).unwrap();
        let slab = slot / BLOCKS_PER_SLAB;
        if self.slabs[slab].is_none() {
            let Some(storage) = self.allocate_slab() else { return };
            self.slabs[slab] = Some(storage);
        }
        self.bytes(slot).copy_from_slice(bytes);
        self.tag[slot] = block;
        self.touch(slot);
    }

    fn finish_io(&mut self, result: Result<(), HalError>) -> Result<(), HalError> {
        if result.is_err() && self.drop_all_on_error { self.invalidate_all(); }
        result
    }
}

impl<D: BlockDevice> BlockDevice for CachedBlockDevice<D> {
    fn block_count(&self) -> u64 { self.dev.block_count() }

    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
        self.validate(start, buf.len())?;
        if self.sets == 0 || buf.len() > self.insert_max {
            self.stats.bypass_reads += 1;
            let result = self.dev.read_blocks(start, buf);
            return self.finish_io(result);
        }
        let count = buf.len() / B;
        let mut i = 0;
        while i < count {
            let block = start + i as u64;
            if let Some(slot) = self.lookup(block) {
                buf[i * B..(i + 1) * B].copy_from_slice(self.bytes(slot));
                self.touch(slot);
                self.stats.hits += 1;
                i += 1;
            } else {
                let first = i;
                i += 1;
                while i < count && self.lookup(start + i as u64).is_none() { i += 1; }
                let run = &mut buf[first * B..i * B];
                let result = self.dev.read_blocks(block, run);
                self.finish_io(result)?;
                for (j, bytes) in run.chunks_exact(B).enumerate() { self.insert(block + j as u64, bytes); }
                self.stats.misses += (i - first) as u64;
            }
        }
        Ok(())
    }

    fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), HalError> {
        self.validate(start, buf.len())?;
        if self.sets != 0 {
            for block in start..start + (buf.len() / B) as u64 {
                if let Some(slot) = self.lookup(block) {
                    self.tag[slot] = EMPTY;
                    self.stats.invalidations += 1;
                }
            }
        }
        let result = self.dev.write_blocks(start, buf);
        self.finish_io(result)?;
        self.stats.write_throughs += 1;
        if self.sets != 0 && buf.len() <= self.insert_max {
            for (i, bytes) in buf.chunks_exact(B).enumerate() { self.insert(start + i as u64, bytes); }
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), HalError> {
        let result = self.dev.flush();
        self.finish_io(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use core::cell::Cell;
    use crate::store::{workspace_len, Store};

    struct Disk {
        data: Vec<u8>,
        reads: usize,
        fail: Cell<bool>,
    }

    impl BlockDevice for Disk {
        fn block_count(&self) -> u64 { (self.data.len() / B) as u64 }
        fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
            self.reads += 1;
            if self.fail.replace(false) { return Err(HalError::Io); }
            buf.copy_from_slice(&self.data[start as usize * B..][..buf.len()]);
            Ok(())
        }
        fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), HalError> {
            let fail = self.fail.replace(false);
            let n = if fail { buf.len() / 2 } else { buf.len() };
            self.data[start as usize * B..][..n].copy_from_slice(&buf[..n]);
            if fail { Err(HalError::Io) } else { Ok(()) }
        }
        fn flush(&mut self) -> Result<(), HalError> {
            if self.fail.replace(false) { Err(HalError::Io) } else { Ok(()) }
        }
    }

    fn device(budget: usize, drop_all: bool) -> CachedBlockDevice<Disk> {
        let disk = Disk { data: vec![42; 512 * B], reads: 0, fail: Cell::new(false) };
        CachedBlockDevice::new(disk, budget, drop_all)
    }

    #[test]
    fn cache_lazy_slab_allocates_on_first_insert() {
        let mut c = device(2 * CACHE_SLAB_BYTES, false);
        let mut buf = [0; B];
        assert_eq!(c.capacity_bytes(), 2 * CACHE_SLAB_BYTES);
        assert_eq!(c.allocated_slabs(), 0);
        c.read_blocks(0, &mut buf).unwrap();
        c.read_blocks(1, &mut buf).unwrap();
        assert_eq!(c.allocated_slabs(), 1);
        c.write_blocks((BLOCKS_PER_SLAB / CACHE_WAYS) as u64, &buf).unwrap();
        assert_eq!(c.allocated_slabs(), 2);
    }

    #[test]
    fn cache_lazy_slab_alloc_failure_is_a_miss() {
        let mut c = device(CACHE_SLAB_BYTES, false);
        c.fail_slab_alloc = true;
        let mut buf = [0; B];
        for expected in [42, 17] {
            c.read_blocks(0, &mut buf).unwrap();
            assert_eq!(buf, [expected; B]);
            c.write_blocks(0, &[17; B]).unwrap();
        }
        assert_eq!((c.stats().misses, c.stats().hits, c.inner().reads), (2, 0, 2));
        assert!(c.tag.iter().all(|&t| t == EMPTY));
        assert!(c.stamp.iter().all(|&t| t == 0));
        assert_eq!(c.allocated_slabs(), 0);
        c.fail_slab_alloc = false;
        c.read_blocks(0, &mut buf).unwrap();
        c.read_blocks(0, &mut buf).unwrap();
        assert_eq!((c.allocated_slabs(), c.stats().misses, c.stats().hits), (1, 3, 1));
    }

    #[test]
    fn cache_hits_return_device_bytes() {
        let mut c = device(CACHE_SLAB_BYTES, false);
        let mut buf = [0; 5 * B];
        c.read_blocks(2, &mut buf[..B]).unwrap();
        c.read_blocks(0, &mut buf).unwrap();
        assert_eq!(buf, [42; 5 * B]);
        assert_eq!((c.stats().hits, c.stats().misses, c.inner().reads), (1, 5, 3));
        buf.fill(0);
        c.read_blocks(0, &mut buf).unwrap();
        assert_eq!(buf, [42; 5 * B]);
        assert_eq!(c.inner().reads, 3);
    }

    #[test]
    fn cache_write_through_updates_and_invalidates() {
        let mut c = device(CACHE_SLAB_BYTES, false);
        let mut buf = [0; B];
        c.read_blocks(8, &mut buf).unwrap();
        c.write_blocks(8, &[19; B]).unwrap();
        assert_eq!(&c.inner().data[8 * B..9 * B], &[19; B]);
        c.read_blocks(8, &mut buf).unwrap();
        assert_eq!(buf, [19; B]);
        c.write_blocks(0, &vec![7; CACHE_INSERT_MAX_BYTES + B]).unwrap();
        c.read_blocks(8, &mut buf).unwrap();
        assert_eq!(buf, [7; B]);
        assert_eq!((c.stats().hits, c.stats().invalidations, c.stats().write_throughs), (1, 2, 2));
    }

    #[test]
    fn cache_failed_write_leaves_no_stale_block() {
        let mut c = device(CACHE_SLAB_BYTES, false);
        let mut buf = [0; 2 * B];
        c.read_blocks(0, &mut buf).unwrap();
        c.inner().fail.set(true);
        assert_eq!(c.write_blocks(0, &[17; 2 * B]), Err(HalError::Io));
        c.read_blocks(0, &mut buf).unwrap();
        assert_eq!(&buf[..B], &[17; B]);
        assert_eq!(&buf[B..], &[42; B]);
        assert_eq!(c.stats().hits, 0);
    }

    #[test]
    fn cache_large_reads_bypass_and_do_not_evict() {
        let mut c = device(CACHE_SLAB_BYTES, false);
        let mut buf = vec![0; CACHE_SLAB_BYTES];
        c.read_blocks(0, &mut buf[..B]).unwrap();
        c.read_blocks(256, &mut buf).unwrap();
        c.read_blocks(0, &mut buf[..B]).unwrap();
        assert_eq!((c.stats().hits, c.stats().misses, c.stats().bypass_reads), (1, 1, 1));
    }

    #[test]
    fn cache_lru_eviction_within_set() {
        let mut c = device(CACHE_SLAB_BYTES, false);
        let mut buf = [0; B];
        for i in 0..CACHE_WAYS { c.read_blocks((i * c.sets) as u64, &mut buf).unwrap(); }
        c.read_blocks(0, &mut buf).unwrap();
        c.read_blocks((CACHE_WAYS * c.sets) as u64, &mut buf).unwrap();
        c.read_blocks(0, &mut buf).unwrap();
        c.read_blocks(c.sets as u64, &mut buf).unwrap();
        assert_eq!((c.stats().hits, c.stats().misses), (2, CACHE_WAYS as u64 + 2));
    }

    #[test]
    fn cache_zero_budget_is_passthrough() {
        let mut c = device(0, false);
        assert_eq!(c.capacity_bytes(), 0);
        c.write_blocks(0, &[13; B]).unwrap();
        let mut buf = [0; B];
        c.read_blocks(0, &mut buf).unwrap();
        assert_eq!(buf, [13; B]);
        assert_eq!((c.stats().hits, c.stats().bypass_reads), (0, 1));
        assert_eq!(c.read_blocks(u64::MAX, &mut buf), Err(HalError::InvalidArg));
        assert_eq!(c.write_blocks(0, &buf[..1]), Err(HalError::InvalidArg));
        assert_eq!(c.write_blocks(c.block_count() + 1, &[]), Err(HalError::InvalidArg));
        assert_eq!(c.read_blocks(c.block_count(), &mut []), Ok(()));
    }

    #[test]
    fn cache_drop_all_on_error() {
        let mut c = device(CACHE_SLAB_BYTES, true);
        let mut buf = vec![0; CACHE_INSERT_MAX_BYTES + B];
        for op in 0..4 {
            c.read_blocks(0, &mut buf[..B]).unwrap();
            c.inner().fail.set(true);
            let result = match op {
                0 => c.read_blocks(1, &mut buf[..B]),
                1 => c.read_blocks(1, &mut buf),
                2 => c.write_blocks(1, &buf),
                _ => c.flush(),
            };
            assert_eq!(result, Err(HalError::Io));
            assert_eq!(c.stats().invalidations, op + 1);
        }
        assert_eq!(c.stats().hits, 0);
    }

    #[test]
    fn cache_differential_random_ops() {
        let mut c = device(CACHE_SLAB_BYTES, false);
        let mut model = c.inner().data.clone();
        let mut buf = vec![0; 24 * B];
        let mut seed = 49u32;
        let mut random = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as usize
        };
        for _ in 0..3000 {
            let n = 1 + random() % 24;
            let block = random() % (513 - n);
            let bytes = &mut buf[..n * B];
            let expected = &mut model[block * B..(block + n) * B];
            if random() % 2 == 0 {
                c.read_blocks(block as u64, bytes).unwrap();
                assert_eq!(bytes, expected);
            } else {
                bytes.fill(random() as u8);
                let fail = random() % 9 == 0;
                c.inner().fail.set(fail);
                assert_eq!(c.write_blocks(block as u64, bytes), if fail { Err(HalError::Io) } else { Ok(()) });
                let written = if fail { bytes.len() / 2 } else { bytes.len() };
                expected[..written].copy_from_slice(&bytes[..written]);
            }
        }
        assert_eq!(c.inner().data, model);
    }

    #[test]
    fn cache_large_reads_insert_when_configured() {
        let mut c = device(2 * CACHE_SLAB_BYTES, false).with_insert_max_bytes(512 << 10);
        assert_eq!(c.insert_max_bytes(), 128 * B);
        for (i, block) in c.dev.data.chunks_exact_mut(B).enumerate() { block.fill(i as u8); }
        let mut buf = vec![0; 128 * B];
        c.read_blocks(0, &mut buf).unwrap();
        assert_eq!((c.stats().misses, c.inner().reads), (128, 1));
        assert_eq!(buf, c.inner().data[..buf.len()]);
        buf.fill(0);
        c.read_blocks(0, &mut buf).unwrap();
        assert_eq!(buf, c.inner().data[..buf.len()]);
        assert_eq!((c.stats().hits, c.stats().misses, c.inner().reads), (128, 128, 1));
    }

    #[test]
    fn cache_large_read_miss_run_is_one_device_read() {
        let mut c = device(2 * CACHE_SLAB_BYTES, false).with_insert_max_bytes(512 << 10);
        let mut buf = vec![0; 128 * B];
        for at in [10, 20] { c.read_blocks(at, &mut buf[..B]).unwrap(); }
        let reads = c.inner().reads;
        c.read_blocks(0, &mut buf).unwrap();
        assert_eq!((c.inner().reads - reads, c.stats().hits, c.stats().misses), (3, 2, 128));
        assert_eq!(buf, c.inner().data[..buf.len()]);
    }

    #[test]
    fn cache_large_write_invalidates_and_reinserts() {
        let mut c = device(2 * CACHE_SLAB_BYTES, false).with_insert_max_bytes(512 << 10);
        let mut model = c.inner().data.clone();
        let mut buf = vec![0; 128 * B];
        c.read_blocks(0, &mut buf).unwrap();
        let start = 64 * B;
        let data = vec![71; buf.len()];
        c.write_blocks(64, &data).unwrap();
        model[start..start + data.len()].copy_from_slice(&data);
        assert_eq!(c.stats().invalidations, 64);
        c.read_blocks(0, &mut buf).unwrap();
        assert_eq!(buf, model[..buf.len()]);
        c.read_blocks(64, &mut buf).unwrap();
        assert_eq!(buf, model[start..start + buf.len()]);
        assert_eq!(c.stats().hits, 256);

        c.inner().fail.set(true);
        let data = vec![19; buf.len()];
        assert_eq!(c.write_blocks(64, &data), Err(HalError::Io));
        model[start..start + data.len() / 2].copy_from_slice(&data[..data.len() / 2]);
        let before = c.stats();
        c.read_blocks(64, &mut buf).unwrap();
        assert_eq!(buf, model[start..start + buf.len()]);
        assert_eq!((c.stats().hits - before.hits, c.stats().misses - before.misses), (0, 128));
    }

    #[test]
    fn cache_reads_above_insert_max_still_bypass() {
        let mut c = device(2 * CACHE_SLAB_BYTES, false).with_insert_max_bytes(512 << 10);
        let mut buf = vec![0; 1 << 20];
        c.read_blocks(0, &mut buf).unwrap();
        c.read_blocks(0, &mut buf[..B]).unwrap();
        assert_eq!((c.stats().bypass_reads, c.stats().misses, c.stats().hits, c.inner().reads), (1, 1, 0, 2));
    }

    #[test]
    fn cache_differential_random_ops_large_insert_max() {
        let mut c = device(CACHE_SLAB_BYTES, false).with_insert_max_bytes(96 << 10);
        let mut model = c.inner().data.clone();
        let mut buf = vec![0; 64 * B];
        let mut seed = 0x517C_C1B7u32;
        let mut random = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as usize
        };
        for _ in 0..1000 {
            let count = 1 + random() % 64;
            let at = random() % (model.len() / B - count + 1);
            let bytes = &mut buf[..count * B];
            let expected = &mut model[at * B..(at + count) * B];
            match random() % 3 {
                0 => {
                    bytes.fill(random() as u8);
                    let fail = random() % 5 == 0;
                    c.inner().fail.set(fail);
                    assert_eq!(c.write_blocks(at as u64, bytes), if fail { Err(HalError::Io) } else { Ok(()) });
                    let n = if fail { bytes.len() / 2 } else { bytes.len() };
                    expected[..n].copy_from_slice(&bytes[..n]);
                }
                _ => {
                    c.read_blocks(at as u64, bytes).unwrap();
                    assert_eq!(bytes, expected);
                }
            }
        }
        assert_eq!(c.inner().data, model);
    }

    #[test]
    fn reconfigure_inner_drops_every_cached_block() {
        let mut c = device(CACHE_SLAB_BYTES, false);
        let mut buf = [0; 3 * B];
        c.read_blocks(9, &mut buf).unwrap();
        c.read_blocks(10, &mut buf[..B]).unwrap();
        let before = c.stats();
        let count = c.reconfigure_inner(|d| {
            d.data.fill(7);
            d.block_count()
        });
        assert_eq!(count, c.block_count());
        assert_eq!(c.stats().invalidations - before.invalidations, 3);
        c.read_blocks(9, &mut buf).unwrap();
        assert_eq!(buf, [7; 3 * B]);
        assert_eq!(c.stats().misses - before.misses, 3);
    }

    #[test]
    fn store_over_cached_device_roundtrips() {
        let c = device(CACHE_SLAB_BYTES, false);
        let mut ws = vec![0; workspace_len(c.block_count())];
        let mut store = Store::format(c, &mut ws).unwrap();
        store.put_kv(b"/v", b"persistent").unwrap();
        let mut c = store.into_device();
        c.invalidate_all();
        let mut store = Store::mount(c, &mut ws).unwrap();
        let mut buf = [0; 10];
        assert_eq!(store.get_kv(b"/v", &mut buf), Ok(10));
        assert_eq!(&buf, b"persistent");
    }
}
