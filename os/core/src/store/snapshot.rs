//! Physical location of one version of a KV payload. Callers must pin it before
//! releasing the store lock if it will be read across transactions.
#![forbid(unsafe_code)]

use super::{crc32_ieee, BlockDevice, HalError, Store, B, STORE_FIRST_DATA_BLOCK};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KvSnapshot {
    pub start_block: u64,
    pub block_count: u32,
    pub byte_len: u32,
    pub payload_crc32: u32,
}

impl KvSnapshot {
    /// Reopens of one record agree. Include payload metadata because the store recycles blocks.
    pub fn ident(&self) -> u64 {
        let payload = (u64::from(self.payload_crc32) << 32) | u64::from(self.byte_len);
        self.start_block.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ payload.rotate_left(17)
    }

    fn validate(&self, total_blocks: u64) -> Result<(), HalError> {
        if self.block_count != self.byte_len.div_ceil(B as u32)
            || (self.byte_len != 0 && self.start_block < STORE_FIRST_DATA_BLOCK)
            || self.start_block.checked_add(u64::from(self.block_count)).is_none_or(|end| end > total_blocks)
        {
            return Err(HalError::Corrupt);
        }
        Ok(())
    }

    /// Reads up to EOF. A read of the entire nonempty value also verifies its payload CRC.
    /// `dev` is any handle on the device of the store the snapshot is pinned in, which has
    /// `total_blocks`; `scratch` holds one block.
    pub fn read<D: BlockDevice + ?Sized>(
        &self, dev: &mut D, total_blocks: u64, scratch: &mut [u8], off: u64, out: &mut [u8],
    ) -> Result<usize, HalError> {
        self.validate(total_blocks)?;
        let len = u64::from(self.byte_len);
        if off >= len || out.is_empty() { return Ok(0); }
        let n = out.len().min((len - off) as usize);
        let mut block = self.start_block + off / B as u64;
        let skip = (off % B as u64) as usize;
        let mut pos = 0;
        if skip != 0 {
            pos = n.min(B - skip);
            dev.read_blocks(block, scratch)?;
            out[..pos].copy_from_slice(&scratch[skip..skip + pos]);
            block += 1;
        }
        let blocks = (n - pos) / B;
        if blocks != 0 {
            let end = pos + blocks * B;
            dev.read_blocks(block, &mut out[pos..end])?;
            pos = end;
            block += blocks as u64;
        }
        if pos < n {
            dev.read_blocks(block, scratch)?;
            out[pos..n].copy_from_slice(&scratch[..n - pos]);
        }
        if off == 0 && n == self.byte_len as usize && crc32_ieee(&out[..n]) != self.payload_crc32 {
            return Err(HalError::Corrupt);
        }
        Ok(n)
    }

    /// Reads physical blocks, including the final block's padding. The mapper zeroes that tail.
    pub fn read_blocks<D: BlockDevice + ?Sized>(
        &self, dev: &mut D, total_blocks: u64, first_block_off: u64, out: &mut [u8],
    ) -> Result<(), HalError> {
        self.validate(total_blocks)?;
        let count = (out.len() / B) as u64;
        if out.len() % B != 0 || first_block_off.checked_add(count).is_none_or(|end| end > u64::from(self.block_count)) {
            return Err(HalError::InvalidArg);
        }
        if out.is_empty() { return Ok(()); }
        dev.read_blocks(self.start_block + first_block_off, out)?;
        if first_block_off == 0 && out.len() >= self.byte_len as usize && crc32_ieee(&out[..self.byte_len as usize]) != self.payload_crc32 {
            return Err(HalError::Corrupt);
        }
        Ok(())
    }
}

impl<D: BlockDevice> Store<'_, D> {
    pub fn snapshot_kv(&mut self, key: &[u8]) -> Result<KvSnapshot, HalError> {
        let rec = self.open_kv_read(key)?.rec;
        Ok(KvSnapshot {
            start_block: rec.start_block,
            block_count: rec.block_count,
            byte_len: rec.byte_len,
            payload_crc32: rec.payload_crc32,
        })
    }

    /// [`KvSnapshot::read`] through the store's own device.
    pub fn read_snapshot(&mut self, s: &KvSnapshot, off: u64, out: &mut [u8]) -> Result<usize, HalError> {
        s.read(&mut self.dev, self.sb.total_blocks, self.scratch, off, out)
    }

    /// [`KvSnapshot::read_blocks`] through the store's own device.
    pub fn read_snapshot_blocks(&mut self, s: &KvSnapshot, first_block_off: u64, out: &mut [u8]) -> Result<(), HalError> {
        s.read_blocks(&mut self.dev, self.sb.total_blocks, first_block_off, out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpt::{testdisk::MemDisk, LbaRead, LbaWrite};
    use crate::store::{workspace_len, PinTable};
    use core::cell::RefCell;

    const BLOCKS: u64 = 32;
    struct Disk(MemDisk);
    impl BlockDevice for Disk {
        fn block_count(&self) -> u64 { self.0.geometry().lba_count }
        fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> { self.0.read(start, buf) }
        fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), HalError> { self.0.write(start, buf) }
        fn flush(&mut self) -> Result<(), HalError> { Ok(()) }
    }

    fn store(workspace: &mut [u8]) -> Store<'_, Disk> {
        Store::format(Disk(MemDisk::new(BLOCKS, 12)), workspace).unwrap()
    }

    std::thread_local! {
        static PINS: RefCell<PinTable> = const { RefCell::new(PinTable::new()) };
    }

    fn pin(s: &mut Store<'_, Disk>, snap: KvSnapshot) -> u64 {
        s.set_block_pins(Some(|start, count| PINS.with_borrow(|p| p.first_pinned(1, start, count))));
        PINS.with_borrow_mut(|p| p.open(snap, 1, b"key").unwrap())
    }

    #[test]
    fn alloc_skips_pinned_freed_blocks_after_commit() {
        let mut ws = [0; workspace_len(BLOCKS)];
        let mut s = store(&mut ws);
        s.put_kv(b"key", &[9; 2 * B]).unwrap();
        let snap = s.snapshot_kv(b"key").unwrap();
        let id = pin(&mut s, snap);
        s.delete_kv(b"key").unwrap();
        s.hint = snap.start_block;
        assert!(s.alloc_run(2, 1).unwrap() >= snap.start_block + 2);
        assert!(PINS.with_borrow_mut(|p| p.close(id)));
        s.hint = snap.start_block;
        assert_eq!(s.alloc_run(2, 1), Ok(snap.start_block));
    }

    #[test]
    fn failed_allocations_distinguish_capacity_fragmentation_and_pins() {
        use crate::store::AllocationFailure;
        let mut ws = [0; workspace_len(BLOCKS)];
        let mut s = store(&mut ws);
        let free = s.free_blocks();
        assert_eq!(s.alloc_run(free + 1, 1), Err(HalError::NoSpace));
        assert_eq!(s.allocation_failure(), Some(AllocationFailure {
            requested_blocks: free + 1, free_blocks: free, pin_conflict: false,
            largest_run_blocks: free, pinned_free_blocks: 0,
        }));

        s.hint = BLOCKS / 2;
        assert_eq!(s.alloc_run(1, 1), Ok(BLOCKS / 2));
        let payload = [0; B * (BLOCKS / 2) as usize];
        assert_eq!(s.put_kv(b"key", &payload), Err(HalError::NoSpace));
        assert_eq!(s.free_blocks(), free, "the failed put rolled back");
        assert_eq!(s.allocation_failure(), Some(AllocationFailure {
            requested_blocks: BLOCKS / 2, free_blocks: free - 1, pin_conflict: false,
            largest_run_blocks: BLOCKS / 2 - 1, pinned_free_blocks: 0,
        }));

        s.set_block_pins(Some(|start, n| (start..start + n).contains(&(BLOCKS / 2)).then_some(BLOCKS / 2..BLOCKS / 2 + 1)));
        assert_eq!(s.put_kv(b"key", &payload), Err(HalError::NoSpace));
        assert_eq!(s.allocation_failure(), Some(AllocationFailure {
            requested_blocks: BLOCKS / 2, free_blocks: free, pin_conflict: true,
            largest_run_blocks: BLOCKS / 2 - 1, pinned_free_blocks: 1,
        }));
        s.set_block_pins(None);
        s.put_kv(b"key", &payload).unwrap();
        assert_eq!(s.allocation_failure(), None);
    }

    #[test]
    fn large_runs_pack_high_and_recover_after_the_last_pin() {
        use crate::store::STORE_EXTENT_2M_BLOCKS as LARGE;
        const TOTAL: u64 = 2 * LARGE + 37;
        let mut ws = [0; workspace_len(TOTAL)];
        let mut s = Store::format(Disk(MemDisk::new(TOTAL, 12)), &mut ws).unwrap();
        let low = s.alloc_run(1, 1).unwrap();
        let high = s.alloc_run(LARGE, 1).unwrap();
        assert_eq!(high, TOTAL - LARGE);
        assert_eq!(s.alloc_run(1, 1), Ok(low + 1), "large allocations preserve the small cursor");
        let snap = KvSnapshot { start_block: high, block_count: LARGE as u32, byte_len: (LARGE * B as u64) as u32, ..Default::default() };
        let a = pin(&mut s, snap);
        let b = pin(&mut s, snap);
        s.free_run(high, LARGE);
        let below = s.alloc_run(LARGE, 1).unwrap();
        assert_eq!(below, high - LARGE, "use the low end when the top is pinned");
        assert_eq!(s.alloc_run(LARGE, 1), Err(HalError::NoSpace));
        let failure = s.allocation_failure().unwrap();
        assert!(failure.pin_conflict);
        assert_eq!(failure.largest_run_blocks, below - low - 2);
        assert_eq!(failure.pinned_free_blocks, LARGE, "overlapping pins count once");
        assert!(PINS.with_borrow_mut(|p| p.close(a)));
        assert_eq!(s.alloc_run(LARGE, 1), Err(HalError::NoSpace));
        assert!(PINS.with_borrow_mut(|p| p.close(b)));
        assert_eq!(s.alloc_run(LARGE, LARGE), Err(HalError::NoSpace));
        let failure = s.allocation_failure().unwrap();
        assert_eq!((failure.largest_run_blocks, failure.pinned_free_blocks), (0, 0));
        assert_eq!(s.alloc_run(LARGE, 1), Ok(high));
        s.free_run(below, LARGE);
        s.free_run(high, LARGE);
        assert_eq!(s.alloc_run(LARGE, LARGE), Ok(LARGE));
    }

    #[test]
    fn overlapping_pins_leave_disjoint_gaps_available() {
        let mut ws = [0; workspace_len(BLOCKS)];
        let mut s = store(&mut ws);
        let ids = [(20, 4), (11, 4), (8, 5)].map(|(start_block, block_count)| {
            pin(&mut s, KvSnapshot { start_block, block_count, byte_len: block_count * B as u32, ..Default::default() })
        });
        assert_eq!(s.alloc_run(9, 1), Err(HalError::NoSpace));
        let failure = s.allocation_failure().unwrap();
        assert_eq!((failure.largest_run_blocks, failure.pinned_free_blocks), (8, 11));
        assert_eq!(s.alloc_run(5, 1), Ok(15));
        assert_eq!(s.alloc_run(8, 1), Ok(24));
        for id in ids { assert!(PINS.with_borrow_mut(|p| p.close(id))); }
    }

    #[test]
    fn pinned_generation_can_block_a_stream_before_any_payload_io() {
        use crate::store::STORE_EXTENT_2M_BLOCKS as LARGE;
        const TOTAL: u64 = 2 * LARGE + 37;
        let mut ws = [0; workspace_len(TOTAL)];
        let mut s = Store::format(Disk(MemDisk::new(TOTAL, 12)), &mut ws).unwrap();
        let mut bounce = [0; 4 * B];
        let len = LARGE as usize * B - 3;
        let mut put = |s: &mut Store<'_, Disk>, value| {
            s.put_kv_stream_ident(b"key", len, &mut bounce, |_, buf| { buf.fill(value); Ok(()) })
        };
        put(&mut s, 1).unwrap();
        let first = s.snapshot_kv(b"key").unwrap();
        let handle = pin(&mut s, first);
        put(&mut s, 2).unwrap();
        assert!(s.free_blocks() > LARGE);
        let result = s.put_kv_stream_ident(b"key", len, &mut [0; B], |_, _| panic!("unexpected payload read"));
        assert_eq!(result, Err(HalError::NoSpace));
        let failure = s.allocation_failure().unwrap();
        assert!(failure.pin_conflict && failure.largest_run_blocks < LARGE);
        assert_eq!(failure.pinned_free_blocks, LARGE);
        let mut bytes = std::vec![0; LARGE as usize * B];
        s.read_snapshot_blocks(&first, 0, &mut bytes).unwrap();
        assert!(bytes[..len].iter().all(|&b| b == 1));
        assert_eq!(s.get_kv(b"key", &mut bytes), Ok(len));
        assert!(bytes[..len].iter().all(|&b| b == 2));
        assert!(PINS.with_borrow_mut(|p| p.close(handle)));
        put(&mut s, 3).unwrap();
        assert_eq!(s.get_kv(b"key", &mut bytes), Ok(len));
        assert!(bytes[..len].iter().all(|&b| b == 3));
    }

    #[test]
    fn pins_only_exclude_otherwise_writable_blocks() {
        let mut ws = [0; workspace_len(BLOCKS)];
        let mut s = store(&mut ws);
        s.put_kv(b"item", &[1; 2 * B]).unwrap();
        let snap = s.snapshot_kv(b"item").unwrap();
        let id = pin(&mut s, snap);
        s.stage_delete_kv(b"item").unwrap();
        assert_eq!(s.alloc_run(s.free_blocks() + 1, 1), Err(HalError::NoSpace));
        assert_eq!(s.allocation_failure().unwrap().pinned_free_blocks, 0, "still committed");
        s.commit().unwrap();
        assert_eq!(s.alloc_run(s.free_blocks() + 1, 1), Err(HalError::NoSpace));
        assert_eq!(s.allocation_failure().unwrap().pinned_free_blocks, 2);
        assert!(PINS.with_borrow_mut(|p| p.close(id)));
    }

    #[test]
    fn snapshot_survives_replace() {
        let mut ws = [0; workspace_len(BLOCKS)];
        let mut s = store(&mut ws);
        s.enable_index();
        s.put_kv(b"key", b"first").unwrap();
        let snap = s.snapshot_kv(b"key").unwrap();
        let id = pin(&mut s, snap);
        s.put_kv(b"key", b"later").unwrap();
        s.hint = snap.start_block;
        s.put_kv(b"other", b"third").unwrap();
        let mut out = [0; 5];
        assert_eq!(s.get_kv(b"key", &mut out), Ok(5));
        assert_eq!(&out, b"later");
        assert_eq!(s.read_snapshot(&snap, 0, &mut out), Ok(5));
        assert_eq!(&out, b"first");
        assert!(PINS.with_borrow_mut(|p| p.close(id)));
    }

    #[test]
    fn pin_oracle_none_allocates_as_before() {
        let mut ws = [0; workspace_len(BLOCKS)];
        let mut s = store(&mut ws);
        s.set_block_pins(Some(|start, _| Some(start..start)));
        assert_eq!(s.alloc_run(1, 1), Err(HalError::NoSpace));
        s.set_block_pins(Some(|start, n| Some(start + n..start + n + 1)));
        assert_eq!(s.alloc_from(1, 1, true), Err(HalError::NoSpace));
        assert_eq!(s.allocation_failure().unwrap().largest_run_blocks, 0);
        s.set_block_pins(None);
        s.put_kv(b"key", b"value").unwrap();
        let snap = s.snapshot_kv(b"key").unwrap();
        s.delete_kv(b"key").unwrap();
        s.hint = snap.start_block;
        assert_eq!(s.alloc_run(1, 1), Ok(snap.start_block));
    }

    #[test]
    fn snapshot_range_read_partial_blocks() {
        let mut ws = [0; workspace_len(BLOCKS)];
        let mut s = store(&mut ws);
        let data: [u8; 10001] = core::array::from_fn(|i| (i % 251) as u8);
        s.put_kv(b"key", &data).unwrap();
        let snap = s.snapshot_kv(b"key").unwrap();
        let mut out = [0xa5; 10001];
        for (off, size, n) in [(4091, 20, 20), (4091, 5800, 5800), (10000, 10, 1), (10001, 10, 0)] {
            out.fill(0xa5);
            assert_eq!(s.read_snapshot(&snap, off as u64, &mut out[..size]), Ok(n));
            assert_eq!(&out[..n], &data[off..off + n]);
            assert_eq!(out[n], 0xa5);
        }
        assert_eq!(s.read_snapshot_blocks(&snap, 1, &mut out[1..1 + B]), Ok(()));
        assert_eq!(&out[1..1 + B], &data[B..2 * B]);
        assert_eq!(s.read_snapshot_blocks(&snap, 3, &mut []), Ok(()));
        for (first, size) in [(4, 0), (0, 1), (3, B), (u64::MAX, B)] {
            assert_eq!(s.read_snapshot_blocks(&snap, first, &mut out[..size]), Err(HalError::InvalidArg));
        }
        for bad in [KvSnapshot { start_block: 1, ..snap }, KvSnapshot { start_block: u64::MAX, ..snap },
                    KvSnapshot { start_block: BLOCKS - 1, ..snap }, KvSnapshot { block_count: 2, ..snap }] {
            assert_eq!(s.read_snapshot(&bad, u64::MAX, &mut []), Err(HalError::Corrupt));
            assert_eq!(s.read_snapshot_blocks(&bad, 0, &mut []), Err(HalError::Corrupt));
        }
    }

    #[test]
    fn snapshot_whole_read_verifies_crc() {
        let mut ws = [0; workspace_len(BLOCKS)];
        let mut s = store(&mut ws);
        s.put_kv(b"key", &[3; B + 1]).unwrap();
        let snap = s.snapshot_kv(b"key").unwrap();
        assert_ne!(snap.ident(), KvSnapshot { payload_crc32: snap.payload_crc32 ^ 1, ..snap }.ident());
        assert_ne!(snap.ident(), KvSnapshot { byte_len: snap.byte_len - 1, ..snap }.ident());
        assert_ne!(snap.ident(), KvSnapshot { start_block: snap.start_block + 1, ..snap }.ident());
        let mut blocks = [0; 2 * B];
        assert_eq!(s.read_snapshot_blocks(&snap, 0, &mut blocks), Ok(()));
        s.device().write_blocks(snap.start_block, &[4; B]).unwrap();
        assert_eq!(s.read_snapshot_blocks(&snap, 0, &mut blocks), Err(HalError::Corrupt));
        assert_eq!(s.read_snapshot_blocks(&snap, 1, &mut blocks[..B]), Ok(()));
        let mut out = [0; B + 8];
        assert_eq!(s.read_snapshot(&snap, 0, &mut out), Err(HalError::Corrupt));
        assert_eq!(s.read_snapshot(&snap, B as u64, &mut out), Ok(1));
        assert_eq!(out[0], 3);
    }
}
