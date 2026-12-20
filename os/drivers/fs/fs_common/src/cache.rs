//! Logical-sector partition slicing and bounded 2–4 MiB O(1) LRU block cache.
#![forbid(unsafe_code)]

pub use crate::{BlockReader, BlockWriter};
use crate::{FsError, CACHE_PAGE_SIZE, DEFAULT_CACHE_BYTES, MAX_CACHE_BYTES, STREAM_BYPASS_THRESHOLD};
use alloc::vec;
use alloc::vec::Vec;

const MIN_CACHE_BYTES: usize = 64 * 1024;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const NULL_IDX: u16 = u16::MAX;
const HASH_EMPTY: u16 = u16::MAX;
const HASH_TOMBSTONE: u16 = u16::MAX - 1;

#[inline]
pub const fn is_valid_sector_size(sector_size: u32) -> bool {
    matches!(sector_size, 512 | 1024 | 2048 | 4096)
}

/// A bounds-checked sub-range `[start_lba .. start_lba + sector_count)` of a `BlockReader`.
#[derive(Clone, Debug)]
pub struct PartitionSlice<B: BlockReader> {
    inner: B,
    start_lba: u64,
    sector_count: u64,
}

impl<B: BlockReader> PartitionSlice<B> {
    pub fn new(inner: B, start_lba: u64, sector_count: u64) -> Result<Self, FsError> {
        let ss = inner.sector_size();
        if !is_valid_sector_size(ss) || sector_count == 0 {
            return Err(FsError::InvalidArg);
        }
        let end = start_lba.checked_add(sector_count).ok_or(FsError::InvalidArg)?;
        if end > inner.sector_count() {
            return Err(FsError::InvalidArg);
        }
        Ok(Self { inner, start_lba, sector_count })
    }

    pub fn start_lba(&self) -> u64 {
        self.start_lba
    }

    pub fn into_inner(self) -> B {
        self.inner
    }

    fn absolute_lba(&self, start_lba: u64, len: usize) -> Result<u64, FsError> {
        let ss = self.inner.sector_size() as usize;
        if len % ss != 0 || (len / ss) as u64 > self.sector_count.saturating_sub(start_lba) {
            return Err(FsError::InvalidArg);
        }
        self.start_lba.checked_add(start_lba).ok_or(FsError::InvalidArg)
    }
}

impl<B: BlockReader> BlockReader for PartitionSlice<B> {
    fn sector_size(&self) -> u32 {
        self.inner.sector_size()
    }

    fn sector_count(&self) -> u64 {
        self.sector_count
    }

    fn read_sectors(&mut self, start_lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        if buf.is_empty() {
            return Ok(());
        }
        let abs = self.absolute_lba(start_lba, buf.len())?;
        self.inner.read_sectors(abs, buf)
    }
}

impl<B: BlockWriter> BlockWriter for PartitionSlice<B> {
    fn write_sectors(&mut self, start_lba: u64, buf: &[u8]) -> Result<(), FsError> {
        if buf.is_empty() {
            return Ok(());
        }
        let abs = self.absolute_lba(start_lba, buf.len())?;
        self.inner.write_sectors(abs, buf)
    }

    fn flush(&mut self) -> Result<(), FsError> {
        self.inner.flush()
    }
}

/// Pure in-memory block device for host tests and synthesized disk images.
#[derive(Clone, Debug)]
pub struct MemBlockReader {
    data: Vec<u8>,
    sector_size: u32,
    read_bytes: u64,
    read_calls: u64,
}

impl MemBlockReader {
    pub fn new(data: Vec<u8>, sector_size: u32) -> Result<Self, FsError> {
        if !is_valid_sector_size(sector_size) || data.is_empty() || data.len() % sector_size as usize != 0 {
            return Err(FsError::InvalidArg);
        }
        Ok(Self { data, sector_size, read_bytes: 0, read_calls: 0 })
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }

    pub fn data_mut(&mut self) -> &mut [u8] {
        &mut self.data
    }

    pub fn read_bytes(&self) -> u64 {
        self.read_bytes
    }

    pub fn read_calls(&self) -> u64 {
        self.read_calls
    }

    pub fn reset_stats(&mut self) {
        self.read_bytes = 0;
        self.read_calls = 0;
    }

    fn bytes(&self, start_lba: u64, len: usize) -> Result<core::ops::Range<usize>, FsError> {
        if len % self.sector_size as usize != 0 {
            return Err(FsError::InvalidArg);
        }
        let start = start_lba.checked_mul(u64::from(self.sector_size))
            .and_then(|v| usize::try_from(v).ok())
            .ok_or(FsError::InvalidArg)?;
        let end = start.checked_add(len).filter(|&v| v <= self.data.len()).ok_or(FsError::InvalidArg)?;
        Ok(start..end)
    }
}

impl BlockReader for MemBlockReader {
    fn sector_size(&self) -> u32 {
        self.sector_size
    }

    fn sector_count(&self) -> u64 {
        (self.data.len() / self.sector_size as usize) as u64
    }

    fn read_sectors(&mut self, start_lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        if buf.is_empty() {
            return Ok(());
        }
        buf.copy_from_slice(&self.data[self.bytes(start_lba, buf.len())?]);
        self.read_bytes = self.read_bytes.saturating_add(buf.len() as u64);
        self.read_calls = self.read_calls.saturating_add(1);
        Ok(())
    }
}

impl BlockWriter for MemBlockReader {
    fn write_sectors(&mut self, start_lba: u64, buf: &[u8]) -> Result<(), FsError> {
        if !buf.is_empty() {
            let range = self.bytes(start_lba, buf.len())?;
            self.data[range].copy_from_slice(buf);
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), FsError> { Ok(()) }
}

#[derive(Clone, Copy)]
struct CacheSlot {
    page_idx: u64,
    valid: bool,
    prev: u16,
    next: u16,
}

/// Bounded O(1) 4 KiB-page LRU block cache with streaming bypass for large sequential reads.
pub struct BlockCache<B: BlockReader> {
    dev: B,
    sector_size: u32,
    sector_count: u64,
    volume_bytes: u64,
    cap_pages: usize,
    used: usize,
    slots: Vec<CacheSlot>,
    pool: Vec<u8>,
    index: Vec<u16>,
    tombstones: usize,
    head: u16,
    tail: u16,
}

#[inline]
fn hash_page(page_idx: u64) -> usize {
    // SplitMix64 finalizer for low collision open-addressing.
    let mut x = page_idx.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    (x ^ (x >> 31)) as usize
}

impl<B: BlockReader> BlockCache<B> {
    pub fn with_default_size(dev: B) -> Result<Self, FsError> {
        Self::new(dev, DEFAULT_CACHE_BYTES)
    }

    pub fn new(dev: B, max_bytes: usize) -> Result<Self, FsError> {
        let sector_size = dev.sector_size();
        let sector_count = dev.sector_count();
        if !is_valid_sector_size(sector_size) || sector_count == 0 {
            return Err(FsError::InvalidArg);
        }
        let volume_bytes = sector_count
            .checked_mul(u64::from(sector_size))
            .ok_or(FsError::InvalidArg)?;

        let clamped = max_bytes.clamp(MIN_CACHE_BYTES, MAX_CACHE_BYTES);
        let cap_pages = clamped / CACHE_PAGE_SIZE;
        let table_len = (cap_pages.next_power_of_two()) * 2;
        let slots = vec![
            CacheSlot {
                page_idx: 0,
                valid: false,
                prev: NULL_IDX,
                next: NULL_IDX,
            };
            cap_pages
        ];
        let pool = vec![0u8; cap_pages * CACHE_PAGE_SIZE];
        let index = vec![HASH_EMPTY; table_len];

        Ok(Self {
            dev,
            sector_size,
            sector_count,
            volume_bytes,
            cap_pages,
            used: 0,
            slots,
            pool,
            index,
            tombstones: 0,
            head: NULL_IDX,
            tail: NULL_IDX,
        })
    }

    pub fn sector_size(&self) -> u32 {
        self.sector_size
    }

    pub fn sector_count(&self) -> u64 {
        self.sector_count
    }

    pub fn volume_bytes(&self) -> u64 {
        self.volume_bytes
    }

    pub fn cap_pages(&self) -> usize {
        self.cap_pages
    }

    pub fn dev(&self) -> &B {
        &self.dev
    }

    pub fn dev_mut(&mut self) -> &mut B {
        &mut self.dev
    }

    pub fn into_inner(self) -> B {
        self.dev
    }

    /// Reads arbitrary unaligned bytes through the bounded 4 KiB LRU metadata cache.
    pub fn read_meta_at(&mut self, byte_off: u64, dst: &mut [u8]) -> Result<(), FsError> {
        let end = byte_off
            .checked_add(dst.len() as u64)
            .ok_or(FsError::InvalidArg)?;
        if end > self.volume_bytes {
            return Err(FsError::InvalidArg);
        }
        if dst.is_empty() {
            return Ok(());
        }

        let mut cur_off = byte_off;
        let mut dst_pos = 0usize;
        while dst_pos < dst.len() {
            let page_idx = cur_off / CACHE_PAGE_SIZE as u64;
            let in_page = (cur_off % CACHE_PAGE_SIZE as u64) as usize;
            let take = (CACHE_PAGE_SIZE - in_page).min(dst.len() - dst_pos);
            let slot_idx = self.fetch_page(page_idx)? as usize;
            let pool_start = slot_idx * CACHE_PAGE_SIZE + in_page;
            dst[dst_pos..dst_pos + take].copy_from_slice(&self.pool[pool_start..pool_start + take]);
            cur_off += take as u64;
            dst_pos += take;
        }
        Ok(())
    }

    /// Allocates and reads `len` bytes through the metadata LRU cache.
    pub fn read_meta_vec(&mut self, byte_off: u64, len: usize) -> Result<Vec<u8>, FsError> {
        let end = byte_off.checked_add(len as u64).ok_or(FsError::InvalidArg)?;
        if end > self.volume_bytes {
            return Err(FsError::InvalidArg);
        }
        let mut buf = vec![0u8; len];
        self.read_meta_at(byte_off, &mut buf)?;
        Ok(buf)
    }

    /// Reads file payload bytes: small reads (`<= 16 KiB`) use the LRU cache; larger reads
    /// stream sector-aligned middle chunks directly from the block device so large files
    /// never evict hot metadata pages.
    pub fn read_data_at(&mut self, byte_off: u64, dst: &mut [u8]) -> Result<(), FsError> {
        let end = byte_off
            .checked_add(dst.len() as u64)
            .ok_or(FsError::InvalidArg)?;
        if end > self.volume_bytes {
            return Err(FsError::InvalidArg);
        }
        if dst.is_empty() {
            return Ok(());
        }
        if dst.len() <= STREAM_BYPASS_THRESHOLD {
            return self.read_meta_at(byte_off, dst);
        }

        let ss = u64::from(self.sector_size);
        let ss_usize = self.sector_size as usize;

        let head_rem = (byte_off % ss) as usize;
        let head_len = if head_rem == 0 {
            0
        } else {
            (ss_usize - head_rem).min(dst.len())
        };
        if head_len > 0 {
            self.read_meta_at(byte_off, &mut dst[..head_len])?;
        }

        let mid_off = byte_off + head_len as u64;
        let rem = dst.len() - head_len;
        let mid_len = (rem / ss_usize) * ss_usize;
        let mut streamed = 0usize;
        while streamed < mid_len {
            let chunk = (mid_len - streamed).min(STREAM_CHUNK_BYTES);
            let lba = (mid_off + streamed as u64) / ss;
            let dst_start = head_len + streamed;
            self.dev.read_sectors(lba, &mut dst[dst_start..dst_start + chunk])?;
            streamed += chunk;
        }

        let tail_start = head_len + mid_len;
        if tail_start < dst.len() {
            self.read_meta_at(byte_off + tail_start as u64, &mut dst[tail_start..])?;
        }
        Ok(())
    }

    fn fetch_page(&mut self, page_idx: u64) -> Result<u16, FsError> {
        if let Some(slot_idx) = self.hash_lookup(page_idx) {
            self.promote_to_head(slot_idx);
            return Ok(slot_idx);
        }

        let page_byte_start = page_idx
            .checked_mul(CACHE_PAGE_SIZE as u64)
            .ok_or(FsError::InvalidArg)?;
        if page_byte_start >= self.volume_bytes {
            return Err(FsError::InvalidArg);
        }
        let remaining_vol = self.volume_bytes - page_byte_start;
        let to_read = (remaining_vol.min(CACHE_PAGE_SIZE as u64)) as usize;
        let start_lba = page_byte_start / u64::from(self.sector_size);

        // Choose a slot (fresh slot while under cap, otherwise evict LRU tail).
        let (slot_idx, allocated_new) = if self.used < self.cap_pages {
            (self.used as u16, true)
        } else {
            let victim = self.tail;
            self.unlink(victim);
            if self.slots[victim as usize].valid {
                let old_page = self.slots[victim as usize].page_idx;
                self.hash_remove(old_page);
                self.slots[victim as usize].valid = false;
            }
            (victim, false)
        };

        let pool_start = slot_idx as usize * CACHE_PAGE_SIZE;
        let res = self.dev.read_sectors(start_lba, &mut self.pool[pool_start..pool_start + to_read]);
        if let Err(e) = res {
            if !allocated_new {
                // Keep invalid slot at LRU tail so it is immediately reused on the next miss.
                self.link_tail(slot_idx);
            }
            return Err(e);
        }
        if to_read < CACHE_PAGE_SIZE {
            self.pool[pool_start + to_read..pool_start + CACHE_PAGE_SIZE].fill(0);
        }
        if allocated_new {
            self.used += 1;
        }
        self.slots[slot_idx as usize].page_idx = page_idx;
        self.slots[slot_idx as usize].valid = true;
        self.hash_insert(page_idx, slot_idx);
        self.link_head(slot_idx);
        Ok(slot_idx)
    }

    fn hash_lookup(&self, page_idx: u64) -> Option<u16> {
        let mask = self.index.len() - 1;
        let mut i = hash_page(page_idx) & mask;
        loop {
            let entry = self.index[i];
            if entry == HASH_EMPTY {
                return None;
            }
            if entry != HASH_TOMBSTONE {
                let slot = &self.slots[entry as usize];
                if slot.valid && slot.page_idx == page_idx {
                    return Some(entry);
                }
            }
            i = (i + 1) & mask;
        }
    }

    fn hash_insert(&mut self, page_idx: u64, slot_idx: u16) {
        if self.tombstones > self.index.len() / 4 {
            self.rehash();
        }
        let mask = self.index.len() - 1;
        let mut i = hash_page(page_idx) & mask;
        let mut first_tomb = None;
        loop {
            let entry = self.index[i];
            if entry == HASH_EMPTY {
                let target = first_tomb.unwrap_or(i);
                if first_tomb.is_some() {
                    self.tombstones -= 1;
                }
                self.index[target] = slot_idx;
                return;
            }
            if entry == HASH_TOMBSTONE && first_tomb.is_none() {
                first_tomb = Some(i);
            }
            i = (i + 1) & mask;
        }
    }

    fn hash_remove(&mut self, page_idx: u64) {
        let mask = self.index.len() - 1;
        let mut i = hash_page(page_idx) & mask;
        loop {
            let entry = self.index[i];
            if entry == HASH_EMPTY {
                return;
            }
            if entry != HASH_TOMBSTONE && self.slots[entry as usize].page_idx == page_idx {
                self.index[i] = HASH_TOMBSTONE;
                self.tombstones += 1;
                return;
            }
            i = (i + 1) & mask;
        }
    }

    fn rehash(&mut self) {
        self.index.fill(HASH_EMPTY);
        self.tombstones = 0;
        let mask = self.index.len() - 1;
        for s in 0..self.used {
            if self.slots[s].valid {
                let mut i = hash_page(self.slots[s].page_idx) & mask;
                while self.index[i] != HASH_EMPTY {
                    i = (i + 1) & mask;
                }
                self.index[i] = s as u16;
            }
        }
    }

    fn unlink(&mut self, idx: u16) {
        let prev = self.slots[idx as usize].prev;
        let next = self.slots[idx as usize].next;
        if prev != NULL_IDX {
            self.slots[prev as usize].next = next;
        } else if self.head == idx {
            self.head = next;
        }
        if next != NULL_IDX {
            self.slots[next as usize].prev = prev;
        } else if self.tail == idx {
            self.tail = prev;
        }
        self.slots[idx as usize].prev = NULL_IDX;
        self.slots[idx as usize].next = NULL_IDX;
    }

    fn link_head(&mut self, idx: u16) {
        self.slots[idx as usize].prev = NULL_IDX;
        self.slots[idx as usize].next = self.head;
        if self.head != NULL_IDX {
            self.slots[self.head as usize].prev = idx;
        } else {
            self.tail = idx;
        }
        self.head = idx;
    }

    fn link_tail(&mut self, idx: u16) {
        self.slots[idx as usize].prev = self.tail;
        self.slots[idx as usize].next = NULL_IDX;
        if self.tail != NULL_IDX {
            self.slots[self.tail as usize].next = idx;
        } else {
            self.head = idx;
        }
        self.tail = idx;
    }

    fn promote_to_head(&mut self, idx: u16) {
        if self.head == idx {
            return;
        }
        self.unlink(idx);
        self.link_head(idx);
    }
}

impl<B: BlockWriter> BlockCache<B> {
    /// Writes arbitrary unaligned bytes through to the device, keeping cached pages
    /// coherent. Nothing stays dirty in the cache; durability needs a device flush.
    pub fn write_through_at(&mut self, byte_off: u64, src: &[u8]) -> Result<(), FsError> {
        let end = byte_off.checked_add(src.len() as u64).ok_or(FsError::InvalidArg)?;
        if end > self.volume_bytes {
            return Err(FsError::InvalidArg);
        }
        let ss = self.sector_size as usize;
        let mut done = 0;
        while done < src.len() {
            let off = byte_off + done as u64;
            let lba = off / ss as u64;
            let within = (off % ss as u64) as usize;
            let left = src.len() - done;
            let (n, res) = if within != 0 || left < ss {
                let mut sector = [0; CACHE_PAGE_SIZE];
                self.dev.read_sectors(lba, &mut sector[..ss])?;
                let n = left.min(ss - within);
                sector[within..within + n].copy_from_slice(&src[done..done + n]);
                (n, self.dev.write_sectors(lba, &sector[..ss]))
            } else {
                let n = (left / ss * ss).min(STREAM_CHUNK_BYTES);
                (n, self.dev.write_sectors(lba, &src[done..done + n]))
            };
            self.patch_pages(off, &src[done..done + n], res.is_ok());
            res?;
            done += n;
        }
        Ok(())
    }

    // After a failed write the device contents are unknown, so drop the pages.
    fn patch_pages(&mut self, mut off: u64, mut src: &[u8], written: bool) {
        while !src.is_empty() {
            let page_idx = off / CACHE_PAGE_SIZE as u64;
            let in_page = (off % CACHE_PAGE_SIZE as u64) as usize;
            let n = src.len().min(CACHE_PAGE_SIZE - in_page);
            if let Some(slot) = self.hash_lookup(page_idx) {
                if written {
                    let at = slot as usize * CACHE_PAGE_SIZE + in_page;
                    self.pool[at..at + n].copy_from_slice(&src[..n]);
                } else {
                    self.hash_remove(page_idx);
                    self.slots[slot as usize].valid = false;
                    self.unlink(slot);
                    self.link_tail(slot);
                }
            }
            off += n as u64;
            src = &src[n..];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern_disk(total_bytes: usize, sector_size: u32) -> MemBlockReader {
        let mut data = vec![0u8; total_bytes];
        for (i, b) in data.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(31) ^ (i >> 8).wrapping_mul(17)) & 0xFF) as u8;
        }
        MemBlockReader::new(data, sector_size).unwrap()
    }

    #[test]
    fn partition_writes_stay_inside_the_volume() {
        let dev = MemBlockReader::new(vec![0; 5 * 512], 512).unwrap();
        let mut part = PartitionSlice::new(dev, 1, 3).unwrap();
        part.write_sectors(1, &[7; 1024]).unwrap();
        assert_eq!(part.write_sectors(2, &[8; 1024]), Err(FsError::InvalidArg));
        assert_eq!(part.write_sectors(u64::MAX, &[9; 512]), Err(FsError::InvalidArg));
        assert_eq!(part.write_sectors(0, &[9; 511]), Err(FsError::InvalidArg));
        part.flush().unwrap();
        let disk = part.into_inner();
        assert_eq!(&disk.data()[..1024], &[0; 1024]);
        assert_eq!(&disk.data()[1024..2048], &[7; 1024]);
        assert_eq!(&disk.data()[2048..], &[0; 512]);
    }

    #[test]
    fn write_through_keeps_cached_pages_coherent() {
        let mut cache = BlockCache::new(pattern_disk(32 * CACHE_PAGE_SIZE, 512), 64 * 1024).unwrap();
        let mut expected = cache.dev().data().to_vec();
        cache.read_meta_at(0, &mut [0; 3 * CACHE_PAGE_SIZE]).unwrap();
        // Unaligned head and tail, spanning cached and uncached pages.
        let patch = [0xa5; 3 * CACHE_PAGE_SIZE + 99];
        cache.write_through_at(4001, &patch).unwrap();
        expected[4001..4001 + patch.len()].copy_from_slice(&patch);
        assert_eq!(cache.dev().data(), expected);
        let mut read = vec![0; 5 * CACHE_PAGE_SIZE];
        cache.read_meta_at(0, &mut read).unwrap();
        assert_eq!(read, expected[..read.len()]);
        let end = expected.len() as u64;
        assert_eq!(cache.write_through_at(end - 1, &[0; 2]), Err(FsError::InvalidArg));
    }

    #[test]
    fn block_cache_lru_eviction_and_unaligned_reads() {
        // 1. Test both 512 B and 2048 B sector geometries, including non-4KiB-multiple tail!
        for sector_size in [512u32, 2048u32] {
            let total = 32 * CACHE_PAGE_SIZE + sector_size as usize; // 128 KiB + 1 odd sector
            let mem = pattern_disk(total, sector_size);
            let expected = mem.data().to_vec();
            let mut cache = BlockCache::new(mem, 64 * 1024).unwrap(); // 16 pages
            assert_eq!(cache.cap_pages(), 16);

            // Unaligned cross-page read spanning page 0..page 2
            let mut buf = vec![0u8; 5000];
            cache.read_meta_at(3500, &mut buf).unwrap();
            assert_eq!(&buf[..], &expected[3500..8500]);

            // Read the odd tail sector (partial 4 KiB page)
            let tail_off = (32 * CACHE_PAGE_SIZE) as u64;
            let mut tail = vec![0u8; sector_size as usize];
            cache.read_meta_at(tail_off, &mut tail).unwrap();
            assert_eq!(&tail[..], &expected[tail_off as usize..total]);

            // Out-of-bounds returns FsError::InvalidArg
            let mut one = [0u8; 1];
            assert_eq!(cache.read_meta_at(total as u64, &mut one), Err(FsError::InvalidArg));
            assert_eq!(cache.read_meta_at(total as u64 - 1, &mut [0u8; 2]), Err(FsError::InvalidArg));
            assert_eq!(cache.read_data_at(u64::MAX, &mut one), Err(FsError::InvalidArg));
        }

        // 2. Verify exact LRU hit / eviction order and > 16 KiB stream bypass!
        let total = 48 * CACHE_PAGE_SIZE; // 192 KiB, 512 B sectors
        let mem = pattern_disk(total, 512);
        let expected = mem.data().to_vec();
        let mut cache = BlockCache::new(mem, 64 * 1024).unwrap(); // exactly 16 pages

        // Populate pages 0..16 in order (page 0 is LRU, page 15 is MRU).
        let mut scratch = [0u8; 16];
        for p in 0..16u64 {
            cache.read_meta_at(p * CACHE_PAGE_SIZE as u64, &mut scratch).unwrap();
        }
        assert_eq!(cache.dev().read_calls(), 16);

        // Touch page 0 -> page 0 becomes MRU, page 1 becomes LRU!
        cache.read_meta_at(0, &mut scratch).unwrap();
        assert_eq!(cache.dev().read_calls(), 16, "page 0 must be a cache hit");

        // Load page 16 -> must evict page 1 (LRU), keeping page 0 hot!
        cache.read_meta_at(16 * CACHE_PAGE_SIZE as u64, &mut scratch).unwrap();
        assert_eq!(cache.dev().read_calls(), 17);

        // Page 0 must STILL hit!
        cache.read_meta_at(0, &mut scratch).unwrap();
        assert_eq!(cache.dev().read_calls(), 17, "page 0 must survive eviction");

        // Page 1 must miss (it was evicted), evicting page 2!
        cache.read_meta_at(CACHE_PAGE_SIZE as u64, &mut scratch).unwrap();
        assert_eq!(cache.dev().read_calls(), 18, "page 1 must have been evicted");

        // Stream bypass: read 32 KiB (> 16 KiB) starting at unaligned offset in upper disk
        // (pages 20..29). Must read exact bytes AND preserve hot page 0 in LRU!
        let stream_off = 20 * CACHE_PAGE_SIZE as u64 + 123;
        let mut big = vec![0u8; 32 * 1024 + 77];
        cache.read_data_at(stream_off, &mut big).unwrap();
        assert_eq!(&big[..], &expected[stream_off as usize..stream_off as usize + big.len()]);

        // Page 0 and page 16 must STILL be cached hits (only head/tail edge pages touched LRU, not the 32 KiB middle)!
        let calls_before = cache.dev().read_calls();
        cache.read_meta_at(0, &mut scratch).unwrap();
        cache.read_meta_at(16 * CACHE_PAGE_SIZE as u64, &mut scratch).unwrap();
        assert_eq!(
            cache.dev().read_calls(),
            calls_before,
            "large >16 KiB stream read must not evict hot metadata pages"
        );
    }
}
