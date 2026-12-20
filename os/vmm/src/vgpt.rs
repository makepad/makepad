//! A virtual GPT disk over a physical one: the guest sees chosen partitions and nothing else.
//!
//! [`VirtualGpt`] gives each exposed partition a place on a smaller disk of its own and answers
//! everything outside them from a generated protective MBR and GPT. The disk GUID, partition
//! GUIDs, types, names and attributes are the host's, since a boot loader finds its partitions
//! by them. A partition that was not asked for leaves no trace: not its entry, its size, nor a
//! gap where it lies. MakepadOS's own partitions are refused even when asked for.
//!
//! Between partitions the disk reads zeros. Writes there, over the tables or to a read-only
//! partition fail, so the guest normally gets this disk under a [`crate::cow_block::CowDisk`].

use makepad_os_core::abi::crc32_ieee;
use makepad_os_core::gpt::{write_named_table, GptEntry, GptHeader, LbaWrite, NsGeometry, GPT_ENTRY_LEN, GPT_MAX_ENTRIES, GPT_NAME_UNITS, GPT_TABLE_ENTRIES, MAKEPADOS_HOME_TYPE_GUID, MAKEPADOS_STORE_TYPE_GUID};
use makepad_os_core::hal::HalError;

use crate::snapshot::{SaveState, SnapError, StateReader};
use crate::virtio_blk::BlockBackend;

/// Partitions keep their place relative to this boundary, so the guest's alignment holds on
/// the physical disk too.
const ALIGN: u64 = 1 << 20;
const NAME_AT: usize = 56;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    ReadOnly,
    ReadWrite,
}

/// A host partition the guest may see, by its unique GUID in GPT byte order.
#[derive(Clone, Copy, Debug)]
pub struct Exposed {
    pub partition: [u8; 16],
    pub access: Access,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VgptError {
    /// Blocks that are neither 512 nor 4096 bytes, or a disk that is not whole blocks.
    Geometry,
    /// The host disk failed a read.
    Io,
    /// Neither GPT header of the host disk, with its entries, passes its checks.
    HostTable,
    /// Host partitions that overlap or leave the usable range.
    HostLayout,
    /// No host partition has this GUID.
    NotFound([u8; 16]),
    /// A partition of MakepadOS itself.
    Protected([u8; 16]),
    /// No partition was asked for, one twice, or more than a table holds.
    Selection,
}

/// `len` bytes at `start` of the virtual disk, kept at `host` of the physical one.
#[derive(Clone, Copy)]
struct Extent {
    start: u64,
    len: u64,
    host: u64,
    access: Access,
}

pub struct VirtualGpt<B> {
    host: B,
    len: u64,
    /// Sorted by `start`, not overlapping.
    extents: Vec<Extent>,
    /// The first bytes of the disk: protective MBR, primary header and entries.
    head: Vec<u8>,
    /// The last bytes: backup entries and header.
    tail: Vec<u8>,
}

/// What lies at an offset of the virtual disk.
enum Place {
    Head(usize),
    Tail(usize),
    Partition(Extent),
    Gap,
}

/// Catches the tables `write_named_table` writes at both ends of the disk.
struct Tables {
    lba_size: usize,
    /// The first LBA of `tail`.
    tail_lba: u64,
    head: Vec<u8>,
    tail: Vec<u8>,
}

impl LbaWrite for Tables {
    fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), HalError> {
        let (part, lba) = match lba.checked_sub(self.tail_lba) {
            Some(lba) => (&mut self.tail, lba),
            None => (&mut self.head, lba),
        };
        let at = lba as usize * self.lba_size;
        part.get_mut(at..at + buf.len()).ok_or(HalError::InvalidArg)?.copy_from_slice(buf);
        Ok(())
    }
}

/// The host's table: its disk GUID and each used entry with its name.
fn read_table(host: &mut impl BlockBackend, lba_size: u64) -> Result<([u8; 16], Vec<(GptEntry, String)>), VgptError> {
    let blocks = host.len() / lba_size;
    for (at, primary) in [(1, true), (blocks - 1, false)] {
        let mut lba = vec![0; lba_size as usize];
        if !host.read_at(at * lba_size, &mut lba) {
            return Err(VgptError::Io);
        }
        let Some(h) = GptHeader::decode(&lba) else { continue };
        let entry_size = h.entry_size as usize;
        if h.my_lba != at || !(GPT_ENTRY_LEN..=4096).contains(&entry_size) || !entry_size.is_power_of_two() || h.num_entries > GPT_MAX_ENTRIES {
            continue;
        }
        let mut array = vec![0; h.num_entries as usize * entry_size];
        let end = h.entries_lba.checked_mul(lba_size).and_then(|start| Some((start, start.checked_add(array.len() as u64)?)));
        let Some((start, _)) = end.filter(|&(_, end)| end <= host.len()) else { continue };
        if !host.read_at(start, &mut array) {
            return Err(VgptError::Io);
        }
        if crc32_ieee(&array) != h.entries_crc {
            continue;
        }
        let (low, high) = if primary { (h.my_lba, h.alternate_lba) } else { (h.alternate_lba, h.my_lba) };
        let mut entries = Vec::new();
        for bytes in array.chunks(entry_size) {
            let entry = GptEntry::decode(bytes);
            if entry.is_unused() {
                continue;
            }
            if entry.first_lba > entry.last_lba || entry.first_lba < h.first_usable || entry.last_lba > h.last_usable
                || entry.first_lba <= low || entry.last_lba >= high.min(blocks) {
                return Err(VgptError::HostLayout);
            }
            let units: Vec<u16> = bytes[NAME_AT..NAME_AT + 2 * GPT_NAME_UNITS].chunks(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&unit| unit != 0).collect();
            entries.push((entry, String::from_utf16_lossy(&units)));
        }
        let mut order: Vec<_> = entries.iter().map(|(e, _)| (e.first_lba, e.last_lba)).collect();
        order.sort_unstable();
        if order.windows(2).any(|pair| pair[0].1 >= pair[1].0) {
            return Err(VgptError::HostLayout);
        }
        return Ok((h.disk_guid, entries));
    }
    Err(VgptError::HostTable)
}

impl<B: BlockBackend> VirtualGpt<B> {
    /// `lba_size` is the physical disk's block size, which the guest's disk must report too.
    pub fn new(mut host: B, lba_size: u32, expose: &[Exposed]) -> Result<Self, VgptError> {
        let lba = u64::from(lba_size);
        if !matches!(lba, 512 | 4096) || host.len() % lba != 0 || host.len() / lba < 8 {
            return Err(VgptError::Geometry);
        }
        if expose.is_empty() || expose.len() > GPT_TABLE_ENTRIES as usize
            || expose.iter().enumerate().any(|(i, a)| expose[..i].iter().any(|b| a.partition == b.partition)) {
            return Err(VgptError::Selection);
        }
        let (disk_guid, table) = read_table(&mut host, lba)?;
        for wanted in expose {
            let (entry, _) = table.iter().find(|(e, _)| e.unique_guid == wanted.partition).ok_or(VgptError::NotFound(wanted.partition))?;
            if matches!(entry.type_guid, MAKEPADOS_STORE_TYPE_GUID | MAKEPADOS_HOME_TYPE_GUID) {
                return Err(VgptError::Protected(wanted.partition));
            }
        }

        let array = u64::from(GPT_TABLE_ENTRIES) * GPT_ENTRY_LEN as u64;
        let head_len = 2 * lba + array;
        let mut cursor = head_len;
        let (mut extents, mut entries, mut names) = (Vec::new(), Vec::new(), Vec::new());
        // Table order, so partition numbers keep their sequence.
        for (entry, name) in &table {
            let Some(wanted) = expose.iter().find(|e| e.partition == entry.unique_guid) else { continue };
            let (from, len) = (entry.first_lba * lba, (entry.last_lba - entry.first_lba + 1) * lba);
            let start = cursor + (from % ALIGN + ALIGN - cursor % ALIGN) % ALIGN;
            cursor = start + len;
            extents.push(Extent { start, len, host: from, access: wanted.access });
            entries.push(GptEntry { first_lba: start / lba, last_lba: cursor / lba - 1, ..*entry });
            names.push(name.as_str());
        }
        let len = (cursor + array + lba).next_multiple_of(ALIGN);
        let tail_len = array + lba;
        let mut tables = Tables {
            lba_size: lba as usize, tail_lba: (len - tail_len) / lba,
            head: vec![0; head_len as usize], tail: vec![0; tail_len as usize],
        };
        let geometry = NsGeometry { lba_count: len / lba, lba_shift: lba.trailing_zeros() as u8 };
        write_named_table(&mut tables, &geometry, disk_guid, &entries, &names).map_err(|_| VgptError::HostLayout)?;
        Ok(Self { host, len, extents, head: tables.head, tail: tables.tail })
    }

    /// What is at `offset`, and how many of `len` bytes from there are the same thing.
    fn locate(&self, offset: u64, len: usize) -> (Place, usize) {
        let tail = self.len - self.tail.len() as u64;
        let (place, end) = if offset < self.head.len() as u64 {
            (Place::Head(offset as usize), self.head.len() as u64)
        } else if offset >= tail {
            (Place::Tail((offset - tail) as usize), self.len)
        } else {
            let next = self.extents.partition_point(|e| e.start <= offset);
            match next.checked_sub(1).map(|i| self.extents[i]).filter(|e| offset < e.start + e.len) {
                Some(extent) => (Place::Partition(extent), extent.start + extent.len),
                None => (Place::Gap, self.extents.get(next).map_or(tail, |e| e.start)),
            }
        };
        (place, (end - offset).min(len as u64) as usize)
    }

    fn contains(&self, offset: u64, len: u64) -> bool {
        offset.checked_add(len).is_some_and(|end| end <= self.len)
    }
}

impl<B: BlockBackend> BlockBackend for VirtualGpt<B> {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&mut self, mut offset: u64, mut buf: &mut [u8]) -> bool {
        if !self.contains(offset, buf.len() as u64) {
            return false;
        }
        while !buf.is_empty() {
            let (place, n) = self.locate(offset, buf.len());
            let (now, rest) = buf.split_at_mut(n);
            match place {
                Place::Head(at) => now.copy_from_slice(&self.head[at..at + n]),
                Place::Tail(at) => now.copy_from_slice(&self.tail[at..at + n]),
                Place::Gap => now.fill(0),
                Place::Partition(e) => if !self.host.read_at(e.host + (offset - e.start), now) {
                    return false;
                },
            }
            offset += n as u64;
            buf = rest;
        }
        true
    }

    fn write_at(&mut self, mut offset: u64, mut data: &[u8]) -> bool {
        if !self.contains(offset, data.len() as u64) {
            return false;
        }
        while !data.is_empty() {
            let (place, n) = self.locate(offset, data.len());
            let (now, rest) = data.split_at(n);
            let ok = match place {
                // An operating system may write back the tables it read. They cannot change.
                Place::Head(at) => self.head[at..at + n] == *now,
                Place::Tail(at) => self.tail[at..at + n] == *now,
                Place::Partition(e) => e.access == Access::ReadWrite && self.host.write_at(e.host + (offset - e.start), now),
                Place::Gap => false,
            };
            if !ok {
                return false;
            }
            offset += n as u64;
            data = rest;
        }
        true
    }

    fn flush(&mut self) -> bool {
        self.host.flush()
    }

    fn is_full(&self) -> bool {
        self.host.is_full()
    }

    /// Only whole-partition-backed, writable bytes reach the host. The rest is a hint dropped.
    fn discard(&mut self, offset: u64, len: u64) -> bool {
        if !self.contains(offset, len) {
            return false;
        }
        let end = offset + len;
        let mut ok = true;
        for e in self.extents.iter().filter(|e| e.access == Access::ReadWrite) {
            let (from, to) = (offset.max(e.start), end.min(e.start + e.len));
            if from < to {
                ok &= self.host.discard(e.host + (from - e.start), to - from);
            }
        }
        ok
    }

    /// The tables' checksum: a clone must find the disk the guest booted from.
    fn save_state(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        true.save(out)?;
        crc32_ieee(&self.head).save(out)?;
        self.host.save_state(out)
    }

    fn load_state(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        if !r.read::<bool>()? || r.read::<u32>()? != crc32_ieee(&self.head) {
            return Err(SnapError::Layout);
        }
        self.host.load_state(r)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::cow_block::{CowDisk, RamDelta, BLOCK_4K};
    use crate::virtio_blk::VecBlockBackend;

    const ESP: [u8; 16] = [0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B];
    const MSR: [u8; 16] = [0x16, 0xE3, 0xC9, 0xE3, 0x5C, 0x0B, 0xB8, 0x4D, 0x81, 0x7D, 0xF9, 0x2D, 0xF0, 0x02, 0x15, 0xAE];
    const BASIC_DATA: [u8; 16] = [0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99, 0xC7];
    const HOST_LEN: usize = 24 << 20;
    const MIB: u64 = 1 << 20;

    struct HostDisk<'a>(&'a mut [u8], usize);

    impl LbaWrite for HostDisk<'_> {
        fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), HalError> {
            self.0[lba as usize * self.1..][..buf.len()].copy_from_slice(buf);
            Ok(())
        }
    }

    fn guid(n: u8) -> [u8; 16] {
        [n; 16]
    }

    /// ESP, MSR, the MakepadOS store and home, then Windows starting off a 1 MiB boundary.
    /// Every byte of a partition holds its number.
    pub(crate) fn host_disk(lba: usize) -> Vec<u8> {
        let mut disk = vec![0xFF; HOST_LEN];
        let parts = [
            (ESP, 1, MIB, 2 * MIB, "EFI system partition"), (MSR, 2, 3 * MIB, MIB, "Microsoft reserved partition"),
            (MAKEPADOS_STORE_TYPE_GUID, 3, 4 * MIB, 8 * MIB, "MakepadOS"), (MAKEPADOS_HOME_TYPE_GUID, 4, 12 * MIB, 4 * MIB, "Home"),
            (BASIC_DATA, 5, 16 * MIB + 4096, 6 * MIB, "Basic data partition"),
        ];
        let entries: Vec<_> = parts.iter().map(|&(type_guid, n, start, len, _)| GptEntry {
            type_guid, unique_guid: guid(n), first_lba: start / lba as u64, last_lba: (start + len) / lba as u64 - 1, attrs: u64::from(n) << 60,
        }).collect();
        let names: Vec<_> = parts.iter().map(|p| p.4).collect();
        let ns = NsGeometry { lba_count: (HOST_LEN / lba) as u64, lba_shift: lba.trailing_zeros() as u8 };
        write_named_table(&mut HostDisk(&mut disk, lba), &ns, [0xD1; 16], &entries, &names).unwrap();
        for (_, n, start, len, _) in parts {
            disk[start as usize..(start + len) as usize].fill(n);
        }
        disk
    }

    pub(crate) fn windows() -> [Exposed; 3] {
        [(1, Access::ReadOnly), (2, Access::ReadWrite), (5, Access::ReadWrite)].map(|(n, access)| Exposed { partition: guid(n), access })
    }

    /// Checks the disk as firmware would: the MBR, both headers, both arrays. Returns the entries.
    pub(crate) fn check_table(disk: &mut impl BlockBackend, lba: u64) -> Vec<(GptEntry, String)> {
        let mut mbr = vec![0; lba as usize];
        assert!(disk.read_at(0, &mut mbr));
        assert_eq!(mbr[510..512], [0x55, 0xAA]);
        assert_eq!((mbr[446 + 4], &mbr[446 + 8..446 + 12]), (0xEE, &[1, 0, 0, 0][..]), "protective record from LBA 1");
        assert!(mbr[462..510].iter().all(|&b| b == 0), "no other record");
        let last = disk.len() / lba - 1;
        let header = |disk: &mut dyn BlockBackend, at: u64| {
            let mut bytes = vec![0; lba as usize];
            assert!(disk.read_at(at * lba, &mut bytes));
            let h = GptHeader::decode(&bytes).expect("header CRC");
            let mut array = vec![0; (h.num_entries * h.entry_size) as usize];
            assert!(disk.read_at(h.entries_lba * lba, &mut array));
            assert_eq!(crc32_ieee(&array), h.entries_crc, "entries CRC");
            assert_eq!(h.my_lba, at);
            (h, array)
        };
        let (primary, entries) = header(disk, 1);
        let (backup, copy) = header(disk, last);
        assert_eq!((primary.alternate_lba, backup.alternate_lba), (last, 1));
        assert_eq!((primary.disk_guid, primary.first_usable, primary.last_usable), (backup.disk_guid, backup.first_usable, backup.last_usable));
        assert_eq!(entries, copy);
        let (guid, table) = read_table(disk, lba).unwrap();
        assert_eq!(guid, [0xD1; 16], "the host's disk GUID");
        table
    }

    #[test]
    fn exposes_only_the_chosen_partitions_with_valid_tables() {
        for lba in [512, 4096] {
            let image = host_disk(lba);
            let mut disk = VirtualGpt::new(VecBlockBackend::new(image.clone()), lba as u32, &windows()).unwrap();
            let table = check_table(&mut disk, lba as u64);
            let names: Vec<_> = table.iter().map(|(_, name)| name.as_str()).collect();
            assert_eq!(names, ["EFI system partition", "Microsoft reserved partition", "Basic data partition"]);
            assert_eq!(table.iter().map(|(e, _)| (e.type_guid, e.unique_guid[0], e.attrs >> 60)).collect::<Vec<_>>(), [(ESP, 1, 1), (MSR, 2, 2), (BASIC_DATA, 5, 5)]);
            let windows = table[2].0;
            assert_eq!(windows.first_lba * lba as u64 % MIB, 4096, "alignment kept");
            assert_eq!((windows.last_lba - windows.first_lba + 1) * lba as u64, 6 * MIB);
            // Nothing of the host shows: no store or home bytes, no unpartitioned filler, no GUIDs.
            let mut whole = vec![0; disk.len() as usize];
            assert!(disk.read_at(0, &mut whole));
            assert!(whole.len() < 12 << 20);
            for (e, _) in &table {
                let range = (e.first_lba * lba as u64) as usize..((e.last_lba + 1) * lba as u64) as usize;
                assert!(whole[range.clone()].iter().all(|&b| b == e.unique_guid[0]));
                whole[range].fill(0);
            }
            let array = 2 * lba + 128 * 128;
            let end = whole.len() - (array - lba);
            assert!(whole[array..end].iter().all(|&b| b == 0), "gaps read zeros");
            for hidden in [&MAKEPADOS_STORE_TYPE_GUID[..], &MAKEPADOS_HOME_TYPE_GUID, &guid(3), &guid(4)] {
                assert!(!whole.windows(16).any(|w| w == hidden));
            }
        }
    }

    #[test]
    fn writes_stay_inside_writable_partitions() {
        let mut disk = VirtualGpt::new(VecBlockBackend::new(host_disk(512)), 512, &windows()).unwrap();
        let before = disk.host.bytes.clone();
        let table = check_table(&mut disk, 512);
        let [esp, msr, data] = [0, 1, 2].map(|i| table[i].0.first_lba * 512);
        let data_end = (table[2].0.last_lba + 1) * 512;
        let mut head = vec![0; 1024];
        assert!(disk.read_at(0, &mut head) && disk.write_at(0, &head), "the same tables written back");
        head[600] ^= 1;
        assert!(!disk.write_at(0, &head), "changed tables");
        assert!(!disk.write_at(esp, &[9; 512]), "read-only partition");
        assert!(!disk.write_at(data - 512, &[9; 512]), "gap");
        assert!(!disk.write_at(data_end - 512, &[0; 1024]) && !disk.write_at(disk.len(), &[0; 512]));
        disk.host.bytes.clone_from(&before);
        assert!(disk.write_at(msr + MIB - 512, &[9; 512]) && disk.write_at(data, &[9; 1024]) && disk.flush());
        let changed: Vec<_> = (0..before.len()).filter(|&i| disk.host.bytes[i] != before[i]).collect();
        assert_eq!((changed.len(), changed[0], changed[512]), (1536, 4 * MIB as usize - 512, 16 * MIB as usize + 4096));

        // Under an overlay every write succeeds and none reaches the host.
        let view = VirtualGpt::new(VecBlockBackend::new(before.clone()), 512, &windows()).unwrap();
        let mut disk = CowDisk::new(view, RamDelta::new(1 << 30), BLOCK_4K).unwrap();
        let zeros = vec![0; disk.len() as usize];
        assert!(disk.write_at(0, &zeros));
        assert!(disk.reset());
        check_table(&mut disk, 512);
    }

    #[test]
    fn refuses_unsafe_selections_and_survives_a_bad_primary_header() {
        let image = host_disk(512);
        let open = |bytes: &[u8], expose: &[Exposed]| VirtualGpt::new(VecBlockBackend::new(bytes.to_vec()), 512, expose).err();
        let one = |n| Exposed { partition: guid(n), access: Access::ReadOnly };
        assert_eq!(open(&image, &[one(1), one(3)]), Some(VgptError::Protected(guid(3))));
        assert_eq!(open(&image, &[one(4)]), Some(VgptError::Protected(guid(4))));
        assert_eq!(open(&image, &[one(9)]), Some(VgptError::NotFound(guid(9))));
        assert_eq!([open(&image, &[]), open(&image, &[one(1), one(1)])], [Some(VgptError::Selection); 2]);
        assert_eq!(open(&image[..1000], &[one(1)]), Some(VgptError::Geometry));
        let mut bad = image.clone();
        bad[512 + 40] ^= 1;
        assert_eq!(open(&bad, &windows()), None, "the backup header serves");
        bad[HOST_LEN - 512 + 40] ^= 1;
        assert_eq!(open(&bad, &windows()), Some(VgptError::HostTable));

        // A clone of another disk is refused.
        let a = VirtualGpt::new(VecBlockBackend::new(image.clone()), 512, &windows()).unwrap();
        let mut b = VirtualGpt::new(VecBlockBackend::new(image), 512, &windows()[..2]).unwrap();
        let mut saved = Vec::new();
        a.save_state(&mut saved).unwrap();
        assert_eq!(b.load_state(&mut StateReader::new(&saved)), Err(SnapError::Layout));
    }
}
