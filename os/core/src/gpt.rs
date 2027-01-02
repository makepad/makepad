//! GPT examination and the NVMe write window (`WriteWindow`): lane 5A.
//!
//! MakepadOS shares its SSD with other operating systems. It may write only inside a verified
//! Store or Home partition. Each grant is a separate `WriteWindow`: a value
//! with private fields that nothing else in the workspace can build. Every NVM Write and Flush
//! takes one (`nvme::sqe_write`, `nvme::sqe_flush`), so a disk `examine` refused cannot be
//! written at all.
//!
//! `examine` grants a window only when all of this holds:
//! 1. LBA 0 is a protective MBR: one `0xEE` record starting at LBA 1 and no other record.
//! 2. The primary and the backup GPT header both pass their CRC, sit where they say they do
//!    and agree on the disk GUID, the usable range and the entry array.
//! 3. Both entry arrays agree and pass that CRC. Exactly one Store and at most one requested Home.
//! 4. Each grant lies inside the usable range and the namespace and overlaps no other entry.
//! 5. The namespace has 512 B or 4 KiB LBAs (`nvme::ns_geometry` also refuses metadata and
//!    protection information before `examine` is called).
//!
//! Anything else is a `GptRefusal` and the disk stays read-only.
//!
//! Cost: one read of LBA 0 and 1, one of the backup header, and three passes over the
//! entry arrays (16 KiB each on an ordinary disk), streamed through the caller's scratch.
//! Nothing here allocates.
#![deny(unsafe_code)]

use crate::abi::crc32_ieee;
use crate::hal::HalError;
use crate::store::{STORE_BLOCK_SIZE, STORE_MIN_BLOCKS};

pub const GPT_SIGNATURE: [u8; 8] = *b"EFI PART";
/// 4D4B5053-544F-5245-8D01-4D414B455041, as stored on disk (first three fields little-endian).
pub const MAKEPADOS_STORE_TYPE_GUID: [u8; 16] = [0x53, 0x50, 0x4B, 0x4D, 0x4F, 0x54, 0x45, 0x52, 0x8D, 0x01, 0x4D, 0x41, 0x4B, 0x45, 0x50, 0x41];
/// "MKPHOMEF", 4D4B5048-4F4D-4546-8D01-4D414B455041, in GPT byte order.
pub const MAKEPADOS_HOME_TYPE_GUID: [u8; 16] = *b"HPKMMOFE\x8d\x01MAKEPA";
/// Reserve the conventional primary GPT area even on 4 KiB media.
pub const MIN_STORE_FIRST_LBA: u64 = 34;
pub const FORMAT_REQUEST_MAGIC: [u8; 8] = *b"MKPFMT01";
pub const FORMAT_REQUEST_VERSION: u32 = 1;
/// Bytes of a format request: magic, version, a zero word, disk GUID, partition GUID, CRC-32.
pub const FORMAT_REQUEST_LEN: usize = 52;

pub const GPT_REVISION: u32 = 0x0001_0000;
pub const GPT_HEADER_LEN: usize = 92;
pub const GPT_ENTRY_LEN: usize = 128;
/// Entries in a table `write_table` makes.
pub const GPT_TABLE_ENTRIES: u32 = 128;
pub const MBR_SIGNATURE_AT: usize = 510;
pub const MBR_RECORDS_AT: usize = 446;
pub const MBR_RECORD_LEN: usize = 16;
pub const MBR_TYPE_PROTECTIVE: u8 = 0xEE;

const BLOCK_SHIFT: u8 = STORE_BLOCK_SIZE.trailing_zeros() as u8;
const MAX_LBA_SIZE: usize = 4096;
/// The most entries a table may claim. `write_table` and every common tool make 128; a header
/// that claims more than this is refused before its array is read, so a corrupt count cannot
/// hold the boot for a CRC over gigabytes.
pub const GPT_MAX_ENTRIES: u32 = 16_384;
/// A partition's name in its entry: UTF-16LE from this offset, this many units at most.
const GPT_NAME_AT: usize = 56;
pub const GPT_NAME_UNITS: usize = 36;
/// The namespace id of a window that is on no NVMe namespace (an image file): no NVMe Write or
/// Flush is ever built from it. NVMe itself never gives a namespace this id.
pub const NSID_NONE: u32 = 0;

pub struct NsGeometry {
    pub lba_count: u64,
    pub lba_shift: u8, // 9 or 12
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GptHeader {
    pub my_lba: u64,
    pub alternate_lba: u64,
    pub first_usable: u64,
    pub last_usable: u64,
    pub disk_guid: [u8; 16],
    pub entries_lba: u64,
    pub num_entries: u32,
    pub entry_size: u32,
    pub entries_crc: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GptEntry {
    pub type_guid: [u8; 16],
    pub unique_guid: [u8; 16],
    pub first_lba: u64,
    pub last_lba: u64, // inclusive
    pub attrs: u64,
}

fn rd32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}
fn rd64(b: &[u8], at: usize) -> u64 {
    u64::from(rd32(b, at)) | u64::from(rd32(b, at + 4)) << 32
}
fn guid_at(b: &[u8], at: usize) -> [u8; 16] {
    let mut guid = [0; 16];
    guid.copy_from_slice(&b[at..at + 16]);
    guid
}

/// IEEE CRC-32 over data that arrives in pieces (the entry array, one read at a time).
struct Crc32(u32);

impl Crc32 {
    const fn new() -> Self {
        Self(0xFFFF_FFFF)
    }
    fn update(&mut self, bytes: &[u8]) {
        for &b in bytes {
            let mut c = self.0 ^ u32::from(b);
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            self.0 = c;
        }
    }
    fn finish(&self) -> u32 {
        self.0 ^ 0xFFFF_FFFF
    }
}

impl GptHeader {
    /// The header in `lba` (one whole LBA), if its signature, revision, size and CRC hold.
    pub fn decode(lba: &[u8]) -> Option<Self> {
        if lba.len() < GPT_HEADER_LEN || lba[0..8] != GPT_SIGNATURE || rd32(lba, 8) != GPT_REVISION {
            return None;
        }
        let header_size = rd32(lba, 12) as usize;
        if !(GPT_HEADER_LEN..=lba.len()).contains(&header_size) {
            return None;
        }
        // The CRC covers the header with its own field as zero.
        let mut crc = Crc32::new();
        crc.update(&lba[..16]);
        crc.update(&[0; 4]);
        crc.update(&lba[20..header_size]);
        if crc.finish() != rd32(lba, 16) {
            return None;
        }
        Some(Self {
            my_lba: rd64(lba, 24),
            alternate_lba: rd64(lba, 32),
            first_usable: rd64(lba, 40),
            last_usable: rd64(lba, 48),
            disk_guid: guid_at(lba, 56),
            entries_lba: rd64(lba, 72),
            num_entries: rd32(lba, 80),
            entry_size: rd32(lba, 84),
            entries_crc: rd32(lba, 88),
        })
    }

    /// Writes the 92-byte header with its CRC at the start of `lba` and zeroes the rest.
    pub fn encode(&self, lba: &mut [u8]) {
        lba.fill(0);
        lba[0..8].copy_from_slice(&GPT_SIGNATURE);
        lba[8..12].copy_from_slice(&GPT_REVISION.to_le_bytes());
        lba[12..16].copy_from_slice(&(GPT_HEADER_LEN as u32).to_le_bytes());
        lba[24..32].copy_from_slice(&self.my_lba.to_le_bytes());
        lba[32..40].copy_from_slice(&self.alternate_lba.to_le_bytes());
        lba[40..48].copy_from_slice(&self.first_usable.to_le_bytes());
        lba[48..56].copy_from_slice(&self.last_usable.to_le_bytes());
        lba[56..72].copy_from_slice(&self.disk_guid);
        lba[72..80].copy_from_slice(&self.entries_lba.to_le_bytes());
        lba[80..84].copy_from_slice(&self.num_entries.to_le_bytes());
        lba[84..88].copy_from_slice(&self.entry_size.to_le_bytes());
        lba[88..92].copy_from_slice(&self.entries_crc.to_le_bytes());
        let crc = crc32_ieee(&lba[..GPT_HEADER_LEN]);
        lba[16..20].copy_from_slice(&crc.to_le_bytes());
    }

    /// LBAs the entry array takes.
    fn array_lbas(&self, lba_size: u64) -> u64 {
        (u64::from(self.num_entries) * u64::from(self.entry_size)).div_ceil(lba_size)
    }
}

impl GptEntry {
    pub fn decode(bytes: &[u8]) -> Self {
        Self { type_guid: guid_at(bytes, 0), unique_guid: guid_at(bytes, 16), first_lba: rd64(bytes, 32), last_lba: rd64(bytes, 40), attrs: rd64(bytes, 48) }
    }

    /// Writes the entry's 56 bytes; the name that follows them is left as it is.
    pub fn encode(&self, bytes: &mut [u8]) {
        bytes[0..16].copy_from_slice(&self.type_guid);
        bytes[16..32].copy_from_slice(&self.unique_guid);
        bytes[32..40].copy_from_slice(&self.first_lba.to_le_bytes());
        bytes[40..48].copy_from_slice(&self.last_lba.to_le_bytes());
        bytes[48..56].copy_from_slice(&self.attrs.to_le_bytes());
    }

    /// An unused slot of the array: the all-zero type GUID.
    pub fn is_unused(&self) -> bool {
        self.type_guid == [0; 16]
    }
}

/// The only proof that writes are allowed. Fields are private; only `examine` builds one.
#[derive(Debug, PartialEq, Eq)]
pub struct WriteWindow {
    nsid: u32,
    first_lba: u64,
    last_lba: u64,
    lba_shift: u8,
    disk_guid: [u8; 16],
    part_guid: [u8; 16],
}

#[derive(Debug)]
pub struct DiskWindows {
    pub store: WriteWindow,
    pub home: Option<WriteWindow>,
    /// The non-overlapping entry immediately before Store. This grants no writes.
    pub predecessor: Option<GptEntry>,
}

impl WriteWindow {
    /// Translate a whole partition-relative transfer before touching the device.
    pub fn block_range(&self, block: u64, bytes: usize) -> Result<u64, HalError> {
        if bytes == 0 || bytes % STORE_BLOCK_SIZE != 0 ||
            block.checked_add((bytes / STORE_BLOCK_SIZE) as u64).is_none_or(|end| end > self.blocks_4k()) {
            return Err(HalError::InvalidArg);
        }
        Ok(self.lba_of_block(block))
    }

    /// `nlb` LBAs from `slba` all lie inside the window. Checked arithmetic; `nlb >= 1`.
    pub fn contains(&self, slba: u64, nlb: u32) -> bool {
        nlb >= 1 && slba >= self.first_lba && slba.checked_add(u64::from(nlb) - 1).is_some_and(|last| last <= self.last_lba)
    }

    /// The window's size in 4 KiB blocks: the store's block count.
    pub fn blocks_4k(&self) -> u64 {
        (self.last_lba - self.first_lba + 1) >> (BLOCK_SHIFT - self.lba_shift)
    }

    /// The LBA at which 4 KiB block `block` of the window starts. A block past the window
    /// gives an LBA that `contains` refuses.
    pub fn lba_of_block(&self, block: u64) -> u64 {
        if block >= self.blocks_4k() {
            return u64::MAX;
        }
        self.first_lba + (block << (BLOCK_SHIFT - self.lba_shift))
    }

    /// The disk GUID and the partition's unique GUID.
    pub fn guids(&self) -> (&[u8; 16], &[u8; 16]) {
        (&self.disk_guid, &self.part_guid)
    }

    pub fn first_lba(&self) -> u64 {
        self.first_lba
    }

    /// The last LBA of the window, inclusive.
    pub fn last_lba(&self) -> u64 {
        self.last_lba
    }

    pub fn lba_shift(&self) -> u8 {
        self.lba_shift
    }

    /// The NVMe namespace the examined disk is: the only one a Write or Flush made from this
    /// window can name. `NSID_NONE` for a window that `examine` made of an image.
    pub fn nsid(&self) -> u32 {
        self.nsid
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GptRefusal {
    NoProtectiveMbr,
    HybridMbr,
    PrimaryHeader,
    BackupHeader,
    HeadersDisagree,
    EntriesCrc,
    EntrySize,
    /// The header claims no entries, or more than `GPT_MAX_ENTRIES`.
    EntryCount,
    NoStorePartition,
    AmbiguousStorePartitions(u32),
    AmbiguousHomePartitions(u32),
    OutOfUsableRange,
    BeyondNamespace,
    Overlap,
    TooSmall,
    Geometry,
}

/// Reads whole LBAs: `buf` is a multiple of the LBA size, filled from `lba` onwards.
pub trait LbaRead {
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), HalError>;
}

/// Writes whole LBAs of a disk image. Image files and test disks implement it; the NVMe driver
/// does not: its only write path takes a `WriteWindow`.
pub trait LbaWrite {
    fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), HalError>;
}

/// Checks LBA 0: `0x55AA`, the protective record first, and nothing else.
fn check_protective_mbr(mbr: &[u8]) -> Result<(), GptRefusal> {
    let record = |n: usize| &mbr[MBR_RECORDS_AT + n * MBR_RECORD_LEN..MBR_RECORDS_AT + (n + 1) * MBR_RECORD_LEN];
    if mbr[MBR_SIGNATURE_AT] != 0x55 || mbr[MBR_SIGNATURE_AT + 1] != 0xAA || record(0)[4] != MBR_TYPE_PROTECTIVE || rd32(record(0), 8) != 1 {
        return Err(GptRefusal::NoProtectiveMbr);
    }
    // A hybrid MBR gives the same sectors to an operating system that never reads the GPT.
    if (1..4).any(|n| record(n).iter().any(|&b| b != 0)) {
        return Err(GptRefusal::HybridMbr);
    }
    Ok(())
}

/// The header's own numbers are consistent with where it was read (`at`) and with the size of
/// the namespace. `primary` selects on which side of the usable range its entry array lies.
fn header_layout_ok(h: &GptHeader, at: u64, lba_size: u64, lba_count: u64, primary: bool) -> bool {
    let (first_header, last_header) = if primary { (h.my_lba, h.alternate_lba) } else { (h.alternate_lba, h.my_lba) };
    if h.my_lba != at || first_header != 1 || last_header >= lba_count || h.first_usable < 2 || h.first_usable > h.last_usable || h.last_usable >= last_header {
        return false;
    }
    let Some(array_end) = h.entries_lba.checked_add(h.array_lbas(lba_size)) else { return false };
    if primary {
        h.entries_lba >= 2 && array_end <= h.first_usable
    } else {
        h.entries_lba > h.last_usable && array_end <= h.my_lba
    }
}

/// Streams the entry array of `h` through `scratch`, as many LBAs a read as it holds, and
/// calls `each(index, entry bytes)`. `EntriesCrc` when a read fails or the CRC does not match;
/// what `each` saw counts only after an `Ok`.
fn scan_entries(dev: &mut impl LbaRead, h: &GptHeader, mirror: Option<&GptHeader>, lba_shift: u8, scratch: &mut [u8], mut each: impl FnMut(u32, &[u8])) -> Result<(), GptRefusal> {
    let lba_size = 1usize << lba_shift;
    let entry_size = h.entry_size as usize;
    let chunk_lbas = (scratch.len() / lba_size / if mirror.is_some() { 2 } else { 1 }) as u64;
    let mut remaining_lbas = h.array_lbas(lba_size as u64);
    let mut lba = h.entries_lba;
    let mut index = 0u32;
    let mut crc = Crc32::new();
    while remaining_lbas != 0 {
        let lbas = remaining_lbas.min(chunk_lbas);
        let (chunk, extra) = scratch.split_at_mut((lbas as usize) << lba_shift);
        dev.read(lba, chunk).map_err(|_| GptRefusal::EntriesCrc)?;
        // The last LBA of the array may hold fewer entries than fit.
        let entries = ((h.num_entries - index) as usize).min(chunk.len() / entry_size);
        if let Some(other) = mirror {
            let copy = &mut extra[..chunk.len()];
            dev.read(other.entries_lba + (lba - h.entries_lba), copy).map_err(|_| GptRefusal::EntriesCrc)?;
            if chunk[..entries * entry_size] != copy[..entries * entry_size] { return Err(GptRefusal::EntriesCrc); }
        }
        crc.update(&chunk[..entries * entry_size]);
        for bytes in chunk[..entries * entry_size].chunks_exact(entry_size) {
            each(index, bytes);
            index += 1;
        }
        lba += lbas;
        remaining_lbas -= lbas;
    }
    if index != h.num_entries || crc.finish() != h.entries_crc {
        return Err(GptRefusal::EntriesCrc);
    }
    Ok(())
}

/// Decides whether the disk behind `dev` has exactly one trustworthy MakepadOS partition, and
/// if so returns the window writes may go to: the partition trimmed inward to whole 4 KiB
/// blocks.
///
/// `scratch` is at least two LBAs. Entries are streamed through it: pass 1 (the primary array)
/// checks the CRC and finds the candidate, pass 2 (the backup array) checks its CRC, that it
/// holds the same candidate, and the candidate against every other entry for overlap.
/// The second pass also compares the two arrays byte for byte.
///
/// The window is on no NVMe namespace (`NSID_NONE`): this is for image files. The NVMe driver
/// calls `examine_namespace`.
pub fn examine(dev: &mut impl LbaRead, ns: &NsGeometry, scratch: &mut [u8]) -> Result<WriteWindow, GptRefusal> {
    examine_namespace(dev, NSID_NONE, ns, scratch)
}

/// `examine` for NVMe namespace `nsid`, which `dev` must read: the window carries the id, and
/// `nvme::sqe_write` and `nvme::sqe_flush` take it from there, so a window found on one
/// namespace can never direct a write to another.
pub fn examine_namespace(dev: &mut impl LbaRead, nsid: u32, ns: &NsGeometry, scratch: &mut [u8]) -> Result<WriteWindow, GptRefusal> {
    examine_partitions(dev, nsid, ns, scratch, false).map(|windows| windows.store)
}

/// Return the verified Store window and any contiguous predecessor, without granting Home writes.
pub fn examine_with_predecessor(
    dev: &mut impl LbaRead, nsid: u32, ns: &NsGeometry, scratch: &mut [u8],
) -> Result<(WriteWindow, Option<GptEntry>), GptRefusal> {
    examine_partitions(dev, nsid, ns, scratch, false).map(|w| (w.store, w.predecessor))
}

/// Grant independent Store and optional Home windows from the same verified namespace.
pub fn examine_namespace_windows(dev: &mut impl LbaRead, nsid: u32, ns: &NsGeometry, scratch: &mut [u8]) -> Result<DiskWindows, GptRefusal> {
    examine_partitions(dev, nsid, ns, scratch, true)
}

fn verified_headers(dev: &mut impl LbaRead, ns: &NsGeometry, scratch: &mut [u8]) -> Result<(GptHeader, GptHeader), GptRefusal> {
    if ns.lba_shift != 9 && ns.lba_shift != 12 {
        return Err(GptRefusal::Geometry);
    }
    let lba_size = 1usize << ns.lba_shift;
    if scratch.len() < 2 * lba_size || ns.lba_count < 3 {
        return Err(GptRefusal::Geometry);
    }

    // LBA 0 and 1 in one read: the protective MBR and the primary header.
    let head = &mut scratch[..2 * lba_size];
    dev.read(0, head).map_err(|_| GptRefusal::NoProtectiveMbr)?;
    check_protective_mbr(&head[..lba_size])?;
    let primary = GptHeader::decode(&head[lba_size..]).ok_or(GptRefusal::PrimaryHeader)?;
    if primary.my_lba == 1 && primary.alternate_lba >= ns.lba_count {
        // A table made for a larger disk: its backup half is not there.
        return Err(GptRefusal::BeyondNamespace);
    }
    if !header_layout_ok(&primary, 1, lba_size as u64, ns.lba_count, true) {
        return Err(GptRefusal::PrimaryHeader);
    }
    if primary.entry_size < GPT_ENTRY_LEN as u32 || !primary.entry_size.is_power_of_two() || primary.entry_size as usize > lba_size {
        return Err(GptRefusal::EntrySize);
    }
    if !(1..=GPT_MAX_ENTRIES).contains(&primary.num_entries) {
        return Err(GptRefusal::EntryCount);
    }

    let tail = &mut scratch[..lba_size];
    dev.read(primary.alternate_lba, tail).map_err(|_| GptRefusal::BackupHeader)?;
    let backup = GptHeader::decode(tail).ok_or(GptRefusal::BackupHeader)?;
    if !header_layout_ok(&backup, primary.alternate_lba, lba_size as u64, ns.lba_count, false) {
        return Err(GptRefusal::BackupHeader);
    }
    let agree = primary.disk_guid == backup.disk_guid
        && primary.first_usable == backup.first_usable
        && primary.last_usable == backup.last_usable
        && primary.num_entries == backup.num_entries
        && primary.entry_size == backup.entry_size
        && primary.entries_crc == backup.entries_crc;
    if !agree {
        return Err(GptRefusal::HeadersDisagree);
    }

    Ok((primary, backup))
}

/// Checks both headers and both entry arrays, and calls `each` with every used entry's index, the
/// entry and its UTF-16LE name. For a board that knows its partitions by more than a type: what
/// `each` saw counts only after an `Ok`, and whether the entries fit each other and the returned
/// primary header's usable range is the caller's to judge.
pub fn verify_table(dev: &mut impl LbaRead, ns: &NsGeometry, scratch: &mut [u8], mut each: impl FnMut(u32, &GptEntry, &[u8])) -> Result<GptHeader, GptRefusal> {
    let (primary, backup) = verified_headers(dev, ns, scratch)?;
    scan_entries(dev, &primary, Some(&backup), ns.lba_shift, scratch, |index, bytes| {
        let entry = GptEntry::decode(bytes);
        if !entry.is_unused() { each(index, &entry, &bytes[GPT_NAME_AT..GPT_ENTRY_LEN]); }
    })?;
    Ok(primary)
}

/// Revalidate a removable data volume before upgrading a read-only probe.
/// A recovery scan can use one surviving table or omit excess entries. A
/// writable slice needs both complete tables and exclusive ownership.
pub fn verify_basic_data(dev: &mut impl LbaRead, ns: &NsGeometry, scratch: &mut [u8], first: u64, count: u64) -> Result<(), GptRefusal> {
    const BASIC_DATA: [u8; 16] = [0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99, 0xC7];
    let (primary, backup) = verified_headers(dev, ns, scratch)?;
    let end = first.checked_add(count).ok_or(GptRefusal::BeyondNamespace)?;
    let mut matched = false;
    let mut refused = None;
    scan_entries(dev, &primary, Some(&backup), ns.lba_shift, scratch, |_, bytes| {
        let e = GptEntry::decode(bytes);
        if e.is_unused() { return; }
        if e.first_lba > e.last_lba || e.first_lba < primary.first_usable || e.last_lba > primary.last_usable {
            refused = Some(GptRefusal::OutOfUsableRange);
        } else if e.first_lba < end && e.last_lba >= first {
            if !matched && e.type_guid == BASIC_DATA && e.attrs & (1 << 60) == 0 && e.first_lba == first && e.last_lba + 1 == end {
                matched = true;
            } else {
                refused = Some(GptRefusal::Overlap);
            }
        }
    })?;
    if let Some(e) = refused { return Err(e); }
    if !matched { return Err(GptRefusal::OutOfUsableRange); }
    Ok(())
}

fn examine_partitions(dev: &mut impl LbaRead, nsid: u32, ns: &NsGeometry, scratch: &mut [u8], want_home: bool) -> Result<DiskWindows, GptRefusal> {
    let (primary, backup) = verified_headers(dev, ns, scratch)?;
    // Find both candidates before checking overlaps, including earlier foreign entries.
    let mut previous: Option<(u32, GptEntry)> = None;
    let mut predecessor = None;
    let mut store = None;
    let mut home = None;
    let mut stores = 0;
    let mut homes = 0;
    let mut all_in_range = true;
    scan_entries(dev, &primary, None, ns.lba_shift, scratch, |index, bytes| {
        let entry = GptEntry::decode(bytes);
        if entry.is_unused() { return; }
        all_in_range &= entry.first_lba <= entry.last_lba && entry.first_lba >= primary.first_usable && entry.last_lba <= primary.last_usable;
        match entry.type_guid {
            MAKEPADOS_STORE_TYPE_GUID => {
                stores += 1;
                store = Some((index, entry));
                predecessor = previous.filter(|(i, e)| {
                    *i + 1 == index && e.last_lba.checked_add(1) == Some(entry.first_lba)
                });
            }
            MAKEPADOS_HOME_TYPE_GUID if want_home => { homes += 1; home = Some((index, entry)); }
            _ => {}
        }
        previous = Some((index, entry));
    })?;
    let Some(store) = store else { return Err(GptRefusal::NoStorePartition) };
    if stores > 1 { return Err(GptRefusal::AmbiguousStorePartitions(stores)); }
    if homes > 1 { return Err(GptRefusal::AmbiguousHomePartitions(homes)); }
    if !all_in_range { return Err(GptRefusal::OutOfUsableRange); }

    let mut disagree = false;
    let mut overlap = false;
    scan_entries(dev, &backup, Some(&primary), ns.lba_shift, scratch, |index, bytes| {
        let entry = GptEntry::decode(bytes);
        if let Some((i, prev)) = predecessor {
            if (i == index && entry != prev) || (i != index && !entry.is_unused()
                && entry.first_lba <= prev.last_lba && prev.first_lba <= entry.last_lba) {
                predecessor = None;
            }
        }
        for (slot, candidate) in [Some(store), home].into_iter().flatten() {
            if index == slot {
                disagree |= entry != candidate;
            } else if !entry.is_unused() {
                overlap |= entry.first_lba <= candidate.last_lba && candidate.first_lba <= entry.last_lba;
            }
        }
    })?;
    if disagree { return Err(GptRefusal::HeadersDisagree); }
    if overlap { return Err(GptRefusal::Overlap); }

    let window = |entry: GptEntry, min_blocks| {
        let per_block = 1u64 << (BLOCK_SHIFT - ns.lba_shift);
        let first_lba = entry.first_lba.checked_next_multiple_of(per_block).ok_or(GptRefusal::TooSmall)?;
        if want_home && first_lba < MIN_STORE_FIRST_LBA { return Err(GptRefusal::OutOfUsableRange); }
        let end = (entry.last_lba + 1) / per_block * per_block;
        if end <= first_lba || (end - first_lba) / per_block < min_blocks {
            return Err(GptRefusal::TooSmall);
        }
        Ok(WriteWindow { nsid, first_lba, last_lba: end - 1, lba_shift: ns.lba_shift, disk_guid: primary.disk_guid, part_guid: entry.unique_guid })
    };
    Ok(DiskWindows {
        store: window(store.1, STORE_MIN_BLOCKS)?,
        home: home.map(|(_, entry)| window(entry, 1)).transpose()?,
        predecessor: predecessor.map(|(_, entry)| entry),
    })
}

/// Writes a format request for the partition with these GUIDs at the start of `block`. The
/// kernel looks for one in the first 4 KiB block of the window, and only when the window holds
/// no store. `false` when `block` is too short.
pub fn encode_format_request(block: &mut [u8], disk_guid: &[u8; 16], part_guid: &[u8; 16]) -> bool {
    if block.len() < FORMAT_REQUEST_LEN {
        return false;
    }
    block[0..8].copy_from_slice(&FORMAT_REQUEST_MAGIC);
    block[8..12].copy_from_slice(&FORMAT_REQUEST_VERSION.to_le_bytes());
    block[12..16].fill(0);
    block[16..32].copy_from_slice(disk_guid);
    block[32..48].copy_from_slice(part_guid);
    let crc = crc32_ieee(&block[..48]);
    block[48..52].copy_from_slice(&crc.to_le_bytes());
    true
}

/// `block` asks for a format of exactly the partition `w` is the window of: magic, version 1,
/// both GUIDs, CRC-32.
pub fn decode_format_request(block: &[u8], w: &WriteWindow) -> bool {
    block.len() >= FORMAT_REQUEST_LEN
        && block[0..8] == FORMAT_REQUEST_MAGIC
        && rd32(block, 8) == FORMAT_REQUEST_VERSION
        && block[16..32] == w.disk_guid
        && block[32..48] == w.part_guid
        && rd32(block, 48) == crc32_ieee(&block[..48])
}

/// Image writer (used by `gpt_image.rs` and the tests): PMBR, both headers, both entry arrays
/// of 128 entries. It writes the entries as given, so a test can also make the tables
/// `examine` refuses; only the count and the disk's size are checked.
pub fn write_table(out: &mut impl LbaWrite, ns: &NsGeometry, disk_guid: [u8; 16], entries: &[GptEntry]) -> Result<(), HalError> {
    write_named_table(out, ns, disk_guid, entries, &[])
}

/// `write_table` with partition names: `names[n]` is entry n's (at most `GPT_NAME_UNITS`
/// UTF-16 units of it; entries past the end of `names` have none).
pub fn write_named_table(out: &mut impl LbaWrite, ns: &NsGeometry, disk_guid: [u8; 16], entries: &[GptEntry], names: &[&str]) -> Result<(), HalError> {
    if (ns.lba_shift != 9 && ns.lba_shift != 12) || entries.len() > GPT_TABLE_ENTRIES as usize {
        return Err(HalError::InvalidArg);
    }
    let lba_size = 1usize << ns.lba_shift;
    let array_lbas = (GPT_TABLE_ENTRIES as usize * GPT_ENTRY_LEN / lba_size) as u64;
    // PMBR, header, array, at least one usable LBA, array, header.
    if ns.lba_count < 2 * (1 + array_lbas) + 2 {
        return Err(HalError::InvalidArg);
    }
    let last_lba = ns.lba_count - 1;
    let first_usable = 2 + array_lbas;
    let last_usable = last_lba - array_lbas - 1;
    let mut lba = [0u8; MAX_LBA_SIZE];
    let lba = &mut lba[..lba_size];

    // Both entry arrays, one LBA at a time, and their CRC on the way.
    let per_lba = lba_size / GPT_ENTRY_LEN;
    let mut crc = Crc32::new();
    for n in 0..array_lbas {
        lba.fill(0);
        for (slot, (index, entry)) in entries.iter().enumerate().skip(n as usize * per_lba).take(per_lba).enumerate() {
            let raw = &mut lba[slot * GPT_ENTRY_LEN..(slot + 1) * GPT_ENTRY_LEN];
            entry.encode(raw);
            for (i, unit) in names.get(index).copied().unwrap_or("").encode_utf16().take(GPT_NAME_UNITS).enumerate() {
                raw[GPT_NAME_AT + 2 * i..GPT_NAME_AT + 2 * i + 2].copy_from_slice(&unit.to_le_bytes());
            }
        }
        crc.update(lba);
        out.write(2 + n, lba)?;
        out.write(last_usable + 1 + n, lba)?;
    }

    let primary = GptHeader {
        my_lba: 1,
        alternate_lba: last_lba,
        first_usable,
        last_usable,
        disk_guid,
        entries_lba: 2,
        num_entries: GPT_TABLE_ENTRIES,
        entry_size: GPT_ENTRY_LEN as u32,
        entries_crc: crc.finish(),
    };
    primary.encode(lba);
    out.write(1, lba)?;
    GptHeader { my_lba: last_lba, alternate_lba: 1, entries_lba: last_usable + 1, ..primary }.encode(lba);
    out.write(last_lba, lba)?;

    // The protective MBR: one record of type 0xEE over the whole disk from LBA 1.
    lba.fill(0);
    let record = &mut lba[MBR_RECORDS_AT..MBR_RECORDS_AT + MBR_RECORD_LEN];
    record[1..4].copy_from_slice(&[0x00, 0x02, 0x00]);
    record[4] = MBR_TYPE_PROTECTIVE;
    record[5..8].copy_from_slice(&[0xFF, 0xFF, 0xFF]);
    record[8..12].copy_from_slice(&1u32.to_le_bytes());
    record[12..16].copy_from_slice(&(last_lba.min(u64::from(u32::MAX)) as u32).to_le_bytes());
    lba[MBR_SIGNATURE_AT] = 0x55;
    lba[MBR_SIGNATURE_AT + 1] = 0xAA;
    out.write(0, lba)
}

/// A disk in memory for the tests of this crate.
#[cfg(test)]
pub(crate) mod testdisk {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    #[derive(Clone)]
    pub struct MemDisk {
        pub bytes: Vec<u8>,
        pub lba_shift: u8,
    }

    impl MemDisk {
        pub fn new(lba_count: u64, lba_shift: u8) -> Self {
            Self { bytes: vec![0; (lba_count as usize) << lba_shift], lba_shift }
        }
        pub fn geometry(&self) -> NsGeometry {
            NsGeometry { lba_count: (self.bytes.len() >> self.lba_shift) as u64, lba_shift: self.lba_shift }
        }
        pub fn lba(&mut self, lba: u64) -> &mut [u8] {
            let at = (lba as usize) << self.lba_shift;
            &mut self.bytes[at..at + (1 << self.lba_shift)]
        }
        fn range(&self, lba: u64, len: usize) -> Result<usize, HalError> {
            let at = (lba as usize) << self.lba_shift;
            if len % (1 << self.lba_shift) != 0 || at + len > self.bytes.len() {
                return Err(HalError::Io);
            }
            Ok(at)
        }
    }

    impl LbaRead for MemDisk {
        fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), HalError> {
            let at = self.range(lba, buf.len())?;
            buf.copy_from_slice(&self.bytes[at..at + buf.len()]);
            Ok(())
        }
    }

    impl LbaWrite for MemDisk {
        fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), HalError> {
            let at = self.range(lba, buf.len())?;
            self.bytes[at..at + buf.len()].copy_from_slice(buf);
            Ok(())
        }
    }

    pub const ESP_TYPE_GUID: [u8; 16] = [0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B];
    pub const DISK_GUID: [u8; 16] = [0xD1; 16];

    pub fn entry(type_guid: [u8; 16], unique: u8, first_lba: u64, last_lba: u64) -> GptEntry {
        GptEntry { type_guid, unique_guid: [unique; 16], first_lba, last_lba, attrs: 0 }
    }

    /// A disk of `lba_count` LBAs with this table.
    pub fn disk_with(lba_count: u64, lba_shift: u8, entries: &[GptEntry]) -> MemDisk {
        let mut disk = MemDisk::new(lba_count, lba_shift);
        let ns = disk.geometry();
        write_table(&mut disk, &ns, DISK_GUID, entries).expect("the test table is written");
        disk
    }

    /// The disk examined as NVMe namespace 1.
    pub fn examine_disk(disk: &mut MemDisk) -> Result<WriteWindow, GptRefusal> {
        examine_disk_as(disk, 1)
    }

    pub fn examine_disk_as(disk: &mut MemDisk, nsid: u32) -> Result<WriteWindow, GptRefusal> {
        let ns = disk.geometry();
        let mut scratch = vec![0u8; 2 << disk.lba_shift];
        examine_namespace(disk, nsid, &ns, &mut scratch)
    }
}

#[cfg(test)]
mod tests {
    use super::testdisk::*;
    use super::*;

    /// 4 MiB of 512 B LBAs: usable LBAs 34..=8158.
    const LBAS_512: u64 = 8192;
    const BASIC_DATA_TYPE_GUID: [u8; 16] = [0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99, 0xC7];

    /// Makes `disk`'s header at `lba` valid again after a test changed a field of it.
    fn reseal_header(disk: &mut MemDisk, lba: u64) {
        let bytes = disk.lba(lba);
        bytes[16..20].fill(0);
        let crc = crc32_ieee(&bytes[..GPT_HEADER_LEN]);
        bytes[16..20].copy_from_slice(&crc.to_le_bytes());
    }

    #[test]
    fn gpt_guid_bytes_and_header_offsets_ok() {
        // 4D4B5053-544F-5245-8D01-4D414B455041: the first three fields are stored little-endian.
        let text: [u8; 16] = [0x4D, 0x4B, 0x50, 0x53, 0x54, 0x4F, 0x52, 0x45, 0x8D, 0x01, 0x4D, 0x41, 0x4B, 0x45, 0x50, 0x41];
        let g = MAKEPADOS_STORE_TYPE_GUID;
        assert_eq!([g[3], g[2], g[1], g[0], g[5], g[4], g[7], g[6]], text[..8], "the first three GUID fields are byte-swapped on disk");
        assert_eq!(g[8..], text[8..], "the last two GUID fields are stored as written");
        assert_eq!(&text[..8], b"MKPSTORE", "the GUID spells the store's name");

        let mut disk = disk_with(LBAS_512, 9, &[entry(ESP_TYPE_GUID, 1, 2048, 4095), entry(MAKEPADOS_STORE_TYPE_GUID, 2, 4096, 8143)]);
        let h = disk.lba(1).to_vec();
        assert_eq!(&h[0..8], b"EFI PART", "signature at 0");
        assert_eq!(rd32(&h, 8), 0x0001_0000, "revision at 8");
        assert_eq!(rd32(&h, 12), 92, "header size at 12");
        let mut zeroed = h[..92].to_vec();
        zeroed[16..20].fill(0);
        assert_eq!(rd32(&h, 16), crc32_ieee(&zeroed), "header CRC at 16, computed with the field zeroed");
        assert_eq!((rd64(&h, 24), rd64(&h, 32)), (1, LBAS_512 - 1), "my_lba at 24, alternate_lba at 32");
        assert_eq!((rd64(&h, 40), rd64(&h, 48)), (34, LBAS_512 - 34), "first_usable at 40, last_usable at 48");
        assert_eq!(h[56..72], DISK_GUID, "disk GUID at 56");
        assert_eq!((rd64(&h, 72), rd32(&h, 80), rd32(&h, 84)), (2, 128, 128), "entries_lba at 72, num_entries at 80, entry_size at 84");
        let array = disk.bytes[2 * 512..34 * 512].to_vec();
        assert_eq!(rd32(&h, 88), crc32_ieee(&array), "entries CRC at 88, over the whole array");
        let mut pieces = Crc32::new();
        for piece in array.chunks(700) {
            pieces.update(piece);
        }
        assert_eq!(pieces.finish(), crc32_ieee(&array), "the streamed CRC is the one-shot CRC");

        let e = &array[128..256];
        assert_eq!(e[0..16], MAKEPADOS_STORE_TYPE_GUID, "entry type GUID at 0");
        assert_eq!(e[16..32], [2; 16], "entry unique GUID at 16");
        assert_eq!((rd64(e, 32), rd64(e, 40), rd64(e, 48)), (4096, 8143, 0), "first_lba at 32, last_lba at 40 (inclusive), attrs at 48");

        let mbr = disk.lba(0).to_vec();
        assert_eq!((mbr[510], mbr[511]), (0x55, 0xAA), "0x55AA at 510");
        assert_eq!((mbr[446 + 4], rd32(&mbr, 446 + 8)), (0xEE, 1), "the protective record: type 0xEE at +4, start LBA 1 at +8");

        let backup = GptHeader::decode(disk.lba(LBAS_512 - 1)).expect("the backup header decodes");
        assert_eq!((backup.my_lba, backup.alternate_lba, backup.entries_lba), (LBAS_512 - 1, 1, LBAS_512 - 33), "the backup header mirrors the primary");
    }

    #[test]
    fn gpt_examine_grants_one_store_window_and_trims_to_4k() {
        // The store partition starts and ends off a 4 KiB boundary: LBAs 4099..=8140.
        let mut disk = disk_with(LBAS_512, 9, &[entry(ESP_TYPE_GUID, 1, 2048, 4095), entry(MAKEPADOS_STORE_TYPE_GUID, 2, 4099, 8140)]);
        let w = examine_disk(&mut disk).expect("one store partition gives a window");
        assert_eq!((w.first_lba(), w.last_lba(), w.lba_shift()), (4104, 8135, 9), "the window is trimmed inward to 4 KiB");
        assert_eq!(w.blocks_4k(), 504, "whole 4 KiB blocks only");
        assert_eq!(w.guids(), (&DISK_GUID, &[2; 16]), "the window names its disk and its partition");
        assert_eq!(w.nsid(), 1, "the window names the namespace it was found on");
        assert_eq!(examine_disk_as(&mut disk, 7).expect("the same disk as namespace 7").nsid(), 7, "another namespace gives a window of its own");
        let (ns, mut scratch) = (disk.geometry(), [0u8; 1024]);
        assert_eq!(examine(&mut disk, &ns, &mut scratch).expect("the disk as an image").nsid(), NSID_NONE, "an image's window is on no namespace");
        assert_eq!((w.lba_of_block(0), w.lba_of_block(503)), (4104, 8128), "blocks map to LBAs inside the window");
        assert!(!w.contains(w.lba_of_block(504), 8), "a block past the window maps to no LBA of it");

        assert!(w.contains(4104, 1) && w.contains(8135, 1) && w.contains(4104, 4032), "the window's own LBAs are inside");
        assert!(!w.contains(4103, 1), "the LBA before the window is outside");
        assert!(!w.contains(4099, 8), "the partition's untrimmed first LBAs are outside");
        assert!(!w.contains(8135, 2) && !w.contains(8136, 1), "the LBA after the window is outside");
        assert!(!w.contains(4104, 0), "an empty range is never inside");
        assert!(!w.contains(u64::MAX, 2) && !w.contains(u64::MAX - 1, u32::MAX), "a range that wraps is outside");

        // The scratch may be larger than two LBAs; the answer is the same.
        let ns = disk.geometry();
        let mut big = [0u8; 4096];
        let again = examine(&mut disk, &ns, &mut big).expect("a larger scratch");
        assert_eq!((again.first_lba(), again.last_lba()), (4104, 8135), "the window does not depend on the scratch size");
    }

    #[test]
    fn gpt_refuses_hybrid_mbr_bad_crc_backup_mismatch_overlap_ambiguous_and_beyond_namespace() {
        let esp = entry(ESP_TYPE_GUID, 1, 2048, 4095);
        let store = entry(MAKEPADOS_STORE_TYPE_GUID, 2, 4096, 8143);
        let good = disk_with(LBAS_512, 9, &[esp, store]);
        let refusal = |disk: &mut MemDisk| examine_disk(disk).expect_err("the disk must be refused");
        assert!(examine_disk(&mut good.clone()).is_ok(), "the unchanged disk is granted a window");

        let mut d = good.clone();
        d.lba(0)[446 + 16 + 4] = 0x07;
        assert_eq!(refusal(&mut d), GptRefusal::HybridMbr, "a second MBR record is a hybrid MBR");

        let mut d = good.clone();
        d.lba(0)[511] = 0;
        assert_eq!(refusal(&mut d), GptRefusal::NoProtectiveMbr, "no 0x55AA is no protective MBR");
        let mut d = good.clone();
        d.lba(0)[446 + 4] = 0x83;
        assert_eq!(refusal(&mut d), GptRefusal::NoProtectiveMbr, "a first record that is not 0xEE is no protective MBR");

        let mut d = good.clone();
        d.lba(1)[40] ^= 1;
        assert_eq!(refusal(&mut d), GptRefusal::PrimaryHeader, "a primary header that fails its CRC");
        let mut d = good.clone();
        d.lba(1)[72] = 40; // the array would run into the usable range
        reseal_header(&mut d, 1);
        assert_eq!(refusal(&mut d), GptRefusal::PrimaryHeader, "a primary header whose entry array is misplaced");

        // A header that claims an absurd number of entries, in an array that would fit before
        // the usable range it names: refused by the count, before anything else is read.
        let mut d = good.clone();
        d.lba(1)[80..84].copy_from_slice(&(GPT_MAX_ENTRIES + 1).to_le_bytes());
        d.lba(1)[40..48].copy_from_slice(&4100u64.to_le_bytes());
        reseal_header(&mut d, 1);
        d.lba(LBAS_512 - 1).fill(0);
        assert_eq!(refusal(&mut d), GptRefusal::EntryCount, "a header with more entries than any table has");
        // No entries at all, in two sound headers that agree: the CRC of nothing is 0.
        let mut d = good.clone();
        for lba in [1, LBAS_512 - 1] {
            d.lba(lba)[80..84].fill(0);
            d.lba(lba)[88..92].fill(0);
            reseal_header(&mut d, lba);
        }
        assert_eq!(refusal(&mut d), GptRefusal::EntryCount, "a table without entries");
        let table = verify_table(&mut d, &NsGeometry { lba_count: LBAS_512, lba_shift: 9 }, &mut [0; 1024], |_, _, _| {});
        assert_eq!(table.unwrap_err(), GptRefusal::EntryCount, "nor for a board that knows its partitions");
        let mut d = good.clone();
        d.lba(1)[40..48].copy_from_slice(&4100u64.to_le_bytes());
        d.lba(LBAS_512 - 1).fill(0);
        d.lba(1)[80..84].copy_from_slice(&GPT_MAX_ENTRIES.to_le_bytes());
        reseal_header(&mut d, 1);
        assert_eq!(refusal(&mut d), GptRefusal::BackupHeader, "the largest count is read on, to the missing backup header");

        let mut d = good.clone();
        d.lba(LBAS_512 - 1)[56] ^= 1;
        assert_eq!(refusal(&mut d), GptRefusal::BackupHeader, "a backup header that fails its CRC");
        let mut d = good.clone();
        d.lba(LBAS_512 - 1).fill(0);
        assert_eq!(refusal(&mut d), GptRefusal::BackupHeader, "a missing backup header");

        let mut d = good.clone();
        d.lba(LBAS_512 - 1)[56] ^= 1;
        reseal_header(&mut d, LBAS_512 - 1);
        assert_eq!(refusal(&mut d), GptRefusal::HeadersDisagree, "two valid headers with different disk GUIDs");

        let mut d = good.clone();
        d.lba(2)[32] ^= 1;
        assert_eq!(refusal(&mut d), GptRefusal::EntriesCrc, "a changed primary entry array");
        let mut d = good.clone();
        d.lba(LBAS_512 - 33)[128 + 40] ^= 1;
        assert_eq!(refusal(&mut d), GptRefusal::EntriesCrc, "a changed backup entry array");

        for lba in [1, LBAS_512 - 1] {
            let mut d = good.clone();
            d.lba(lba)[84..88].copy_from_slice(&96u32.to_le_bytes());
            reseal_header(&mut d, lba);
            let want = if lba == 1 { GptRefusal::EntrySize } else { GptRefusal::HeadersDisagree };
            assert_eq!(refusal(&mut d), want, "an entry size that is not a power of two in the header at LBA {lba}");
        }

        let mut d = disk_with(LBAS_512, 9, &[esp, entry(BASIC_DATA_TYPE_GUID, 3, 4096, 8143)]);
        assert_eq!(refusal(&mut d), GptRefusal::NoStorePartition, "no entry with the MakepadOS type");
        let mut d = disk_with(LBAS_512, 9, &[]);
        assert_eq!(refusal(&mut d), GptRefusal::NoStorePartition, "an empty table");

        let mut d = disk_with(LBAS_512, 9, &[esp, entry(MAKEPADOS_STORE_TYPE_GUID, 2, 4096, 6143), entry(MAKEPADOS_STORE_TYPE_GUID, 3, 6144, 8143)]);
        assert_eq!(refusal(&mut d), GptRefusal::AmbiguousStorePartitions(2), "two entries with the MakepadOS type");

        let mut d = disk_with(LBAS_512, 9, &[entry(ESP_TYPE_GUID, 1, 2048, 4096), store]);
        assert_eq!(refusal(&mut d), GptRefusal::Overlap, "another entry shares the store partition's first LBA");
        let mut d = disk_with(LBAS_512, 9, &[store, entry(BASIC_DATA_TYPE_GUID, 3, 5000, 5000)]);
        assert_eq!(refusal(&mut d), GptRefusal::Overlap, "another entry lies inside the store partition");

        let mut d = disk_with(LBAS_512, 9, &[esp, entry(MAKEPADOS_STORE_TYPE_GUID, 2, 4096, LBAS_512 - 20)]);
        assert_eq!(refusal(&mut d), GptRefusal::OutOfUsableRange, "the store partition runs past the last usable LBA");
        let mut d = disk_with(LBAS_512, 9, &[entry(MAKEPADOS_STORE_TYPE_GUID, 2, 20, 4000)]);
        assert_eq!(refusal(&mut d), GptRefusal::OutOfUsableRange, "the store partition starts inside the entry array");
        let mut d = disk_with(LBAS_512, 9, &[entry(ESP_TYPE_GUID, 1, 3000, 2999), store]);
        assert_eq!(refusal(&mut d), GptRefusal::OutOfUsableRange, "another entry ends before it starts");

        // The namespace is smaller than the disk the table was made for.
        let mut d = good.clone();
        let mut scratch = [0u8; 1024];
        let shrunk = NsGeometry { lba_count: LBAS_512 - 100, lba_shift: 9 };
        assert_eq!(examine(&mut d, &shrunk, &mut scratch).expect_err("a shrunk namespace"), GptRefusal::BeyondNamespace, "the table reaches beyond the namespace");

        let mut d = disk_with(LBAS_512, 9, &[esp, entry(MAKEPADOS_STORE_TYPE_GUID, 2, 4096, 4096 + 8 * 15 - 1)]);
        assert_eq!(refusal(&mut d), GptRefusal::TooSmall, "a store partition of 15 blocks of 4 KiB");
        let mut d = disk_with(LBAS_512, 9, &[esp, entry(MAKEPADOS_STORE_TYPE_GUID, 2, 4097, 4099)]);
        assert_eq!(refusal(&mut d), GptRefusal::TooSmall, "a store partition that holds no aligned 4 KiB block");

        let mut d = good.clone();
        let odd = NsGeometry { lba_count: LBAS_512 / 2, lba_shift: 10 };
        assert_eq!(examine(&mut d, &odd, &mut scratch).expect_err("1 KiB LBAs"), GptRefusal::Geometry, "an LBA size that is neither 512 B nor 4 KiB");
        let ns = good.geometry();
        assert_eq!(examine(&mut d, &ns, &mut scratch[..1023]).expect_err("a short scratch"), GptRefusal::Geometry, "a scratch below two LBAs");
    }

    fn windows(disk: &mut MemDisk) -> Result<DiskWindows, GptRefusal> {
        let ns = disk.geometry();
        examine_namespace_windows(disk, 7, &ns, &mut [0; 8192])
    }

    #[test]
    fn separate_store_and_home_grants() {
        let g = MAKEPADOS_HOME_TYPE_GUID;
        assert_eq!(&[g[3], g[2], g[1], g[0], g[5], g[4], g[7], g[6]], b"MKPHOMEF");
        let store = entry(MAKEPADOS_STORE_TYPE_GUID, 1, 2048, 4095);
        let home = entry(g, 2, 4097, 6142);
        let data = entry(BASIC_DATA_TYPE_GUID, 3, 64, 2047);
        let mut disk = disk_with(LBAS_512, 9, &[data, store, home]);
        let both = windows(&mut disk).unwrap();
        assert_eq!(both.predecessor, Some(data));
        let overlap = entry(ESP_TYPE_GUID, 4, 80, 120);
        let shared = windows(&mut disk_with(LBAS_512, 9, &[data, store, home, overlap])).unwrap();
        assert_eq!(shared.predecessor, None);
        assert_eq!(shared.home, both.home);
        assert_eq!(both.store, examine_disk_as(&mut disk, 7).unwrap());
        let w = both.home.unwrap();
        assert_eq!((w.nsid(), w.first_lba(), w.last_lba()), (7, 4104, 6135));
        assert_eq!(w.block_range(253, 4096), Ok(6128));
        assert!(w.block_range(254, 4096).is_err() && w.block_range(u64::MAX, 8192).is_err());
        assert!(!both.store.contains(w.first_lba(), 1) && !w.contains(both.store.last_lba(), 1));
        for (lba, count) in [(4103, 1), (6136, 1), (6135, 2), (u64::MAX, 2)] {
            assert!(!w.contains(lba, count));
            assert!(crate::nvme::sqe_write(&w, lba, count, 4096, 0).is_none());
        }
        assert!(windows(&mut disk_with(LBAS_512, 9, &[store])).unwrap().home.is_none());
    }

    #[test]
    fn removable_writes_need_a_unique_writable_data_partition() {
        let data = entry(BASIC_DATA_TYPE_GUID, 4, 128, 319);
        let check = |entries: &[GptEntry]| {
            let mut d = disk_with(1024, 12, entries);
            let ns = d.geometry();
            verify_basic_data(&mut d, &ns, &mut [0; 8192], 128, 192)
        };
        assert_eq!(check(&[data]), Ok(()));
        assert!(check(&[GptEntry { attrs: 1 << 60, ..data }]).is_err());
        assert!(check(&[GptEntry { type_guid: ESP_TYPE_GUID, ..data }]).is_err());
        assert!(check(&[data, entry(ESP_TYPE_GUID, 3, 319, 400)]).is_err());
    }

    #[test]
    fn refuse_ambiguous_overlapping_and_untrusted_home() {
        let store = entry(MAKEPADOS_STORE_TYPE_GUID, 1, 128, 319);
        let home = entry(MAKEPADOS_HOME_TYPE_GUID, 2, 320, 511);
        let examine = |entries: &[GptEntry]| windows(&mut disk_with(1024, 12, entries)).unwrap_err();
        assert_eq!(examine(&[store, GptEntry { first_lba: 319, ..home }]), GptRefusal::Overlap);
        assert_eq!(examine(&[GptEntry { first_lba: 33, ..store }, home]), GptRefusal::OutOfUsableRange);
        assert_eq!(examine(&[entry(ESP_TYPE_GUID, 3, 511, 600), store, home]), GptRefusal::Overlap);
        assert_eq!(examine(&[store, home, entry(MAKEPADOS_HOME_TYPE_GUID, 3, 600, 800)]), GptRefusal::AmbiguousHomePartitions(2));
        let mut disk = disk_with(1024, 12, &[store, home]);
        disk.lba(0)[MBR_RECORDS_AT + MBR_RECORD_LEN + 4] = 7;
        assert_eq!(windows(&mut disk).unwrap_err(), GptRefusal::HybridMbr);
        disk.lba(0)[MBR_RECORDS_AT + MBR_RECORD_LEN + 4] = 0;
        disk.lba(1023)[16] ^= 1;
        assert_eq!(windows(&mut disk).unwrap_err(), GptRefusal::BackupHeader);
        disk.lba(1023)[16] ^= 1;
        disk.lba(1019)[128] ^= 1;
        assert_eq!(windows(&mut disk).unwrap_err(), GptRefusal::EntriesCrc);
    }

    #[test]
    fn gpt_512_and_4k_lba_images_agree() {
        // The same byte layout on both: 4 MiB, the store partition from 2 MiB to 3.5 MiB.
        let mut small = disk_with(8192, 9, &[entry(ESP_TYPE_GUID, 1, 2048, 4095), entry(MAKEPADOS_STORE_TYPE_GUID, 2, 4096, 7167)]);
        let mut large = disk_with(1024, 12, &[entry(ESP_TYPE_GUID, 1, 256, 511), entry(MAKEPADOS_STORE_TYPE_GUID, 2, 512, 895)]);
        let h = GptHeader::decode(large.lba(1)).expect("the 4 KiB header decodes");
        assert_eq!((h.first_usable, h.last_usable, h.entries_lba), (6, 1024 - 6, 2), "128 entries take 4 LBAs of 4 KiB");
        let a = examine_disk(&mut small).expect("the 512 B image is granted a window");
        let b = examine_disk(&mut large).expect("the 4 KiB image is granted a window");
        assert_eq!((a.lba_shift(), b.lba_shift()), (9, 12), "each window keeps its LBA size");
        assert_eq!(a.first_lba() << 9, b.first_lba() << 12, "both windows start at the same byte");
        assert_eq!((a.last_lba() + 1) << 9, (b.last_lba() + 1) << 12, "both windows end at the same byte");
        assert_eq!((a.blocks_4k(), b.blocks_4k()), (384, 384), "both windows hold the same 4 KiB blocks");
        assert_eq!(a.lba_of_block(7) << 9, b.lba_of_block(7) << 12, "a block is at the same byte on both");
        assert_eq!(a.guids(), b.guids(), "both windows name the same GUIDs");
        assert!(b.contains(512, 384) && !b.contains(511, 1) && !b.contains(896, 1), "the 4 KiB window's bounds");
    }

    #[test]
    fn gpt_format_request_bound_to_both_guids() {
        let mut disk = disk_with(LBAS_512, 9, &[entry(MAKEPADOS_STORE_TYPE_GUID, 2, 4096, 8143)]);
        let w = examine_disk(&mut disk).expect("a window");
        let (disk_guid, part_guid) = (*w.guids().0, *w.guids().1);
        let mut block = [0u8; 4096];
        assert!(encode_format_request(&mut block, &disk_guid, &part_guid), "a 4 KiB block holds a request");
        assert!(decode_format_request(&block, &w), "the request for this disk and partition is accepted");
        assert_eq!(&block[0..8], b"MKPFMT01", "the request's magic");
        assert!(block[FORMAT_REQUEST_LEN..].iter().all(|&b| b == 0), "the request is {} bytes", FORMAT_REQUEST_LEN);

        let mut other = block;
        assert!(encode_format_request(&mut other, &[0xD2; 16], &part_guid));
        assert!(!decode_format_request(&other, &w), "a request for another disk is refused");
        assert!(encode_format_request(&mut other, &disk_guid, &[3; 16]));
        assert!(!decode_format_request(&other, &w), "a request for another partition is refused");

        for (at, why) in [(0, "a wrong magic"), (8, "another version"), (16, "a changed disk GUID"), (47, "a changed partition GUID"), (48, "a wrong CRC")] {
            let mut bad = block;
            bad[at] ^= 1;
            assert!(!decode_format_request(&bad, &w), "{why} is refused");
        }
        let mut v2 = block;
        v2[8] = 2;
        let crc = crc32_ieee(&v2[..48]);
        v2[48..52].copy_from_slice(&crc.to_le_bytes());
        assert!(!decode_format_request(&v2, &w), "version 2 with a valid CRC is refused");
        assert!(!decode_format_request(&block[..FORMAT_REQUEST_LEN - 1], &w), "a short block is refused");
        assert!(!decode_format_request(&[0u8; 4096], &w), "an empty block is no request");
        assert!(!encode_format_request(&mut [0u8; 51], &disk_guid, &part_guid), "a short block takes no request");
    }
}
