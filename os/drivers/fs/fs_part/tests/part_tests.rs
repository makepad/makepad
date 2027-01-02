//! Host tests for `fs_part` covering GPT primary + backup fallback, MBR + EBR chains,
//! hostile EBR cycles & OOB rejections, superfloppy/ISO-hybrid `<= 16 KiB` I/O budget,
//! and the full 9-filesystem volume magic table + BitLocker handling.
#![forbid(unsafe_code)]

use fs_common::binary::crc32_ieee;
use fs_common::{BlockReader, FsError, FsKind};
use fs_part::{probe_fs_kind, scan_disk, PartitionTableKind};
use std::collections::BTreeMap;

/// Sparse sector-backed counting `BlockReader` so tests can synthesize multi-MiB/GiB
/// disk geometries with tiny RAM and verify exact bytes read (`<= 16 KiB`).
struct SparseDisk {
    sector_size: u32,
    sector_count: u64,
    sectors: BTreeMap<u64, Vec<u8>>,
    bytes_read: u64,
    /// Reads touching these sectors fail.
    bad: BTreeMap<u64, FsError>,
}

impl SparseDisk {
    fn new(sector_size: u32, sector_count: u64) -> Self {
        Self {
            sector_size,
            sector_count,
            sectors: BTreeMap::new(),
            bytes_read: 0,
            bad: BTreeMap::new(),
        }
    }

    fn write_bytes(&mut self, byte_off: u64, data: &[u8]) {
        let ss = u64::from(self.sector_size);
        let mut pos = 0usize;
        while pos < data.len() {
            let cur = byte_off + pos as u64;
            let lba = cur / ss;
            let in_sec = (cur % ss) as usize;
            let take = (self.sector_size as usize - in_sec).min(data.len() - pos);
            let sec = self
                .sectors
                .entry(lba)
                .or_insert_with(|| vec![0u8; self.sector_size as usize]);
            sec[in_sec..in_sec + take].copy_from_slice(&data[pos..pos + take]);
            pos += take;
        }
    }

    fn write_lba(&mut self, lba: u64, data: &[u8]) {
        self.write_bytes(lba * u64::from(self.sector_size), data);
    }

    fn reset_read_count(&mut self) {
        self.bytes_read = 0;
    }
}

impl BlockReader for SparseDisk {
    fn sector_size(&self) -> u32 {
        self.sector_size
    }

    fn sector_count(&self) -> u64 {
        self.sector_count
    }

    fn read_sectors(&mut self, start_lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        let ss = self.sector_size as usize;
        if buf.len() % ss != 0 {
            return Err(FsError::InvalidArg);
        }
        let n = (buf.len() / ss) as u64;
        let end = start_lba.checked_add(n).ok_or(FsError::InvalidArg)?;
        if end > self.sector_count {
            return Err(FsError::InvalidArg);
        }
        if let Some((_, e)) = self.bad.range(start_lba..end).next() {
            return Err(e.clone());
        }
        for i in 0..n {
            let dst = &mut buf[i as usize * ss..(i as usize + 1) * ss];
            if let Some(sec) = self.sectors.get(&(start_lba + i)) {
                dst.copy_from_slice(sec);
            } else {
                dst.fill(0);
            }
        }
        self.bytes_read += buf.len() as u64;
        Ok(())
    }
}

fn make_fat_vbr(kind: FsKind, with_fat_sig: bool) -> [u8; 512] {
    let mut b = [0u8; 512];
    b[0] = 0xEB;
    b[1] = 0x58;
    b[2] = 0x90;
    b[11..13].copy_from_slice(&512u16.to_le_bytes()); // bps
    b[13] = 1; // spc
    b[14..16].copy_from_slice(&32u16.to_le_bytes()); // reserved
    b[16] = 2; // num_fats
    match kind {
        FsKind::Fat12 => {
            b[17..19].copy_from_slice(&224u16.to_le_bytes());
            b[19..21].copy_from_slice(&2880u16.to_le_bytes()); // < 4085 clusters
            b[22..24].copy_from_slice(&9u16.to_le_bytes());
            if with_fat_sig {
                b[54..62].copy_from_slice(b"FAT12   ");
            }
        }
        FsKind::Fat16 => {
            b[17..19].copy_from_slice(&512u16.to_le_bytes());
            b[19..21].copy_from_slice(&32_768u16.to_le_bytes()); // ~32k clusters (4085..65525)
            b[22..24].copy_from_slice(&128u16.to_le_bytes());
            if with_fat_sig {
                b[54..62].copy_from_slice(b"FAT16   ");
            }
        }
        FsKind::Fat32 => {
            b[17..19].copy_from_slice(&0u16.to_le_bytes());
            b[19..21].copy_from_slice(&0u16.to_le_bytes());
            b[22..24].copy_from_slice(&0u16.to_le_bytes());
            b[32..36].copy_from_slice(&131_072u32.to_le_bytes()); // > 65525 clusters
            b[36..40].copy_from_slice(&1024u32.to_le_bytes());
            b[44..48].copy_from_slice(&2u32.to_le_bytes()); // root_cluster
            if with_fat_sig {
                b[82..90].copy_from_slice(b"FAT32   ");
            }
        }
        _ => panic!("not FAT"),
    }
    b[510] = 0x55;
    b[511] = 0xAA;
    b
}

fn make_exfat_vbr() -> [u8; 512] {
    let mut b = [0u8; 512];
    b[0] = 0xEB;
    b[1] = 0x76;
    b[2] = 0x90;
    b[3..11].copy_from_slice(b"EXFAT   ");
    // [11..64] are already zeroed.
    b[108] = 9; // 512 B sectors
    b[109] = 3; // 4 KiB clusters
    b[110] = 1; // 1 FAT
    b[510] = 0x55;
    b[511] = 0xAA;
    b
}

fn make_ntfs_vbr() -> [u8; 512] {
    let mut b = [0u8; 512];
    b[0] = 0xEB;
    b[1] = 0x52;
    b[2] = 0x90;
    b[3..11].copy_from_slice(b"NTFS    ");
    b[11..13].copy_from_slice(&512u16.to_le_bytes());
    b[13] = 8; // 4 KiB clusters
    b[40..48].copy_from_slice(&65_536u64.to_le_bytes()); // total_sectors
    b[48..56].copy_from_slice(&4u64.to_le_bytes()); // mft_lcn
    b[510] = 0x55;
    b[511] = 0xAA;
    b
}

fn make_bitlocker_vbr() -> [u8; 512] {
    let mut b = [0u8; 512];
    b[0] = 0xEB;
    b[1] = 0x58;
    b[2] = 0x90;
    b[3..11].copy_from_slice(b"-FVE-FS-");
    b[510] = 0x55;
    b[511] = 0xAA;
    b
}

fn make_ext_sb(kind: FsKind) -> [u8; 1024] {
    let mut sb = [0u8; 1024];
    sb[0x04..0x08].copy_from_slice(&8192u32.to_le_bytes()); // s_blocks_count_lo
    sb[0x18..0x1C].copy_from_slice(&2u32.to_le_bytes()); // 4 KiB blocks
    sb[0x20..0x24].copy_from_slice(&8192u32.to_le_bytes()); // s_blocks_per_group
    sb[0x28..0x2C].copy_from_slice(&2048u32.to_le_bytes()); // s_inodes_per_group
    sb[0x38..0x3A].copy_from_slice(&0xEF53u16.to_le_bytes());
    match kind {
        FsKind::Ext2 => {}
        FsKind::Ext3 => {
            sb[0x5C..0x60].copy_from_slice(&0x0004u32.to_le_bytes()); // HAS_JOURNAL
        }
        FsKind::Ext4 => {
            sb[0x5C..0x60].copy_from_slice(&0x0004u32.to_le_bytes());
            sb[0x60..0x64].copy_from_slice(&0x0040u32.to_le_bytes()); // EXTENTS
        }
        _ => panic!("not ext"),
    }
    sb
}

fn make_iso_pvd() -> [u8; 2048] {
    let mut pvd = [0u8; 2048];
    pvd[0] = 1;
    pvd[1..6].copy_from_slice(b"CD001");
    pvd[6] = 1;
    pvd[128..130].copy_from_slice(&2048u16.to_le_bytes());
    pvd[130..132].copy_from_slice(&2048u16.to_be_bytes());
    pvd
}

fn write_mbr_entry(sector: &mut [u8], idx: usize, status: u8, part_type: u8, start: u32, count: u32) {
    let base = 446 + idx * 16;
    sector[base] = status;
    sector[base + 4] = part_type;
    sector[base + 8..base + 12].copy_from_slice(&start.to_le_bytes());
    sector[base + 12..base + 16].copy_from_slice(&count.to_le_bytes());
    sector[510] = 0x55;
    sector[511] = 0xAA;
}

fn build_gpt_header(
    my_lba: u64,
    alt_lba: u64,
    first_usable: u64,
    last_usable: u64,
    entries_lba: u64,
    num_entries: u32,
    entry_size: u32,
    entries_crc: u32,
) -> [u8; 512] {
    let mut h = [0u8; 512];
    h[0..8].copy_from_slice(b"EFI PART");
    h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
    h[12..16].copy_from_slice(&92u32.to_le_bytes());
    h[24..32].copy_from_slice(&my_lba.to_le_bytes());
    h[32..40].copy_from_slice(&alt_lba.to_le_bytes());
    h[40..48].copy_from_slice(&first_usable.to_le_bytes());
    h[48..56].copy_from_slice(&last_usable.to_le_bytes());
    h[56..72].copy_from_slice(&[0x11; 16]);
    h[72..80].copy_from_slice(&entries_lba.to_le_bytes());
    h[80..84].copy_from_slice(&num_entries.to_le_bytes());
    h[84..88].copy_from_slice(&entry_size.to_le_bytes());
    h[88..92].copy_from_slice(&entries_crc.to_le_bytes());
    let crc = crc32_ieee(&h[0..92]);
    h[16..20].copy_from_slice(&crc.to_le_bytes());
    h
}

fn encode_gpt_entry(type_guid: [u8; 16], first_lba: u64, last_lba: u64, name: &str) -> [u8; 128] {
    let mut e = [0u8; 128];
    e[0..16].copy_from_slice(&type_guid);
    e[16..32].copy_from_slice(&[0xAA; 16]);
    e[32..40].copy_from_slice(&first_lba.to_le_bytes());
    e[40..48].copy_from_slice(&last_lba.to_le_bytes());
    let mut off = 56;
    for u in name.encode_utf16().take(36) {
        e[off..off + 2].copy_from_slice(&u.to_le_bytes());
        off += 2;
    }
    e
}

#[test]
fn gpt_primary_and_backup_fallback_ok() {
    let total_sectors = 500_000u64;
    let mut disk = SparseDisk::new(512, total_sectors);

    // Protective MBR at LBA 0
    let mut pmbr = [0u8; 512];
    write_mbr_entry(&mut pmbr, 0, 0x00, 0xEE, 1, (total_sectors - 1) as u32);
    disk.write_lba(0, &pmbr);

    // 3 GPT entries: FAT32, ext4, NTFS
    let mut array = vec![0u8; 128 * 128];
    let e0 = encode_gpt_entry([0x01; 16], 2048, 199_999, "USB_FAT32");
    let e1 = encode_gpt_entry([0x02; 16], 200_000, 299_999, "LinuxRoot");
    let e2 = encode_gpt_entry([0x03; 16], 300_000, 399_999, "WinData");
    array[0..128].copy_from_slice(&e0);
    array[128..256].copy_from_slice(&e1);
    array[256..384].copy_from_slice(&e2);
    let arr_crc = crc32_ieee(&array);

    let first_usable = 34u64;
    let last_usable = total_sectors - 34;
    let primary_hdr = build_gpt_header(1, total_sectors - 1, first_usable, last_usable, 2, 128, 128, arr_crc);
    let backup_hdr = build_gpt_header(
        total_sectors - 1,
        1,
        first_usable,
        last_usable,
        total_sectors - 33,
        128,
        128,
        arr_crc,
    );

    disk.write_lba(1, &primary_hdr);
    disk.write_lba(2, &array);
    disk.write_lba(total_sectors - 33, &array);
    disk.write_lba(total_sectors - 1, &backup_hdr);

    // Populate partition filesystem headers
    disk.write_lba(2048, &make_fat_vbr(FsKind::Fat32, true));
    disk.write_bytes(200_000 * 512 + 1024, &make_ext_sb(FsKind::Ext4));
    disk.write_lba(300_000, &make_ntfs_vbr());

    // 1. Primary GPT succeeds
    let probe = scan_disk(&mut disk).unwrap();
    assert_eq!(probe.table_kind, PartitionTableKind::Gpt);
    assert_eq!(probe.partitions.len(), 3);
    assert_eq!((probe.partitions[0].index, probe.partitions[0].name.as_str(), probe.partitions[0].fs_kind), (1, "USB_FAT32", FsKind::Fat32));
    assert_eq!((probe.partitions[1].index, probe.partitions[1].name.as_str(), probe.partitions[1].fs_kind), (2, "LinuxRoot", FsKind::Ext4));
    assert_eq!((probe.partitions[2].index, probe.partitions[2].name.as_str(), probe.partitions[2].fs_kind), (3, "WinData", FsKind::Ntfs));

    // 2. Corrupt primary LBA 1 header CRC -> falls back to backup GPT at last LBA!
    let mut bad_primary = primary_hdr;
    bad_primary[16] ^= 0xFF;
    disk.write_lba(1, &bad_primary);
    let probe2 = scan_disk(&mut disk).unwrap();
    assert_eq!(probe2.table_kind, PartitionTableKind::Gpt);
    assert_eq!(probe2.partitions, probe.partitions);

    // 3. Corrupt backup GPT as well -> returns fallback/empty cleanly without panic
    let mut bad_backup = backup_hdr;
    bad_backup[16] ^= 0xFF;
    disk.write_lba(total_sectors - 1, &bad_backup);
    let probe3 = scan_disk(&mut disk).unwrap();
    assert_eq!(probe3.table_kind, PartitionTableKind::Superfloppy);
    assert!(probe3.partitions.is_empty());

    // 4. An unreadable primary header or entry array uses the backup as well.
    disk.write_lba(1, &primary_hdr);
    disk.write_lba(total_sectors - 1, &backup_hdr);
    for lba in [1, 2] {
        disk.bad = BTreeMap::from([(lba, FsError::Io)]);
        assert_eq!(scan_disk(&mut disk).unwrap(), probe);
    }

    // 5. An unreadable partition stays listed and hides no other.
    disk.bad = BTreeMap::from([(200_000, FsError::Io), (200_002, FsError::Io)]);
    let partial = scan_disk(&mut disk).unwrap();
    let kinds: Vec<_> = partial.partitions.iter().map(|p| p.fs_kind).collect();
    assert_eq!(kinds, [FsKind::Fat32, FsKind::Unknown, FsKind::Ntfs]);

    // 6. With both copies unreadable there is no table to report.
    disk.bad = BTreeMap::from([(1, FsError::Io), (total_sectors - 1, FsError::Io)]);
    assert_eq!(scan_disk(&mut disk).unwrap_err(), FsError::Io);

    // 7. A removed disk is an error wherever it is noticed.
    for lba in [1, 2, 200_000] {
        disk.bad = BTreeMap::from([(lba, FsError::DeviceGone)]);
        assert_eq!(scan_disk(&mut disk).unwrap_err(), FsError::DeviceGone);
    }
}

#[test]
fn mbr_primary_and_ebr_chain_ok() {
    let mut disk = SparseDisk::new(512, 600_000);
    let mut mbr = [0u8; 512];
    // Primary 1: FAT16 at LBA 2048
    write_mbr_entry(&mut mbr, 0, 0x80, 0x06, 2048, 40_000);
    // Primary 2: ext3 at LBA 50_000
    write_mbr_entry(&mut mbr, 1, 0x00, 0x83, 50_000, 40_000);
    // Extended container (0x0F) at LBA 100_000..500_000
    write_mbr_entry(&mut mbr, 2, 0x00, 0x0F, 100_000, 400_000);
    disk.write_lba(0, &mbr);

    // EBR 1 at 100_000: logical 5 at +63 (100_063, len 50_000, exFAT), next EBR at ext_base + 60_000
    let mut ebr1 = [0u8; 512];
    write_mbr_entry(&mut ebr1, 0, 0x00, 0x07, 63, 50_000);
    write_mbr_entry(&mut ebr1, 1, 0x00, 0x05, 60_000, 100_000);
    disk.write_lba(100_000, &ebr1);

    // EBR 2 at 160_000: logical 6 at +63 (160_063, len 50_000, NTFS), next EBR at ext_base + 120_000
    let mut ebr2 = [0u8; 512];
    write_mbr_entry(&mut ebr2, 0, 0x00, 0x07, 63, 50_000);
    write_mbr_entry(&mut ebr2, 1, 0x00, 0x05, 120_000, 100_000);
    disk.write_lba(160_000, &ebr2);

    // EBR 3 at 220_000: logical 7 at +63 (220_063, len 150_000, FAT32), end of chain
    let mut ebr3 = [0u8; 512];
    write_mbr_entry(&mut ebr3, 0, 0x00, 0x0C, 63, 150_000);
    disk.write_lba(220_000, &ebr3);

    disk.write_lba(2048, &make_fat_vbr(FsKind::Fat16, true));
    disk.write_bytes(50_000 * 512 + 1024, &make_ext_sb(FsKind::Ext3));
    disk.write_lba(100_063, &make_exfat_vbr());
    disk.write_lba(160_063, &make_ntfs_vbr());
    disk.write_lba(220_063, &make_fat_vbr(FsKind::Fat32, true));

    let probe = scan_disk(&mut disk).unwrap();
    assert_eq!(probe.table_kind, PartitionTableKind::Mbr);
    assert_eq!(probe.partitions.len(), 5);
    assert_eq!((probe.partitions[0].index, probe.partitions[0].start_lba, probe.partitions[0].fs_kind), (1, 2048, FsKind::Fat16));
    assert_eq!((probe.partitions[1].index, probe.partitions[1].start_lba, probe.partitions[1].fs_kind), (2, 50_000, FsKind::Ext3));
    assert_eq!((probe.partitions[2].index, probe.partitions[2].start_lba, probe.partitions[2].fs_kind), (5, 100_063, FsKind::ExFat));
    assert_eq!((probe.partitions[3].index, probe.partitions[3].start_lba, probe.partitions[3].fs_kind), (6, 160_063, FsKind::Ntfs));
    assert_eq!((probe.partitions[4].index, probe.partitions[4].start_lba, probe.partitions[4].fs_kind), (7, 220_063, FsKind::Fat32));

    // An unreadable link ends the chain and keeps the partitions before it.
    disk.bad = BTreeMap::from([(160_000, FsError::Io)]);
    assert_eq!(scan_disk(&mut disk).unwrap().partitions, probe.partitions[..3]);
    disk.bad = BTreeMap::from([(160_000, FsError::DeviceGone)]);
    assert_eq!(scan_disk(&mut disk).unwrap_err(), FsError::DeviceGone);
}

#[test]
fn mbr_ebr_cycle_and_oob_no_panic() {
    // 1. Self-looping EBR (EBR at 1000 points next EBR to ext_base + 0 == 1000)
    let mut disk = SparseDisk::new(512, 10_000);
    let mut mbr = [0u8; 512];
    write_mbr_entry(&mut mbr, 0, 0x00, 0x0F, 1000, 5000);
    disk.write_lba(0, &mbr);

    let mut self_ebr = [0u8; 512];
    write_mbr_entry(&mut self_ebr, 0, 0x00, 0x07, 63, 500);
    write_mbr_entry(&mut self_ebr, 1, 0x00, 0x05, 0, 500);
    disk.write_lba(1000, &self_ebr);
    let probe = scan_disk(&mut disk).unwrap();
    assert_eq!(probe.table_kind, PartitionTableKind::Mbr);
    assert_eq!(probe.partitions.len(), 1);

    // 2. 2-node EBR cycle (1000 -> 2000 -> 3000 -> 2000)
    let mut ebr_a = [0u8; 512];
    write_mbr_entry(&mut ebr_a, 0, 0x00, 0x07, 63, 500);
    write_mbr_entry(&mut ebr_a, 1, 0x00, 0x05, 1000, 1000); // ext_base + 1000 = 2000
    disk.write_lba(1000, &ebr_a);

    let mut ebr_b = [0u8; 512];
    write_mbr_entry(&mut ebr_b, 0, 0x00, 0x07, 63, 500);
    write_mbr_entry(&mut ebr_b, 1, 0x00, 0x05, 2000, 1000); // ext_base + 2000 = 3000
    disk.write_lba(2000, &ebr_b);

    let mut ebr_c = [0u8; 512];
    write_mbr_entry(&mut ebr_c, 0, 0x00, 0x07, 63, 500);
    write_mbr_entry(&mut ebr_c, 1, 0x00, 0x05, 1000, 1000); // cycles back to 2000
    disk.write_lba(3000, &ebr_c);
    let probe_cycle = scan_disk(&mut disk).unwrap();
    assert_eq!(probe_cycle.partitions.len(), 3);

    // 3. OOB primary partition length rejected cleanly (no panic)
    let mut oob_disk = SparseDisk::new(512, 1000);
    let mut bad_mbr = [0u8; 512];
    write_mbr_entry(&mut bad_mbr, 0, 0x80, 0x0C, 500, 1000); // ends at 1500 > 1000
    oob_disk.write_lba(0, &bad_mbr);
    let probe_oob = scan_disk(&mut oob_disk).unwrap();
    assert_eq!(probe_oob.table_kind, PartitionTableKind::Superfloppy);
    assert!(probe_oob.partitions.is_empty());
}

#[test]
fn superfloppy_and_isohybrid_disambiguation_ok() {
    // 1. Partitionless FAT32
    let mut fat32 = SparseDisk::new(512, 200_000);
    fat32.write_lba(0, &make_fat_vbr(FsKind::Fat32, true));
    let p = scan_disk(&mut fat32).unwrap();
    assert_eq!(p.table_kind, PartitionTableKind::Superfloppy);
    assert_eq!(p.partitions.len(), 1);
    assert_eq!((p.partitions[0].index, p.partitions[0].fs_kind), (0, FsKind::Fat32));
    assert!(fat32.bytes_read <= 16_384, "FAT32 probe read {} bytes > 16 KiB", fat32.bytes_read);

    // 2. Partitionless exFAT
    let mut exfat = SparseDisk::new(512, 200_000);
    exfat.write_lba(0, &make_exfat_vbr());
    let p = scan_disk(&mut exfat).unwrap();
    assert_eq!(p.table_kind, PartitionTableKind::Superfloppy);
    assert_eq!(p.partitions[0].fs_kind, FsKind::ExFat);
    assert!(exfat.bytes_read <= 16_384, "exFAT probe read {} bytes > 16 KiB", exfat.bytes_read);

    // 3. Partitionless ext4
    let mut ext4 = SparseDisk::new(512, 200_000);
    ext4.write_bytes(1024, &make_ext_sb(FsKind::Ext4));
    let p = scan_disk(&mut ext4).unwrap();
    assert_eq!(p.table_kind, PartitionTableKind::Superfloppy);
    assert_eq!(p.partitions[0].fs_kind, FsKind::Ext4);
    assert!(ext4.bytes_read <= 16_384, "ext4 probe read {} bytes > 16 KiB", ext4.bytes_read);

    // 4. Partitionless NTFS
    let mut ntfs = SparseDisk::new(512, 200_000);
    ntfs.write_lba(0, &make_ntfs_vbr());
    let p = scan_disk(&mut ntfs).unwrap();
    assert_eq!(p.table_kind, PartitionTableKind::Superfloppy);
    assert_eq!(p.partitions[0].fs_kind, FsKind::Ntfs);
    assert!(ntfs.bytes_read <= 16_384, "NTFS probe read {} bytes > 16 KiB", ntfs.bytes_read);

    // 5. ISO-hybrid: MBR with partition 1 at LBA 0 + EFI FAT16 partition 2 + CD001 at 32768
    let mut iso_hybrid = SparseDisk::new(512, 100_000);
    let mut mbr = [0u8; 512];
    write_mbr_entry(&mut mbr, 0, 0x80, 0x17, 0, 80_000);
    write_mbr_entry(&mut mbr, 1, 0x00, 0xEF, 200, 40_000);
    iso_hybrid.write_lba(0, &mbr);
    iso_hybrid.write_bytes(32_768, &make_iso_pvd());
    iso_hybrid.write_lba(200, &make_fat_vbr(FsKind::Fat16, true));

    let p = scan_disk(&mut iso_hybrid).unwrap();
    assert_eq!(p.table_kind, PartitionTableKind::IsoHybrid);
    assert_eq!(p.partitions.len(), 2);
    assert_eq!((p.partitions[0].index, p.partitions[0].start_lba, p.partitions[0].fs_kind), (1, 0, FsKind::Iso9660));
    assert_eq!((p.partitions[1].index, p.partitions[1].start_lba, p.partitions[1].fs_kind), (2, 200, FsKind::Fat16));
    assert!(iso_hybrid.bytes_read <= 16_384, "ISO-hybrid probe read {} bytes > 16 KiB", iso_hybrid.bytes_read);
}

#[test]
fn magic_table_all_filesystems_and_bitlocker_ok() {
    let cases: &[(FsKind, Box<dyn Fn(&mut SparseDisk)>)] = &[
        (FsKind::Fat12, Box::new(|d| d.write_lba(0, &make_fat_vbr(FsKind::Fat12, true)))),
        (FsKind::Fat16, Box::new(|d| d.write_lba(0, &make_fat_vbr(FsKind::Fat16, true)))),
        (FsKind::Fat32, Box::new(|d| d.write_lba(0, &make_fat_vbr(FsKind::Fat32, true)))),
        (FsKind::ExFat, Box::new(|d| d.write_lba(0, &make_exfat_vbr()))),
        (FsKind::Ext2, Box::new(|d| d.write_bytes(1024, &make_ext_sb(FsKind::Ext2)))),
        (FsKind::Ext3, Box::new(|d| d.write_bytes(1024, &make_ext_sb(FsKind::Ext3)))),
        (FsKind::Ext4, Box::new(|d| d.write_bytes(1024, &make_ext_sb(FsKind::Ext4)))),
        (FsKind::Ntfs, Box::new(|d| d.write_lba(0, &make_ntfs_vbr()))),
        (FsKind::Iso9660, Box::new(|d| d.write_bytes(32_768, &make_iso_pvd()))),
    ];

    for (expected, init) in cases {
        let mut disk = SparseDisk::new(512, 200_000);
        init(&mut disk);
        disk.reset_read_count();
        let got = probe_fs_kind(&mut disk, 0, 200_000).unwrap();
        assert_eq!(got, *expected, "magic probe mismatch for {expected:?}");
        assert!(disk.bytes_read <= 8192, "{expected:?} probe read {} bytes > 8 KiB", disk.bytes_read);
    }

    // Reformatted FAT32-over-stale-ext4 disambiguation: FAT32 VBR at 0 + stale ext4 SB at 1024 -> Fat32!
    let mut reformatted = SparseDisk::new(512, 200_000);
    reformatted.write_lba(0, &make_fat_vbr(FsKind::Fat32, true));
    reformatted.write_bytes(1024, &make_ext_sb(FsKind::Ext4));
    assert_eq!(probe_fs_kind(&mut reformatted, 0, 200_000).unwrap(), FsKind::Fat32);

    // BitLocker `"-FVE-FS-"` returns FsKind::Unknown cleanly.
    let mut bitlocker = SparseDisk::new(512, 200_000);
    bitlocker.write_lba(0, &make_bitlocker_vbr());
    assert_eq!(probe_fs_kind(&mut bitlocker, 0, 200_000).unwrap(), FsKind::Unknown);
}
