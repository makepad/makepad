//! A VirtIO block device (device ID 2): the guest's read-only root file system (`vda`) and its
//! writable data disk (`vdb`).
//!
//! In MakepadOS a disk is a `/vm/<name>.img` extent of `makepad-store`
//! ([`StoreExtentBackend`] over the PAL's `store_read_ext` / `store_write_ext`); host tests use
//! [`VecBlockBackend`]. A read-only disk refuses every write with `VIRTIO_BLK_S_IOERR` and
//! never touches its backing store.

use crate::guest_mem::GuestMemory;
use crate::virtio_mmio::{config_bytes, ChainReader, ChainWriter, DescChain, QueueError, VirtioDevice, Virtqueue, VIRTIO_ID_BLOCK};

pub const VIRTIO_BLK_T_IN: u32 = 0;
pub const VIRTIO_BLK_T_OUT: u32 = 1;
pub const VIRTIO_BLK_T_FLUSH: u32 = 4;
pub const VIRTIO_BLK_T_GET_ID: u32 = 8;
pub const VIRTIO_BLK_S_OK: u8 = 0;
pub const VIRTIO_BLK_S_IOERR: u8 = 1;
pub const VIRTIO_BLK_S_UNSUPP: u8 = 2;
const BLK_F_RO: u64 = 1 << 5;
const BLK_F_FLUSH: u64 = 1 << 9;
pub const SECTOR: u64 = 512;
const CHUNK: usize = 64 * 1024;

/// What a block device stores its sectors in.
pub trait BlockBackend: Send {
    /// The size in bytes.
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Fills `buf` from `offset`; `false` on an I/O error or a range past the end.
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool;
    /// Stores `data` at `offset`; `false` on an I/O error or a range past the end.
    fn write_at(&mut self, offset: u64, data: &[u8]) -> bool;
    fn flush(&mut self) -> bool {
        true
    }
}

impl BlockBackend for Box<dyn BlockBackend> {
    fn len(&self) -> u64 {
        (**self).len()
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool {
        (**self).read_at(offset, buf)
    }
    fn write_at(&mut self, offset: u64, data: &[u8]) -> bool {
        (**self).write_at(offset, data)
    }
    fn flush(&mut self) -> bool {
        (**self).flush()
    }
}

/// A disk held in memory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VecBlockBackend {
    pub bytes: Vec<u8>,
    pub flushes: u32,
}

impl VecBlockBackend {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self { bytes, flushes: 0 }
    }

    fn range(&self, offset: u64, len: usize) -> Option<std::ops::Range<usize>> {
        let start = usize::try_from(offset).ok()?;
        let end = start.checked_add(len)?;
        (end <= self.bytes.len()).then_some(start..end)
    }
}

impl BlockBackend for VecBlockBackend {
    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool {
        let Some(range) = self.range(offset, buf.len()) else { return false };
        buf.copy_from_slice(&self.bytes[range]);
        true
    }

    fn write_at(&mut self, offset: u64, data: &[u8]) -> bool {
        let Some(range) = self.range(offset, data.len()) else { return false };
        self.bytes[range].copy_from_slice(data);
        true
    }

    fn flush(&mut self) -> bool {
        self.flushes += 1;
        true
    }
}

/// The store's block size: extents are read and written in whole blocks.
pub const STORE_BLOCK: u64 = 4096;

/// Block I/O on the store, as the PAL offers it (`store_read_ext`, `store_write_ext`):
/// whole `STORE_BLOCK`s at an absolute store block address.
pub trait StoreExtentIo: Send {
    fn read_blocks(&mut self, lba: u64, dst: &mut [u8]) -> bool;
    fn write_blocks(&mut self, lba: u64, src: &[u8], flush: bool) -> bool;
}

/// A disk that is one store extent (found with `store_find_extent`): `blocks` blocks from
/// `start_lba`, of which the first `byte_len` bytes are the image. Byte ranges that do not
/// cover whole blocks are read, merged and written back.
pub struct StoreExtentBackend<S: StoreExtentIo> {
    io: S,
    start_lba: u64,
    byte_len: u64,
    block: Vec<u8>,
}

impl<S: StoreExtentIo> StoreExtentBackend<S> {
    /// `None` when `byte_len` does not fit the extent's blocks.
    pub fn new(io: S, start_lba: u64, blocks: u64, byte_len: u64) -> Option<Self> {
        if blocks.checked_mul(STORE_BLOCK)? < byte_len || start_lba.checked_add(blocks).is_none() {
            return None;
        }
        Some(Self { io, start_lba, byte_len, block: vec![0; STORE_BLOCK as usize] })
    }

    pub fn io(&self) -> &S {
        &self.io
    }

    fn in_range(&self, offset: u64, len: usize) -> bool {
        offset.checked_add(len as u64).is_some_and(|end| end <= self.byte_len)
    }
}

impl<S: StoreExtentIo> BlockBackend for StoreExtentBackend<S> {
    fn len(&self) -> u64 {
        self.byte_len
    }

    fn read_at(&mut self, mut offset: u64, buf: &mut [u8]) -> bool {
        if !self.in_range(offset, buf.len()) {
            return false;
        }
        let mut done = 0;
        while done < buf.len() {
            let (lba, within) = (offset / STORE_BLOCK, (offset % STORE_BLOCK) as usize);
            let take = (STORE_BLOCK as usize - within).min(buf.len() - done);
            if !self.io.read_blocks(self.start_lba + lba, &mut self.block) {
                return false;
            }
            buf[done..done + take].copy_from_slice(&self.block[within..within + take]);
            done += take;
            offset += take as u64;
        }
        true
    }

    fn write_at(&mut self, mut offset: u64, data: &[u8]) -> bool {
        if !self.in_range(offset, data.len()) {
            return false;
        }
        let mut done = 0;
        while done < data.len() {
            let (lba, within) = (offset / STORE_BLOCK, (offset % STORE_BLOCK) as usize);
            let take = (STORE_BLOCK as usize - within).min(data.len() - done);
            if take < STORE_BLOCK as usize && !self.io.read_blocks(self.start_lba + lba, &mut self.block) {
                return false;
            }
            self.block[within..within + take].copy_from_slice(&data[done..done + take]);
            if !self.io.write_blocks(self.start_lba + lba, &self.block, false) {
                return false;
            }
            done += take;
            offset += take as u64;
        }
        true
    }

    fn flush(&mut self) -> bool {
        // A zero-length write with `flush` set is the store's device flush.
        self.io.write_blocks(self.start_lba, &[], true)
    }
}

/// A VirtIO block device over a [`BlockBackend`].
pub struct VirtioBlkDevice<B: BlockBackend> {
    backend: B,
    read_only: bool,
    id: [u8; 20],
}

impl<B: BlockBackend> VirtioBlkDevice<B> {
    /// `serial` is the id the guest reads (`/sys/block/vdX/serial`), cut at 20 bytes.
    pub fn new(backend: B, read_only: bool, serial: &str) -> Self {
        let mut id = [0u8; 20];
        let len = serial.len().min(20);
        id[..len].copy_from_slice(&serial.as_bytes()[..len]);
        Self { backend, read_only, id }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// Serves one request; the bytes written into the chain.
    fn request(&mut self, chain: &DescChain, mem: &mut GuestMemory) -> Result<u32, QueueError> {
        let mut reader = ChainReader::new(&chain.readable);
        let mut writer = ChainWriter::new(&chain.writable);
        let Some(data_room) = writer.remaining().checked_sub(1) else {
            // No room for the status byte: nothing can be answered.
            return Ok(0);
        };
        let mut header = [0u8; 16];
        let header_ok = reader.read(mem, &mut header)? == header.len();
        let kind = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
        let sector = u64::from_le_bytes([header[8], header[9], header[10], header[11], header[12], header[13], header[14], header[15]]);
        let len_dev = self.backend.len();
        // Whether `len` bytes from `sector` are whole sectors inside the device.
        let in_range = |len: u64| len.is_multiple_of(SECTOR) && sector.checked_mul(SECTOR).and_then(|start| start.checked_add(len)).is_some_and(|end| end <= len_dev);
        let status = if !header_ok {
            VIRTIO_BLK_S_IOERR
        } else {
            match kind {
                VIRTIO_BLK_T_IN if in_range(data_room) => {
                    let mut buf = vec![0u8; CHUNK.min(data_room as usize)];
                    let (mut offset, mut left, mut ok) = (sector * SECTOR, data_room, true);
                    while left > 0 && ok {
                        let n = left.min(buf.len() as u64) as usize;
                        ok = self.backend.read_at(offset, &mut buf[..n]);
                        if ok {
                            writer.write(mem, &buf[..n])?;
                            offset += n as u64;
                            left -= n as u64;
                        }
                    }
                    if ok { VIRTIO_BLK_S_OK } else { VIRTIO_BLK_S_IOERR }
                }
                // A write to a read-only disk never reaches the backing store.
                VIRTIO_BLK_T_OUT if !self.read_only && in_range(reader.remaining()) => {
                    let mut buf = vec![0u8; CHUNK.min(reader.remaining() as usize)];
                    let (mut offset, mut ok) = (sector * SECTOR, true);
                    while ok {
                        let n = reader.read(mem, &mut buf)?;
                        if n == 0 {
                            break;
                        }
                        ok = self.backend.write_at(offset, &buf[..n]);
                        offset += n as u64;
                    }
                    if ok { VIRTIO_BLK_S_OK } else { VIRTIO_BLK_S_IOERR }
                }
                VIRTIO_BLK_T_IN | VIRTIO_BLK_T_OUT => VIRTIO_BLK_S_IOERR,
                VIRTIO_BLK_T_FLUSH if self.read_only || self.backend.flush() => VIRTIO_BLK_S_OK,
                VIRTIO_BLK_T_FLUSH => VIRTIO_BLK_S_IOERR,
                VIRTIO_BLK_T_GET_ID => {
                    let id = self.id;
                    writer.write(mem, &id[..data_room.min(20) as usize])?;
                    VIRTIO_BLK_S_OK
                }
                _ => VIRTIO_BLK_S_UNSUPP,
            }
        };
        // The status byte is the last byte of the chain's writable part.
        let zeros = [0u8; 512];
        let mut left = writer.remaining() - 1;
        while left > 0 {
            let n = left.min(zeros.len() as u64) as usize;
            writer.write(mem, &zeros[..n])?;
            left -= n as u64;
        }
        writer.write(mem, &[status])?;
        Ok(writer.written())
    }
}

impl<B: BlockBackend> VirtioDevice for VirtioBlkDevice<B> {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_BLOCK
    }

    fn features(&self) -> u64 {
        BLK_F_FLUSH | if self.read_only { BLK_F_RO } else { 0 }
    }

    fn queue_count(&self) -> usize {
        1
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // The capacity in 512-byte sectors.
        config_bytes(&(self.backend.len() / SECTOR).to_le_bytes(), offset, data);
    }

    fn process(&mut self, queues: &mut [Virtqueue], mem: &mut GuestMemory) -> Result<bool, QueueError> {
        let mut used = false;
        while let Some(chain) = queues[0].pop(mem)? {
            let written = self.request(&chain, mem)?;
            queues[0].push_used(mem, chain.head, written)?;
            used = true;
        }
        Ok(used)
    }

    fn reset(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_mmio::test_driver::{bring_up, notify, TestQueue};
    use crate::virtio_mmio::{MmioDevice, VirtioMmio};

    const HDR: u64 = 0x40000;
    const DATA: u64 = 0x41000;
    const STATUS: u64 = 0x43000;

    /// Sends one request and returns its status byte.
    fn request(dev: &mut dyn MmioDevice, mem: &mut GuestMemory, q: &mut TestQueue, kind: u32, sector: u64, data_len: u32, data_writable: bool) -> u8 {
        let mut header = [0u8; 16];
        header[0..4].copy_from_slice(&kind.to_le_bytes());
        header[8..16].copy_from_slice(&sector.to_le_bytes());
        mem.write_bytes(HDR, &header).unwrap();
        mem.write_u8(STATUS, 0xEE).unwrap();
        let mut chain = vec![(HDR, 16, false)];
        if data_len > 0 {
            chain.push((DATA, data_len, data_writable));
        }
        chain.push((STATUS, 1, true));
        let head = q.push(mem, &chain);
        assert!(notify(dev, mem, 0), "used buffer raises the interrupt");
        assert_eq!(q.pop_used(mem).map(|(h, _)| h), Some(head));
        mem.read_u8(STATUS).unwrap()
    }

    struct VecStore {
        blocks: Vec<u8>,
        flushes: u32,
    }

    impl StoreExtentIo for VecStore {
        fn read_blocks(&mut self, lba: u64, dst: &mut [u8]) -> bool {
            let start = (lba * STORE_BLOCK) as usize;
            dst.copy_from_slice(&self.blocks[start..start + dst.len()]);
            true
        }
        fn write_blocks(&mut self, lba: u64, src: &[u8], flush: bool) -> bool {
            let start = (lba * STORE_BLOCK) as usize;
            self.blocks[start..start + src.len()].copy_from_slice(src);
            self.flushes += u32::from(flush);
            true
        }
    }

    #[test]
    fn virtio_blk_read_write_flush_and_readonly_enforcement() {
        let mut mem = GuestMemory::new();
        mem.add_slot(0, Box::new(vec![0u8; 1 << 20])).unwrap();

        // A writable disk: write two sectors, read them back, flush.
        let mut rw = VirtioMmio::new(VirtioBlkDevice::new(VecBlockBackend::new(vec![0u8; 64 * 1024]), false, "data"));
        let mut q = bring_up(&mut rw, &mut mem, 1, 0x10000).remove(0);
        let pattern: Vec<u8> = (0..1024u32).map(|i| (i * 7 + 3) as u8).collect();
        mem.write_bytes(DATA, &pattern).unwrap();
        assert_eq!(request(&mut rw, &mut mem, &mut q, VIRTIO_BLK_T_OUT, 2, 1024, false), VIRTIO_BLK_S_OK, "OUT on rw disk");
        assert_eq!(&rw.device().backend().bytes[1024..2048], &pattern[..], "OUT reached the backing store");
        mem.fill(DATA, 1024, 0).unwrap();
        assert_eq!(request(&mut rw, &mut mem, &mut q, VIRTIO_BLK_T_IN, 2, 1024, true), VIRTIO_BLK_S_OK, "IN on rw disk");
        assert_eq!(mem.slice(DATA, 1024).unwrap(), &pattern[..], "IN returns what OUT wrote");
        assert_eq!(request(&mut rw, &mut mem, &mut q, VIRTIO_BLK_T_FLUSH, 0, 0, false), VIRTIO_BLK_S_OK, "FLUSH");
        assert_eq!(rw.device().backend().flushes, 1, "FLUSH reached the backend");
        assert_eq!(request(&mut rw, &mut mem, &mut q, VIRTIO_BLK_T_IN, 127, 1024, true), VIRTIO_BLK_S_IOERR, "IN past the end");
        assert_eq!(request(&mut rw, &mut mem, &mut q, 99, 0, 0, false), VIRTIO_BLK_S_UNSUPP, "unknown request type");
        assert_eq!(rw.mmio_read(0x100, 8), 128, "capacity in sectors");

        // A read-only root disk: OUT fails and leaves the store as it was.
        let image: Vec<u8> = (0..64 * 1024u32).map(|i| (i % 251) as u8).collect();
        let mut ro = VirtioMmio::new(VirtioBlkDevice::new(VecBlockBackend::new(image.clone()), true, "root"));
        let mut q = bring_up(&mut ro, &mut mem, 1, 0x20000).remove(0);
        assert_eq!(ro.mmio_read(0x10, 4) & BLK_F_RO, BLK_F_RO, "RO feature offered");
        mem.write_bytes(DATA, &pattern).unwrap();
        assert_eq!(request(&mut ro, &mut mem, &mut q, VIRTIO_BLK_T_OUT, 0, 1024, false), VIRTIO_BLK_S_IOERR, "OUT on ro disk");
        assert_eq!(ro.device().backend().bytes, image, "ro backing store untouched");
        assert_eq!(request(&mut ro, &mut mem, &mut q, VIRTIO_BLK_T_IN, 0, 1024, true), VIRTIO_BLK_S_OK, "IN on ro disk");
        assert_eq!(mem.slice(DATA, 1024).unwrap(), &image[..1024]);
        assert_eq!(ro.device().backend().flushes, 0, "FLUSH on ro disk does not write");

        // A store extent: unaligned writes merge into whole blocks; flush is a device flush.
        let store = VecStore { blocks: vec![0xAA; 4 * STORE_BLOCK as usize], flushes: 0 };
        let mut disk = StoreExtentBackend::new(store, 1, 2, 2 * STORE_BLOCK - 512).unwrap();
        assert!(disk.write_at(STORE_BLOCK - 512, &[1u8; 1024]), "write across a block boundary");
        let mut back = [0u8; 2048];
        assert!(disk.read_at(STORE_BLOCK - 1024, &mut back));
        assert_eq!(&back[..512], &[0xAA; 512][..], "bytes before the write kept");
        assert_eq!(&back[512..1536], &[1u8; 1024][..]);
        assert_eq!(&back[1536..], &[0xAA; 512][..], "bytes after the write kept");
        assert!(!disk.write_at(2 * STORE_BLOCK - 1024, &[0u8; 1024]), "write past the image refused");
        assert_eq!(&disk.io().blocks[..STORE_BLOCK as usize], &[0xAA; STORE_BLOCK as usize][..], "blocks before the extent untouched");
        assert!(disk.flush());
        assert_eq!(disk.io().flushes, 1);
    }
}
