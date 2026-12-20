#![forbid(unsafe_code)]
//! A file's logical blocks mapped onto a partition. The filesystem supplies
//! exclusive byte runs in file order and must keep the allocation pinned.

use alloc::vec::Vec;
use crate::hal::HalError;
use crate::store::{BlockDevice, STORE_BLOCK_SIZE as B};

struct Run {
    logical_end: u64,
    physical: u64,
}

pub struct ExtentBlockDevice<B> {
    dev: B,
    runs: Vec<Run>,
    blocks: u64,
}

impl<D: BlockDevice> ExtentBlockDevice<D> {
    /// Each pair is (byte offset from the start of dev, byte length).
    pub fn new(dev: D, extents: &[(u64, u64)]) -> Result<Self, HalError> {
        if extents.is_empty() { return Err(HalError::InvalidArg); }
        let mut physical = extents.to_vec();
        physical.sort_unstable();
        let mut end = 0;
        for (off, len) in physical {
            if off % B as u64 != 0 || len % B as u64 != 0 {
                return Err(HalError::UnalignedAddress);
            }
            if len == 0 || off < end { return Err(HalError::InvalidArg); }
            end = off.checked_add(len).ok_or(HalError::InvalidArg)?;
            if end / B as u64 > dev.block_count() { return Err(HalError::InvalidArg); }
        }
        // Disjoint runs fit in the device, hence their sum fits too.
        let mut blocks = 0;
        let runs = extents.iter().map(|&(off, len)| {
            blocks += len / B as u64;
            Run { logical_end: blocks, physical: off / B as u64 }
        }).collect();
        Ok(Self { dev, runs, blocks })
    }

    pub fn into_inner(self) -> D { self.dev }

    fn transfer(&mut self, mut block: u64, bytes: usize,
        mut io: impl FnMut(&mut D, u64, core::ops::Range<usize>) -> Result<(), HalError>,
    ) -> Result<(), HalError> {
        // Check the whole request before issuing even its first physical write.
        let count = (bytes / B) as u64;
        if bytes % B != 0 || block > self.blocks || count > self.blocks - block {
            return Err(HalError::InvalidArg);
        }
        let mut i = self.runs.partition_point(|r| r.logical_end <= block);
        let mut at = 0;
        while at < bytes {
            let run = &self.runs[i];
            let start = if i == 0 { 0 } else { self.runs[i - 1].logical_end };
            let n = (run.logical_end - block).min(((bytes - at) / B) as u64);
            let end = at + n as usize * B;
            io(&mut self.dev, run.physical + (block - start), at..end)?;
            at = end;
            block += n;
            i += 1;
        }
        Ok(())
    }
}

impl<D: BlockDevice> BlockDevice for ExtentBlockDevice<D> {
    fn block_count(&self) -> u64 { self.blocks }

    fn read_blocks(&mut self, block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        self.transfer(block, buf.len(), |dev, at, range| dev.read_blocks(at, &mut buf[range]))
    }

    fn write_blocks(&mut self, block: u64, buf: &[u8]) -> Result<(), HalError> {
        self.transfer(block, buf.len(), |dev, at, range| dev.write_blocks(at, &buf[range]))
    }

    fn flush(&mut self) -> Result<(), HalError> { self.dev.flush() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    struct Disk(Vec<u8>, usize);
    impl BlockDevice for Disk {
        fn block_count(&self) -> u64 { self.0.as_slice().block_count() }
        fn read_blocks(&mut self, block: u64, buf: &mut [u8]) -> Result<(), HalError> {
            self.0.as_mut_slice().read_blocks(block, buf)
        }
        fn write_blocks(&mut self, block: u64, buf: &[u8]) -> Result<(), HalError> {
            self.0.as_mut_slice().write_blocks(block, buf)
        }
        fn flush(&mut self) -> Result<(), HalError> { self.1 += 1; Ok(()) }
    }

    #[test]
    fn fragmented_io_checks_entire_request_before_writing() {
        let b = B as u64;
        let mut disk = Disk(vec![0xaa; 9 * B], 0);
        let mut file = ExtentBlockDevice::new(&mut disk, &[(6*b, 2*b), (b, b), (3*b, 2*b)]).unwrap();
        assert_eq!(file.block_count(), 5);
        let data: Vec<u8> = (0..4*B).map(|i| (i / B) as u8).collect();
        file.write_blocks(1, &data).unwrap();
        let mut out = vec![0; 4*B];
        file.read_blocks(1, &mut out).unwrap();
        assert_eq!(out, data);
        file.flush().unwrap();
        for start in [2, 5, u64::MAX] {
            assert_eq!(file.write_blocks(start, &data), Err(HalError::InvalidArg));
            assert_eq!(file.read_blocks(start, &mut out), Err(HalError::InvalidArg));
        }
        assert!(file.write_blocks(0, &[1]).is_err());
        assert!(file.read_blocks(0, &mut [0; B-1]).is_err());
        assert_eq!(disk.1, 1);
        for (page, value) in disk.0.chunks_exact(B).zip([0xaa, 1, 0xaa, 2, 3, 0xaa, 0xaa, 0, 0xaa]) {
            assert!(page.iter().all(|&x| x == value));
        }
    }

    #[test]
    fn reject_empty_overlapping_unaligned_and_overflowing_runs() {
        let b = B as u64;
        let mut data = [0; 3*B];
        for runs in [&[][..], &[(0, 0)], &[(1, b)], &[(b, b-1)], &[(3*b, b)],
            &[(u64::MAX - b + 1, b)], &[(b, b), (0, 2*b)]] {
            assert!(ExtentBlockDevice::new(&mut data[..], runs).is_err());
        }
    }
}
