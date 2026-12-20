#![forbid(unsafe_code)]
//! Partition-relative 4 KiB I/O on USB mass storage. All discovery I/O is read-only.
use alloc::{boxed::Box, vec::Vec};
use makepad_os_core::{
    gpt::{GptEntry, GptHeader, LbaRead, GPT_ENTRY_LEN, GPT_MAX_ENTRIES, GPT_SIGNATURE},
    hal::HalError,
    store::{BlockDevice, StoreSuperblock, STORE_BLOCK_SIZE as B, STORE_MIN_BLOCKS},
};

pub const USB_MOUNT_BUDGET_MS: u64 = 1800;

pub trait UsbBlkIo {
    fn read_blocks_4k(&mut self, block: u64, buf: &mut [u8]) -> Result<(), HalError>;
    fn write_blocks_4k(&mut self, block: u64, buf: &[u8], flush: bool) -> Result<(), HalError>;
    fn flush(&mut self) -> Result<(), HalError>;
}

pub struct UsbMscBlockDevice<I: UsbBlkIo> {
    io: I,
    part_start_block: u64,
    block_count: u64,
    writable: bool,
}

struct Sectors<'a, I> {
    io: &'a mut I,
    size: usize,
    block: Option<u64>,
    cache: Box<[u8; B]>,
}

impl<I: UsbBlkIo> LbaRead for Sectors<'_, I> {
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), HalError> {
        if buf.len() % self.size != 0 { return Err(HalError::InvalidArg); }
        let per_block = (B / self.size) as u64;
        for (i, dst) in buf.chunks_exact_mut(self.size).enumerate() {
            let at = lba.checked_add(i as u64).ok_or(HalError::InvalidArg)?;
            let block = at / per_block;
            if self.block != Some(block) {
                self.io.read_blocks_4k(block, &mut self.cache[..])?;
                self.block = Some(block);
            }
            let off = (at % per_block) as usize * self.size;
            dst.copy_from_slice(&self.cache[off..off + self.size]);
        }
        Ok(())
    }
}

impl<I: UsbBlkIo> Sectors<'_, I> {
    // Stream the array through a single sector, including padding within oversized entries
    // in the CRC. Only the fixed 128-byte GPT prefix of each entry needs decoding.
    fn entries(&mut self, h: &GptHeader, primary: bool, mut entry: impl FnMut(GptEntry) -> Result<(), HalError>) -> Result<(), HalError> {
        let bytes = u64::from(h.num_entries) * u64::from(h.entry_size);
        let sectors = bytes.div_ceil(self.size as u64);
        let end = h.entries_lba.checked_add(sectors).ok_or(HalError::Corrupt)?;
        let (lo, hi) = if primary { (2, h.first_usable) } else { (h.last_usable + 1, h.my_lba) };
        if h.entries_lba < lo || end > hi { return Err(HalError::Corrupt); }
        let mut buf = [0; B];
        let mut crc = u32::MAX;
        for i in 0..sectors {
            self.read(h.entries_lba + i, &mut buf[..self.size])?;
            let off = i * self.size as u64;
            let len = (bytes - off).min(self.size as u64) as usize;
            for &b in &buf[..len] {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
                }
            }
            // Both the sector and entry size are powers of two and >= 128.
            let stride = u64::from(h.entry_size);
            let start = (stride - off % stride) % stride;
            for at in (start as usize..len).step_by(h.entry_size as usize) {
                let e = GptEntry::decode(&buf[at..at + GPT_ENTRY_LEN]);
                if !e.is_unused() { entry(e)?; }
            }
        }
        let actual_crc = !crc;
        if actual_crc != h.entries_crc { return Err(HalError::Corrupt); }
        Ok(())
    }
}

impl<I: UsbBlkIo> UsbMscBlockDevice<I> {
    pub fn open_partition(mut io: I, total_blocks_4k: u64, type_guid: [u8; 16], writable: bool) -> Result<Self, HalError> {
        if total_blocks_4k < STORE_MIN_BLOCKS { return Err(HalError::NotFound); }
        let mut first = Box::new([0; B]);
        let mut second = Box::new([0; B]);
        io.read_blocks_4k(0, &mut first[..])?;
        io.read_blocks_4k(1, &mut second[..])?;
        let mbr = first[510..512] == [0x55, 0xaa];
        let (size, header) = if first[512..520] == GPT_SIGNATURE {
            (512, &first[512..1024])
        } else if second[..8] == GPT_SIGNATURE {
            (B, &second[..])
        } else {
            if !mbr && (StoreSuperblock::decode(&first[..], 0, total_blocks_4k).is_some()
                || StoreSuperblock::decode(&second[..], 1, total_blocks_4k).is_some()) {
                return Ok(Self { io, part_start_block: 0, block_count: total_blocks_4k, writable });
            }
            return Err(HalError::NotFound);
        };
        if !mbr || first[450] != 0xee || first[454..458] != 1u32.to_le_bytes() || first[462..510].iter().any(|b| *b != 0) {
            return Err(HalError::Corrupt);
        }
        let primary = GptHeader::decode(header).ok_or(HalError::Corrupt)?;
        let sectors_per_block = (B / size) as u64;
        let lbas = total_blocks_4k.checked_mul(sectors_per_block).ok_or(HalError::Corrupt)?;
        if primary.my_lba != 1 || primary.alternate_lba >= lbas || primary.first_usable < 2 || primary.first_usable > primary.last_usable
            || primary.last_usable >= primary.alternate_lba || primary.entry_size < GPT_ENTRY_LEN as u32 || !primary.entry_size.is_power_of_two()
            || primary.num_entries == 0 || primary.num_entries > GPT_MAX_ENTRIES {
            return Err(HalError::Corrupt);
        }
        let mut sectors = Sectors { io: &mut io, size, block: None, cache: first };
        sectors.read(primary.alternate_lba, &mut second[..size])?;
        let backup = GptHeader::decode(&second[..size]).ok_or(HalError::Corrupt)?;
        if backup.my_lba != primary.alternate_lba || backup.alternate_lba != 1 || backup.disk_guid != primary.disk_guid
            || backup.first_usable != primary.first_usable || backup.last_usable != primary.last_usable || backup.num_entries != primary.num_entries
            || backup.entry_size != primary.entry_size || backup.entries_crc != primary.entries_crc {
            return Err(HalError::Corrupt);
        }
        let mut candidate = None;
        let mut others = Vec::new();
        sectors.entries(&primary, true, |entry| {
            if entry.first_lba > entry.last_lba || entry.first_lba < primary.first_usable || entry.last_lba > primary.last_usable { return Err(HalError::Corrupt); }
            if entry.type_guid == type_guid {
                if candidate.replace(entry).is_some() { return Err(HalError::Corrupt); }
            } else {
                others.try_reserve(1).map_err(|_| HalError::OutOfMemory)?;
                others.push((entry.first_lba, entry.last_lba));
            }
            Ok(())
        })?;
        let target = candidate.ok_or(HalError::NotFound)?;
        let count = target.last_lba - target.first_lba + 1;
        if others.iter().any(|&(first, last)| first <= target.last_lba && last >= target.first_lba)
            || target.first_lba % sectors_per_block != 0 || count % sectors_per_block != 0 || count / sectors_per_block < STORE_MIN_BLOCKS {
            return Err(HalError::Corrupt);
        }
        let mut matched = false;
        sectors.entries(&backup, false, |other| {
            if other.type_guid == type_guid {
                if matched || other != target { return Err(HalError::Corrupt); }
                matched = true;
            } else if other.first_lba <= target.last_lba && other.last_lba >= target.first_lba {
                return Err(HalError::Corrupt);
            }
            Ok(())
        })?;
        if !matched { return Err(HalError::Corrupt); }
        let mut dev = Self { io, part_start_block: target.first_lba / sectors_per_block, block_count: count / sectors_per_block, writable };
        for slot in 0..2 {
            dev.read_blocks(slot, &mut second[..])?;
            if StoreSuperblock::decode(&second[..], slot, dev.block_count).is_some() { return Ok(dev); }
        }
        Err(HalError::NotFound)
    }

    pub fn is_writable(&self) -> bool { self.writable }

    fn check(&self, start: u64, bytes: usize) -> Result<(), HalError> {
        if bytes % B != 0 || start.checked_add((bytes / B) as u64).is_none_or(|end| end > self.block_count) {
            return Err(HalError::InvalidArg);
        }
        Ok(())
    }
}

impl<I: UsbBlkIo> BlockDevice for UsbMscBlockDevice<I> {
    fn block_count(&self) -> u64 { self.block_count }
    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
        self.check(start, buf.len())?;
        if buf.is_empty() { return Ok(()); }
        self.io.read_blocks_4k(self.part_start_block + start, buf)
    }
    fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), HalError> {
        if !self.writable { return Err(HalError::Unsupported); }
        self.check(start, buf.len())?;
        if buf.is_empty() { return Ok(()); }
        self.io.write_blocks_4k(self.part_start_block + start, buf, false)
    }
    fn flush(&mut self) -> Result<(), HalError> {
        if self.writable { self.io.flush() } else { Ok(()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{collections::BTreeMap, vec};
    use makepad_os_core::{gpt::{self, LbaWrite, NsGeometry}, store::{Store, workspace_len}};

    // Keep the host tests architecture-neutral. These are GPT wire bytes (mixed endian).
    const GUID: [u8; 16] = [0x53,0x50,0x4b,0x4d,0x52,0x54,0x53,0x4f,1,0,0x44,0x48,0x4f,0x39,0x30,0x30];
    const DATA: [u8; 16] = [0xa2,0xa0,0xd0,0xeb,0xe5,0xb9,0x33,0x44,0x87,0xc0,0x68,0xb6,0xb7,0x26,0x99,0xc7];
    const START: u64 = 128;
    const IMAGE: u64 = START + (2 << 30) / B as u64 + 8;
    const CAPACITY: u64 = IMAGE * 4;

    #[derive(Clone, Default)]
    struct SparseDisk {
        blocks: BTreeMap<u64, Box<[u8; B]>>,
        shift: u8,
        flushes: u32,
    }

    impl UsbBlkIo for SparseDisk {
        fn read_blocks_4k(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
            for (i, dst) in buf.chunks_exact_mut(B).enumerate() {
                if let Some(b) = self.blocks.get(&(start + i as u64)) {
                    dst.copy_from_slice(&b[..]);
                } else { dst.fill(0); }
            }
            Ok(())
        }
        fn write_blocks_4k(&mut self, start: u64, buf: &[u8], flush: bool) -> Result<(), HalError> {
            assert!(!flush);
            for (i, src) in buf.chunks_exact(B).enumerate() {
                self.blocks.insert(start + i as u64, Box::new(src.try_into().unwrap()));
            }
            Ok(())
        }
        fn flush(&mut self) -> Result<(), HalError> { self.flushes += 1; Ok(()) }
    }

    impl LbaWrite for SparseDisk {
        fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), HalError> {
            let at = lba << self.shift;
            let block = self.blocks.entry(at / B as u64).or_insert_with(|| Box::new([0; B]));
            let off = (at % B as u64) as usize;
            block[off..off + buf.len()].copy_from_slice(buf);
            Ok(())
        }
    }

    fn formatted(io: SparseDisk, start: u64, count: u64) -> SparseDisk {
        let dev = UsbMscBlockDevice { io, part_start_block: start, block_count: count, writable: true };
        let mut ws = vec![0; workspace_len(count)];
        let mut store = Store::format(dev, &mut ws).unwrap();
        store.put_kv(b"key", b"value").unwrap();
        store.into_device().io
    }

    fn image(shift: u8, overlap: bool) -> SparseDisk {
        let per_block = (B >> shift) as u64;
        let count = IMAGE - START - 8;
        let mut disk = SparseDisk { shift, ..SparseDisk::default() };
        let entries = [
            GptEntry { type_guid: DATA, unique_guid: [1; 16], first_lba: 8 * per_block,
                last_lba: START * per_block - u64::from(!overlap), attrs: 0 },
            GptEntry { type_guid: GUID, unique_guid: [2; 16], first_lba: START * per_block,
                last_lba: (START + count) * per_block - 1, attrs: 0 },
        ];
        gpt::write_table(&mut disk, &NsGeometry { lba_count: IMAGE * per_block, lba_shift: shift }, [3; 16], &entries).unwrap();
        disk.blocks.insert(8, Box::new([0xfa; B])); // FAT32 partition contents
        formatted(disk, START, count)
    }

    #[test]
    fn gpt_locates_makepad_store_and_rejects_oob_writes() {
        assert_eq!(USB_MOUNT_BUDGET_MS, 1800);
        for shift in [9, 12] {
            let disk = image(shift, false);
            let before = disk.blocks.clone();
            let dev = UsbMscBlockDevice::open_partition(disk, CAPACITY, GUID, true).unwrap();
            assert!(dev.is_writable());
            let count = dev.block_count();
            assert_eq!(count * B as u64, 2 << 30);
            let mut workspace = vec![0; workspace_len(count)];
            let mut store = Store::mount(dev, &mut workspace).unwrap();
            let mut value = [0; 5];
            assert_eq!(store.get_kv(b"key", &mut value), Ok(5));
            assert_eq!(&value, b"value");
            let dev = store.device();
            let data = vec![0x37; 2 * B];
            let mut buf = vec![0; data.len()];
            dev.write_blocks(count - 2, &data).unwrap();
            dev.read_blocks(count - 2, &mut buf).unwrap();
            assert_eq!(buf, data);
            assert_eq!(dev.read_blocks(count, &mut buf), Err(HalError::InvalidArg));
            assert_eq!(dev.write_blocks(count, &data), Err(HalError::InvalidArg));
            assert_eq!(dev.write_blocks(u64::MAX, &data), Err(HalError::InvalidArg));
            assert_eq!(dev.read_blocks(0, &mut buf[..1]), Err(HalError::InvalidArg));
            assert!(dev.read_blocks(count, &mut []).is_ok());
            let flushes = dev.io.flushes;
            dev.flush().unwrap();
            assert_eq!(dev.io.flushes, flushes + 1);
            for (block, bytes) in before {
                if !(START..START + count).contains(&block) {
                    assert_eq!(dev.io.blocks.get(&block), Some(&bytes), "changed outside partition at {block}");
                }
            }
        }
    }

    #[test]
    fn rejects_hybrid_mbr_corrupt_backup_gpt_and_overlapping_entries() {
        let good = image(9, false);
        for (block, off) in [(0, 462), (0, 512 + 16), (0, 1024 + 56), (IMAGE - 1, B - 512 + 16), (IMAGE - 2, 0)] {
            let mut bad = good.clone();
            bad.blocks.get_mut(&block).unwrap()[off] ^= 1;
            assert!(UsbMscBlockDevice::open_partition(bad, CAPACITY, GUID, true).is_err(), "{block}:{off}");
        }
        assert!(UsbMscBlockDevice::open_partition(image(9, true), CAPACITY, GUID, true).is_err());
        assert!(UsbMscBlockDevice::open_partition(good, IMAGE - 1, GUID, true).is_err());
    }

    #[test]
    fn raw_whole_disk_store_fallback_only_without_mbr_or_gpt() {
        let disk = formatted(SparseDisk::default(), 0, 64);
        assert!(UsbMscBlockDevice::open_partition(disk.clone(), 64, GUID, true).is_ok());
        for (block, off, sig) in [(0, 510, &[0x55, 0xaa][..]), (0, 512, &GPT_SIGNATURE[..]), (1, 0, &GPT_SIGNATURE[..])] {
            let mut bad = disk.clone();
            bad.blocks.get_mut(&block).unwrap()[off..off + sig.len()].copy_from_slice(sig);
            assert!(UsbMscBlockDevice::open_partition(bad, 64, GUID, true).is_err());
        }
        assert!(matches!(UsbMscBlockDevice::open_partition(SparseDisk::default(), 64, GUID, true), Err(HalError::NotFound)));
    }

    #[test]
    fn readonly_usb_device_refuses_writes_and_flush_is_noop() {
        let disk = image(12, false);
        let flushes = disk.flushes;
        let mut dev = UsbMscBlockDevice::open_partition(disk, CAPACITY, GUID, false).unwrap();
        assert!(!dev.is_writable());
        assert_eq!(dev.write_blocks(0, &[0; B]), Err(HalError::Unsupported));
        dev.flush().unwrap();
        assert_eq!(dev.io.flushes, flushes);
    }
}
