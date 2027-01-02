#![forbid(unsafe_code)]
//! makepad-store: pure block storage, no POSIX file system.
//!
//! A key/value directory and a table of contiguous extents over any `BlockDevice`, committed
//! copy-on-write through an A/B superblock, plus the raw A/B `BootSlotConfig` record in blocks
//! 2 and 3.
//!
//! On-disk block map (4 KiB blocks):
//! ```text
//!   0     superblock slot A            generation G lives in slot G & 1
//!   1     superblock slot B
//!   2     BootSlotConfig copy A        written by PushKind::CommitSlot, never by the store
//!   3     BootSlotConfig copy B
//!   4..N  bitmap, table and data blocks, tracked by the bitmap
//! ```
//!
//! Atomicity: a transaction writes only blocks that are free in the committed state, flushes,
//! then writes the superblock of generation G+1 into the slot the committed generation does not
//! use, and flushes again. A power cut at any write leaves the committed generation and every
//! block it names intact. Mount reads blocks 0 and 1 and takes the valid one with the higher
//! generation; a copy the device cannot read counts as an invalid one.
//!
//! The superblock carries a checksum of the bitmap. The bitmap only repeats what the tables say,
//! so a mount that finds it damaged rebuilds it from them, and the next commit writes it.
//! [`Store::mount_salvage`] reads a store whose tables cannot be reconciled with any bitmap.
//!
//! Payloads leave a few blocks free ([`Store::reserve`]): deleting works on a full store.
//!
//! Costs, in block transfers (n = keys, e = extents):
//! * `get_kv` / `stat_kv`: n/18 table reads worst case (the directory is one chain of blocks),
//!   then the payload. With `enable_index`, one read of both tables per mount and none after.
//! * `put_kv` of a new key: the same lookup, the payload, 1 table write. Replacing or deleting a
//!   key rewrites the chain from its head down to the key's block.
//! * extents: e/102 table reads; reads and writes of extent contents go straight to the device.
//! * `commit`: the bitmap blocks (1 per 128 MiB of disk) this commit and the one before changed,
//!   and 1 superblock, 2 flushes. The first commit of a mount writes the whole bitmap.
//! * RAM: two bitmaps and one block, supplied by the caller (`workspace_len`).

use crate::abi::time_zone::TIME_ZONE_PATH;
use crate::abi::{crc32_ieee, Crc32, BootSlotConfig, STORE_MAGIC};
use crate::hal::HalError;
use crate::pool_wire::{PoolError, PublishOutcome, SelectorV2, SourceFence, WireError, SELECTOR_LEN};

#[cfg(any(test, feature = "alloc"))]
mod index;
pub mod inflight;
pub mod mmap_plan;
#[cfg(any(test, feature = "alloc"))]
mod pins;
#[cfg(test)]
mod pool_tests;
pub mod read_gate;
mod snapshot;
pub mod stage_table;
#[cfg(any(test, feature = "alloc"))]
pub use index::{StoreIndex, StoreIndexStats};
pub use mmap_plan::{file_offset_for_va, plan_cluster, zero_tail_slice, ClusterPlan};
#[cfg(any(test, feature = "alloc"))]
pub use pins::{Pin, PinStats, PinTable};
pub use snapshot::KvSnapshot;

/// Where one version of a key lies, with a handle on the device of its own: what a bulk read
/// or a mapping needs after one lookup. While the snapshot is pinned no transaction writes its
/// blocks, so they are read without the store's lock.
pub struct KvExtent<D> {
    dev: D,
    snap: KvSnapshot,
}

impl<D: BlockDevice> KvExtent<D> {
    pub fn snapshot(&self) -> &KvSnapshot {
        &self.snap
    }

    /// Reads whole blocks into `buf`, from the one that holds byte `off` on, with one device
    /// read. Returns where in `buf` the value's bytes from `off` lie: nowhere past its end.
    /// The last block's padding is read too. A caller that reads the whole value checks
    /// `payload_crc32`.
    pub fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<core::ops::Range<usize>, HalError> {
        let (first, skip) = (off / B as u64, (off % B as u64) as usize);
        if off >= u64::from(self.snap.byte_len) {
            return Ok(0..0);
        }
        let blocks = ((buf.len() / B) as u64).min(u64::from(self.snap.block_count) - first);
        if blocks == 0 {
            return Err(HalError::InvalidArg);
        }
        let bytes = blocks as usize * B;
        self.dev.read_blocks(self.snap.start_block + first, &mut buf[..bytes])?;
        Ok(skip..bytes.min((u64::from(self.snap.byte_len) - first * B as u64) as usize))
    }
}

pub const STORE_BLOCK_SIZE: usize = 4096; // 1 block = 4 KiB (8 x 512 B sectors)
pub const STORE_EXTENT_2M_BLOCKS: u64 = 512; // 2 MiB = 512 x 4 KiB blocks
pub const STORE_MAX_KEY_LEN: usize = 192;
/// Values a store can be writing at once outside a transaction ([`Store::begin_kv_stream`]).
pub const STORE_MAX_STREAMS: usize = 8;
pub const STORE_VERSION: u32 = 1;
pub const STORE_SUPERBLOCK_A: u64 = 0;
pub const STORE_SUPERBLOCK_B: u64 = 1;
pub const STORE_BOOT_SLOT_A: u64 = 2;
pub const STORE_BOOT_SLOT_B: u64 = 3;
pub const STORE_FIRST_DATA_BLOCK: u64 = 4;
/// The smallest device a store fits on: the fixed blocks, two bitmap generations, some data.
pub const STORE_MIN_BLOCKS: u64 = 16;

pub const KV_FLAG_TOMBSTONE: u16 = 1 << 0;
pub const EXTENT_KIND_MODEL_WEIGHTS: u8 = 1;
pub const EXTENT_KIND_JIT_CACHE: u8 = 2;
pub const EXTENT_KIND_MEDIA_BLOB: u8 = 3;
pub const EXTENT_KIND_KERNEL_SLOT: u8 = 4;
/// A read-only bundle of files (`Bundle`): the JIT's standard-library sources.
pub const EXTENT_KIND_STD_BUNDLE: u8 = 5;
/// The extent that holds the standard-library bundle ("MKPSTD01").
pub const STORE_EXTENT_ID_STD_BUNDLE: u64 = 0x4D4B_5053_5444_3031;
/// A read-only or overlay Git packfile v2 + `.idx` v2 extent ("MKPGIT01").
pub const EXTENT_KIND_GIT_PACK: u8 = 6;
/// A VM disk image extent (`/vm/*.img`) backed by `virtio-blk`.
pub const EXTENT_KIND_VM_DISK: u8 = 7;
/// The read-only Linux root filesystem and the base for private build disks.
pub const VM_ROOTFS_EXTENT_ID: u64 = u64::from_be_bytes(*b"MKPVMRT1");
pub const VM_TARGET_EXTENT_ID: u64 = u64::from_be_bytes(*b"MKPVMTG1");
/// A VM's private writable disk (`vmm::cow_block::VolumeDisk`). Its blocks are no source of
/// anything the host compiles, so neither they nor the extent advance `source_generation`.
pub const EXTENT_KIND_VM_VOLUME: u8 = 9;
/// The ids such extents take: `"MKPVOL"` and a number below [`VM_VOLUMES`].
pub const VM_VOLUME_EXTENT_ID: u64 = u64::from_be_bytes(*b"MKPVOL\0\0");
pub const VM_VOLUMES: u64 = 64;
/// A VM's swap disk. It is worth nothing after its guest: whoever starts the VMs frees all there are.
/// What holds for the space and the blocks of an [`EXTENT_KIND_VM_VOLUME`] holds for it.
pub const EXTENT_KIND_VM_SWAP: u8 = 10;
/// The ids such extents take: `"MKPSWP"` and a number below [`VM_SWAPS`].
pub const VM_SWAP_EXTENT_ID: u64 = u64::from_be_bytes(*b"MKPSWP\0\0");
pub const VM_SWAPS: u64 = 64;
/// The writable disks of VMs: each kind, its first id and how many there can be.
const VM_DISKS: [(u8, u64, u64); 2] = [(EXTENT_KIND_VM_VOLUME, VM_VOLUME_EXTENT_ID, VM_VOLUMES), (EXTENT_KIND_VM_SWAP, VM_SWAP_EXTENT_ID, VM_SWAPS)];
const fn vm_writable(kind: u8) -> bool { matches!(kind, EXTENT_KIND_VM_VOLUME | EXTENT_KIND_VM_SWAP) }
/// What VM volumes leave free of a store of `total` bytes, for updates and everything else.
pub const fn vm_volume_floor(total: u64) -> u64 {
    const GIB: u64 = 1 << 30;
    let share = total / 10;
    let floor = if share < 4 * GIB { 4 * GIB } else if share > 32 * GIB { 32 * GIB } else { share };
    if floor < total / 2 { floor } else { total / 2 }
}
/// Fixed extent id (`"MKPGIT01"`) for the read-only base sparse git pack shipped in `store.img`.
pub const STORE_EXTENT_ID_GIT_PACK: u64 = 0x4D4B_5047_4954_3031;
/// Fixed extent id (`"MKPGIT02"`) for the optional second read-only sparse git pack, the
/// commercial repository's (`apps/commercial`), in the same `GitPackExtentHeader` format and
/// mounted at `/src/apps/commercial` beside the base pack.
pub const STORE_EXTENT_ID_GIT_PACK_COMMERCIAL: u64 = u64::from_be_bytes(*b"MKPGIT02");
/// Optional packed apps repository, mounted at /src/apps/apps.
pub const STORE_EXTENT_ID_GIT_PACK_APPS: u64 = u64::from_be_bytes(*b"MKPGIT03");
/// Base id range (`"MKPG"` + u32 seq >= 1) for fetched overlay packs persisted on NVMe/SD.
pub const STORE_EXTENT_ID_GIT_DELTA_BASE: u64 = 0x4D4B_5047_0000_0000;
/// The crash extent (`crash_slot`): two 128 KiB slots a fatal path writes in place, by block
/// number, without the store.
pub const EXTENT_KIND_CRASH_SLOT: u8 = 8;
/// Fixed extent id (`"MKPCRS01"`) of the crash extent.
pub const STORE_EXTENT_ID_CRASH_SLOT: u64 = u64::from_be_bytes(*b"MKPCRS01");

const B: usize = STORE_BLOCK_SIZE;
const BITS_PER_BLOCK: u64 = (B * 8) as u64;

pub trait BlockDevice {
    fn block_count(&self) -> u64; // in 4 KiB blocks
    fn read_blocks(&mut self, start_block: u64, buf: &mut [u8]) -> Result<(), HalError>;
    fn write_blocks(&mut self, start_block: u64, buf: &[u8]) -> Result<(), HalError>;
    fn flush(&mut self) -> Result<(), HalError>;
}

impl<D: BlockDevice + ?Sized> BlockDevice for &mut D {
    fn block_count(&self) -> u64 {
        (**self).block_count()
    }
    fn read_blocks(&mut self, start_block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        (**self).read_blocks(start_block, buf)
    }
    fn write_blocks(&mut self, start_block: u64, buf: &[u8]) -> Result<(), HalError> {
        (**self).write_blocks(start_block, buf)
    }
    fn flush(&mut self) -> Result<(), HalError> {
        (**self).flush()
    }
}

/// In-memory backing for formatting and inspecting block-aligned image slices.
fn block_slice(bytes: usize, block: u64, len: usize) -> Result<core::ops::Range<usize>, HalError> {
    if len % B != 0 || len > bytes || block > ((bytes - len) / B) as u64 {
        return Err(HalError::InvalidArg);
    }
    let at = block as usize * B;
    Ok(at..at + len)
}

impl BlockDevice for [u8] {
    fn block_count(&self) -> u64 { (self.len() / B) as u64 }

    fn read_blocks(&mut self, block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        buf.copy_from_slice(&self[block_slice(self.len(), block, buf.len())?]);
        Ok(())
    }

    fn write_blocks(&mut self, block: u64, buf: &[u8]) -> Result<(), HalError> {
        let range = block_slice(self.len(), block, buf.len())?;
        self[range].copy_from_slice(buf);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), HalError> { Ok(()) }
}

impl BlockDevice for &[u8] {
    fn block_count(&self) -> u64 { (self.len() / B) as u64 }

    fn read_blocks(&mut self, block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        buf.copy_from_slice(&self[block_slice(self.len(), block, buf.len())?]);
        Ok(())
    }

    fn write_blocks(&mut self, _: u64, _: &[u8]) -> Result<(), HalError> { Err(HalError::Unsupported) }
    fn flush(&mut self) -> Result<(), HalError> { Ok(()) }
}

fn rd16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
fn rd32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}
fn rd64(b: &[u8], at: usize) -> u64 {
    u64::from(rd32(b, at)) | u64::from(rd32(b, at + 4)) << 32
}
fn wr16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}
fn wr32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
fn wr64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/// FNV-1a, 64 bit: the key hash that lets a directory scan skip most key comparisons.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xCBF2_9CE4_8422_2325, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01B3))
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoreSuperblock {
    pub magic: [u8; 8],         // "MKPSTR01"
    pub version: u32,           // 1
    pub block_size: u32,        // 4096
    pub generation: u64,        // strictly monotonic; the highest with a valid CRC wins on mount
    pub total_blocks: u64,
    pub bitmap_block: u64,      // first block of the free-block bitmap (1 block covers 128 MiB)
    pub bitmap_blocks: u32,
    pub bitmap_sum: u32,        // checksum of the bitmap, if `bitmap_check` is its complement
    pub kv_root_block: u64,     // head of the KV directory chain (0 = empty)
    pub kv_count: u32,
    pub bitmap_check: u32,      // both 0 in a store written before it had one
    pub extent_root_block: u64, // head of the extent table chain (0 = empty)
    pub extent_count: u32,
    pub flags: u32,
    pub crc32: u32,             // IEEE CRC-32 over all preceding bytes
}
const SUPERBLOCK_CRC_AT: usize = core::mem::offset_of!(StoreSuperblock, crc32);
const _: () = assert!(SUPERBLOCK_CRC_AT == 80 && core::mem::size_of::<StoreSuperblock>() == 88);

/// Accept a nonempty read wholly within the superblock pair or current bitmap.
pub fn is_allowed_meta_read(sb: &StoreSuperblock, start_lba: u64, blocks: u64) -> bool {
    let Some(end) = start_lba.checked_add(blocks) else { return false };
    blocks != 0 && (end <= 2 || (start_lba >= sb.bitmap_block
        && end <= sb.bitmap_block.saturating_add(u64::from(sb.bitmap_blocks))))
}

/// Extent reads additionally permit a span wholly inside one registered extent.
pub fn is_allowed_ext_read(sb: &StoreSuperblock, start_lba: u64, blocks: u64, extents: &[(u64, u64)]) -> bool {
    let Some(end) = start_lba.checked_add(blocks) else { return false };
    is_allowed_meta_read(sb, start_lba, blocks) || (blocks != 0
        && extents.iter().any(|&(first, count)| start_lba >= first && end <= first.saturating_add(count)))
}

impl StoreSuperblock {
    /// Reads the newest valid generation using a single block of scratch space.
    pub fn read(dev: &mut impl BlockDevice, scratch: &mut [u8]) -> Result<Self, HalError> {
        if scratch.len() < B {
            return Err(HalError::InvalidArg);
        }
        let device_blocks = dev.block_count();
        let mut best: Option<StoreSuperblock> = None;
        let mut unread = None;
        for slot in [STORE_SUPERBLOCK_A, STORE_SUPERBLOCK_B] {
            if let Err(e) = dev.read_blocks(slot, &mut scratch[..B]) {
                unread = Some(e);
                continue;
            }
            if let Some(sb) = StoreSuperblock::decode(&scratch[..B], slot, device_blocks) {
                if best.is_none_or(|b| sb.generation > b.generation) {
                    best = Some(sb);
                }
            }
        }
        // Without a valid copy, one that could not be read may still be a store's.
        best.ok_or(unread.unwrap_or(HalError::NotFound))
    }

    fn with_bitmap_sum(self, sum: Option<u32>) -> Self {
        Self { bitmap_sum: sum.unwrap_or(0), bitmap_check: sum.map_or(0, |sum| !sum), ..self }
    }

    fn bitmap_sum(&self) -> Option<u32> {
        (self.bitmap_check == !self.bitmap_sum).then_some(self.bitmap_sum)
    }

    /// Writes the superblock into a zeroed block, CRC in place.
    fn encode(&self, block: &mut [u8]) {
        block.fill(0);
        block[0..8].copy_from_slice(&self.magic);
        wr32(block, 8, self.version);
        wr32(block, 12, self.block_size);
        wr64(block, 16, self.generation);
        wr64(block, 24, self.total_blocks);
        wr64(block, 32, self.bitmap_block);
        wr32(block, 40, self.bitmap_blocks);
        wr32(block, 44, self.bitmap_sum);
        wr64(block, 48, self.kv_root_block);
        wr32(block, 56, self.kv_count);
        wr32(block, 60, self.bitmap_check);
        wr64(block, 64, self.extent_root_block);
        wr32(block, 72, self.extent_count);
        wr32(block, 76, self.flags);
        let crc = crc32_ieee(&block[..SUPERBLOCK_CRC_AT]);
        wr32(block, SUPERBLOCK_CRC_AT, crc);
    }

    /// A superblock read from slot `slot` of a device of `device_blocks`, if it is one: magic,
    /// version, block size, CRC, the slot its generation belongs in, and sane geometry.
    pub fn decode(block: &[u8], slot: u64, device_blocks: u64) -> Option<Self> {
        if block.len() < B || block[0..8] != STORE_MAGIC || rd32(block, SUPERBLOCK_CRC_AT) != crc32_ieee(&block[..SUPERBLOCK_CRC_AT]) {
            return None;
        }
        let sb = Self {
            magic: STORE_MAGIC,
            version: rd32(block, 8),
            block_size: rd32(block, 12),
            generation: rd64(block, 16),
            total_blocks: rd64(block, 24),
            bitmap_block: rd64(block, 32),
            bitmap_blocks: rd32(block, 40),
            bitmap_sum: rd32(block, 44),
            kv_root_block: rd64(block, 48),
            kv_count: rd32(block, 56),
            bitmap_check: rd32(block, 60),
            extent_root_block: rd64(block, 64),
            extent_count: rd32(block, 72),
            flags: rd32(block, 76),
            crc32: rd32(block, SUPERBLOCK_CRC_AT),
        };
        let geometry_ok = sb.total_blocks >= STORE_MIN_BLOCKS
            && sb.total_blocks <= device_blocks
            && u64::from(sb.bitmap_blocks) == sb.total_blocks.div_ceil(BITS_PER_BLOCK)
            && sb.bitmap_block >= STORE_FIRST_DATA_BLOCK
            && sb.bitmap_block.checked_add(u64::from(sb.bitmap_blocks)).is_some_and(|end| end <= sb.total_blocks);
        (sb.version == STORE_VERSION && sb.block_size == B as u32 && sb.generation & 1 == slot && geometry_ok).then_some(sb)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtentEntry {
    pub id: u64,          // caller/hash id (e.g. a model file or a JIT cache)
    pub start_block: u64, // 4 KiB LBA; 512-block (2 MiB) aligned if align_2m == 1
    pub block_count: u64,
    pub byte_len: u64,
    pub align_2m: u8, // 0 = 4 KiB, 1 = 2 MiB
    pub kind: u8,     // EXTENT_KIND_*
    pub _pad: [u8; 6],
}
const EXTENT_LEN: usize = 40;
const _: () = assert!(core::mem::size_of::<ExtentEntry>() == EXTENT_LEN);

impl ExtentEntry {
    fn encode(&self) -> [u8; EXTENT_LEN] {
        let mut b = [0u8; EXTENT_LEN];
        wr64(&mut b, 0, self.id);
        wr64(&mut b, 8, self.start_block);
        wr64(&mut b, 16, self.block_count);
        wr64(&mut b, 24, self.byte_len);
        (b[32], b[33]) = (self.align_2m, self.kind);
        b
    }

    fn decode(b: &[u8]) -> Self {
        Self { id: rd64(b, 0), start_block: rd64(b, 8), block_count: rd64(b, 16), byte_len: rd64(b, 24), align_2m: b[32], kind: b[33], _pad: [0; 6] }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KvRecord {
    pub key_hash: u64,    // FNV-1a 64-bit for a fast scan
    pub key_len: u16,
    pub flags: u16,       // bit 0 = tombstone: the slot is free again
    pub byte_len: u32,    // exact payload byte length
    pub start_block: u64, // first 4 KiB data block of the contiguous run (0 for an empty payload)
    pub block_count: u32,
    pub payload_crc32: u32,
    pub key: [u8; STORE_MAX_KEY_LEN], // UTF-8 normalised path key, e.g. "/std/core/lib.rs"
}
const KV_LEN: usize = 224;
const _: () = assert!(core::mem::size_of::<KvRecord>() == KV_LEN);

impl KvRecord {
    pub fn key(&self) -> &[u8] {
        &self.key[..usize::from(self.key_len).min(STORE_MAX_KEY_LEN)]
    }

    /// The record that frees this one's slot.
    fn tombstone(&self) -> Self {
        Self { flags: self.flags | KV_FLAG_TOMBSTONE, byte_len: 0, start_block: 0, block_count: 0, payload_crc32: 0, ..*self }
    }

    fn encode(&self) -> [u8; KV_LEN] {
        let mut b = [0u8; KV_LEN];
        wr64(&mut b, 0, self.key_hash);
        wr16(&mut b, 8, self.key_len);
        wr16(&mut b, 10, self.flags);
        wr32(&mut b, 12, self.byte_len);
        wr64(&mut b, 16, self.start_block);
        wr32(&mut b, 24, self.block_count);
        wr32(&mut b, 28, self.payload_crc32);
        b[32..].copy_from_slice(&self.key);
        b
    }

    fn decode(b: &[u8]) -> Self {
        let mut key = [0u8; STORE_MAX_KEY_LEN];
        key.copy_from_slice(&b[32..KV_LEN]);
        Self { key_hash: rd64(b, 0), key_len: rd16(b, 8), flags: rd16(b, 10), byte_len: rd32(b, 12), start_block: rd64(b, 16), block_count: rd32(b, 24), payload_crc32: rd32(b, 28), key }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct KvReadCursor {
    rec: KvRecord,
    generation: u64,
    off: usize,
    crc: Crc32,
}

impl KvReadCursor {
    pub fn len(&self) -> usize { self.rec.byte_len as usize }
    pub fn is_empty(&self) -> bool { self.rec.byte_len == 0 }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KvChunk {
    Data { off: usize, n: usize },
    Done,
    Changed,
}

// A table block (KV directory or extent table): `next: u64`, `crc32: u32` over the block with
// this field 0, 4 reserved bytes, then fixed-size records. A chain of them hangs off the
// superblock.
const TABLE_HDR_LEN: usize = 16;
const TABLE_CRC_AT: usize = 8;

struct Table {
    kind: TableKind,
    rec_len: usize,
    per_block: usize,
    is_free: fn(&[u8]) -> bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TableKind { Kv, Extent }

const KV_TABLE: Table = Table { kind: TableKind::Kv, rec_len: KV_LEN, per_block: (B - TABLE_HDR_LEN) / KV_LEN, is_free: |rec| rd16(rec, 8) == 0 || rd16(rec, 10) & KV_FLAG_TOMBSTONE != 0 };
const EXTENT_TABLE: Table = Table { kind: TableKind::Extent, rec_len: EXTENT_LEN, per_block: (B - TABLE_HDR_LEN) / EXTENT_LEN, is_free: |rec| rd64(rec, 16) == 0 };
const _: () = assert!(KV_TABLE.per_block == 18 && EXTENT_TABLE.per_block == 102);
/// Key records per directory block: what a transaction that copies the directory needs.
pub const STORE_KV_PER_BLOCK: usize = KV_TABLE.per_block;

/// Where a record was found: the `depth`th block of its chain.
#[derive(Clone, Copy)]
struct Hit {
    depth: u64,
    block: u64,
    slot: usize,
    next: u64,
}

/// Bytes of caller memory a store over `total_blocks` needs: two bitmaps and one block.
pub const fn workspace_len(total_blocks: u64) -> usize {
    2 * total_blocks.div_ceil(BITS_PER_BLOCK) as usize * B + B
}

/// A set of groups of bitmap blocks. Up to `GROUPS` bitmap blocks (512 GiB of store) a group is
/// one block; a larger store puts more in each.
const GROUPS: usize = 4096;
#[derive(Clone, Copy)]
struct GroupSet([u64; GROUPS / 64]);

impl GroupSet {
    const NONE: Self = Self([0; GROUPS / 64]);
    const ALL: Self = Self([u64::MAX; GROUPS / 64]);

    /// Bytes of a `map_len` byte bitmap in one group.
    fn group_len(map_len: usize) -> usize {
        map_len.div_ceil(GROUPS).next_multiple_of(B)
    }

    /// Adds the groups with the bits of blocks `start..start + count`.
    fn insert(&mut self, map_len: usize, start: u64, count: u64) {
        if count == 0 { return; }
        let bits = Self::group_len(map_len) as u64 * 8;
        for group in start / bits..=(start + count - 1) / bits {
            self.0[(group / 64) as usize] |= 1 << (group % 64);
        }
    }

    fn extend(&mut self, other: &Self) {
        for (word, more) in self.0.iter_mut().zip(&other.0) { *word |= more; }
    }

    /// The first group from `from` on that is in the set, or with `!member` is not; `GROUPS`
    /// if there is none.
    fn next(&self, from: usize, member: bool) -> usize {
        let mut group = from;
        while group < GROUPS {
            let word = if member { self.0[group / 64] } else { !self.0[group / 64] } >> (group % 64);
            if word != 0 { return group + word.trailing_zeros() as usize; }
            group = (group / 64 + 1) * 64;
        }
        GROUPS
    }

    /// The set's byte ranges in a bitmap of `map_len` bytes, neighbours joined.
    fn ranges(self, map_len: usize) -> impl Iterator<Item = core::ops::Range<usize>> {
        let len = Self::group_len(map_len);
        let mut from = 0;
        core::iter::from_fn(move || {
            let first = self.next(from, true);
            from = self.next(first, false);
            (first * len < map_len).then(|| first * len..(from * len).min(map_len))
        })
    }
}

/// One change of a batch, see [`Store::commit_batch`].
#[derive(Clone, Copy, Debug)]
pub enum KvEdit<'k> {
    Put { key: &'k [u8], data: &'k [u8] },
    Delete { key: &'k [u8] },
}

/// Space at a failed allocation, before rolling back its transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AllocationFailure {
    pub requested_blocks: u64,
    pub free_blocks: u64,
    /// Largest run available at the request's alignment after both bitmaps and pins.
    pub largest_run_blocks: u64,
    /// Blocks clear in both bitmaps but held by a live snapshot, counted once.
    pub pinned_free_blocks: u64,
    /// At least one aligned run fit both bitmaps but intersected a live snapshot.
    pub pin_conflict: bool,
}

type PinOracle = fn(start: u64, count: u64) -> Option<core::ops::Range<u64>>;

pub struct Store<'a, D: BlockDevice> {
    dev: D,
    pins: Option<PinOracle>,
    allocation_failure: Option<AllocationFailure>,
    #[cfg(any(test, feature = "alloc"))]
    index: index::IndexState,
    /// The committed generation, as on disk.
    sb: StoreSuperblock,
    // The open transaction's view of the four roots.
    kv_root: u64,
    kv_count: u32,
    extent_root: u64,
    extent_count: u32,
    /// Blocks the committed generation uses: never written by a transaction.
    committed: &'a mut [u8],
    /// Blocks in use once the open transaction commits; this is what goes to disk.
    working: &'a mut [u8],
    /// Where `working` may differ from `committed`.
    changed: GroupSet,
    /// A second run for the bitmap, free in both bitmaps and kept from other allocations while
    /// space allows. The next commit writes it and leaves the superseded run in its place, so
    /// a commit rewrites only `stale`: where the run may differ from `committed`.
    standby: Option<u64>,
    stale: GroupSet,
    scratch: &'a mut [u8],
    hint: u64,
    free: u64,
    committed_free: u64,
    dirty: bool,
    /// Monotonic count of committed transactions (or extent writes) touching keys outside `/cache/`.
    non_cache_commits: u64,
    pending_non_cache: bool,
    /// A superblock write was dispatched and failed: which generation is on disk is unknown
    /// until a remount, and the store refuses changes until then.
    uncertain: Option<UncertainCommit>,
    /// The generation found on the device when this store was opened, before its own commits.
    mounted_generation: u64,
    /// Block runs of unfinished [`KvStream`]s, `(start, count)` (count 0: unused). Neither
    /// bitmap marks them: a crash or an abort leaves them free, and no allocation takes them.
    reserved: [(u64, u64); STORE_MAX_STREAMS],
    bitmap_rebuilt: bool,
    /// Mounted by [`Store::mount_salvage`]: the bitmaps say nothing.
    salvage: bool,
}

/// A value written chunk by chunk with no transaction open in between, so its writer never
/// holds the store across a copy of its source ([`Store::begin_kv_stream`]). Its blocks are
/// reserved in RAM: the key appears only when [`Store::finish_kv_stream`] commits it.
#[derive(Clone, Debug)]
pub struct KvStream {
    key: [u8; STORE_MAX_KEY_LEN],
    key_len: usize,
    start_block: u64,
    block_count: u64,
    len: u64,
    written: u64,
    crc: Crc32,
}

impl KvStream {
    pub fn key(&self) -> &[u8] { &self.key[..self.key_len] }
    pub fn len(&self) -> u64 { self.len }
    pub fn is_empty(&self) -> bool { self.len == 0 }
    pub fn written(&self) -> u64 { self.written }
}

/// A commit whose superblock write was dispatched and reported an error. The device holds
/// either generation, and only reading it back after a remount tells which.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UncertainCommit {
    pub prior_generation: u64,
    pub attempted_generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitResolution {
    Committed,
    NotCommitted,
}

impl UncertainCommit {
    /// The outcome, from the generation the next mount found on the device
    /// ([`Store::mounted_generation`]). Never the current generation of a store that committed
    /// since: its commits reuse the attempted number. `None` for any other generation.
    pub fn resolve(&self, mounted_generation: u64) -> Option<CommitResolution> {
        match mounted_generation {
            g if g == self.attempted_generation => Some(CommitResolution::Committed),
            g if g == self.prior_generation => Some(CommitResolution::NotCommitted),
            _ => None,
        }
    }
}

/// How a commit ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitOutcome {
    /// Durable at `generation` (the current one when nothing was staged).
    Committed { generation: u64 },
    /// Failed before the superblock was dispatched: the committed generation is on disk,
    /// untouched, and the transaction is gone.
    RolledBack { error: HalError },
    /// Either generation may be on disk. Never retry a mutation on this; remount and
    /// [`UncertainCommit::resolve`] it.
    Unknown { commit: UncertainCommit, error: HalError },
}

fn bit(map: &[u8], block: u64) -> bool {
    map[(block / 8) as usize] & 1 << (block % 8) != 0
}

fn set_bits(map: &mut [u8], start: u64, count: u64, value: bool) {
    for block in start..start + count {
        let (byte, mask) = ((block / 8) as usize, 1u8 << (block % 8));
        if value {
            map[byte] |= mask;
        } else {
            map[byte] &= !mask;
        }
    }
}

/// Free blocks in a bitmap. The bits past the end of the device are set, so every clear bit is
/// a block.
fn count_free(map: &[u8]) -> u64 {
    map.iter().map(|b| u64::from(b.count_zeros())).sum()
}

/// What `blocks`, the bitmap's blocks from the `first`th on, add to its checksum. The checksum is
/// the sum over all blocks, so a commit updates it from the blocks it changed.
fn sum_bitmap(blocks: &[u8], first: usize) -> u32 {
    blocks.chunks(B).enumerate().fold(0, |sum, (i, block)| {
        let mut crc = Crc32::new();
        crc.update(&((first + i) as u32).to_le_bytes());
        crc.update(block);
        sum.wrapping_add(crc.finish())
    })
}

/// Safe mode clears source edits and disposable caches. The lease, the OTA journal and the
/// chosen time zone must survive both a cache clear and a local reset.
pub const LOCAL_STATE_PREFIXES: [&[u8]; 2] = [b"/overlay/", b"/cache/"];

fn matches_deletion(prefix: &[u8], key: &[u8]) -> bool {
    key.starts_with(prefix) && !(prefix == b"/cache/"
        && (key == b"/cache/devhub/lease.conf" || key == TIME_ZONE_PATH.as_bytes() || key.starts_with(b"/cache/ota/")))
}

/// What the OTA "clear overlay sources" request deletes: the `/src` edits and deletion marks the
/// JIT reads over the mounted source packs. Caches, user files, secrets and system records stay.
pub const OVERLAY_SOURCE_PREFIXES: [&[u8]; 2] = [b"/overlay/src/", b"/overlay/deleted/"];

/// User data, derived caches and boot records leave the JIT's source tree unchanged. `/boot/`
/// is the loader's namespace (A/B slot selector and trial counters, kernel images, picker
/// state, the app to start next boot): a running JIT never compiles from it, so committing a
/// trial slot cannot invalidate a pool being published from `/git/`, `/overlay/` or `/sys/`.
pub fn affects_sources(key: &[u8]) -> bool {
    !matches!(key, b"/home" | b"/secrets" | b"/boot") && !key.starts_with(b"/home/")
        && !key.starts_with(b"/secrets/") && !key.starts_with(b"/cache/") && !key.starts_with(b"/sys/boot/")
        && !key.starts_with(b"/boot/") && !key.starts_with(b"/var/crash/")
}

fn check_key(key: &[u8]) -> Result<(), HalError> {
    if key.is_empty() || key.len() > STORE_MAX_KEY_LEN {
        return Err(HalError::InvalidArg);
    }
    Ok(())
}

impl<'a, D: BlockDevice> Store<'a, D> {
    /// Makes an empty store on `dev`, whatever was there. Blocks 2 and 3 (the boot-slot record)
    /// are left alone. Not atomic: a power cut during a format leaves no store.
    pub fn format(mut dev: D, workspace: &'a mut [u8]) -> Result<Self, HalError> {
        let total_blocks = dev.block_count();
        if total_blocks < STORE_MIN_BLOCKS || workspace.len() < workspace_len(total_blocks) {
            return Err(HalError::InvalidArg);
        }
        let bitmap_blocks = total_blocks.div_ceil(BITS_PER_BLOCK);
        let map_len = bitmap_blocks as usize * B;
        let (committed, rest) = workspace.split_at_mut(map_len);
        let (working, rest) = rest.split_at_mut(map_len);
        let scratch = &mut rest[..B];

        // Both superblocks go first, so no half-made store can be mounted.
        scratch.fill(0);
        dev.write_blocks(STORE_SUPERBLOCK_A, scratch)?;
        dev.write_blocks(STORE_SUPERBLOCK_B, scratch)?;
        dev.flush()?;
        committed.fill(0);
        set_bits(committed, 0, STORE_FIRST_DATA_BLOCK + bitmap_blocks, true);
        // The bits past the end of the device are "in use" for good.
        set_bits(committed, total_blocks, bitmap_blocks * BITS_PER_BLOCK - total_blocks, true);
        dev.write_blocks(STORE_FIRST_DATA_BLOCK, committed)?;
        dev.flush()?;
        let sb = StoreSuperblock {
            magic: STORE_MAGIC,
            version: STORE_VERSION,
            block_size: B as u32,
            generation: 1,
            total_blocks,
            bitmap_block: STORE_FIRST_DATA_BLOCK,
            bitmap_blocks: bitmap_blocks as u32,
            bitmap_sum: 0,
            kv_root_block: 0,
            kv_count: 0,
            bitmap_check: 0,
            extent_root_block: 0,
            extent_count: 0,
            flags: 0,
            crc32: 0,
        }
        .with_bitmap_sum(Some(sum_bitmap(committed, 0)));
        sb.encode(scratch);
        dev.write_blocks(sb.generation & 1, scratch)?;
        dev.flush()?;
        let sb = StoreSuperblock { crc32: rd32(scratch, SUPERBLOCK_CRC_AT), ..sb };
        working.copy_from_slice(committed);
        let free = count_free(committed);
        let mut store = Self {
            dev, pins: None, allocation_failure: None, sb, kv_root: 0, kv_count: 0, extent_root: 0, extent_count: 0, committed, working, scratch,
            changed: GroupSet::NONE, standby: None, stale: GroupSet::ALL,
            hint: STORE_FIRST_DATA_BLOCK, free, committed_free: free, dirty: false, non_cache_commits: 0, pending_non_cache: false, uncertain: None,
            mounted_generation: sb.generation, reserved: [(0, 0); STORE_MAX_STREAMS], bitmap_rebuilt: false, salvage: false,
            #[cfg(any(test, feature = "alloc"))]
            index: Default::default(),
        };
        store.pick_standby();
        Ok(store)
    }

    /// Opens the store on `dev`: the valid superblock with the higher generation, then its
    /// bitmap, rebuilt from the tables if it is damaged. `Corrupt` when the tables are damaged
    /// too or name a block twice. `NotFound` when neither superblock is one (an unformatted device); `InvalidArg`
    /// when `workspace` is shorter than `workspace_len` of the store.
    pub fn mount(mut dev: D, workspace: &'a mut [u8]) -> Result<Self, HalError> {
        let sb = StoreSuperblock::read(&mut dev, workspace)?;
        Self::open(dev, workspace, sb, sb.total_blocks)
    }

    /// Opens a store to read what is left of it: any bitmap will do, as long as the superblock
    /// and every table block pass their checksums. Every change is refused.
    pub fn mount_salvage(mut dev: D, workspace: &'a mut [u8]) -> Result<Self, HalError> {
        let sb = StoreSuperblock::read(&mut dev, workspace)?;
        let mut store = Self::with_maps(dev, workspace, sb, sb.total_blocks)?;
        store.committed.fill(u8::MAX);
        store.working.fill(u8::MAX);
        (store.free, store.committed_free, store.salvage) = (0, 0, true);
        for (table, root) in [(&KV_TABLE, sb.kv_root_block), (&EXTENT_TABLE, sb.extent_root_block)] {
            store.table_find(table, root, |_| false)?;
        }
        Ok(store)
    }

    /// Mounts a store and extends it to at least `target` blocks. Only call with a verified
    /// writable device. On success the second result is the size before the mount.
    pub fn mount_growing(mut dev: D, workspace: &'a mut [u8], target: u64) -> Result<(Self, u64), HalError> {
        let sb = StoreSuperblock::read(&mut dev, workspace)?;
        let store = Self::open(dev, workspace, sb, target.max(sb.total_blocks))?;
        Ok((store, sb.total_blocks))
    }

    /// The store of `sb` over a workspace with room for `total` blocks, its bitmaps unread.
    fn with_maps(dev: D, workspace: &'a mut [u8], sb: StoreSuperblock, total: u64) -> Result<Self, HalError> {
        let map_len = usize::try_from(total.div_ceil(BITS_PER_BLOCK)).ok().and_then(|n| n.checked_mul(B)).ok_or(HalError::InvalidArg)?;
        if total > dev.block_count() || map_len > workspace.len().saturating_sub(B) / 2 {
            return Err(HalError::InvalidArg);
        }
        let (committed, rest) = workspace.split_at_mut(map_len);
        let (working, rest) = rest.split_at_mut(map_len);
        let scratch = &mut rest[..B];
        Ok(Self {
            dev,
            pins: None,
            allocation_failure: None,
            sb,
            kv_root: sb.kv_root_block,
            kv_count: sb.kv_count,
            extent_root: sb.extent_root_block,
            extent_count: sb.extent_count,
            #[cfg(any(test, feature = "alloc"))]
            index: Default::default(),
            committed,
            working,
            changed: GroupSet::NONE,
            standby: None,
            stale: GroupSet::ALL,
            scratch,
            hint: STORE_FIRST_DATA_BLOCK,
            free: 0,
            committed_free: 0,
            dirty: false,
            non_cache_commits: 0,
            pending_non_cache: false,
            uncertain: None,
            mounted_generation: sb.generation,
            reserved: [(0, 0); STORE_MAX_STREAMS],
            bitmap_rebuilt: false,
            salvage: false,
        })
    }

    fn open(dev: D, workspace: &'a mut [u8], sb: StoreSuperblock, total: u64) -> Result<Self, HalError> {
        let bitmap_blocks = u32::try_from(total.div_ceil(BITS_PER_BLOCK)).map_err(|_| HalError::InvalidArg)?;
        let mut store = Self::with_maps(dev, workspace, sb, total)?;
        let old_len = sb.bitmap_blocks as usize * B;
        let read = store.dev.read_blocks(sb.bitmap_block, &mut store.committed[..old_len]);
        // Without a checksum: at least what must be in use has to be.
        let fixed = (0..STORE_FIRST_DATA_BLOCK).chain(sb.bitmap_block..sb.bitmap_block + u64::from(sb.bitmap_blocks));
        let roots = [sb.kv_root_block, sb.extent_root_block];
        let sound = read.is_ok()
            && fixed.chain(roots.into_iter().filter(|&r| r != 0)).all(|block| block < sb.total_blocks && bit(store.committed, block))
            && sb.bitmap_sum().is_none_or(|sum| sum == sum_bitmap(&store.committed[..old_len], 0));
        if !sound { store.rebuild_bitmap(old_len)?; }
        if total > sb.total_blocks {
            store.committed[old_len..].fill(0);
            let old_end = u64::from(sb.bitmap_blocks) * BITS_PER_BLOCK;
            set_bits(store.committed, sb.total_blocks, old_end - sb.total_blocks, false);
            set_bits(store.committed, total, u64::from(bitmap_blocks) * BITS_PER_BLOCK - total, true);
            store.sb = store.sb.with_bitmap_sum(None);
        }
        store.working.copy_from_slice(store.committed);
        store.free = count_free(store.committed);
        store.committed_free = store.free;
        if total > sb.total_blocks {
            // Search the appended tail first. For tiny extensions alloc_run can also use free
            // space in the old geometry. The old bitmap is protected until the superblock flip.
            store.sb.total_blocks = total;
            store.hint = sb.total_blocks;
            let bitmap_block = store.alloc_from(u64::from(bitmap_blocks), 1, false)?;
            store.free_run(sb.bitmap_block, u64::from(sb.bitmap_blocks));
            let next = StoreSuperblock { bitmap_block, bitmap_blocks, ..store.sb };
            store.publish_bitmap(next)?;
            store.hint = STORE_FIRST_DATA_BLOCK;
        }
        store.pick_standby();
        Ok(store)
    }

    /// Makes `committed` say what the superblock and the tables do. They must agree on every
    /// block: one in use twice would be freed under its other owner.
    fn rebuild_bitmap(&mut self, map_len: usize) -> Result<(), HalError> {
        let (total, bitmap, blocks) = (self.sb.total_blocks, self.sb.bitmap_block, u64::from(self.sb.bitmap_blocks));
        self.committed[..map_len].fill(0);
        set_bits(self.committed, total, map_len as u64 * 8 - total, true);
        self.claim(0, STORE_FIRST_DATA_BLOCK)?;
        self.claim(bitmap, blocks)?;
        for (table, root) in [(&KV_TABLE, self.sb.kv_root_block), (&EXTENT_TABLE, self.sb.extent_root_block)] {
            let mut block = root;
            while block != 0 {
                self.load_table(block)?;
                self.claim(block, 1)?;
                for slot in 0..table.per_block {
                    let rec = self.record(table, slot);
                    if (table.is_free)(rec) { continue; }
                    let (start, count) = match table.kind {
                        TableKind::Kv => self.checked_kv(KvRecord::decode(rec)).map(|rec| (rec.start_block, u64::from(rec.block_count)))?,
                        TableKind::Extent => self.checked_extent(ExtentEntry::decode(rec)).map(|e| (e.start_block, e.block_count))?,
                    };
                    self.claim(start, count)?;
                }
                block = rd64(self.scratch, 0);
            }
        }
        self.sb = self.sb.with_bitmap_sum(None);
        self.bitmap_rebuilt = true;
        Ok(())
    }

    fn claim(&mut self, start: u64, count: u64) -> Result<(), HalError> {
        if (start..start + count).any(|block| bit(self.committed, block)) { return Err(HalError::Corrupt); }
        set_bits(self.committed, start, count, true);
        Ok(())
    }

    /// The bitmap on the device was damaged when this store was mounted.
    pub fn bitmap_rebuilt(&self) -> bool {
        self.bitmap_rebuilt
    }

    /// The committed generation's superblock.
    pub fn superblock(&self) -> &StoreSuperblock {
        &self.sb
    }

    /// The generation this store found on the device when it was formatted or mounted.
    pub fn mounted_generation(&self) -> u64 {
        self.mounted_generation
    }

    /// Monotonic counter incremented only when a commit or extent write affects data a JIT may
    /// read as source: neither `/cache/`, the kernel's `/sys/boot/` records nor the loader's
    /// `/boot/` namespace ([`affects_sources`]).
    pub fn source_generation(&self) -> u64 {
        self.non_cache_commits
    }

    /// Writing table blocks through this handle is forbidden because it would desynchronize the index.
    pub fn device(&mut self) -> &mut D {
        &mut self.dev
    }

    pub fn into_device(self) -> D {
        self.dev
    }

    /// Blocks clear in the working bitmap that no unfinished stream holds. Commit protection,
    /// pins and fragmentation may prevent allocating this many blocks in one run.
    pub fn free_blocks(&self) -> u64 {
        self.free.saturating_sub(self.reserved_blocks())
    }

    fn reserved_blocks(&self) -> u64 {
        self.reserved.iter().map(|&(_, count)| count).sum()
    }

    /// The reserved run that meets the requested blocks, if one does.
    fn reserved_in(&self, start: u64, count: u64) -> Option<core::ops::Range<u64>> {
        self.reserved.iter().find(|&&(at, n)| n != 0 && at < start + count && start < at + n).map(|&(at, n)| at..at + n)
    }

    /// The most recent allocation failure since the last staged operation began.
    pub fn allocation_failure(&self) -> Option<AllocationFailure> {
        self.allocation_failure
    }

    fn no_space(&mut self, requested_blocks: u64, align: u64, pin_conflict: bool) -> HalError {
        // Only a failed allocation pays for the census. Walk pin boundaries
        // independently of the bitmaps so fragmented space costs no extra locks.
        let total = self.sb.total_blocks;
        let mut block = STORE_FIRST_DATA_BLOCK;
        let mut run = block;
        let mut largest = 0;
        let mut pinned_free_blocks = 0;
        while block < total {
            let pin = self.first_pin(block, total - block).unwrap_or(total..total);
            let start = pin.start.max(block);
            let end = pin.end.min(total);
            while block < end {
                let pinned = block >= start;
                let stop = if pinned { end } else { start };
                let byte = (block / 8) as usize;
                let bits = self.working[byte] | self.committed[byte];
                let n = if bits == 0 || bits == u8::MAX { (8 - block % 8).min(stop - block) } else { 1 };
                let used = self.used(block) || self.reserved_in(block, n).is_some();
                block += n;
                if pinned && !used { pinned_free_blocks += n; }
                if pinned || used {
                    run = block;
                } else {
                    largest = largest.max(block.saturating_sub(run.next_multiple_of(align)));
                }
            }
        }
        self.allocation_failure = Some(AllocationFailure {
            requested_blocks, free_blocks: self.free, pin_conflict,
            largest_run_blocks: largest / align * align, pinned_free_blocks,
        });
        HalError::NoSpace
    }

    pub fn kv_count(&self) -> u32 {
        self.kv_count
    }

    pub fn extent_count(&self) -> u32 {
        self.extent_count
    }

    // --- blocks ---------------------------------------------------------------------------

    /// The oracle returns the full range of the first pin intersecting the requested blocks.
    pub fn set_block_pins(&mut self, oracle: Option<PinOracle>) {
        self.pins = oracle;
    }

    fn first_pin(&self, start: u64, count: u64) -> Option<core::ops::Range<u64>> {
        let pin = self.pins.and_then(|oracle| oracle(start, count))?;
        // A malformed answer cannot advance the search safely in both directions.
        if pin.is_empty() || pin.end <= start || pin.start >= start + count {
            return Some(0..self.sb.total_blocks);
        }
        Some(pin)
    }

    fn used(&self, block: u64) -> bool {
        let (byte, mask) = ((block / 8) as usize, 1u8 << (block % 8));
        (self.committed[byte] | self.working[byte]) & mask != 0
    }

    /// Marks blocks in the open transaction's bitmap.
    fn mark(&mut self, start: u64, count: u64, used: bool) {
        set_bits(self.working, start, count, used);
        self.changed.insert(self.working.len(), start, count);
        if used { self.free -= count; } else { self.free += count; }
    }

    /// The standby bitmap run, if it meets the requested blocks.
    fn standby_in(&self, start: u64, count: u64) -> Option<core::ops::Range<u64>> {
        let run = self.standby?;
        let end = run + u64::from(self.sb.bitmap_blocks);
        (run < start + count && start < end).then_some(run..end)
    }

    /// Keeps a run for the next commit's bitmap while there is still one.
    fn pick_standby(&mut self) {
        let hint = core::mem::replace(&mut self.hint, STORE_FIRST_DATA_BLOCK);
        self.standby = self.find_run(u64::from(self.sb.bitmap_blocks), 1, false).ok();
        self.hint = hint;
    }

    /// Free blocks that payloads leave to deletes and commits: a copy of the tables as they are
    /// when packed, a new head for each, and the bitmap's next run.
    fn reserve(&self) -> u64 {
        2 + (self.kv_count as usize).div_ceil(KV_TABLE.per_block) as u64
            + (self.extent_count as usize).div_ceil(EXTENT_TABLE.per_block) as u64
            + u64::from(self.sb.bitmap_blocks)
    }

    /// A run for `count` payload blocks, unmarked, that leaves [`Self::reserve`] and the standby.
    /// Pack large payloads down from the high end to leave their holes free
    /// of small writes. Both searches can use the entire device.
    fn payload_run(&mut self, count: u64, align: u64) -> Result<u64, HalError> {
        if count.saturating_add(self.reserve()) > self.free_blocks() {
            return Err(self.no_space(count, align, false));
        }
        self.find_run(count, align, count >= STORE_EXTENT_2M_BLOCKS).map_err(|pin_conflict| self.no_space(count, align, pin_conflict))
    }

    fn alloc_run(&mut self, count: u64, align: u64) -> Result<u64, HalError> {
        let start = self.payload_run(count, align)?;
        self.mark(start, count, true);
        if count < STORE_EXTENT_2M_BLOCKS { self.hint = start + count; }
        Ok(start)
    }

    fn alloc_from(&mut self, count: u64, align: u64, high: bool) -> Result<u64, HalError> {
        let start = self.take_run(count, align, high)?;
        self.mark(start, count, true);
        if !high { self.hint = start + count; }
        Ok(start)
    }

    /// A run no bitmap, pin, standby or stream holds, unmarked.
    fn take_run(&mut self, count: u64, align: u64, high: bool) -> Result<u64, HalError> {
        if count == 0 || count > self.free_blocks() {
            return Err(self.no_space(count, align, false));
        }
        loop {
            let pin_conflict = match self.find_run(count, align, high) {
                Ok(start) => return Ok(start),
                Err(pin_conflict) => pin_conflict,
            };
            // The standby is a convenience: a table that needs its blocks gets them.
            if self.standby.take().is_none() {
                return Err(self.no_space(count, align, pin_conflict));
            }
        }
    }

    /// A free run, or whether a pin stood in the way of one.
    fn find_run(&self, count: u64, align: u64, high: bool) -> Result<u64, bool> {
        let total = self.sb.total_blocks;
        let mut pin_conflict = false;
        let first = STORE_FIRST_DATA_BLOCK;
        let from = if high { first } else { self.hint.clamp(first, total) };
        for (mut lo, mut hi) in [(from, total), (first, from.saturating_add(count).min(total))] {
            'candidate: while lo + count <= hi {
                let start = if high { (hi - count) / align * align } else { lo.next_multiple_of(align) };
                if start < lo || start + count > hi { break; }
                // Scan from the far edge. A blocker rules out every
                // candidate up to that block in the search direction.
                let mut left = count;
                while left != 0 {
                    let block = if high { start + count - left } else { start + left - 1 };
                    let byte = (block / 8) as usize;
                    if (self.committed[byte] | self.working[byte]) == 0 {
                        left = left.saturating_sub(if high { 8 - block % 8 } else { block % 8 + 1 });
                    } else if self.used(block) {
                        if high { hi = block; } else { lo = block + 1; }
                        continue 'candidate;
                    } else {
                        left -= 1;
                    }
                }
                let pin = self.first_pin(start, count);
                pin_conflict |= pin.is_some();
                if let Some(held) = pin.or_else(|| self.standby_in(start, count)).or_else(|| self.reserved_in(start, count)) {
                    if high { hi = held.start; } else { lo = held.end.min(hi); }
                    continue 'candidate;
                }
                return Ok(start);
            }
            if from == first {
                break;
            }
        }
        Err(pin_conflict)
    }

    /// One run for a table or bitmap block. These are short-lived (the next commit that touches
    /// one writes its successor elsewhere and frees it), so they are taken first-fit from the
    /// start of the device, where they reuse each other's holes. Taken next-fit like payloads,
    /// they would leave a hole between every two payloads, too small for the next payload.
    fn alloc_meta(&mut self, count: u64) -> Result<u64, HalError> {
        let hint = core::mem::replace(&mut self.hint, STORE_FIRST_DATA_BLOCK);
        let run = self.alloc_from(count, 1, false);
        self.hint = hint;
        run
    }

    /// Gives blocks back. Those the committed generation uses stay unavailable until the
    /// transaction commits; the transaction's own are free at once.
    fn free_run(&mut self, start: u64, count: u64) {
        self.mark(start, count, false);
    }

    // --- table chains ---------------------------------------------------------------------

    fn load_table(&mut self, block: u64) -> Result<(), HalError> {
        if block < STORE_FIRST_DATA_BLOCK || block >= self.sb.total_blocks {
            return Err(HalError::Corrupt);
        }
        self.dev.read_blocks(block, self.scratch)?;
        let stored = rd32(self.scratch, TABLE_CRC_AT);
        wr32(self.scratch, TABLE_CRC_AT, 0);
        if crc32_ieee(self.scratch) != stored {
            return Err(HalError::Corrupt);
        }
        Ok(())
    }

    fn store_table(&mut self, block: u64) -> Result<(), HalError> {
        wr32(self.scratch, TABLE_CRC_AT, 0);
        let crc = crc32_ieee(self.scratch);
        wr32(self.scratch, TABLE_CRC_AT, crc);
        self.dev.write_blocks(block, self.scratch)
    }

    fn record(&self, t: &Table, slot: usize) -> &[u8] {
        &self.scratch[TABLE_HDR_LEN + slot * t.rec_len..][..t.rec_len]
    }

    /// Whether a record may own these blocks: in the data area and none of the bitmap's. What
    /// passes here can be read, freed and reused without touching another structure.
    fn may_own(&self, start: u64, count: u64) -> bool {
        let (bitmap, end) = (self.sb.bitmap_block, start.saturating_add(count));
        start >= STORE_FIRST_DATA_BLOCK && end <= self.sb.total_blocks && (end <= bitmap || start >= bitmap + u64::from(self.sb.bitmap_blocks))
    }

    fn checked_kv(&self, rec: KvRecord) -> Result<KvRecord, HalError> {
        let blocks = u64::from(rec.block_count);
        let ok = blocks == u64::from(rec.byte_len).div_ceil(B as u64) && (blocks == 0 || self.may_own(rec.start_block, blocks));
        ok.then_some(rec).ok_or(HalError::Corrupt)
    }

    fn checked_extent(&self, e: ExtentEntry) -> Result<ExtentEntry, HalError> {
        let ok = e.byte_len.div_ceil(B as u64) <= e.block_count && self.may_own(e.start_block, e.block_count);
        ok.then_some(e).ok_or(HalError::Corrupt)
    }

    fn free_slot(&self, t: &Table) -> Option<usize> {
        (0..t.per_block).find(|&slot| (t.is_free)(self.record(t, slot)))
    }

    /// Walks a chain, calling `visit` on every record in use, until it returns `true`. The
    /// record's block is then in the scratch block.
    fn table_find(&mut self, t: &Table, root: u64, mut visit: impl FnMut(&[u8]) -> bool) -> Result<Option<Hit>, HalError> {
        let (mut block, mut depth) = (root, 0u64);
        while block != 0 {
            if depth > self.sb.total_blocks {
                return Err(HalError::Corrupt); // a chain that loops
            }
            self.load_table(block)?;
            let next = rd64(self.scratch, 0);
            for slot in 0..t.per_block {
                let rec = self.record(t, slot);
                if !(t.is_free)(rec) && visit(rec) {
                    return Ok(Some(Hit { depth, block, slot, next }));
                }
            }
            (block, depth) = (next, depth + 1);
        }
        Ok(None)
    }

    /// Adds a record at the head of a chain: into the head block's first free slot, or into a
    /// new head block. One table write. Returns the new head.
    fn table_insert(&mut self, t: &Table, root: u64, rec: &[u8]) -> Result<u64, HalError> {
        let slot = if root == 0 {
            None
        } else {
            self.load_table(root)?;
            self.free_slot(t)
        };
        let new_root = self.alloc_meta(1)?;
        let slot = slot.unwrap_or_else(|| {
            self.scratch.fill(0);
            wr64(self.scratch, 0, root);
            0
        });
        self.scratch[TABLE_HDR_LEN + slot * t.rec_len..][..t.rec_len].copy_from_slice(rec);
        self.store_table(new_root)?;
        let chained = rd64(self.scratch, 0) == root;
        if !chained {
            // The old head was copied, not chained behind a new block: it is superseded.
            self.free_run(root, 1);
        }
        self.index_inserted(t.kind, new_root, chained, slot, rec);
        Ok(new_root)
    }

    /// Replaces the record at `hit` (with a free-form record to remove it). The chain is copied
    /// from its head down to that block; a block left with no record in use is unlinked.
    /// Returns the new head.
    fn table_rewrite(&mut self, t: &Table, root: u64, hit: Hit, rec: &[u8]) -> Result<u64, HalError> {
        self.load_table(hit.block)?;
        self.scratch[TABLE_HDR_LEN + hit.slot * t.rec_len..][..t.rec_len].copy_from_slice(rec);
        let emptied = (0..t.per_block).all(|slot| (t.is_free)(self.record(t, slot)));
        let copies = if emptied { hit.depth } else { hit.depth + 1 };
        if emptied {
            self.free_run(hit.block, 1);
        }
        if copies == 0 {
            self.index_rewritten(t.kind, hit, None);
            return Ok(hit.next);
        }
        let new_root = self.alloc_meta(1)?;
        let (mut old, mut new) = (root, new_root);
        for i in 0..copies {
            self.load_table(old)?;
            let old_next = rd64(self.scratch, 0);
            let last = i + 1 == copies;
            let new_next = if !last {
                self.alloc_meta(1)?
            } else if emptied {
                hit.next
            } else {
                self.scratch[TABLE_HDR_LEN + hit.slot * t.rec_len..][..t.rec_len].copy_from_slice(rec);
                old_next
            };
            wr64(self.scratch, 0, new_next);
            self.store_table(new)?;
            self.free_run(old, 1);
            self.index_moved(t.kind, i, new);
            (old, new) = (old_next, new_next);
        }
        self.index_rewritten(t.kind, hit, (!emptied).then_some(rec));
        Ok(new_root)
    }

    // --- key/value ------------------------------------------------------------------------

    fn find_kv(&mut self, key: &[u8]) -> Result<Option<(Hit, KvRecord)>, HalError> {
        check_key(key)?;
        #[cfg(any(test, feature = "alloc"))]
        if self.index_ready() {
            let found = self.index.index.as_ref().unwrap().find_kv(key);
            return found.map(|(hit, rec)| Ok((hit, self.checked_kv(rec)?))).transpose();
        }
        self.walk_kv(key)
    }

    fn walk_kv(&mut self, key: &[u8]) -> Result<Option<(Hit, KvRecord)>, HalError> {
        let hash = fnv1a64(key);
        let root = self.kv_root;
        let hit = self.table_find(&KV_TABLE, root, |rec| rd64(rec, 0) == hash && usize::from(rd16(rec, 8)) == key.len() && &rec[32..32 + key.len()] == key)?;
        hit.map(|hit| Ok((hit, self.checked_kv(KvRecord::decode(self.record(&KV_TABLE, hit.slot)))?))).transpose()
    }

    #[cfg(not(any(test, feature = "alloc")))]
    fn lookup_kv(&mut self, key: &[u8]) -> Result<Option<KvRecord>, HalError> {
        Ok(self.find_kv(key)?.map(|(_, rec)| rec))
    }

    #[cfg(not(any(test, feature = "alloc")))]
    fn index_inserted(&mut self, _: TableKind, _: u64, _: bool, _: usize, _: &[u8]) {}
    #[cfg(not(any(test, feature = "alloc")))]
    fn index_moved(&mut self, _: TableKind, _: u64, _: u64) {}
    #[cfg(not(any(test, feature = "alloc")))]
    fn index_rewritten(&mut self, _: TableKind, _: Hit, _: Option<&[u8]>) {}

    /// The record of `key`, if it exists.
    pub fn stat_kv(&mut self, key: &[u8]) -> Result<Option<KvRecord>, HalError> {
        self.lookup_kv(key)
    }

    /// Reads the value of `key` into `out` and returns its length. `NotFound` if there is no
    /// such key, `InvalidArg` if `out` is too short, `Corrupt` if the payload fails its CRC.
    pub fn get_kv(&mut self, key: &[u8], out: &mut [u8]) -> Result<usize, HalError> {
        let rec = self.open_kv_read(key)?.rec;
        let len = rec.byte_len as usize;
        if out.len() < len {
            return Err(HalError::InvalidArg);
        }
        let whole = len / B * B;
        if whole != 0 {
            self.dev.read_blocks(rec.start_block, &mut out[..whole])?;
        }
        if whole != len {
            self.dev.read_blocks(rec.start_block + (whole / B) as u64, self.scratch)?;
            out[whole..len].copy_from_slice(&self.scratch[..len - whole]);
        }
        if crc32_ieee(&out[..len]) != rec.payload_crc32 {
            return Err(HalError::Corrupt);
        }
        Ok(len)
    }

    pub fn open_kv_read(&mut self, key: &[u8]) -> Result<KvReadCursor, HalError> {
        let rec = self.lookup_kv(key)?.ok_or(HalError::NotFound)?;
        Ok(KvReadCursor { rec, generation: self.sb.generation, off: 0, crc: Crc32::new() })
    }

    /// The caller can release the store between chunks. Restart if the key changed.
    pub fn read_kv_chunk(&mut self, cur: &mut KvReadCursor, buf: &mut [u8]) -> Result<KvChunk, HalError> {
        if buf.is_empty() || buf.len() % B != 0 { return Err(HalError::InvalidArg); }
        if cur.off >= cur.len() { return Ok(KvChunk::Done); }
        if self.sb.generation != cur.generation {
            if !self.lookup_kv(cur.rec.key())?.is_some_and(|rec| rec == cur.rec) {
                return Ok(KvChunk::Changed);
            }
            cur.generation = self.sb.generation;
        }
        let off = cur.off;
        let n = (cur.len() - off).min(buf.len());
        self.dev.read_blocks(cur.rec.start_block + (off / B) as u64, &mut buf[..n.next_multiple_of(B)])?;
        cur.crc.update(&buf[..n]);
        cur.off += n;
        if cur.off == cur.len() && cur.crc.finish() != cur.rec.payload_crc32 {
            return Err(HalError::Corrupt);
        }
        Ok(KvChunk::Data { off, n })
    }

    pub fn in_transaction(&self) -> bool { self.dirty }

    /// Calls `visit` with every key that starts with `prefix`, in directory order.
    pub fn for_each_kv(&mut self, prefix: &[u8], mut visit: impl FnMut(&KvRecord)) -> Result<(), HalError> {
        #[cfg(any(test, feature = "alloc"))]
        if self.index_ready() {
            for rec in self.index.index.as_ref().unwrap().kv.iter() {
                if rec.key().starts_with(prefix) { visit(rec); }
            }
            return Ok(());
        }
        let root = self.kv_root;
        self.table_find(&KV_TABLE, root, |rec| {
            let rec = KvRecord::decode(rec);
            if rec.key().starts_with(prefix) {
                visit(&rec);
            }
            false
        })?;
        Ok(())
    }

    fn staged<R>(&mut self, op: impl FnOnce(&mut Self) -> Result<R, HalError>) -> Result<R, HalError> {
        if self.salvage { return Err(HalError::Unsupported); }
        if self.uncertain.is_some() {
            return Err(HalError::Io);
        }
        self.allocation_failure = None;
        #[cfg(any(test, feature = "alloc"))]
        if !self.dirty { self.index_begin(); }
        self.dirty = true;
        let result = op(self);
        if result.is_err() {
            self.abort();
        }
        result
    }

    /// Adds `key` or replaces its value, in the open transaction. Nothing is visible on disk
    /// until `commit`; an error rolls the whole transaction back.
    pub fn stage_put_kv(&mut self, key: &[u8], data: &[u8]) -> Result<(), HalError> {
        self.stage_put_ident(key, data).map(|_| ())
    }

    fn stage_put_ident(&mut self, key: &[u8], data: &[u8]) -> Result<u64, HalError> {
        self.stage_put_with(key, data.len(), |s, start| {
            s.write_payload(start, data)?;
            Ok(crc32_ieee(data))
        })
    }

    fn write_payload(&mut self, start: u64, data: &[u8]) -> Result<(), HalError> {
        let whole = data.len() / B * B;
        if whole != 0 {
            self.dev.write_blocks(start, &data[..whole])?;
        }
        if whole != data.len() {
            self.scratch.fill(0);
            self.scratch[..data.len() - whole].copy_from_slice(&data[whole..]);
            self.dev.write_blocks(start + (whole / B) as u64, self.scratch)?;
        }
        Ok(())
    }

    pub fn stage_put_kv_stream(&mut self, key: &[u8], len: usize, bounce: &mut [u8],
        fill: impl FnMut(usize, &mut [u8]) -> Result<(), HalError>) -> Result<(), HalError> {
        self.stage_put_kv_stream_with(key, len, bounce, fill, || {})
    }

    /// As [`Self::stage_put_kv_stream`], calling `on_chunk` after each bounce reaches the device
    /// so a kernel caller can kick a hardware watchdog across a long write.
    pub fn stage_put_kv_stream_with(&mut self, key: &[u8], len: usize, bounce: &mut [u8],
        fill: impl FnMut(usize, &mut [u8]) -> Result<(), HalError>, on_chunk: impl FnMut()) -> Result<(), HalError> {
        self.stage_put_stream_ident(key, len, bounce, fill, on_chunk).map(|_| ())
    }

    fn stage_put_stream_ident(&mut self, key: &[u8], len: usize, bounce: &mut [u8],
        mut fill: impl FnMut(usize, &mut [u8]) -> Result<(), HalError>, mut on_chunk: impl FnMut()) -> Result<u64, HalError> {
        if bounce.is_empty() || bounce.len() % B != 0 { return Err(HalError::InvalidArg); }
        self.stage_put_with(key, len, |s, start| {
            let mut crc = Crc32::new();
            let mut off = 0;
            while off < len {
                let n = (len - off).min(bounce.len());
                let padded = n.next_multiple_of(B);
                fill(off, &mut bounce[..n])?;
                crc.update(&bounce[..n]);
                bounce[n..padded].fill(0);
                s.dev.write_blocks(start + (off / B) as u64, &bounce[..padded])?;
                off += n;
                on_chunk();
            }
            Ok(crc.finish())
        })
    }

    /// Reserves `len` bytes of blocks for `key` and returns the stream that fills them. No
    /// transaction stays open: other writers commit while the stream is filled, and none of
    /// them takes its blocks. The key is untouched until [`Self::finish_kv_stream`].
    pub fn begin_kv_stream(&mut self, key: &[u8], len: u64) -> Result<KvStream, HalError> {
        check_key(key)?;
        if len > u64::from(u32::MAX) { return Err(HalError::InvalidArg); }
        if self.salvage { return Err(HalError::Unsupported); }
        if self.uncertain.is_some() { return Err(HalError::Io); }
        let blocks = len.div_ceil(B as u64);
        let start = if blocks == 0 { 0 } else {
            let slot = self.reserved.iter().position(|&(_, n)| n == 0).ok_or(HalError::OutOfMemory)?;
            self.allocation_failure = None;
            let start = self.payload_run(blocks, 1)?;
            self.reserved[slot] = (start, blocks);
            start
        };
        let mut stream = KvStream { key: [0; STORE_MAX_KEY_LEN], key_len: key.len(), start_block: start, block_count: blocks, len,
            written: 0, crc: Crc32::new() };
        stream.key[..key.len()].copy_from_slice(key);
        Ok(stream)
    }

    /// Writes the stream's next bytes to its blocks. Every chunk but the last is a whole number
    /// of blocks; the last one's block is padded with zeros.
    pub fn write_kv_stream_chunk(&mut self, stream: &mut KvStream, data: &[u8]) -> Result<(), HalError> {
        let end = stream.written.checked_add(data.len() as u64).filter(|&end| end <= stream.len).ok_or(HalError::InvalidArg)?;
        if stream.written % B as u64 != 0 || (data.len() % B != 0 && end != stream.len) || !self.holds(stream) {
            return Err(HalError::InvalidArg);
        }
        if data.is_empty() { return Ok(()); }
        if self.uncertain.is_some() { return Err(HalError::Io); }
        self.write_payload(stream.start_block + stream.written / B as u64, data)?;
        stream.crc.update(data);
        stream.written = end;
        Ok(())
    }

    /// Puts the filled stream under its key (replacing any value) in one committed
    /// transaction and returns the value's identity. Refused while another transaction is open,
    /// so it never commits another caller's changes. Either way the reservation ends.
    pub fn finish_kv_stream(&mut self, stream: KvStream) -> Result<u64, HalError> {
        let held = self.holds(&stream);
        self.release(&stream);
        if !held || stream.written != stream.len || self.dirty { return Err(HalError::InvalidArg); }
        let crc = stream.crc.finish();
        let ident = self.staged(|s| {
            if stream.block_count != 0 { s.mark(stream.start_block, stream.block_count, true); }
            s.link_kv(stream.key(), stream.len as usize, stream.start_block, stream.block_count, crc)
        })?;
        self.commit()?;
        Ok(ident)
    }

    /// Ends an unfinished stream. Its blocks were never marked, so nothing is written.
    pub fn abort_kv_stream(&mut self, stream: KvStream) {
        self.release(&stream);
    }

    fn holds(&self, stream: &KvStream) -> bool {
        stream.block_count == 0 || self.reserved.contains(&(stream.start_block, stream.block_count))
    }

    fn release(&mut self, stream: &KvStream) {
        if stream.block_count == 0 { return; }
        if let Some(slot) = self.reserved.iter_mut().find(|r| **r == (stream.start_block, stream.block_count)) { *slot = (0, 0); }
    }

    pub fn put_kv_stream(&mut self, key: &[u8], len: usize, bounce: &mut [u8],
        fill: impl FnMut(usize, &mut [u8]) -> Result<(), HalError>) -> Result<(), HalError> {
        self.put_kv_stream_ident(key, len, bounce, fill).map(|_| ())
    }

    pub fn put_kv_stream_ident(&mut self, key: &[u8], len: usize, bounce: &mut [u8],
        fill: impl FnMut(usize, &mut [u8]) -> Result<(), HalError>) -> Result<u64, HalError> {
        let ident = self.stage_put_stream_ident(key, len, bounce, fill, || {})?;
        self.commit()?;
        Ok(ident)
    }

    fn stage_put_with(&mut self, key: &[u8], len: usize,
        write: impl FnOnce(&mut Self, u64) -> Result<u32, HalError>) -> Result<u64, HalError> {
        check_key(key)?;
        if len > u32::MAX as usize { return Err(HalError::InvalidArg); }
        self.staged(|s| {
            let blocks = (len as u64).div_ceil(B as u64);
            let (start, crc) = if blocks == 0 {
                // An empty value is only a record, but enough of them fill the store as well.
                if s.reserve() > s.free_blocks() && s.find_kv(key)?.is_none() { return Err(s.no_space(1, 1, false)); }
                (0, 0)
            } else {
                let start = s.alloc_run(blocks, 1)?;
                (start, write(s, start)?)
            };
            s.link_kv(key, len, start, blocks, crc)
        })
    }

    /// Points `key` at `blocks` blocks from `start`, which the open transaction marks, and
    /// frees the blocks of the value it replaces.
    fn link_kv(&mut self, key: &[u8], len: usize, start: u64, blocks: u64, crc: u32) -> Result<u64, HalError> {
        let old = self.find_kv(key)?;
        let mut rec = KvRecord {
            key_hash: fnv1a64(key),
            key_len: key.len() as u16,
            flags: 0,
            byte_len: len as u32,
            start_block: start,
            block_count: blocks as u32,
            payload_crc32: crc,
            key: [0; STORE_MAX_KEY_LEN],
        };
        rec.key[..key.len()].copy_from_slice(key);
        let root = self.kv_root;
        self.kv_root = match old {
            Some((hit, old)) => {
                self.free_run(old.start_block, u64::from(old.block_count));
                self.table_rewrite(&KV_TABLE, root, hit, &rec.encode())?
            }
            None => {
                self.kv_count += 1;
                self.table_insert(&KV_TABLE, root, &rec.encode())?
            }
        };
        if affects_sources(key) { self.pending_non_cache = true; }
        Ok(KvSnapshot { start_block: start, block_count: rec.block_count, byte_len: rec.byte_len, payload_crc32: crc }.ident())
    }

    /// Removes `key` in the open transaction. `NotFound` if there is no such key.
    pub fn stage_delete_kv(&mut self, key: &[u8]) -> Result<(), HalError> {
        check_key(key)?;
        self.staged(|s| {
            let (hit, old) = s.find_kv(key)?.ok_or(HalError::NotFound)?;
            s.free_run(old.start_block, u64::from(old.block_count));
            let root = s.kv_root;
            s.kv_root = s.table_rewrite(&KV_TABLE, root, hit, &old.tombstone().encode())?;
            s.kv_count -= 1;
            if affects_sources(key) { s.pending_non_cache = true; }
            Ok(())
        })
    }

    /// Puts the value of each `from` key under its `to` key and removes the `from` keys, in the
    /// open transaction, as if all moved at once. A moved value keeps its blocks: none is copied,
    /// and only a value a `to` key held before is freed. The `from` keys leave the directory head
    /// first, so a block all of whose keys move is unlinked rather than copied once per key;
    /// then each `to` key is linked. `on_key` runs after each key leaves and after each lands,
    /// so a kernel caller can kick a hardware watchdog. `NotFound` if a `from` key is missing or
    /// named twice; any error rolls the whole transaction back.
    #[cfg(any(test, feature = "alloc"))]
    pub fn stage_move_kvs(&mut self, moves: &[(&[u8], &[u8])], mut on_key: impl FnMut()) -> Result<(), HalError> {
        for &(from, to) in moves {
            check_key(from)?;
            check_key(to)?;
        }
        self.staged(|s| {
            let mut order = alloc::vec::Vec::new();
            order.try_reserve_exact(moves.len()).map_err(|_| HalError::OutOfMemory)?;
            for (i, &(from, _)) in moves.iter().enumerate() {
                let (hit, _) = s.find_kv(from)?.ok_or(HalError::NotFound)?;
                order.push((hit.depth, hit.slot, i));
            }
            // Chain order stays chain order as blocks are copied and unlinked.
            order.sort_unstable();
            let mut taken = alloc::vec::Vec::new();
            taken.try_reserve_exact(moves.len()).map_err(|_| HalError::OutOfMemory)?;
            for &(.., i) in &order {
                let from = moves[i].0;
                let (hit, rec) = s.find_kv(from)?.ok_or(HalError::NotFound)?;
                let root = s.kv_root;
                s.kv_root = s.table_rewrite(&KV_TABLE, root, hit, &rec.tombstone().encode())?;
                s.kv_count -= 1;
                if affects_sources(from) { s.pending_non_cache = true; }
                taken.push((i, rec));
                on_key();
            }
            // Every move took exactly one value.
            taken.sort_unstable_by_key(|&(i, _)| i);
            for (&(_, to), (_, rec)) in moves.iter().zip(&taken) {
                s.link_kv(to, rec.byte_len as usize, rec.start_block, u64::from(rec.block_count), rec.payload_crc32)?;
                on_key();
            }
            Ok(())
        })
    }

    /// One transaction: `stage_put_kv` and `commit`.
    pub fn put_kv(&mut self, key: &[u8], data: &[u8]) -> Result<(), HalError> {
        self.put_kv_ident(key, data).map(|_| ())
    }

    /// All of `edits` in one generation and one pair of flushes, with whatever the open
    /// transaction already holds. An error rolls all of it back.
    pub fn commit_batch(&mut self, edits: &[KvEdit]) -> Result<(), HalError> {
        for edit in edits {
            match *edit {
                KvEdit::Put { key, data } => self.stage_put_kv(key, data)?,
                KvEdit::Delete { key } => self.stage_delete_kv(key)?,
            }
        }
        self.commit()
    }

    /// Identity of the record constructed by this commit, without another store read.
    pub fn put_kv_ident(&mut self, key: &[u8], data: &[u8]) -> Result<u64, HalError> {
        let ident = self.stage_put_ident(key, data)?;
        self.commit()?;
        Ok(ident)
    }

    /// Publish under the same Store writer lock as source mutations. The caller certifies
    /// the seal and stages durable immutable dependencies before taking this step. The
    /// sequence is local to this mount and must be captured when pinning those sources.
    pub fn compare_publish_selector(&mut self, key: &[u8], expected: Option<&SelectorV2>,
        source: &SourceFence, candidate: &SelectorV2) -> Result<PublishOutcome, PoolError> {
        let expected = expected.map(SelectorV2::encode).transpose()?;
        self.compare_put_selector(key, expected.as_ref().map(|b| b.as_slice()), Some(source.sequence), &candidate.encode()?)
    }

    /// Conditional single-key commit of a wire selector. None expects absence. A failed
    /// comparison returns the actual validated selector without writing. After Unknown,
    /// retain both generations and remount before any further publication or collection.
    pub fn compare_put_selector(&mut self, key: &[u8], expected: Option<&[u8]>,
        source_fence_seq: Option<u64>, candidate: &[u8]) -> Result<PublishOutcome, PoolError> {
        if self.uncertain.is_some() { return Ok(PublishOutcome::Unknown); }
        // Never publish (or abort) another caller's staged changes.
        if self.dirty { return Err(PoolError::Io); }
        let mut bytes = [0; SELECTOR_LEN];
        let observed = match self.lookup_kv(key).map_err(|_| PoolError::Io)? {
            None => None,
            Some(rec) => {
                if rec.byte_len as usize != SELECTOR_LEN {
                    return Err(WireError::Invalid { field: "selector length" }.into());
                }
                let snap = KvSnapshot {
                    start_block: rec.start_block, block_count: rec.block_count,
                    byte_len: rec.byte_len, payload_crc32: rec.payload_crc32,
                };
                self.read_snapshot(&snap, 0, &mut bytes).map_err(|_| PoolError::Io)?;
                Some(SelectorV2::decode(&bytes)?)
            }
        };
        let current = observed.as_ref().map(|_| bytes.as_slice());
        if current != expected || current == Some(candidate)
            || source_fence_seq.is_some_and(|seq| seq != self.source_generation())
        {
            return Ok(PublishOutcome::Unchanged { observed });
        }
        let next = SelectorV2::decode(candidate)?;
        SelectorV2::validate_advance(observed.as_ref(), &next)?;
        match self.put_kv(key, candidate) {
            Ok(()) => Ok(PublishOutcome::Committed { generation: next.current.generation }),
            // publish_bitmap marks the commit uncertain immediately before dispatching the
            // superblock and clears it only after the final flush. Even an error can be durable.
            Err(_) if self.uncertain.is_some() => Ok(PublishOutcome::Unknown),
            Err(HalError::NoSpace) => Err(PoolError::NoSpace),
            Err(HalError::Unsupported) => Err(PoolError::ReadOnly),
            Err(_) => Err(PoolError::Io),
        }
    }

    /// One transaction: `stage_delete_kv` and `commit`.
    pub fn delete_kv(&mut self, key: &[u8]) -> Result<(), HalError> {
        self.stage_delete_kv(key)?;
        self.commit()
    }

    /// Deletes every key that starts with `prefix` (itself a non-empty key) in one transaction
    /// and returns how many. Clearing `/cache/` preserves the DevHub lease, OTA state and the time zone.
    /// Explicit deletion of a narrower prefix still works.
    pub fn delete_prefix(&mut self, prefix: &[u8]) -> Result<u32, HalError> {
        self.delete_prefix_with(prefix, || {})
    }

    /// As [`Self::delete_prefix`], calling `on_block` after each directory block so a kernel
    /// caller can kick a hardware watchdog across large wipes.
    pub fn delete_prefix_with(&mut self, prefix: &[u8], on_block: impl FnMut()) -> Result<u32, HalError> {
        check_key(prefix)?;
        let mut found = false;
        self.for_each_kv(prefix, |rec| found |= matches_deletion(prefix, rec.key()))?;
        if !found {
            return Ok(0);
        }
        let deleted = self.staged(|s| s.unlink_prefix(prefix, on_block))?;
        self.commit()?;
        Ok(deleted)
    }

    /// Takes every key with `prefix` out of the directory, reading and writing each of its
    /// blocks once: deleted one by one, each key copies the chain down to its own block.
    fn unlink_prefix(&mut self, prefix: &[u8], mut on_block: impl FnMut()) -> Result<u32, HalError> {
        // The blocks from the head to the last one with a match are copied, but for those left
        // empty. The last copy links to `tail`, the rest of the chain.
        let (mut copied, mut last_kept, mut tail) = (0, None, 0);
        let (mut block, mut depth, mut kept) = (self.kv_root, 0, None);
        while block != 0 {
            if depth > self.sb.total_blocks {
                return Err(HalError::Corrupt); // a chain that loops
            }
            self.load_table(block)?;
            block = rd64(self.scratch, 0);
            let mut matched = false;
            for slot in 0..KV_TABLE.per_block {
                let rec = self.record(&KV_TABLE, slot);
                if (KV_TABLE.is_free)(rec) {
                    continue;
                }
                if matches_deletion(prefix, KvRecord::decode(rec).key()) { matched = true } else { kept = Some(depth) }
            }
            depth += 1;
            if matched {
                (copied, last_kept, tail) = (depth, kept, block);
            }
            on_block();
        }
        let (mut deleted, mut copy) = (0, 0);
        #[cfg(any(test, feature = "alloc"))]
        { self.index.index = None; }
        block = core::mem::replace(&mut self.kv_root, tail);
        for depth in 0..copied {
            self.load_table(block)?;
            let next = rd64(self.scratch, 0);
            let mut keeps = false;
            for slot in 0..KV_TABLE.per_block {
                let rec = self.record(&KV_TABLE, slot);
                if (KV_TABLE.is_free)(rec) {
                    continue;
                }
                let rec = KvRecord::decode(rec);
                if !matches_deletion(prefix, rec.key()) {
                    keeps = true;
                    continue;
                }
                self.checked_kv(rec)?;
                self.free_run(rec.start_block, u64::from(rec.block_count));
                self.scratch[TABLE_HDR_LEN + slot * KV_LEN..][..KV_LEN].copy_from_slice(&rec.tombstone().encode());
                self.kv_count -= 1;
                deleted += 1;
                if affects_sources(rec.key()) { self.pending_non_cache = true; }
            }
            self.free_run(block, 1);
            if keeps {
                if copy == 0 {
                    copy = self.alloc_meta(1)?;
                    self.kv_root = copy;
                }
                let link = if last_kept == Some(depth) { tail } else { self.alloc_meta(1)? };
                wr64(self.scratch, 0, link);
                self.store_table(copy)?;
                copy = link;
            }
            on_block();
            block = next;
        }
        Ok(deleted)
    }

    /// Deletes disposable keys under `LOCAL_STATE_PREFIXES`; returns how many.
    pub fn reset_local_state(&mut self) -> Result<u32, HalError> {
        self.reset_local_state_with(|| {})
    }

    /// As [`Self::reset_local_state`], calling `on_block` after each directory block.
    pub fn reset_local_state_with(&mut self, on_block: impl FnMut()) -> Result<u32, HalError> {
        self.delete_prefixes_with(&LOCAL_STATE_PREFIXES, on_block)
    }

    /// As [`Self::delete_prefix_with`] for each prefix, one transaction per prefix; returns the
    /// total deleted.
    pub fn delete_prefixes_with(&mut self, prefixes: &[&[u8]], mut on_block: impl FnMut()) -> Result<u32, HalError> {
        let mut deleted = 0;
        for prefix in prefixes {
            deleted += self.delete_prefix_with(prefix, &mut on_block)?;
        }
        Ok(deleted)
    }

    // --- extents --------------------------------------------------------------------------

    fn find_extent_hit(&mut self, id: u64) -> Result<Option<(Hit, ExtentEntry)>, HalError> {
        #[cfg(any(test, feature = "alloc"))]
        if self.index_ready() {
            let found = self.index.index.as_ref().unwrap().find_extent(id);
            return found.map(|(hit, e)| Ok((hit, self.checked_extent(e)?))).transpose();
        }
        let root = self.extent_root;
        let hit = self.table_find(&EXTENT_TABLE, root, |rec| rd64(rec, 0) == id)?;
        hit.map(|hit| Ok((hit, self.checked_extent(ExtentEntry::decode(self.record(&EXTENT_TABLE, hit.slot)))?))).transpose()
    }

    pub fn find_extent(&mut self, id: u64) -> Result<Option<ExtentEntry>, HalError> {
        Ok(self.find_extent_hit(id)?.map(|(_, e)| e))
    }

    #[cfg(not(any(test, feature = "alloc")))]
    pub fn extent_containing(&mut self, block: u64) -> Result<Option<ExtentEntry>, HalError> {
        self.walk_extent_containing(block)
    }

    fn walk_extent_containing(&mut self, block: u64) -> Result<Option<ExtentEntry>, HalError> {
        let mut found = None;
        self.walk_extents(|e| {
            if block.checked_sub(e.start_block).is_some_and(|rel| rel < e.block_count) {
                found = Some(*e);
            }
        })?;
        Ok(found)
    }

    /// Calls `visit` with every extent, in table order.
    pub fn for_each_extent(&mut self, mut visit: impl FnMut(&ExtentEntry)) -> Result<(), HalError> {
        #[cfg(any(test, feature = "alloc"))]
        if self.index_ready() {
            for e in self.index.index.as_ref().unwrap().extents.iter() { visit(e); }
            return Ok(());
        }
        self.walk_extents(&mut visit)
    }

    fn walk_extents(&mut self, mut visit: impl FnMut(&ExtentEntry)) -> Result<(), HalError> {
        let root = self.extent_root;
        self.table_find(&EXTENT_TABLE, root, |rec| {
            visit(&ExtentEntry::decode(rec));
            false
        })?;
        Ok(())
    }

    /// Reserves a contiguous run for `byte_len` bytes under `id`, in the open transaction. With
    /// `align_2m` the run starts on a 512-block boundary and is a whole number of 2 MiB long.
    /// Its contents are whatever the blocks held. `AlreadyMapped` if `id` exists.
    ///
    /// A VM's volume or swap has to leave [`vm_volume_floor`] free, and its first block is zeroed: its blocks
    /// may be an older volume's, whose head would make this one that volume again after a power cut.
    pub fn stage_alloc_extent(&mut self, id: u64, byte_len: u64, align_2m: bool, kind: u8) -> Result<ExtentEntry, HalError> {
        if byte_len == 0 {
            return Err(HalError::InvalidArg);
        }
        self.staged(|s| {
            if s.find_extent_hit(id)?.is_some() {
                return Err(HalError::AlreadyMapped);
            }
            let align = if align_2m { STORE_EXTENT_2M_BLOCKS } else { 1 };
            let block_count = byte_len.div_ceil(B as u64).next_multiple_of(align);
            let volume = vm_writable(kind);
            let floor = vm_volume_floor(s.sb.total_blocks * B as u64).div_ceil(B as u64);
            if volume && block_count.saturating_add(floor) > s.free_blocks() {
                return Err(s.no_space(block_count, align, false));
            }
            let start_block = s.alloc_run(block_count, align)?;
            if volume {
                s.scratch.fill(0);
                s.dev.write_blocks(start_block, s.scratch)?;
            }
            let entry = ExtentEntry { id, start_block, block_count, byte_len, align_2m: u8::from(align_2m), kind, _pad: [0; 6] };
            let root = s.extent_root;
            s.extent_root = s.table_insert(&EXTENT_TABLE, root, &entry.encode())?;
            // Its record may have taken a new table block. The commit itself takes none for good.
            if volume && s.free_blocks() < floor {
                return Err(s.no_space(block_count, align, false));
            }
            s.extent_count += 1;
            s.pending_non_cache |= !volume;
            Ok(entry)
        })
    }

    /// Stage a new unaligned extent and its complete contents. Keep the
    /// committed generation readable until the caller also commits its refs.
    pub fn stage_put_extent(&mut self, id: u64, data: &[u8], kind: u8) -> Result<(), HalError> {
        self.staged(|s| {
            if s.find_extent(id)?.is_some() { s.stage_free_extent(id)?; }
            let ext = s.stage_alloc_extent(id, data.len() as u64, false, kind)?;
            s.write_payload(ext.start_block, data)
        })
    }

    /// Drops extent `id` in the open transaction. `NotFound` if there is none.
    pub fn stage_free_extent(&mut self, id: u64) -> Result<(), HalError> {
        self.staged(|s| {
            let (hit, entry) = s.find_extent_hit(id)?.ok_or(HalError::NotFound)?;
            s.free_run(entry.start_block, entry.block_count);
            let root = s.extent_root;
            s.extent_root = s.table_rewrite(&EXTENT_TABLE, root, hit, &[0; EXTENT_LEN])?;
            s.extent_count -= 1;
            s.pending_non_cache |= !vm_writable(entry.kind);
            Ok(())
        })
    }

    /// One transaction: `stage_alloc_extent` and `commit`.
    pub fn alloc_extent(&mut self, id: u64, byte_len: u64, align_2m: bool, kind: u8) -> Result<ExtentEntry, HalError> {
        let entry = self.stage_alloc_extent(id, byte_len, align_2m, kind)?;
        self.commit()?;
        Ok(entry)
    }

    /// One transaction: `stage_free_extent` and `commit`.
    pub fn free_extent(&mut self, id: u64) -> Result<(), HalError> {
        self.stage_free_extent(id)?;
        self.commit()
    }

    /// The PAL's `store_alloc_ext`: [`Self::alloc_extent`], and for a VM volume or swap of 0
    /// bytes the way to free it (`NotFound` if there is none). Their ids hold nothing else, so
    /// the image can free no extent but those. The id after the last one never exists: freeing it
    /// is `NotFound` here and `InvalidArg` from a kernel that frees none. Returns the first
    /// block, 0 for a freed one.
    pub fn alloc_or_free_extent(&mut self, id: u64, byte_len: u64, align_2m: bool, kind: u8) -> Result<u64, HalError> {
        let of = VM_DISKS.iter().find(|(_, first, count)| id.checked_sub(*first).is_some_and(|n| n < *count)).map(|d| d.0);
        if byte_len == 0 && VM_DISKS.iter().any(|(k, first, count)| (*k, first + count) == (kind, id)) { return Err(HalError::NotFound); }
        if of != vm_writable(kind).then_some(kind) { return Err(HalError::InvalidArg); }
        if of.is_some() && byte_len == 0 {
            if self.find_extent(id)?.is_some_and(|e| e.kind != kind) { return Err(HalError::InvalidArg); }
            return self.free_extent(id).map(|()| 0);
        }
        self.alloc_extent(id, byte_len, align_2m, kind).map(|e| e.start_block)
    }

    /// The crash extent, made on first use on any mounted store, formatted long ago or not.
    /// A new extent's slot headers are zeroed before it is committed, so blocks an older extent
    /// left behind never read as a crash. Returns it and whether this call made it. `Corrupt`
    /// when the id names an extent of another shape; an open transaction is refused.
    pub fn ensure_crash_slot_extent(&mut self) -> Result<(ExtentEntry, bool), HalError> {
        use crate::crash_slot::{SlotCopy, CRASH_EXTENT_BLOCKS, CRASH_EXTENT_BYTES};
        if let Some(e) = self.find_extent(STORE_EXTENT_ID_CRASH_SLOT)? {
            if e.kind != EXTENT_KIND_CRASH_SLOT || e.block_count != CRASH_EXTENT_BLOCKS {
                return Err(HalError::Corrupt);
            }
            return Ok((e, false));
        }
        if self.dirty {
            return Err(HalError::InvalidArg);
        }
        let entry = self.stage_alloc_extent(STORE_EXTENT_ID_CRASH_SLOT, CRASH_EXTENT_BYTES, false, EXTENT_KIND_CRASH_SLOT)?;
        let zero = [0u8; B];
        for copy in [SlotCopy::A, SlotCopy::B] {
            if let Err(e) = self.dev.write_blocks(entry.start_block + copy.block_offset(), &zero) {
                self.abort();
                return Err(e);
            }
        }
        self.commit()?;
        Ok((entry, true))
    }

    fn extent_span(extent: &ExtentEntry, block_offset: u64, len: usize) -> Result<u64, HalError> {
        let blocks = (len / B) as u64;
        if len % B != 0 || block_offset.checked_add(blocks).is_none_or(|end| end > extent.block_count) {
            return Err(HalError::InvalidArg);
        }
        Ok(extent.start_block + block_offset)
    }

    /// The blocks of a pinned snapshot on `dev`, a second handle on this store's device.
    pub fn kv_extent<R: BlockDevice>(&mut self, snap: &KvSnapshot, dev: R) -> Result<KvExtent<R>, HalError> {
        // An empty read checks that the snapshot's blocks are this store's.
        self.read_snapshot(snap, 0, &mut [])?;
        Ok(KvExtent { dev, snap: *snap })
    }

    /// Reads whole blocks of an extent, straight from the device.
    pub fn read_extent(&mut self, extent: &ExtentEntry, block_offset: u64, buf: &mut [u8]) -> Result<(), HalError> {
        let start = Self::extent_span(extent, block_offset, buf.len())?;
        self.dev.read_blocks(start, buf)
    }

    /// Writes whole blocks of an extent in place (extent contents are not copy-on-write);
    /// `flush` makes them durable.
    pub fn write_extent(&mut self, extent: &ExtentEntry, block_offset: u64, data: &[u8]) -> Result<(), HalError> {
        let start = Self::extent_span(extent, block_offset, data.len())?;
        if self.salvage { return Err(HalError::Unsupported); }
        // Advance before issuing a validated nonempty in-place write so a partial multi-chunk
        // device failure still invalidates source fences.
        if !data.is_empty() && !vm_writable(extent.kind) {
            self.non_cache_commits = self.non_cache_commits.wrapping_add(1);
        }
        self.dev.write_blocks(start, data)
    }

    pub fn flush(&mut self) -> Result<(), HalError> {
        self.dev.flush()
    }

    // --- transactions ---------------------------------------------------------------------

    /// Makes the open transaction the committed generation: bitmap, flush, superblock, flush.
    /// On an error the transaction is rolled back; if the error hit the superblock write the
    /// store also refuses further changes until it is mounted again, because the disk may hold
    /// either generation ([`Self::commit_outcome`] and [`Self::uncertain_commit`] say which case).
    pub fn commit(&mut self) -> Result<(), HalError> {
        match self.commit_outcome() {
            CommitOutcome::Committed { .. } => Ok(()),
            CommitOutcome::RolledBack { error } | CommitOutcome::Unknown { error, .. } => Err(error),
        }
    }

    /// `commit`, telling a clean rollback from an outcome only a remount can resolve.
    pub fn commit_outcome(&mut self) -> CommitOutcome {
        if let Some(commit) = self.uncertain {
            return CommitOutcome::Unknown { commit, error: HalError::Io };
        }
        if !self.dirty {
            return CommitOutcome::Committed { generation: self.sb.generation };
        }
        let result = self.commit_inner();
        if let Err(error) = result {
            self.abort();
            return match self.uncertain {
                Some(commit) => CommitOutcome::Unknown { commit, error },
                None => CommitOutcome::RolledBack { error },
            };
        }
        CommitOutcome::Committed { generation: self.sb.generation }
    }

    /// The commit whose outcome is unknown until a remount, if one is.
    pub fn uncertain_commit(&self) -> Option<UncertainCommit> {
        self.uncertain
    }

    fn commit_inner(&mut self) -> Result<(), HalError> {
        let (superseded, bitmap_blocks) = (self.sb.bitmap_block, u64::from(self.sb.bitmap_blocks));
        let bitmap_block = match self.standby {
            Some(run) => { self.mark(run, bitmap_blocks, true); run }
            None => {
                let run = self.alloc_meta(bitmap_blocks)?;
                (self.standby, self.stale) = (Some(run), GroupSet::ALL);
                run
            }
        };
        self.free_run(superseded, bitmap_blocks);
        let next = StoreSuperblock {
            bitmap_block,
            kv_root_block: self.kv_root,
            kv_count: self.kv_count,
            extent_root_block: self.extent_root,
            extent_count: self.extent_count,
            ..self.sb
        };
        self.publish_bitmap(next)?;
        self.standby = Some(superseded);
        self.dirty = false;
        if self.pending_non_cache {
            self.non_cache_commits = self.non_cache_commits.wrapping_add(1);
            self.pending_non_cache = false;
        }
        Ok(())
    }

    /// Writes `working` to the run `next` names, where that run is stale, then `next` itself.
    fn publish_bitmap(&mut self, mut next: StoreSuperblock) -> Result<(), HalError> {
        next.generation = self.sb.generation.checked_add(1).ok_or(HalError::InvalidArg)?;
        // Whatever fails from here on, the run differs from `committed` only where it is stale.
        self.stale.extend(&self.changed);
        for bytes in self.stale.ranges(self.working.len()) {
            self.dev.write_blocks(next.bitmap_block + (bytes.start / B) as u64, &self.working[bytes])?;
        }
        self.dev.flush()?;
        let sum = match self.sb.bitmap_sum() {
            None => sum_bitmap(self.working, 0),
            Some(sum) => self.changed.ranges(self.working.len()).fold(sum, |sum, bytes| {
                let first = bytes.start / B;
                sum.wrapping_sub(sum_bitmap(&self.committed[bytes.clone()], first)).wrapping_add(sum_bitmap(&self.working[bytes], first))
            }),
        };
        next = next.with_bitmap_sum(Some(sum));
        next.encode(self.scratch);
        self.uncertain = Some(UncertainCommit { prior_generation: self.sb.generation, attempted_generation: next.generation });
        self.dev.write_blocks(next.generation & 1, self.scratch)?;
        self.dev.flush()?;
        self.uncertain = None;
        self.sb = StoreSuperblock { crc32: rd32(self.scratch, SUPERBLOCK_CRC_AT), ..next };
        for bytes in self.changed.ranges(self.working.len()) {
            self.committed[bytes.clone()].copy_from_slice(&self.working[bytes]);
        }
        self.committed_free = self.free;
        // The superseded run still holds the generation before this one.
        self.stale = core::mem::replace(&mut self.changed, GroupSet::NONE);
        #[cfg(any(test, feature = "alloc"))]
        self.index_committed();
        Ok(())
    }

    /// Forgets the open transaction. The disk still holds the committed generation, untouched.
    pub fn abort(&mut self) {
        for bytes in self.changed.ranges(self.working.len()) {
            self.working[bytes.clone()].copy_from_slice(&self.committed[bytes]);
        }
        self.changed = GroupSet::NONE;
        (self.kv_root, self.kv_count) = (self.sb.kv_root_block, self.sb.kv_count);
        (self.extent_root, self.extent_count) = (self.sb.extent_root_block, self.sb.extent_count);
        self.free = self.committed_free;
        self.dirty = false;
        self.pending_non_cache = false;
        #[cfg(any(test, feature = "alloc"))]
        self.index_aborted();
    }
}

// ---------------------------------------------------------------------------------------------
// The raw A/B boot-slot record in blocks 2 and 3
// ---------------------------------------------------------------------------------------------

// A copy's block: the 64-byte `BootSlotConfig`, `seq: u64`, CRC-32 over those 72 bytes.
const BOOT_SLOT_SEQ_AT: usize = BootSlotConfig::SIZE;
const BOOT_SLOT_CRC_AT: usize = BOOT_SLOT_SEQ_AT + 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootSlotRecord {
    pub config: BootSlotConfig,
    pub seq: u64,   // the copy with the higher sequence number is the current one
    pub block: u64, // STORE_BOOT_SLOT_A or STORE_BOOT_SLOT_B
}

/// One copy as read from `block`, if it is whole and valid.
pub fn decode_boot_slot(bytes: &[u8], block: u64) -> Option<BootSlotRecord> {
    let head = bytes.first_chunk::<{ BOOT_SLOT_CRC_AT + 4 }>()?;
    if rd32(head, BOOT_SLOT_CRC_AT) != crc32_ieee(&head[..BOOT_SLOT_CRC_AT]) {
        return None;
    }
    let config = BootSlotConfig::from_bytes(head.first_chunk::<{ BootSlotConfig::SIZE }>()?);
    config.validate().ok()?;
    Some(BootSlotRecord { config, seq: rd64(head, BOOT_SLOT_SEQ_AT), block })
}

/// The current boot-slot record: the valid copy with the higher sequence number, or `None` on
/// a disk that has none. A copy the device cannot read counts as an invalid one. `buf` is one block of scratch.
pub fn read_boot_slot<D: BlockDevice>(dev: &mut D, buf: &mut [u8]) -> Result<Option<BootSlotRecord>, HalError> {
    let buf = buf.get_mut(..B).ok_or(HalError::InvalidArg)?;
    let mut best: Option<BootSlotRecord> = None;
    let mut unread = None;
    for block in [STORE_BOOT_SLOT_A, STORE_BOOT_SLOT_B] {
        if let Err(e) = dev.read_blocks(block, buf) {
            unread = Some(e);
            continue;
        }
        if let Some(rec) = decode_boot_slot(buf, block) {
            if best.is_none_or(|b| rec.seq > b.seq) {
                best = Some(rec);
            }
        }
    }
    match (best, unread) {
        // Without a valid copy, the one that could not be read may still hold the record.
        (None, Some(e)) => Err(e),
        _ => Ok(best),
    }
}

/// Commits `config` as the new boot-slot record: written to the copy that is not the current
/// one, with the next sequence number, then flushed. A power cut leaves the current record.
pub fn write_boot_slot<D: BlockDevice>(dev: &mut D, config: &BootSlotConfig, buf: &mut [u8]) -> Result<BootSlotRecord, HalError> {
    let current = read_boot_slot(dev, buf)?;
    let rec = match current {
        Some(cur) => BootSlotRecord { config: *config, seq: cur.seq + 1, block: if cur.block == STORE_BOOT_SLOT_A { STORE_BOOT_SLOT_B } else { STORE_BOOT_SLOT_A } },
        None => BootSlotRecord { config: *config, seq: 1, block: STORE_BOOT_SLOT_A },
    };
    let buf = &mut buf[..B];
    buf.fill(0);
    buf[..BootSlotConfig::SIZE].copy_from_slice(&config.to_bytes());
    wr64(buf, BOOT_SLOT_SEQ_AT, rec.seq);
    let crc = crc32_ieee(&buf[..BOOT_SLOT_CRC_AT]);
    wr32(buf, BOOT_SLOT_CRC_AT, crc);
    dev.write_blocks(rec.block, buf)?;
    dev.flush()?;
    Ok(rec)
}

// ---------------------------------------------------------------------------------------------
// File bundles: many read-only files in one extent
// ---------------------------------------------------------------------------------------------

pub const BUNDLE_MAGIC: [u8; 8] = *b"MKPBDL01";
pub const BUNDLE_VERSION: u32 = 1;
/// magic 0..8, version 8..12, file count 12..16, total bytes 16..24, CRC-32 24..28, zero 28..32.
pub const BUNDLE_HEADER_LEN: usize = 32;
/// path offset 0..4, path length 4..8, data offset 8..16, data length 16..20, zero 20..24.
pub const BUNDLE_ENTRY_LEN: usize = 24;

/// The byte length of a bundle of files with these (path length, data length) pairs.
pub fn bundle_len(files: impl Iterator<Item = (usize, usize)>) -> usize {
    files.fold(BUNDLE_HEADER_LEN, |n, (path, data)| n + BUNDLE_ENTRY_LEN + path + data)
}

/// Writes the bundle of `files` (path, contents) into `out` and returns its length.
///
/// Layout: the header, one entry per file, every path, every file's bytes; offsets count from
/// the start of the bundle. The CRC-32 covers the entries and the paths (the index a reader
/// walks); what the files hold is the business of whoever pins them (the JIT checks its
/// standard library against the digest it was built with).
///
/// `InvalidArg` unless the paths are non-empty UTF-8, strictly ascending bytewise and `out`
/// is large enough (`bundle_len`).
pub fn bundle_encode(files: &[(&[u8], &[u8])], out: &mut [u8]) -> Result<usize, HalError> {
    let total = bundle_len(files.iter().map(|(p, d)| (p.len(), d.len())));
    let ascending = files.windows(2).all(|w| w[0].0 < w[1].0);
    let paths_ok = files.iter().all(|(p, d)| !p.is_empty() && core::str::from_utf8(p).is_ok() && d.len() <= u32::MAX as usize);
    if out.len() < total || !ascending || !paths_ok || files.len() > u32::MAX as usize || total > u32::MAX as usize {
        return Err(HalError::InvalidArg);
    }
    let paths_at = BUNDLE_HEADER_LEN + files.len() * BUNDLE_ENTRY_LEN;
    let data_at = paths_at + files.iter().map(|(p, _)| p.len()).sum::<usize>();
    let (mut path_off, mut data_off) = (paths_at, data_at);
    for (i, (path, data)) in files.iter().enumerate() {
        let e = BUNDLE_HEADER_LEN + i * BUNDLE_ENTRY_LEN;
        wr32(out, e, path_off as u32);
        wr32(out, e + 4, path.len() as u32);
        wr64(out, e + 8, data_off as u64);
        wr32(out, e + 16, data.len() as u32);
        wr32(out, e + 20, 0);
        out[path_off..path_off + path.len()].copy_from_slice(path);
        out[data_off..data_off + data.len()].copy_from_slice(data);
        path_off += path.len();
        data_off += data.len();
    }
    out[..8].copy_from_slice(&BUNDLE_MAGIC);
    wr32(out, 8, BUNDLE_VERSION);
    wr32(out, 12, files.len() as u32);
    wr64(out, 16, total as u64);
    wr32(out, 24, crc32_ieee(&out[BUNDLE_HEADER_LEN..data_at]));
    wr32(out, 28, 0);
    Ok(total)
}

/// A bundle in memory: file `i` by index, or by path in O(log n) with no device access.
#[derive(Clone, Copy)]
pub struct Bundle<'a> {
    bytes: &'a [u8],
    count: usize,
}

impl<'a> Bundle<'a> {
    /// The total byte length the header at the start of `head` (at least `BUNDLE_HEADER_LEN`
    /// bytes) announces, for a reader that fetches the header before the rest.
    pub fn total_len(head: &[u8]) -> Result<usize, HalError> {
        if head.len() < BUNDLE_HEADER_LEN || head[..8] != BUNDLE_MAGIC || rd32(head, 8) != BUNDLE_VERSION {
            return Err(HalError::Corrupt);
        }
        usize::try_from(rd64(head, 16)).map_err(|_| HalError::Corrupt)
    }

    /// Checks the whole index once: the header, the CRC, every entry inside the bundle, the
    /// paths UTF-8 and strictly ascending. After this no lookup can go out of bounds.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, HalError> {
        let total = Self::total_len(bytes)?;
        if total > bytes.len() {
            return Err(HalError::Corrupt);
        }
        let bytes = &bytes[..total];
        let count = rd32(bytes, 12) as usize;
        let paths_at = count.checked_mul(BUNDLE_ENTRY_LEN).and_then(|n| n.checked_add(BUNDLE_HEADER_LEN)).filter(|&n| n <= total).ok_or(HalError::Corrupt)?;
        let this = Self { bytes, count };
        let (mut data_at, mut prev): (usize, &[u8]) = (total, &[]);
        for i in 0..count {
            let e = BUNDLE_HEADER_LEN + i * BUNDLE_ENTRY_LEN;
            let (path_off, path_len) = (rd32(bytes, e) as usize, rd32(bytes, e + 4) as usize);
            let (data_off, data_len) = (rd64(bytes, e + 8), rd32(bytes, e + 16) as u64);
            let path_ok = path_len != 0 && path_off >= paths_at && path_off.checked_add(path_len).is_some_and(|end| end <= total);
            let data_ok = data_off >= paths_at as u64 && data_off.checked_add(data_len).is_some_and(|end| end <= total as u64);
            if !path_ok || !data_ok {
                return Err(HalError::Corrupt);
            }
            let path = &bytes[path_off..path_off + path_len];
            if core::str::from_utf8(path).is_err() || (i != 0 && prev >= path) {
                return Err(HalError::Corrupt);
            }
            prev = path;
            data_at = data_at.min(data_off as usize);
        }
        // The index ends where the first file begins (or the bundle, when it holds none).
        let index_end = if count == 0 { total } else { data_at };
        if index_end < paths_at || crc32_ieee(&bytes[BUNDLE_HEADER_LEN..index_end]) != rd32(bytes, 24) {
            return Err(HalError::Corrupt);
        }
        Ok(this)
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn path(&self, i: usize) -> &'a [u8] {
        let e = BUNDLE_HEADER_LEN + i * BUNDLE_ENTRY_LEN;
        &self.bytes[rd32(self.bytes, e) as usize..][..rd32(self.bytes, e + 4) as usize]
    }

    pub fn data(&self, i: usize) -> &'a [u8] {
        let e = BUNDLE_HEADER_LEN + i * BUNDLE_ENTRY_LEN;
        &self.bytes[rd64(self.bytes, e + 8) as usize..][..rd32(self.bytes, e + 16) as usize]
    }

    /// The index of the first file whose path is not below `path`: where the files under a
    /// directory prefix begin.
    pub fn lower_bound(&self, path: &[u8]) -> usize {
        let (mut lo, mut hi) = (0, self.count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.path(mid) < path {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    pub fn find(&self, path: &[u8]) -> Option<usize> {
        let i = self.lower_bound(path);
        (i < self.count && self.path(i) == path).then_some(i)
    }
}

// ---------------------------------------------------------------------------------------------
// Sparse Git pack extents ("MKPGIT01") and overlay pack manifest ("MKPGM001")
// ---------------------------------------------------------------------------------------------

pub const GIT_EXTENT_MAGIC: [u8; 8] = *b"MKPGIT01";
pub const GIT_EXTENT_VERSION: u32 = 1;
pub const GIT_PACK_HEADER_LEN: usize = 192;
pub const GIT_PACK_ALIGN: u64 = 64;
pub const GIT_IDX_ALIGN: u64 = 8;
/// Minimum length of a valid Git PACK v2 stream (12-byte header + 20-byte SHA-1 trailer).
pub const GIT_PACK_MIN_LEN: u64 = 32;
/// Minimum length of a valid Git `.idx` v2 file (8-byte header + 1024-byte fanout + 40-byte trailers).
pub const GIT_IDX_MIN_LEN: u64 = 1072;

pub const GIT_EXTENT_FLAG_SPARSE_TREE: u32 = 1 << 0;
pub const GIT_EXTENT_FLAG_CONTAINS_STD: u32 = 1 << 1;
pub const GIT_EXTENT_FLAG_THIN_OVERLAY: u32 = 1 << 2;

/// Computes `(pack_offset, idx_offset, total_len)` for a `MKPGIT01` extent carrying a raw Git
/// PACK v2 stream of `pack_len` bytes and `.idx` v2 table of `idx_len` bytes.
pub fn git_pack_extent_layout(pack_len: u64, idx_len: u64) -> Result<(u64, u64, u64), HalError> {
    if pack_len < GIT_PACK_MIN_LEN || idx_len < GIT_IDX_MIN_LEN {
        return Err(HalError::InvalidArg);
    }
    let pack_offset = (GIT_PACK_HEADER_LEN as u64).next_multiple_of(GIT_PACK_ALIGN);
    let pack_end = pack_offset.checked_add(pack_len).ok_or(HalError::InvalidArg)?;
    let idx_offset = pack_end.checked_next_multiple_of(GIT_IDX_ALIGN).ok_or(HalError::InvalidArg)?;
    let total_len = idx_offset.checked_add(idx_len).ok_or(HalError::InvalidArg)?;
    Ok((pack_offset, idx_offset, total_len))
}

/// Builds the extent ID for fetched overlay pack sequence number `seq` (`seq >= 1`).
pub fn git_delta_extent_id(seq: u32) -> Result<u64, HalError> {
    if seq == 0 {
        return Err(HalError::InvalidArg);
    }
    Ok(STORE_EXTENT_ID_GIT_DELTA_BASE | u64::from(seq))
}

/// Header at byte offset 0 of an `EXTENT_KIND_GIT_PACK` extent (192 bytes, 64-byte aligned).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GitPackExtentHeader {
    pub magic: [u8; 8],            // b"MKPGIT01"
    pub version: u32,              // 1
    pub flags: u32,                // bit 0: SPARSE_TREE, bit 1: CONTAINS_STD, bit 2: THIN_OVERLAY
    pub head_commit_oid: [u8; 20], // SHA-1 OID of the initial commit contained in this pack
    pub root_tree_oid: [u8; 20],   // SHA-1 OID of head_commit's root tree (fast boot mount)
    pub pack_offset: u64,          // byte offset from extent start (64-byte aligned, >= 192)
    pub pack_len: u64,             // exact length of standard Git PACK v2 stream (ends with 20B SHA-1)
    pub idx_offset: u64,           // byte offset from extent start (8-byte aligned)
    pub idx_len: u64,              // exact length of standard Git .idx v2 file (ends with 40B SHA-1s)
    pub branch_len: u16,           // length of initial branch name in `branch` (e.g. "refs/heads/main")
    pub _pad: [u8; 6],
    pub branch: [u8; 40],          // UTF-8 ref name, zero-padded
    pub _pad2: [u8; 48],           // reserved zero padding to 192 bytes
    pub header_crc32: u32,         // IEEE CRC-32 of bytes [0..184]
    pub _reserved: u32,
}
const GIT_PACK_HEADER_CRC_AT: usize = core::mem::offset_of!(GitPackExtentHeader, header_crc32);
const _: () = assert!(GIT_PACK_HEADER_CRC_AT == 184 && core::mem::size_of::<GitPackExtentHeader>() == GIT_PACK_HEADER_LEN);

impl GitPackExtentHeader {
    pub fn new(
        head_commit_oid: [u8; 20],
        root_tree_oid: [u8; 20],
        flags: u32,
        pack_len: u64,
        idx_len: u64,
        branch_ref: &str,
    ) -> Result<Self, HalError> {
        let branch_bytes = branch_ref.as_bytes();
        if branch_bytes.len() > 40 {
            return Err(HalError::InvalidArg);
        }
        let (pack_offset, idx_offset, _) = git_pack_extent_layout(pack_len, idx_len)?;
        let mut branch = [0u8; 40];
        branch[..branch_bytes.len()].copy_from_slice(branch_bytes);
        Ok(Self {
            magic: GIT_EXTENT_MAGIC,
            version: GIT_EXTENT_VERSION,
            flags,
            head_commit_oid,
            root_tree_oid,
            pack_offset,
            pack_len,
            idx_offset,
            idx_len,
            branch_len: branch_bytes.len() as u16,
            _pad: [0; 6],
            branch,
            _pad2: [0; 48],
            header_crc32: 0,
            _reserved: 0,
        })
    }

    pub fn branch_str(&self) -> Option<&str> {
        let len = usize::from(self.branch_len);
        if len > self.branch.len() {
            return None;
        }
        core::str::from_utf8(&self.branch[..len]).ok()
    }

    pub fn total_len(&self) -> Result<u64, HalError> {
        let pack_end = self.pack_offset.checked_add(self.pack_len).ok_or(HalError::Corrupt)?;
        let idx_end = self.idx_offset.checked_add(self.idx_len).ok_or(HalError::Corrupt)?;
        Ok(pack_end.max(idx_end))
    }

    pub fn validate(&self, extent_byte_len: u64) -> Result<(), HalError> {
        if self.magic != GIT_EXTENT_MAGIC || self.version != GIT_EXTENT_VERSION || self._reserved != 0 {
            return Err(HalError::Corrupt);
        }
        if self._pad != [0; 6] || self._pad2 != [0; 48] {
            return Err(HalError::Corrupt);
        }
        let branch_len = usize::from(self.branch_len);
        if branch_len > self.branch.len() || core::str::from_utf8(&self.branch[..branch_len]).is_err() {
            return Err(HalError::Corrupt);
        }
        if self.branch[branch_len..].iter().any(|&b| b != 0) {
            return Err(HalError::Corrupt);
        }
        if self.pack_offset < GIT_PACK_HEADER_LEN as u64
            || self.pack_offset % GIT_PACK_ALIGN != 0
            || self.pack_len < GIT_PACK_MIN_LEN
            || self.idx_offset < GIT_PACK_HEADER_LEN as u64
            || self.idx_offset % GIT_IDX_ALIGN != 0
            || self.idx_len < GIT_IDX_MIN_LEN
        {
            return Err(HalError::Corrupt);
        }
        let pack_end = self.pack_offset.checked_add(self.pack_len).ok_or(HalError::Corrupt)?;
        let idx_end = self.idx_offset.checked_add(self.idx_len).ok_or(HalError::Corrupt)?;
        if pack_end > extent_byte_len || idx_end > extent_byte_len {
            return Err(HalError::Corrupt);
        }
        // Pack and index ranges must not overlap.
        if self.pack_offset < idx_end && self.idx_offset < pack_end {
            return Err(HalError::Corrupt);
        }
        Ok(())
    }

    /// Serializes the header into the first 192 bytes of `out` with its IEEE CRC-32 computed.
    pub fn encode(&self, out: &mut [u8]) -> Result<u32, HalError> {
        if out.len() < GIT_PACK_HEADER_LEN {
            return Err(HalError::InvalidArg);
        }
        let total = self.total_len().map_err(|_| HalError::InvalidArg)?;
        self.validate(total).map_err(|_| HalError::InvalidArg)?;
        let dst = &mut out[..GIT_PACK_HEADER_LEN];
        dst.fill(0);
        dst[0..8].copy_from_slice(&self.magic);
        wr32(dst, 8, self.version);
        wr32(dst, 12, self.flags);
        dst[16..36].copy_from_slice(&self.head_commit_oid);
        dst[36..56].copy_from_slice(&self.root_tree_oid);
        wr64(dst, 56, self.pack_offset);
        wr64(dst, 64, self.pack_len);
        wr64(dst, 72, self.idx_offset);
        wr64(dst, 80, self.idx_len);
        wr16(dst, 88, self.branch_len);
        dst[90..96].copy_from_slice(&self._pad);
        dst[96..136].copy_from_slice(&self.branch);
        dst[136..184].copy_from_slice(&self._pad2);
        let crc = crc32_ieee(&dst[..GIT_PACK_HEADER_CRC_AT]);
        wr32(dst, GIT_PACK_HEADER_CRC_AT, crc);
        wr32(dst, 188, self._reserved);
        Ok(crc)
    }

    /// Decodes and validates a header from `bytes` (at least 192 bytes) against `extent_byte_len`.
    pub fn decode(bytes: &[u8], extent_byte_len: u64) -> Result<Self, HalError> {
        if bytes.len() < GIT_PACK_HEADER_LEN || extent_byte_len < GIT_PACK_HEADER_LEN as u64 {
            return Err(HalError::Corrupt);
        }
        let hdr = &bytes[..GIT_PACK_HEADER_LEN];
        if hdr[0..8] != GIT_EXTENT_MAGIC {
            return Err(HalError::Corrupt);
        }
        let stored_crc = rd32(hdr, GIT_PACK_HEADER_CRC_AT);
        if stored_crc != crc32_ieee(&hdr[..GIT_PACK_HEADER_CRC_AT]) {
            return Err(HalError::Corrupt);
        }
        let mut head_commit_oid = [0u8; 20];
        head_commit_oid.copy_from_slice(&hdr[16..36]);
        let mut root_tree_oid = [0u8; 20];
        root_tree_oid.copy_from_slice(&hdr[36..56]);
        let mut _pad = [0u8; 6];
        _pad.copy_from_slice(&hdr[90..96]);
        let mut branch = [0u8; 40];
        branch.copy_from_slice(&hdr[96..136]);
        let mut _pad2 = [0u8; 48];
        _pad2.copy_from_slice(&hdr[136..184]);
        let parsed = Self {
            magic: GIT_EXTENT_MAGIC,
            version: rd32(hdr, 8),
            flags: rd32(hdr, 12),
            head_commit_oid,
            root_tree_oid,
            pack_offset: rd64(hdr, 56),
            pack_len: rd64(hdr, 64),
            idx_offset: rd64(hdr, 72),
            idx_len: rd64(hdr, 80),
            branch_len: rd16(hdr, 88),
            _pad,
            branch,
            _pad2,
            header_crc32: stored_crc,
            _reserved: rd32(hdr, 188),
        };
        parsed.validate(extent_byte_len)?;
        Ok(parsed)
    }
}

pub const OVERLAY_PACK_ENTRY_LEN: usize = 64;
pub const OVERLAY_MANIFEST_MAGIC: [u8; 8] = *b"MKPGM001";
pub const OVERLAY_MANIFEST_VERSION: u32 = 1;
pub const OVERLAY_MANIFEST_HEADER_LEN: usize = 24;

/// Compact binary record in `/git/packs/manifest.bin` describing one persisted overlay pack extent.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OverlayPackEntry {
    pub extent_id: u64,      // STORE_EXTENT_ID_GIT_DELTA_BASE + seq
    pub pack_sha1: [u8; 20], // trailer SHA-1 of the pack
    pub _pad0: [u8; 4],
    pub pack_len: u64,
    pub idx_offset: u64,
    pub idx_len: u64,
    pub obj_count: u32,
    pub flags: u32,
}
const _: () = assert!(core::mem::size_of::<OverlayPackEntry>() == OVERLAY_PACK_ENTRY_LEN);

impl OverlayPackEntry {
    pub fn encode(&self) -> [u8; OVERLAY_PACK_ENTRY_LEN] {
        let mut b = [0u8; OVERLAY_PACK_ENTRY_LEN];
        wr64(&mut b, 0, self.extent_id);
        b[8..28].copy_from_slice(&self.pack_sha1);
        b[28..32].copy_from_slice(&self._pad0);
        wr64(&mut b, 32, self.pack_len);
        wr64(&mut b, 40, self.idx_offset);
        wr64(&mut b, 48, self.idx_len);
        wr32(&mut b, 56, self.obj_count);
        wr32(&mut b, 60, self.flags);
        b
    }

    pub fn decode(b: &[u8]) -> Result<Self, HalError> {
        if b.len() < OVERLAY_PACK_ENTRY_LEN {
            return Err(HalError::Corrupt);
        }
        let mut pack_sha1 = [0u8; 20];
        pack_sha1.copy_from_slice(&b[8..28]);
        let mut _pad0 = [0u8; 4];
        _pad0.copy_from_slice(&b[28..32]);
        let entry = Self {
            extent_id: rd64(b, 0),
            pack_sha1,
            _pad0,
            pack_len: rd64(b, 32),
            idx_offset: rd64(b, 40),
            idx_len: rd64(b, 48),
            obj_count: rd32(b, 56),
            flags: rd32(b, 60),
        };
        if entry.extent_id <= STORE_EXTENT_ID_GIT_DELTA_BASE
            || (entry.extent_id >> 32) != (STORE_EXTENT_ID_GIT_DELTA_BASE >> 32)
            || entry.pack_len < GIT_PACK_MIN_LEN
            || entry.idx_len < GIT_IDX_MIN_LEN
            || entry.idx_offset < GIT_PACK_HEADER_LEN as u64
            || entry.idx_offset % GIT_IDX_ALIGN != 0
            || entry._pad0 != [0; 4]
        {
            return Err(HalError::Corrupt);
        }
        Ok(entry)
    }
}

pub const fn overlay_manifest_len(count: usize) -> usize {
    OVERLAY_MANIFEST_HEADER_LEN + count * OVERLAY_PACK_ENTRY_LEN
}

/// Encodes `/git/packs/manifest.bin` (`MKPGM001` header with IEEE CRC-32 + `entries`).
pub fn encode_overlay_manifest(entries: &[OverlayPackEntry], out: &mut [u8]) -> Result<usize, HalError> {
    let total = overlay_manifest_len(entries.len());
    if out.len() < total || entries.len() > u32::MAX as usize {
        return Err(HalError::InvalidArg);
    }
    for (i, entry) in entries.iter().enumerate() {
        let encoded = entry.encode();
        // Validate invariants before writing.
        OverlayPackEntry::decode(&encoded).map_err(|_| HalError::InvalidArg)?;
        let at = OVERLAY_MANIFEST_HEADER_LEN + i * OVERLAY_PACK_ENTRY_LEN;
        out[at..at + OVERLAY_PACK_ENTRY_LEN].copy_from_slice(&encoded);
    }
    let crc = crc32_ieee(&out[OVERLAY_MANIFEST_HEADER_LEN..total]);
    out[0..8].copy_from_slice(&OVERLAY_MANIFEST_MAGIC);
    wr32(out, 8, OVERLAY_MANIFEST_VERSION);
    wr32(out, 12, entries.len() as u32);
    wr32(out, 16, crc);
    wr32(out, 20, 0);
    Ok(total)
}

/// Verifies `/git/packs/manifest.bin` magic, version, length, and CRC-32; returns entry count.
pub fn decode_overlay_manifest_count(bytes: &[u8]) -> Result<usize, HalError> {
    if bytes.len() < OVERLAY_MANIFEST_HEADER_LEN
        || bytes[0..8] != OVERLAY_MANIFEST_MAGIC
        || rd32(bytes, 8) != OVERLAY_MANIFEST_VERSION
        || rd32(bytes, 20) != 0
    {
        return Err(HalError::Corrupt);
    }
    let count = rd32(bytes, 12) as usize;
    let expected_len = count
        .checked_mul(OVERLAY_PACK_ENTRY_LEN)
        .and_then(|n| n.checked_add(OVERLAY_MANIFEST_HEADER_LEN))
        .ok_or(HalError::Corrupt)?;
    if bytes.len() != expected_len {
        return Err(HalError::Corrupt);
    }
    let stored_crc = rd32(bytes, 16);
    if stored_crc != crc32_ieee(&bytes[OVERLAY_MANIFEST_HEADER_LEN..expected_len]) {
        return Err(HalError::Corrupt);
    }
    Ok(count)
}

/// Decodes entry `index` from a verified `/git/packs/manifest.bin` buffer.
pub fn decode_overlay_manifest_entry(bytes: &[u8], index: usize) -> Result<OverlayPackEntry, HalError> {
    let count = decode_overlay_manifest_count(bytes)?;
    if index >= count {
        return Err(HalError::InvalidArg);
    }
    let at = OVERLAY_MANIFEST_HEADER_LEN + index * OVERLAY_PACK_ENTRY_LEN;
    OverlayPackEntry::decode(&bytes[at..at + OVERLAY_PACK_ENTRY_LEN])
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::abi::{SLOT_B, SLOT_FLAG_CONFIRMED};
    use std::collections::BTreeMap;
    use std::vec;
    use std::vec::Vec;

    #[test]
    fn image_blocks_share_bounds_for_writable_and_read_only_views() {
        let mut bytes = [0; B + 1];
        let image = bytes.as_mut_slice();
        image.write_blocks(0, &[7; B]).unwrap();
        assert_eq!(image.write_blocks(1, &[8; B]), Err(HalError::InvalidArg));
        assert_eq!(image.write_blocks(0, &[8]), Err(HalError::InvalidArg));
        let mut view = bytes.as_slice();
        let mut out = [0; B];
        view.read_blocks(0, &mut out).unwrap();
        assert_eq!(out, [7; B]);
        assert_eq!(view.read_blocks(u64::MAX, &mut out), Err(HalError::InvalidArg));
        assert_eq!(view.write_blocks(0, &out), Err(HalError::Unsupported));
    }

    #[test]
    fn user_data_preserves_the_source_fence() {
        let note = [b"/home".as_slice(), b"/Documents/note.md"].concat();
        for key in [b"/home".as_slice(), &note, b"/secrets/token", b"/cache/index", b"/sys/boot/rename_txn",
            b"/boot", b"/boot/active_slot", b"/boot/slot_b/Image", b"/boot/app", b"/var/crash/0123456789abcdef.txt"] {
            assert!(!affects_sources(key));
        }
        assert!(affects_sources(b"/overlay/src/foo.rs"));
        assert!(affects_sources(b"/homework/foo.rs"));
        assert!(affects_sources(b"/bootstrap/lib.rs"));
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Cut { Before, Torn, After }

    /// Writes are volatile until a flush. At a power cut each cached write may survive
    /// and the write in flight can be lost, torn or fully durable despite the error.
    #[derive(Clone)]
    pub(super) struct Disk {
        bytes: Vec<u8>,
        cache: Vec<(u64, Vec<u8>)>,
        pub(super) writes_until_cut: Option<usize>,
        pub(super) cut_after_flush: Option<usize>,
        pub(super) cut: Cut,
        dead: bool,
        rng: u64,
        pub(super) writes: usize,
        pub(super) flushes: usize,
    }

    /// A large device that backs only the blocks written. Writes are volatile until a flush,
    /// and at a power cut each of them survives or not by the coin.
    #[derive(Clone)]
    struct SparseDisk {
        blocks: u64,
        data: BTreeMap<u64, Vec<u8>>,
        cache: Vec<(u64, Vec<u8>)>,
        writes_until_cut: Option<usize>,
        rng: u64,
        /// Every write since the log was last taken: first block and count.
        log: Vec<(u64, u64)>,
    }

    impl SparseDisk {
        fn new(blocks: u64) -> Self {
            Self { blocks, data: BTreeMap::new(), cache: Vec::new(), writes_until_cut: None, rng: 0x2545_F491_4F6C_DD1D, log: Vec::new() }
        }
    }

    impl BlockDevice for SparseDisk {
        fn block_count(&self) -> u64 { self.blocks }
        fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
            assert_eq!(buf.len() % B, 0);
            assert!(start + (buf.len() / B) as u64 <= self.blocks);
            for (block, dst) in (start..).zip(buf.chunks_exact_mut(B)) {
                let cached = self.cache.iter().rev().find(|w| w.0 == block).map(|w| &w.1);
                match cached.or_else(|| self.data.get(&block)) {
                    Some(src) => dst.copy_from_slice(src),
                    None => dst.fill(0),
                }
            }
            Ok(())
        }
        fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), HalError> {
            assert_eq!(buf.len() % B, 0);
            assert!(start + (buf.len() / B) as u64 <= self.blocks);
            self.log.push((start, (buf.len() / B) as u64));
            self.cache.extend((start..).zip(buf.chunks_exact(B)).map(|(block, src)| (block, src.to_vec())));
            let Some(left) = self.writes_until_cut else { return Ok(()) };
            self.writes_until_cut = left.checked_sub(1);
            if left != 0 { return Ok(()); }
            for (block, src) in core::mem::take(&mut self.cache) {
                self.rng ^= self.rng << 13;
                self.rng ^= self.rng >> 7;
                self.rng ^= self.rng << 17;
                if self.rng & 1 == 0 { self.data.insert(block, src); }
            }
            Err(HalError::Io)
        }
        fn flush(&mut self) -> Result<(), HalError> {
            self.data.extend(core::mem::take(&mut self.cache));
            Ok(())
        }
    }

    #[test]
    fn group_set_ranges_join_neighbours_at_every_map_size() {
        for (blocks, per) in [(1usize, 1usize), (63, 1), (64, 1), (4096, 1), (4097, 2), (9000, 3)] {
            let map_len = blocks * B;
            assert_eq!(GroupSet::group_len(map_len), per * B);
            assert!(GroupSet::ALL.ranges(map_len).eq([0..map_len]));
            assert_eq!(GroupSet::NONE.ranges(map_len).next(), None);
            let mut set = GroupSet::NONE;
            let last = blocks as u64 * BITS_PER_BLOCK - 1;
            set.insert(map_len, last, 1);
            set.insert(map_len, 0, 0);
            let tail = (blocks - 1) / per * per * B..map_len;
            assert!(set.ranges(map_len).eq([tail.clone()]));
            set.insert(map_len, 0, 1);
            if tail.start > per * B {
                assert!(set.ranges(map_len).eq([0..per * B, tail]));
                set.insert(map_len, 0, last + 1);
            }
            assert!(set.ranges(map_len).eq([0..map_len]));
        }
    }

    /// Makes two keys own the same blocks, under valid checksums.
    pub(crate) fn share_blocks(disk: &mut [u8]) {
        let slot = usize::from(rd64(disk, B + 16) > rd64(disk, 16));
        let root = rd64(disk, slot * B + 48) as usize;
        let table = &mut disk[root * B..][..B];
        let used: Vec<usize> = (0..KV_TABLE.per_block).map(|slot| TABLE_HDR_LEN + slot * KV_LEN).filter(|&at| !(KV_TABLE.is_free)(&table[at..])).collect();
        let first = table[used[0] + 12..used[0] + 32].to_vec();
        table[used[1] + 12..used[1] + 32].copy_from_slice(&first);
        reseal(table);
    }

    fn reseal(table: &mut [u8]) {
        wr32(table, TABLE_CRC_AT, 0);
        let crc = crc32_ieee(table);
        wr32(table, TABLE_CRC_AT, crc);
    }

    #[test]
    fn a_damaged_bitmap_is_rebuilt_from_the_tables_and_an_old_store_gains_its_checksum() {
        let mut disk = vec![0; 64 * B];
        let mut ws = vec![0; workspace_len(64)];
        let (sb, map, free) = {
            let mut s = Store::format(&mut disk[..], &mut ws).unwrap();
            for i in 0..30usize { s.put_kv(std::format!("/k{i}").as_bytes(), &value(i, 1 + i * 100)).unwrap(); }
            s.alloc_extent(7, 3 * B as u64, false, EXTENT_KIND_MEDIA_BLOB).unwrap();
            for i in 0..5 { s.delete_kv(std::format!("/k{i}").as_bytes()).unwrap(); }
            (s.sb, s.committed.to_vec(), s.free_blocks())
        };
        assert!(sb.bitmap_sum().is_some());
        for at in [0, 5, B - 1] {
            let mut damaged = disk.clone();
            damaged[sb.bitmap_block as usize * B + at] ^= 0x10;
            let mut s = Store::mount(&mut damaged[..], &mut ws).unwrap();
            assert!(s.bitmap_rebuilt());
            assert_eq!((&*s.committed, s.free_blocks()), (&map[..], free));
            s.put_kv(b"/after", b"x").unwrap();
            assert!(!Store::mount(&mut damaged[..], &mut ws).unwrap().bitmap_rebuilt(), "the next commit writes it");
        }
        // As a writer without the checksum leaves it.
        let old = sb.with_bitmap_sum(None);
        old.encode(&mut disk[(sb.generation & 1) as usize * B..][..B]);
        let mut s = Store::mount(&mut disk[..], &mut ws).unwrap();
        assert!(!s.bitmap_rebuilt() && s.sb.bitmap_sum().is_none());
        s.put_kv(b"/after", b"x").unwrap();
        assert_eq!(s.sb.bitmap_sum(), Some(sum_bitmap(s.committed, 0)));
    }

    #[test]
    fn a_record_that_names_blocks_it_cannot_own_is_never_read_or_freed() {
        for (start, count) in [(0u64, 1u32), (2, 1), (3, 2), (31, 2), (u64::MAX, 1), (STORE_FIRST_DATA_BLOCK, 1), (9, 2)] {
            let mut disk = vec![0; 32 * B];
            let mut ws = vec![0; workspace_len(32)];
            let mut s = Store::format(&mut disk[..], &mut ws).unwrap();
            s.put_kv(b"/cache/a", b"x").unwrap();
            // The bitmap lies at the first data block again.
            while s.sb.bitmap_block != STORE_FIRST_DATA_BLOCK { s.put_kv(b"/b", b"y").unwrap(); }
            let table = s.sb.kv_root_block;
            let mut block = [0; B];
            s.dev.read_blocks(table, &mut block).unwrap();
            let at = (0..KV_TABLE.per_block).map(|slot| TABLE_HDR_LEN + slot * KV_LEN).find(|&at| block[at + 32..].starts_with(b"/cache/a")).unwrap();
            wr64(&mut block, at + 16, start);
            wr32(&mut block, at + 24, count);
            reseal(&mut block);
            s.dev.write_blocks(table, &block).unwrap();
            for index in [false, true] {
                if index { s.enable_index(); }
                let before = (s.sb, s.free_blocks());
                assert_eq!(s.get_kv(b"/cache/a", &mut [0; 8]), Err(HalError::Corrupt), "{start}+{count}");
                assert_eq!(s.put_kv(b"/cache/a", b"z"), Err(HalError::Corrupt));
                assert_eq!(s.delete_kv(b"/cache/a"), Err(HalError::Corrupt));
                assert_eq!(s.delete_prefix(b"/cache/"), Err(HalError::Corrupt));
                assert_eq!((s.sb, s.free_blocks()), before);
            }
        }
    }

    /// Fails every read that touches `bad`.
    struct BadBlock<'a> { disk: &'a mut [u8], bad: u64 }
    impl BlockDevice for BadBlock<'_> {
        fn block_count(&self) -> u64 { self.disk.block_count() }
        fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
            if (start..start + (buf.len() / B) as u64).contains(&self.bad) { return Err(HalError::Io); }
            self.disk.read_blocks(start, buf)
        }
        fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), HalError> { self.disk.write_blocks(start, buf) }
        fn flush(&mut self) -> Result<(), HalError> { Ok(()) }
    }

    #[test]
    fn one_unreadable_copy_of_a_pair_leaves_the_other_in_charge() {
        let mut disk = vec![0; 32 * B];
        let mut ws = vec![0; workspace_len(32)];
        let mut scratch = [0; B];
        Store::format(&mut disk[..], &mut ws).unwrap().put_kv(b"/k", b"v").unwrap();
        for bad in [STORE_SUPERBLOCK_A, STORE_SUPERBLOCK_B] {
            let mut disk = disk.clone();
            let mut s = Store::mount(BadBlock { disk: &mut disk, bad }, &mut ws).unwrap();
            // Generation 2 is in slot A: without it the store is the one before the put.
            assert_eq!(s.stat_kv(b"/k").unwrap().is_some(), bad == STORE_SUPERBLOCK_B);
            s.put_kv(b"/next", b"w").unwrap();
        }
        let mut config = BootSlotConfig::new_default();
        let first = write_boot_slot(&mut &mut disk[..], &config, &mut scratch).unwrap();
        config.confirm_boot_healthy(1);
        let second = write_boot_slot(&mut &mut disk[..], &config, &mut scratch).unwrap();
        for (bad, current) in [(first.block, second), (second.block, first)] {
            let mut dev = BadBlock { disk: &mut disk.clone(), bad };
            assert_eq!(read_boot_slot(&mut dev, &mut scratch), Ok(Some(current)));
            assert_eq!(write_boot_slot(&mut dev, &config, &mut scratch).map(|rec| (rec.block, rec.seq)), Ok((bad, current.seq + 1)));
        }
        // With no valid copy, the unreadable one may be the record: that is no empty disk.
        let mut blank = vec![0; 32 * B];
        let mut dev = BadBlock { disk: &mut blank, bad: STORE_SUPERBLOCK_A };
        assert_eq!(StoreSuperblock::read(&mut dev, &mut scratch), Err(HalError::Io));
        dev.bad = STORE_BOOT_SLOT_B;
        assert_eq!(write_boot_slot(&mut dev, &config, &mut scratch), Err(HalError::Io));
    }

    #[test]
    fn a_full_store_still_deletes_every_key() {
        let mut disk = vec![0; 256 * B];
        let mut ws = vec![0; workspace_len(256)];
        let mut s = Store::format(&mut disk[..], &mut ws).unwrap();
        let mut keys = 0;
        while s.put_kv(std::format!("/cache/{keys}").as_bytes(), &value(keys, 1 + keys * 700)).is_ok() { keys += 1; }
        while s.put_kv(std::format!("/cache/{keys}").as_bytes(), b"x").is_ok() { keys += 1; }
        // Empty values take no payload block, but their records fill the directory.
        while s.put_kv(std::format!("/cache/{keys}").as_bytes(), b"").is_ok() { keys += 1; }
        assert!(matches!(s.begin_kv_stream(b"/s", 1), Err(HalError::NoSpace)));
        drop(s);
        let full = disk.clone();
        let mut s = Store::mount(&mut disk[..], &mut ws).unwrap();
        for key in 0..keys { s.delete_kv(std::format!("/cache/{key}").as_bytes()).unwrap(); }
        assert_eq!(s.kv_count(), 0);
        disk = full;
        let mut s = Store::mount(&mut disk[..], &mut ws).unwrap();
        assert_eq!(s.delete_prefix(b"/cache/"), Ok(keys as u32));
        s.put_kv(b"/fits", &value(1, 200 * B)).unwrap();
    }

    #[test]
    fn commit_rewrites_only_the_bitmap_blocks_two_generations_changed() {
        const BITMAP: u64 = 40;
        let blocks = BITMAP * BITS_PER_BLOCK;
        let (mut ws, mut check) = (vec![0; workspace_len(blocks)], vec![0; workspace_len(blocks)]);
        let mut s = Store::format(SparseDisk::new(blocks), &mut ws).unwrap();
        let mut runs = vec![s.sb.bitmap_block];
        for i in 0..14usize {
            let before = s.sb.bitmap_block;
            s.device().log.clear();
            // A 2 MiB value is taken from the high end: the last bitmap block changes too.
            let len = if i % 5 == 2 { 2 << 20 } else { 9000 };
            s.put_kv(std::format!("/k{}", i % 5).as_bytes(), &value(i, len)).unwrap();
            let run = s.sb.bitmap_block;
            let log = core::mem::take(&mut s.device().log);
            assert!(log.iter().all(|w| w.0 + w.1 <= before || w.0 >= before + BITMAP), "the committed run is not written");
            let written: u64 = log.iter().filter(|w| (run..run + BITMAP).contains(&w.0)).map(|w| w.1).sum();
            if i == 0 {
                assert_eq!(written, BITMAP, "a new run is written whole");
                runs.push(run);
            } else {
                assert_eq!(run, runs[(i + 1) % 2], "commits alternate between two runs");
                // Low blocks in every commit, high ones in a large put and the commit after it.
                assert_eq!(written, if i >= 2 && matches!(i % 5, 2 | 3) { 2 } else { 1 });
            }
            let mounted = Store::mount(s.device().clone(), &mut check).unwrap();
            assert!(mounted.committed == s.committed, "the run on disk is the whole bitmap");
            assert_eq!(mounted.free_blocks(), s.free_blocks());
        }
        // A table that fits only over the standby run gets its blocks, and the next commit makes do.
        // Data does not.
        let free = s.free_blocks();
        assert!(s.standby.is_some());
        s.stage_put_kv(b"/staged", b"x").unwrap();
        s.hint = STORE_FIRST_DATA_BLOCK;
        let total = s.sb.total_blocks;
        let held = s.standby.unwrap();
        for block in STORE_FIRST_DATA_BLOCK..total {
            if !(held..held + BITMAP).contains(&block) && !s.used(block) { s.mark(block, 1, true); }
        }
        assert_eq!(s.find_run(BITMAP / 2, 1, false), Err(false));
        assert!((held..held + BITMAP).contains(&s.alloc_meta(BITMAP / 2).unwrap()));
        assert_eq!(s.standby, None);
        s.abort();
        assert_eq!(s.free_blocks(), free);
        s.put_kv(b"/after", b"y").unwrap();
        assert!(Store::mount(s.device().clone(), &mut check).unwrap().committed == s.committed);
    }

    #[test]
    fn dirty_bitmap_commits_survive_a_cut_at_every_write() {
        let blocks = 4 * BITS_PER_BLOCK;
        let mut ws = vec![0; workspace_len(blocks)];
        let mut check = vec![0; workspace_len(blocks)];
        // Two generations in, both runs exist and differ.
        let mut s = Store::format(SparseDisk::new(blocks), &mut ws).unwrap();
        s.put_kv(b"/big", &value(1, 2 << 20)).unwrap();
        s.put_kv(b"/small", &value(2, 5000)).unwrap();
        let (mut cuts, mut committed) = (0, 0);
        for round in 0..48usize {
            let old = (s.free_blocks(), snapshot(&mut s));
            s.device().writes_until_cut = Some(round % 12);
            let edits = [
                KvEdit::Put { key: b"/big", data: &value(round, 2 << 20) },
                KvEdit::Put { key: b"/small", data: &value(round + 9, 5000 + round) },
                KvEdit::Put { key: b"/new", data: &value(round, 10) },
                KvEdit::Delete { key: b"/new" },
            ];
            let result = s.commit_batch(&edits);
            s.device().writes_until_cut = None;
            let mut new = old.1.clone();
            new.0.insert(b"/big".to_vec(), value(round, 2 << 20));
            new.0.insert(b"/small".to_vec(), value(round + 9, 5000 + round));
            // Power comes back: only what was flushed, or survived, is there.
            let mut disk = s.device().clone();
            disk.cache.clear();
            let mut mounted = Store::mount(disk, &mut check).unwrap();
            let found = snapshot(&mut mounted);
            assert!(found == old.1 || found == new, "round {round}: either generation, never a mix");
            assert!(result.is_err() || found == new);
            let in_use = mounted.sb.total_blocks - mounted.free_blocks();
            mounted.put_kv(b"/probe", b"recovered").unwrap();
            mounted.delete_kv(b"/probe").unwrap();
            assert_eq!(mounted.sb.total_blocks - mounted.free_blocks(), in_use, "no block leaks");
            if result.is_ok() { committed += 1; } else { cuts += 1; }
            if s.uncertain.is_some() {
                let mut disk = s.into_device();
                disk.cache.clear();
                s = Store::mount(disk, &mut ws).unwrap();
            } else if result.is_err() {
                // The store outlives a failed write, though its cached writes may be lost.
                assert_eq!((s.free_blocks(), snapshot(&mut s)), old);
                s.device().cache.clear();
            }
        }
        assert!(cuts >= 24 && committed > 0, "{cuts} cuts, {committed} commits");
    }

    #[test]
    fn unknown_commit_outcome_is_kept_and_resolved_by_generation() {
        const KEY: &[u8] = b"/sys/boot/state";
        let mut ws = vec![0; workspace_len(64)];
        let mut check = vec![0; workspace_len(64)];
        let read = |store: &mut Store<'_, Disk>| {
            let mut out = [0; 8];
            let n = store.get_kv(KEY, &mut out).unwrap();
            out[..n].to_vec()
        };

        // The bitmap flush fails before the superblock is dispatched: a clean rollback.
        let mut s = Store::format(Disk::new(64), &mut ws).unwrap();
        s.put_kv(KEY, b"one").unwrap();
        let prior = s.superblock().generation;
        (s.device().cut, s.device().cut_after_flush) = (Cut::Before, Some(0));
        s.stage_put_kv(KEY, b"two").unwrap();
        assert_eq!(s.commit_outcome(), CommitOutcome::RolledBack { error: HalError::Io });
        assert_eq!((s.uncertain_commit(), s.superblock().generation), (None, prior));
        s.device().power_on();
        s.put_kv(KEY, b"two").unwrap();
        assert_eq!((s.commit_outcome(), read(&mut s)), (CommitOutcome::Committed { generation: prior + 1 }, b"two".to_vec()));

        // The flush after the superblock fails: the write may or may not have landed.
        for (cut, landed) in [(Cut::Before, false), (Cut::After, true)] {
            let mut s = Store::format(Disk::new(64), &mut ws).unwrap();
            s.put_kv(KEY, b"one").unwrap();
            let prior = s.superblock().generation;
            (s.device().cut, s.device().cut_after_flush) = (cut, Some(1));
            s.stage_put_kv(KEY, b"two").unwrap();
            let CommitOutcome::Unknown { commit, error: HalError::Io } = s.commit_outcome() else { panic!("{cut:?}: not unknown") };
            assert_eq!(commit, UncertainCommit { prior_generation: prior, attempted_generation: prior + 1 });
            // Preserved through every later call, and no mutation is retried on it.
            let writes = s.device().writes;
            assert_eq!(s.commit_outcome(), CommitOutcome::Unknown { commit, error: HalError::Io });
            assert_eq!(s.put_kv(KEY, b"two"), Err(HalError::Io));
            assert_eq!((s.uncertain_commit(), s.device().writes), (Some(commit), writes));
            // Power returns; the generation the mount finds decides.
            let mut disk = s.into_device();
            disk.power_on();
            let mut mounted = Store::mount(disk, &mut check).unwrap();
            let expected = if landed { CommitResolution::Committed } else { CommitResolution::NotCommitted };
            assert_eq!(commit.resolve(mounted.mounted_generation()), Some(expected), "{cut:?}");
            assert_eq!(read(&mut mounted), if landed { b"two".to_vec() } else { b"one".to_vec() });
            // A later commit takes the next number, possibly the attempted one: the answer
            // comes from what the mount found, which later commits do not change.
            mounted.put_kv(KEY, b"three").unwrap();
            assert_eq!(mounted.superblock().generation, if landed { prior + 2 } else { prior + 1 });
            assert_eq!(commit.resolve(mounted.mounted_generation()), Some(expected));
            assert_eq!(commit.resolve(prior + 2), None);
        }
    }

    #[test]
    fn commit_batch_is_one_generation_and_two_flushes() {
        let mut ws = vec![0; workspace_len(256)];
        let mut s = Store::format(Disk::new(256), &mut ws).unwrap();
        s.put_kv(b"/gone", b"old").unwrap();
        let (generation, flushes) = (s.sb.generation, s.dev.flushes);
        let keys: Vec<_> = (0..40).map(|i| std::format!("/batch/{i}").into_bytes()).collect();
        let mut edits: Vec<_> = keys.iter().map(|key| KvEdit::Put { key, data: &key[1..] }).collect();
        edits.push(KvEdit::Delete { key: b"/gone" });
        s.commit_batch(&edits).unwrap();
        assert_eq!((s.sb.generation, s.dev.flushes, s.kv_count()), (generation + 1, flushes + 2, 40));
        let before = (s.free_blocks(), s.sb);
        edits[0] = KvEdit::Put { key: b"/batch/0", data: b"changed" };
        assert_eq!(s.commit_batch(&edits), Err(HalError::NotFound), "/gone is deleted already");
        assert_eq!((s.free_blocks(), s.sb, s.dev.flushes), (before.0, before.1, flushes + 2));
        let mut out = [0; 8];
        assert_eq!(s.get_kv(b"/batch/0", &mut out), Ok(7));
        assert_eq!(&out[..7], b"batch/0");
    }

    #[test]
    fn grow_image_from_64_to_512_mib_preserves_data_and_allocates_in_tail() {
        let old = (64 << 20) / B as u64;
        let new = (512 << 20) / B as u64;
        let mut disk = SparseDisk::new(old);
        let mut ws = vec![0; workspace_len(new)];
        let mut s = Store::format(&mut disk, &mut ws).unwrap();
        s.put_kv(b"/boot/app", b"wm").unwrap();
        let extent = s.alloc_extent(42, (old - 16) * B as u64, false, EXTENT_KIND_STD_BUNDLE).unwrap();
        s.write_extent(&extent, extent.block_count - 1, &[0x57; B]).unwrap();
        let payload = vec![0xc7; 256 * B];
        assert_eq!(s.put_kv(b"/cache/item", &payload), Err(HalError::NoSpace));
        let before = *s.superblock();
        let free = s.free_blocks();
        s.into_device().blocks = new;
        assert!(matches!(Store::mount_growing(&mut disk, &mut ws[..workspace_len(old)], new), Err(HalError::InvalidArg)));
        assert!(matches!(Store::mount_growing(&mut disk, &mut ws, new + 1), Err(HalError::InvalidArg)));
        let (mut s, previous) = Store::mount_growing(&mut disk, &mut ws, new).unwrap();
        assert_eq!(previous, old);
        assert_eq!((s.sb.total_blocks, s.sb.bitmap_block, s.sb.bitmap_blocks), (new, old, 4));
        assert_eq!(s.sb.generation, before.generation + 1);
        assert_eq!(s.free_blocks(), free + (new - old) - 3);
        assert!(!s.used(before.bitmap_block));
        s.put_kv(b"/cache/item", &payload).unwrap();
        assert!(s.stat_kv(b"/cache/item").unwrap().unwrap().start_block >= old);
        let gen = s.sb.generation;
        drop(s);
        let (mut s, previous) = Store::mount_growing(&mut disk, &mut ws, new).unwrap();
        assert_eq!((previous, s.sb.generation), (new, gen));
        let mut out = vec![0; payload.len()];
        assert_eq!(s.get_kv(b"/cache/item", &mut out), Ok(payload.len()));
        assert_eq!(out, payload);
        assert_eq!(s.get_kv(b"/boot/app", &mut out), Ok(2));
        assert_eq!(&out[..2], b"wm");
        assert_eq!(s.find_extent(42), Ok(Some(extent)));
        s.read_extent(&extent, extent.block_count - 1, &mut out[..B]).unwrap();
        assert_eq!(&out[..B], &[0x57; B]);
    }

    #[test]
    fn grow_survives_power_cuts_at_bitmap_and_superblock() {
        let mut ws = vec![0xff; workspace_len(97)];
        for (write, flush) in [(Some(0), None), (None, Some(0)), (Some(1), None), (None, Some(1))] {
            let mut disk = Disk::new(33);
            let mut s = Store::format(&mut disk, &mut ws).unwrap();
            s.put_kv(b"/boot/app", b"wm").unwrap();
            let old = *s.superblock();
            let free = s.free_blocks();
            drop(s);
            disk.bytes.resize(97 * B, 0xa5);
            let prefix = disk.bytes[..33 * B].to_vec();
            disk.writes_until_cut = write;
            disk.cut_after_flush = flush;
            assert!(matches!(Store::mount_growing(&mut disk, &mut ws, 97), Err(HalError::Io)));
            disk.power_on();
            // The alternate superblock may have torn after its complete CRC-covered header.
            let slot = (old.generation as usize + 1) & 1;
            assert_eq!(disk.bytes[..slot * B], prefix[..slot * B]);
            assert_eq!(disk.bytes[(slot + 1) * B..33 * B], prefix[(slot + 1) * B..]);
            let mut s = Store::mount(&mut disk, &mut ws).unwrap();
            if write == Some(0) || flush == Some(0) || s.sb.generation == old.generation {
                assert_eq!(s.sb, old);
                assert_eq!(s.free_blocks(), free);
            } else {
                assert_eq!((s.sb.generation, s.sb.total_blocks), (old.generation + 1, 97));
                assert_eq!(s.free_blocks(), free + 64);
            }
            let mut out = [0; 2];
            assert_eq!(s.get_kv(b"/boot/app", &mut out), Ok(2));
            assert_eq!(&out, b"wm");
            drop(s);
            let (mut s, _) = Store::mount_growing(&mut disk, &mut ws, 97).unwrap();
            s.put_kv(b"/after-recovery", b"ok").unwrap();
        }
    }

    #[test]
    fn store_seq_bumps_on_every_commit() {
        let mut ws = vec![0; workspace_len(64)];
        let mut store = Store::format(Disk::new(64), &mut ws).unwrap();
        let mut generation = store.superblock().generation;
        for value in [b"first".as_slice(), b"replacement"] {
            store.put_kv(b"/key", value).unwrap();
            assert!(store.superblock().generation > generation);
            generation = store.superblock().generation;
        }
        store.delete_kv(b"/key").unwrap();
        assert!(store.superblock().generation > generation);
    }

    #[test]
    fn reset_local_state_deletes_overlay_and_cache_only() {
        for indexed in [false, true] {
            let mut ws = vec![0; workspace_len(256)];
            let mut store = Store::format(Disk::new(256), &mut ws).unwrap();
            if indexed { store.enable_index(); }
            let kept = [&b"/sys/makepad-jit.elf"[..], b"/sys/boot/self_update.bin", b"/boot/kernel.Image", b"/std/lib.rs", b"/git/HEAD", b"/cachet", b"/overlay"];
            for key in kept { store.put_kv(key, b"keep").unwrap(); }
            for i in 0..70 { store.put_kv(alloc::format!("/cache/relax/u{i}.rcs").as_bytes(), b"jit").unwrap(); }
            store.put_kv(b"/overlay/src/main.rs", b"edit").unwrap();
            assert_eq!(store.reset_local_state().unwrap(), 71, "every cache and overlay key");
            for prefix in LOCAL_STATE_PREFIXES {
                let mut left = 0;
                store.for_each_kv(prefix, |_| left += 1).unwrap();
                assert_eq!(left, 0, "nothing left under {:?}", core::str::from_utf8(prefix));
            }
            let mut out = [0; 8];
            for key in kept { assert_eq!(store.get_kv(key, &mut out).unwrap(), 4, "{:?} stays", core::str::from_utf8(key)); }
            assert_eq!(store.reset_local_state().unwrap(), 0, "a second reset finds nothing");
            assert_eq!(store.delete_prefix(b""), Err(HalError::InvalidArg), "an empty prefix would match every key");
        }
    }

    #[test]
    fn cache_clear_and_local_reset_keep_the_lease_time_zone_and_staged_update() {
        for indexed in [false, true] {
            for reset in [false, true] {
                let mut ws = vec![0; workspace_len(128)];
                let mut store = Store::format(Disk::new(128), &mut ws).unwrap();
                if indexed { store.enable_index(); }
                let keep = [&b"/cache/devhub/lease.conf"[..], b"/cache/etc/tz", b"/cache/ota/apply", b"/cache/ota/staged", b"/cache/ota/stage/vm/os"];
                for key in keep { store.put_kv(key, key).unwrap(); }
                for key in [&b"/cache/ota-old"[..], b"/cache/devhub/lease.conf.bak", b"/cache/etc/tz.old", b"/cache/code/x"] {
                    store.put_kv(key, b"discard").unwrap();
                }
                store.put_kv(b"/overlay/edit", b"edit").unwrap();
                if reset {
                    assert_eq!(store.reset_local_state_with(|| {}), Ok(5));
                } else {
                    assert_eq!(store.delete_prefix_with(b"/cache/", || {}), Ok(4));
                }
                assert_eq!(store.stat_kv(b"/overlay/edit").unwrap().is_none(), reset);
                let generation = store.superblock().generation;
                assert_eq!(store.delete_prefix(b"/cache/"), Ok(0));
                assert_eq!(store.superblock().generation, generation);
                for key in keep {
                    let mut buf = [0; 64];
                    let n = store.get_kv(key, &mut buf).unwrap();
                    assert_eq!(&buf[..n], key);
                }
                assert_eq!(store.delete_prefix(b"/cache/ota/"), Ok(3));
            }
        }
    }

    #[test]
    fn pending_update_can_commit_after_reset_and_remount() {
        use crate::store_update::{commit_staged, stage_key, Committed, OtaItem, OtaRecord, OverlayEdits, OTA_APPLY_KEY};
        let mut disk = Disk::new(64);
        let mut ws = vec![0; workspace_len(64)];
        let mut store = Store::format(&mut disk, &mut ws).unwrap();
        let data = b"replacement";
        let mut record = OtaRecord::new(OverlayEdits::Refuse);
        record.upsert(OtaItem { item: "vm/image".into(), len: data.len() as u64, sha256: crate::ota::Sha256::digest(data) });
        store.put_kv(&stage_key("vm/image"), data).unwrap();
        store.put_kv(OTA_APPLY_KEY, &record.encode()).unwrap();
        store.put_kv(b"/cache/code/old", b"discard").unwrap();
        assert_eq!(store.reset_local_state(), Ok(1));
        drop(store);
        let mut store = Store::mount(&mut disk, &mut ws).unwrap();
        assert_eq!(commit_staged(&mut store), Ok(Some(Committed { keys: 1, packs: 0 })));
        assert_eq!(commit_staged(&mut store), Ok(None));
        let mut out = [0; 11];
        assert_eq!(store.get_kv(b"/vm/image", &mut out), Ok(data.len()));
        assert_eq!(&out, data);
    }

    #[test]
    fn clearing_overlay_sources_keeps_caches_secrets_and_system_records() {
        let mut ws = vec![0; workspace_len(256)];
        let mut store = Store::format(Disk::new(256), &mut ws).unwrap();
        let kept = [&b"/sys/makepad-jit.elf"[..], b"/etc/hostname", b"/firmware/fw.bin", b"/secrets/ota.key",
            b"/cache/code/page", b"/boot/app", b"/overlay/srcx", b"/overlay/settings", b"/src/main.rs"];
        for key in kept { store.put_kv(key, b"keep").unwrap(); }
        for key in [&b"/overlay/src/apps/dso/src/lib.rs"[..], b"/overlay/src/a.rs", b"/overlay/deleted/b.rs"] {
            store.put_kv(key, b"edit").unwrap();
        }
        let mut blocks = 0;
        assert_eq!(store.delete_prefixes_with(&OVERLAY_SOURCE_PREFIXES, || blocks += 1).unwrap(), 3);
        assert!(blocks > 0, "the watchdog hook runs");
        for prefix in OVERLAY_SOURCE_PREFIXES {
            let mut left = 0;
            store.for_each_kv(prefix, |_| left += 1).unwrap();
            assert_eq!(left, 0, "nothing left under {:?}", core::str::from_utf8(prefix));
        }
        let mut out = [0; 8];
        for key in kept { assert_eq!(store.get_kv(key, &mut out).unwrap(), 4, "{:?} stays", core::str::from_utf8(key)); }
        assert_eq!(store.delete_prefixes_with(&OVERLAY_SOURCE_PREFIXES, || {}).unwrap(), 0, "a retry finds nothing");
    }

    #[test]
    fn delete_prefix_writes_each_directory_block_once() {
        let names = |s: &mut Store<'_, &mut Disk>| {
            let mut names = Vec::new();
            s.for_each_kv(b"", |rec| names.push(rec.key().to_vec())).unwrap();
            names.sort();
            names
        };
        // `stride` 1 leaves no key, 3 leaves some in most blocks, 60 leaves whole blocks untouched.
        for (stride, indexed) in [(1, false), (3, true), (60, false)] {
            let mut disk = Disk::new(1024);
            let mut ws = vec![0; workspace_len(1024)];
            let mut s = Store::format(&mut disk, &mut ws).unwrap();
            for i in 0..300usize {
                let folder = if i % stride == 0 { "/cache/relax/" } else { "/sys/" };
                s.put_kv(alloc::format!("{folder}{i}").as_bytes(), &vec![i as u8; i % 3 * B]).unwrap();
            }
            drop(s);
            let (full, deleted) = (disk.clone(), 300usize.div_ceil(stride));

            let mut s = Store::mount(&mut disk, &mut ws).unwrap();
            let gone: Vec<_> = names(&mut s).into_iter().filter(|key| key.starts_with(b"/cache/")).collect();
            for key in &gone { s.delete_kv(key).unwrap(); }
            let (left, free) = (names(&mut s), s.free_blocks());
            drop(s);

            disk = full.clone();
            let before = disk.writes;
            let mut s = Store::mount(&mut disk, &mut ws).unwrap();
            if indexed { s.enable_index(); }
            let mut blocks = 0;
            assert_eq!(s.delete_prefix_with(b"/cache/", || blocks += 1).unwrap() as usize, deleted);
            assert_eq!((names(&mut s), s.free_blocks(), s.kv_count as usize), (left.clone(), free, left.len()), "as deleted one by one");
            drop(s);
            let writes = disk.writes - before;
            assert!(writes <= 300usize.div_ceil(KV_TABLE.per_block) + 2 && blocks >= writes - 2, "{writes} writes, {blocks} steps");

            for cut in 0..writes {
                disk = full.clone();
                disk.writes_until_cut = Some(cut);
                let mut s = Store::mount(&mut disk, &mut ws).unwrap();
                assert_eq!(s.delete_prefix(b"/cache/"), Err(HalError::Io));
                drop(s);
                disk.power_on();
                let mut s = Store::mount(&mut disk, &mut ws).unwrap();
                let now = names(&mut s);
                assert!(now.len() == 300 || now == left, "all or none of the keys are gone");
            }
        }
    }

    #[test]
    fn crash_extent_joins_an_already_populated_store_once() {
        use crate::crash_slot::{SlotCopy, CRASH_EXTENT_BLOCKS};
        let mut disk = Disk::new(256);
        let mut ws = vec![0u8; workspace_len(256)];
        let mut s = Store::format(&mut disk, &mut ws).unwrap();
        s.put_kv(b"/etc/devhub.conf", b"enabled = true").unwrap();
        let git = s.alloc_extent(STORE_EXTENT_ID_GIT_PACK, 3 * B as u64, false, EXTENT_KIND_GIT_PACK).unwrap();
        s.write_extent(&git, 0, &[0x61; 3 * B]).unwrap();
        // Blocks an earlier, freed extent filled: the crash extent will be placed over them.
        let old = s.alloc_extent(77, 64 * B as u64, false, EXTENT_KIND_MEDIA_BLOB).unwrap();
        s.write_extent(&old, 0, &vec![0xee; 64 * B]).unwrap();
        s.free_extent(77).unwrap();
        drop(s);
        let mut s = Store::mount(&mut disk, &mut ws).unwrap();
        let generation = s.superblock().generation;
        let (e, made) = s.ensure_crash_slot_extent().unwrap();
        assert!(made);
        assert_eq!((e.id, e.kind, e.block_count, e.byte_len), (STORE_EXTENT_ID_CRASH_SLOT, EXTENT_KIND_CRASH_SLOT, CRASH_EXTENT_BLOCKS, 256 << 10));
        assert_eq!(s.superblock().generation, generation + 1, "one commit");
        let mut block = [0xffu8; B];
        for copy in [SlotCopy::A, SlotCopy::B] {
            s.read_extent(&e, copy.block_offset(), &mut block).unwrap();
            assert!(block.iter().all(|&b| b == 0), "slot {copy:?} still holds stale bytes");
        }
        drop(s);
        let mut s = Store::mount(&mut disk, &mut ws).unwrap();
        let generation = s.superblock().generation;
        assert_eq!(s.ensure_crash_slot_extent().unwrap(), (e, false), "later boots find it");
        assert_eq!(s.superblock().generation, generation, "and commit nothing");
        let mut out = [0u8; 64];
        assert_eq!(s.get_kv(b"/etc/devhub.conf", &mut out), Ok(14));
        let mut buf = vec![0u8; 3 * B];
        s.read_extent(&git, 0, &mut buf).unwrap();
        assert!(buf.iter().all(|&b| b == 0x61), "neighbouring extents are untouched");
        // Writes to the extent are in place and go around the store's transactions.
        s.write_extent(&e, SlotCopy::B.block_offset(), &[0x5a; B]).unwrap();
        assert_eq!(s.superblock().generation, generation);
        s.stage_put_kv(b"/var/crash/index", b"x\n").unwrap();
        assert_eq!(s.ensure_crash_slot_extent().map(|(e, _)| e.id), Ok(STORE_EXTENT_ID_CRASH_SLOT), "an existing extent is found inside a transaction");
        s.abort();
        // An id of another shape is not taken over.
        s.free_extent(STORE_EXTENT_ID_CRASH_SLOT).unwrap();
        s.alloc_extent(STORE_EXTENT_ID_CRASH_SLOT, B as u64, false, EXTENT_KIND_MEDIA_BLOB).unwrap();
        assert_eq!(s.ensure_crash_slot_extent(), Err(HalError::Corrupt));
    }

    #[test]
    fn staged_source_pack_replacement_keeps_the_old_extent_until_commit() {
        let mut disk = Disk::new(64);
        let mut ws = vec![0u8; workspace_len(64)];
        let mut s = Store::format(&mut disk, &mut ws).unwrap();
        let id = STORE_EXTENT_ID_GIT_PACK;
        s.stage_put_extent(id, b"old", EXTENT_KIND_GIT_PACK).unwrap();
        s.commit().unwrap();
        let first = s.find_extent(id).unwrap().unwrap();
        let generation = s.source_generation();
        assert_eq!(s.stage_put_extent(id, &vec![0; B * 64], EXTENT_KIND_GIT_PACK), Err(HalError::NoSpace));
        assert_eq!(s.find_extent(id).unwrap(), Some(first));
        let bytes = vec![17; B + 3];
        s.stage_put_extent(id, &bytes, EXTENT_KIND_GIT_PACK).unwrap();
        s.abort();
        let mut buf = [0; B * 2];
        s.read_extent(&first, 0, &mut buf[..B]).unwrap();
        assert_eq!(&buf[..3], b"old");
        assert_eq!(s.source_generation(), generation);
        s.stage_put_extent(id, &bytes, EXTENT_KIND_GIT_PACK).unwrap();
        s.stage_put_kv(b"/git/HEAD", b"new").unwrap();
        s.commit().unwrap();
        let new = s.find_extent(id).unwrap().unwrap();
        assert_eq!(s.source_generation(), generation + 1);
        s.read_extent(&new, 0, &mut buf).unwrap();
        assert_eq!(&buf[..bytes.len()], bytes.as_slice());
        assert!(buf[bytes.len()..].iter().all(|&b| b == 0));
    }

    #[test]
    fn source_generation_ignores_cache_and_tracks_source_and_extents() {
        let mut ws = vec![0; workspace_len(64)];
        let mut store = Store::format(Disk::new(64), &mut ws).unwrap();
        assert_eq!(store.source_generation(), 0);
        store.put_kv(b"/cache/a", b"1").unwrap();
        store.delete_kv(b"/cache/a").unwrap();
        assert_eq!(store.source_generation(), 0, "/cache commits must not advance source_generation");
        store.put_kv(b"/sys/boot/self_update.bin", b"journal").unwrap();
        store.delete_kv(b"/sys/boot/self_update.bin").unwrap();
        assert_eq!(store.source_generation(), 0, "kernel boot records must not advance source_generation");
        store.put_kv(b"/overlay/src/foo.rs", b"v2").unwrap();
        assert_eq!(store.source_generation(), 1);
        store.put_kv(b"/overlay/src/foo.rs", b"v1").unwrap();
        assert_eq!(store.source_generation(), 2, "reverting to prior bytes must still advance source_generation");
        store.stage_put_kv(b"/overlay/src/aborted.rs", b"x").unwrap();
        store.abort();
        assert_eq!(store.source_generation(), 2, "aborted staging must not advance source_generation");
        let ext = store.alloc_extent(STORE_EXTENT_ID_GIT_PACK, B as u64, false, EXTENT_KIND_GIT_PACK).unwrap();
        assert_eq!(store.source_generation(), 3);
        store.write_extent(&ext, 0, &[0u8; B]).unwrap();
        assert_eq!(store.source_generation(), 4);
        // Even a failing in-place extent write (which may have written earlier chunks) must bump source_generation.
        store.device().dead = true;
        assert!(store.write_extent(&ext, 0, &[1u8; B]).is_err());
        assert_eq!(store.source_generation(), 5);
    }

    #[test]
    fn vm_volumes_come_and_go_without_touching_the_source_fence_or_other_extents() {
        let mut ws = vec![0; workspace_len(64)];
        let mut s = Store::format(Disk::new(64), &mut ws).unwrap();
        let git = s.alloc_or_free_extent(STORE_EXTENT_ID_GIT_PACK, B as u64, false, EXTENT_KIND_GIT_PACK).unwrap();
        let (generation, free) = (s.source_generation(), s.free_blocks());
        for (kind, first, count) in VM_DISKS {
            let id = first + count - 1;
            assert_eq!(s.alloc_or_free_extent(id, 0, false, kind), Err(HalError::NotFound));
            let start = s.alloc_or_free_extent(id, 8 * B as u64, false, kind).unwrap();
            assert_ne!(start, git);
            assert_eq!(s.alloc_or_free_extent(id, B as u64, false, kind), Err(HalError::AlreadyMapped));
            assert_eq!(s.alloc_or_free_extent(id - 1, 1 << 30, false, kind), Err(HalError::NoSpace));
            let extent = s.extent_containing(start).unwrap().unwrap();
            s.write_extent(&extent, 1, &[7; B]).unwrap();
            assert_eq!(s.alloc_or_free_extent(id, 0, false, kind), Ok(0));
            assert_eq!((s.source_generation(), s.free_blocks()), (generation, free));
            assert_eq!(s.alloc_or_free_extent(id + 1, 0, false, kind), Err(HalError::NotFound), "tells that volumes can be freed");
            // Neither the kind nor the id alone frees or makes anything.
            let other = VM_DISKS.iter().find(|d| d.0 != kind).unwrap();
            for (id, bytes, kind) in [(STORE_EXTENT_ID_GIT_PACK, 0, kind), (STORE_EXTENT_ID_GIT_PACK, 0, EXTENT_KIND_GIT_PACK),
                (id + 1, 4096, kind), (id, 4096, EXTENT_KIND_JIT_CACHE), (id, 4096, other.0), (id, 0, other.0), (other.1, 4096, kind)] {
                assert_eq!(s.alloc_or_free_extent(id, bytes, false, kind), Err(HalError::InvalidArg));
            }
        }
        assert!(s.find_extent(STORE_EXTENT_ID_GIT_PACK).unwrap().is_some());
    }

    #[test]
    fn a_vm_volume_leaves_the_floor_free_and_never_shows_an_older_ones_head() {
        const GIB: u64 = 1 << 30;
        assert_eq!([6, 10, 100, 1000].map(|gib| vm_volume_floor(gib * GIB) / GIB), [3, 4, 10, 32]);
        let mut ws = vec![0; workspace_len(64)];
        let mut disk = Disk::new(64);
        let mut s = Store::format(&mut disk, &mut ws).unwrap();
        let (id, kind) = (VM_VOLUME_EXTENT_ID, EXTENT_KIND_VM_VOLUME);
        // Whatever else is in the open transaction counts, and other extents may use the floor.
        // The first record takes a table block as well.
        let most = s.free_blocks() - 32 - 1;
        s.stage_put_kv(b"/a", &[1; B]).unwrap();
        assert_eq!(s.alloc_or_free_extent(id, most * B as u64, false, kind), Err(HalError::NoSpace));
        assert_eq!(s.alloc_or_free_extent(id, (most + 1) * B as u64, false, kind), Err(HalError::NoSpace));
        s.alloc_or_free_extent(id, most * B as u64, false, kind).unwrap();
        assert_eq!(s.free_blocks(), 32);
        s.alloc_extent(1, B as u64, false, EXTENT_KIND_JIT_CACHE).unwrap();
        s.alloc_or_free_extent(id, 0, false, kind).unwrap();
        // Older volumes were everywhere.
        for block in 0..64 {
            if !s.used(block) { s.device().write_blocks(block, &[7; B]).unwrap(); }
        }
        s.alloc_or_free_extent(id + 1, 8 * B as u64, false, kind).unwrap();
        drop(s);
        // The power goes right after the commit.
        let mut s = Store::mount(&mut disk, &mut ws).unwrap();
        let extent = s.find_extent(id + 1).unwrap().unwrap();
        let mut blocks = [1; 2 * B];
        s.read_extent(&extent, 0, &mut blocks).unwrap();
        assert!(blocks[..B] == [0; B] && blocks[B..] == [7; B]);
    }

    #[test]
    fn store_read_ext_permits_sb_bitmap_extents_blocks_kv() {
        let mut ws = vec![0; workspace_len(64)];
        let mut s = Store::format(Disk::new(64), &mut ws).unwrap();
        s.put_kv(b"/value", b"private").unwrap();
        let ext = s.alloc_extent(42, (2 * B) as u64, false, 1).unwrap();
        let value_block = s.stat_kv(b"/value").unwrap().unwrap().start_block;
        let sb = s.superblock();
        let allowed = |start, blocks| is_allowed_ext_read(sb, start, blocks, &[(ext.start_block, ext.block_count)]);
        assert!(allowed(0, 1) && allowed(1, 1) && allowed(0, 2));
        assert!(!allowed(1, 2));
        assert!(allowed(sb.bitmap_block, sb.bitmap_blocks.into()));
        assert!(!allowed(sb.bitmap_block, u64::from(sb.bitmap_blocks) + 1));
        assert!(allowed(ext.start_block, 2));
        assert!(!allowed(ext.start_block + 1, 2));
        assert!(!allowed(sb.kv_root_block, 1) && !allowed(value_block, 1));
        assert!(!allowed(0, 0) && !allowed(u64::MAX, 1));
    }

    impl Disk {
        pub(super) fn new(blocks: usize) -> Self {
            Self { bytes: vec![0; blocks * B], cache: Vec::new(), writes_until_cut: None, cut_after_flush: None,
                cut: Cut::Torn, dead: false, rng: 0x9E37_79B9_7F4A_7C15, writes: 0, flushes: 0 }
        }

        fn coin(&mut self) -> bool {
            self.rng ^= self.rng << 13;
            self.rng ^= self.rng >> 7;
            self.rng ^= self.rng << 17;
            self.rng & 1 == 0
        }

        fn apply(&mut self, block: u64, data: &[u8]) {
            self.bytes[block as usize * B..][..data.len()].copy_from_slice(data);
        }

        /// Power comes back: what reached the platters is what there is.
        pub(super) fn power_on(&mut self) {
            (self.dead, self.writes_until_cut, self.cut_after_flush) = (false, None, None);
            self.cache.clear();
        }
    }

    impl BlockDevice for Disk {
        fn block_count(&self) -> u64 {
            (self.bytes.len() / B) as u64
        }

        fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
            if self.dead || buf.len() % B != 0 || start as usize * B + buf.len() > self.bytes.len() {
                return Err(HalError::Io);
            }
            buf.copy_from_slice(&self.bytes[start as usize * B..][..buf.len()]);
            // Reads see the cache: overlay every cached write that overlaps, oldest first.
            for (at, data) in &self.cache {
                let (lo, hi) = ((*at).max(start), (*at + (data.len() / B) as u64).min(start + (buf.len() / B) as u64));
                if lo < hi {
                    let n = (hi - lo) as usize * B;
                    buf[(lo - start) as usize * B..][..n].copy_from_slice(&data[(lo - *at) as usize * B..][..n]);
                }
            }
            Ok(())
        }

        fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), HalError> {
            if self.dead || buf.len() % B != 0 || start as usize * B + buf.len() > self.bytes.len() {
                return Err(HalError::Io);
            }
            self.writes += 1;
            if self.writes_until_cut == Some(0) {
                self.dead = true;
                for (at, data) in core::mem::take(&mut self.cache) {
                    if self.coin() {
                        self.apply(at, &data);
                    }
                }
                match self.cut {
                    Cut::Before => (),
                    Cut::Torn => self.apply(start, &buf[..buf.len() / 2]),
                    Cut::After => self.apply(start, buf),
                }
                return Err(HalError::Io);
            }
            self.writes_until_cut = self.writes_until_cut.map(|n| n - 1);
            self.cache.push((start, buf.to_vec()));
            Ok(())
        }

        fn flush(&mut self) -> Result<(), HalError> {
            if self.dead {
                return Err(HalError::Io);
            }
            self.flushes += 1;
            if self.cut_after_flush == Some(0) && self.cut == Cut::Before {
                self.dead = true;
                return Err(HalError::Io);
            }
            for (at, data) in core::mem::take(&mut self.cache) {
                self.apply(at, &data);
            }
            if self.cut_after_flush == Some(0) {
                self.dead = true;
                return Err(HalError::Io);
            }
            self.cut_after_flush = self.cut_after_flush.map(|n| n - 1);
            Ok(())
        }
    }

    type Model = (BTreeMap<Vec<u8>, Vec<u8>>, BTreeMap<u64, ExtentEntry>);

    /// Everything the store holds, read back through its own API, with the structural
    /// invariants checked on the way: counts, CRCs, and no block used twice.
    pub(super) fn snapshot<D: BlockDevice>(store: &mut Store<'_, D>) -> Model {
        let mut records = Vec::new();
        store.for_each_kv(b"", |r| records.push(*r)).unwrap();
        let mut extents = BTreeMap::new();
        store.for_each_extent(|e| assert!(extents.insert(e.id, *e).is_none(), "extent id listed twice")).unwrap();
        assert_eq!((records.len(), extents.len()), (store.kv_count() as usize, store.extent_count() as usize), "the counts match the tables");
        let total = store.superblock().total_blocks;
        let mut spans: Vec<(u64, u64)> = extents.values().map(|e| (e.start_block, e.block_count)).collect();
        let mut kv = BTreeMap::new();
        for r in records {
            let mut out = vec![0u8; r.byte_len as usize];
            assert_eq!(store.get_kv(r.key(), &mut out), Ok(out.len()), "every listed key reads back with a good CRC");
            assert_eq!(store.stat_kv(r.key()).unwrap(), Some(r));
            assert!(kv.insert(r.key().to_vec(), out).is_none(), "key listed twice");
            spans.push((r.start_block, u64::from(r.block_count)));
        }
        spans.retain(|s| s.1 != 0);
        spans.sort();
        assert!(spans.first().is_none_or(|s| s.0 >= STORE_FIRST_DATA_BLOCK) && spans.last().is_none_or(|s| s.0 + s.1 <= total), "data stays in the data area");
        assert!(spans.windows(2).all(|w| w[0].0 + w[0].1 <= w[1].0), "no two KV payloads or extents share a block");
        (kv, extents)
    }

    fn value(seed: usize, len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 131 + seed * 17 + (i >> 8)) as u8).collect()
    }

    #[test]
    fn put_kv_stream_roundtrips_and_matches_put_kv() {
        for len in [0, 1, B - 1, B, B + 1, (256 << 10) - 1, 256 << 10, (256 << 10) + 1, (1 << 20) + 13] {
            let input = value(7, len);
            let blocks = len.div_ceil(B) + 32;
            let make = || vec![0; workspace_len(blocks as u64)];
            let mut ws = make();
            let mut direct = Store::format(Disk::new(blocks), &mut ws).unwrap();
            let expected_ident = direct.put_kv_ident(b"/v", &input).unwrap();
            assert_eq!(expected_ident, direct.snapshot_kv(b"/v").unwrap().ident());
            let expected = direct.into_device().bytes;
            for chunk in [B, 256 << 10] {
                let mut ws = make();
                let mut s = Store::format(Disk::new(blocks), &mut ws).unwrap();
                let mut bounce = vec![0xff; chunk];
                let id = s.put_kv_stream_ident(b"/v", len, &mut bounce, |off, dst| {
                    assert!(!dst.is_empty() && dst.len() <= chunk);
                    dst.copy_from_slice(&input[off..off + dst.len()]);
                    Ok(())
                }).unwrap();
                assert_eq!(id, expected_ident);
                let disk = s.into_device();
                assert_eq!(disk.bytes, expected, "on-disk record, CRC and padding at {len}/{chunk}");
                let mut s = Store::mount(disk, &mut ws).unwrap();
                let mut result = vec![0; len];
                assert_eq!(s.get_kv(b"/v", &mut result), Ok(len));
                assert_eq!(result, input);
            }
        }
    }

    #[test]
    fn put_kv_stream_fill_error_aborts_without_trace() {
        let mut ws = vec![0; workspace_len(32)];
        let mut s = Store::format(Disk::new(32), &mut ws).unwrap();
        s.put_kv(b"/key", b"old").unwrap();
        let free = s.free_blocks();
        s.stage_put_kv(b"/staged", b"abort this too").unwrap();
        let result = s.put_kv_stream(b"/key", 2 * B, &mut [0; B], |off, _| {
            if off == B { Err(HalError::InvalidArg) } else { Ok(()) }
        });
        assert_eq!(result, Err(HalError::InvalidArg));
        assert_eq!(s.free_blocks(), free);
        assert!(s.stat_kv(b"/staged").unwrap().is_none());
        let mut out = [0; 3];
        s.get_kv(b"/key", &mut out).unwrap();
        assert_eq!(&out, b"old");
    }

    #[test]
    fn put_kv_stream_device_error_mid_payload_rolls_back() {
        let mut ws = vec![0; workspace_len(32)];
        let mut s = Store::format(Disk::new(32), &mut ws).unwrap();
        s.put_kv(b"/key", b"old").unwrap();
        let generation = s.superblock().generation;
        let free = s.free_blocks();
        s.dev.writes_until_cut = Some(1);
        assert_eq!(s.put_kv_stream(b"/key", 3 * B, &mut [1; B], |_, _| Ok(())), Err(HalError::Io));
        assert!(!s.in_transaction());
        let mut disk = s.into_device();
        disk.power_on();
        let mut s = Store::mount(disk, &mut ws).unwrap();
        assert_eq!((s.superblock().generation, s.free_blocks()), (generation, free));
        let mut out = [0; 3];
        s.get_kv(b"/key", &mut out).unwrap();
        assert_eq!(&out, b"old");
    }

    #[test]
    fn put_kv_stream_rejects_bad_bounce() {
        let mut ws = vec![0; workspace_len(32)];
        let mut s = Store::format(Disk::new(32), &mut ws).unwrap();
        for len in [0, 1] {
            for n in [0, 1, B + 1] {
                assert_eq!(s.put_kv_stream(b"/v", len, &mut vec![0; n], |_, _| unreachable!()), Err(HalError::InvalidArg));
            }
        }
        if let Some(len) = (u32::MAX as usize).checked_add(1) {
            assert_eq!(s.put_kv_stream(b"/v", len, &mut [0; B], |_, _| unreachable!()), Err(HalError::InvalidArg));
        }
    }

    #[test]
    fn stage_put_kv_stream_with_reports_every_chunk() {
        let mut ws = vec![0; workspace_len(32)];
        let mut s = Store::format(Disk::new(32), &mut ws).unwrap();
        let input = value(3, 3 * B + 5);
        let mut chunks = 0;
        s.stage_put_kv_stream_with(b"/v", input.len(), &mut [0; B], |off, dst| {
            dst.copy_from_slice(&input[off..off + dst.len()]);
            Ok(())
        }, || chunks += 1).unwrap();
        s.commit().unwrap();
        assert_eq!(chunks, 4);
        let mut out = vec![0; input.len()];
        assert_eq!(s.get_kv(b"/v", &mut out), Ok(input.len()));
        assert_eq!(out, input);
    }

    #[test]
    fn kv_streams_hold_their_blocks_across_other_commits_and_finish_like_a_put() {
        let mut ws = vec![0; workspace_len(96)];
        let mut s = Store::format(Disk::new(96), &mut ws).unwrap();
        s.put_kv(b"/cache/code/old", b"replaced").unwrap();
        let free = s.free_blocks();
        let input = value(5, 5 * B + 77);
        let mut stream = s.begin_kv_stream(b"/cache/code/old", input.len() as u64).unwrap();
        assert_eq!(s.free_blocks(), free - 6, "a reservation is not free space");
        assert!(s.stat_kv(b"/cache/code/old").unwrap().is_some_and(|r| r.byte_len == 8), "the key is untouched until it finishes");
        // Only the last chunk may leave a partial block.
        assert_eq!(s.write_kv_stream_chunk(&mut stream, &input[..B + 1]), Err(HalError::InvalidArg));
        s.write_kv_stream_chunk(&mut stream, &input[..2 * B]).unwrap();
        // Other writers allocate and commit between chunks without touching the run.
        for i in 0..6 { s.put_kv(std::format!("/other/{i}").as_bytes(), &value(i, 2 * B + i)).unwrap(); }
        s.write_kv_stream_chunk(&mut stream, &input[2 * B..5 * B]).unwrap();
        assert_eq!(s.write_kv_stream_chunk(&mut stream, &input[..input.len() - 5 * B + 1]), Err(HalError::InvalidArg));
        s.write_kv_stream_chunk(&mut stream, &input[5 * B..]).unwrap();
        assert_eq!(stream.written(), input.len() as u64);
        let ident = s.finish_kv_stream(stream).unwrap();
        assert_eq!(ident, s.snapshot_kv(b"/cache/code/old").unwrap().ident());
        let rec = s.stat_kv(b"/cache/code/old").unwrap().unwrap();
        assert_eq!((rec.byte_len as usize, rec.payload_crc32), (input.len(), crc32_ieee(&input)));
        let mut disk = s.into_device();
        disk.power_on();
        let mut s = Store::mount(disk, &mut ws).unwrap();
        let mut out = vec![0; input.len()];
        assert_eq!(s.get_kv(b"/cache/code/old", &mut out), Ok(input.len()));
        assert_eq!(out, input);
        for i in 0..6 {
            let mut out = vec![0; 2 * B + i];
            assert_eq!(s.get_kv(std::format!("/other/{i}").as_bytes(), &mut out), Ok(2 * B + i));
            assert_eq!(out, value(i, 2 * B + i));
        }
        snapshot(&mut s);
    }

    #[test]
    fn unfinished_kv_streams_leave_nothing_behind() {
        let mut ws = vec![0; workspace_len(64)];
        let mut s = Store::format(Disk::new(64), &mut ws).unwrap();
        let free = s.free_blocks();
        let mut stream = s.begin_kv_stream(b"/cache/code/a", 3 * B as u64).unwrap();
        s.write_kv_stream_chunk(&mut stream, &[7; 2 * B]).unwrap();
        s.abort_kv_stream(stream.clone());
        assert_eq!(s.free_blocks(), free);
        assert_eq!(s.write_kv_stream_chunk(&mut stream, &[7; B]), Err(HalError::InvalidArg), "an aborted stream writes nothing");
        assert_eq!(s.finish_kv_stream(stream), Err(HalError::InvalidArg));
        assert!(s.stat_kv(b"/cache/code/a").unwrap().is_none());
        // A short stream, or one finished inside another caller's transaction, is refused and released.
        let mut short = s.begin_kv_stream(b"/cache/code/a", 2 * B as u64).unwrap();
        s.write_kv_stream_chunk(&mut short, &[1; B]).unwrap();
        assert_eq!(s.finish_kv_stream(short), Err(HalError::InvalidArg));
        let mut whole = s.begin_kv_stream(b"/cache/code/a", B as u64).unwrap();
        s.write_kv_stream_chunk(&mut whole, &[1; B]).unwrap();
        s.stage_put_kv(b"/staged", b"theirs").unwrap();
        assert_eq!(s.finish_kv_stream(whole), Err(HalError::InvalidArg));
        assert!(s.in_transaction());
        s.abort();
        assert_eq!(s.free_blocks(), free);
        // A power cut mid-stream: the blocks were never marked, so a remount finds them free.
        let mut cut = s.begin_kv_stream(b"/cache/code/a", 4 * B as u64).unwrap();
        s.write_kv_stream_chunk(&mut cut, &[9; 4 * B]).unwrap();
        s.put_kv(b"/committed", b"meanwhile").unwrap();
        let used = s.sb.total_blocks - s.free_blocks() - 4;
        let mut disk = s.into_device();
        disk.power_on();
        let mut s = Store::mount(disk, &mut ws).unwrap();
        assert!(s.stat_kv(b"/cache/code/a").unwrap().is_none());
        assert_eq!(s.sb.total_blocks - s.free_blocks(), used, "no block leaks");
        // An empty value reserves nothing and still commits its key.
        let empty = s.begin_kv_stream(b"/cache/code/empty", 0).unwrap();
        s.finish_kv_stream(empty).unwrap();
        assert_eq!(s.stat_kv(b"/cache/code/empty").unwrap().map(|r| r.byte_len), Some(0));
    }

    #[test]
    fn kv_stream_reservations_are_bounded_and_never_overlap_allocations() {
        let mut ws = vec![0; workspace_len(64)];
        let mut s = Store::format(Disk::new(64), &mut ws).unwrap();
        let mut streams: Vec<_> = (0..STORE_MAX_STREAMS)
            .map(|i| s.begin_kv_stream(std::format!("/s{i}").as_bytes(), B as u64 + 1).unwrap()).collect();
        assert_eq!(s.begin_kv_stream(b"/one-more", 1).map(|_| ()), Err(HalError::OutOfMemory));
        // Puts take every block the streams do not hold, and then find no space.
        let mut puts = 0;
        while s.put_kv(std::format!("/fill/{puts}").as_bytes(), &value(puts, B)).is_ok() { puts += 1; }
        assert!(puts > 0 && s.allocation_failure().is_some());
        let mut runs: Vec<_> = streams.iter().map(|st| (st.start_block, st.block_count)).collect();
        s.for_each_kv(b"/fill/", |r| runs.push((r.start_block, u64::from(r.block_count)))).unwrap();
        runs.sort();
        assert!(runs.windows(2).all(|w| w[0].0 + w[0].1 <= w[1].0), "streams and payloads share no block");
        let (last, free) = (streams.pop().unwrap(), s.free_blocks());
        s.abort_kv_stream(last);
        assert_eq!(s.free_blocks(), free + 2);
        let again = s.begin_kv_stream(b"/again", B as u64 + 1).unwrap();
        s.abort_kv_stream(again);
        // Filling the held runs leaves every committed value intact.
        for (i, mut st) in streams.into_iter().enumerate() {
            s.write_kv_stream_chunk(&mut st, &value(i, B + 1)).unwrap();
            s.abort_kv_stream(st);
        }
        assert_eq!(snapshot(&mut s).0.len(), puts);
    }

    #[test]
    fn read_kv_chunk_roundtrip_and_crc() {
        let mut ws = vec![0; workspace_len(32)];
        let mut s = Store::format(Disk::new(32), &mut ws).unwrap();
        let input = value(19, B + 9);
        s.put_kv(b"/v", &input).unwrap();
        let mut cur = s.open_kv_read(b"/v").unwrap();
        let mut buf = [0; B];
        assert_eq!(s.read_kv_chunk(&mut cur, &mut buf[..1]), Err(HalError::InvalidArg));
        assert_eq!(s.read_kv_chunk(&mut cur, &mut buf), Ok(KvChunk::Data { off: 0, n: B }));
        assert_eq!(buf, input[..B]);
        let mut damaged = cur;
        assert_eq!(s.read_kv_chunk(&mut cur, &mut buf), Ok(KvChunk::Data { off: B, n: 9 }));
        assert_eq!(&buf[..9], &input[B..]);
        assert_eq!(s.read_kv_chunk(&mut cur, &mut buf), Ok(KvChunk::Done));
        s.dev.bytes[(cur.rec.start_block as usize + 1) * B] ^= 1;
        assert_eq!(s.read_kv_chunk(&mut damaged, &mut buf), Err(HalError::Corrupt));
    }

    #[test]
    fn read_kv_chunk_survives_unrelated_commit() {
        let mut ws = vec![0; workspace_len(32)];
        let mut s = Store::format(Disk::new(32), &mut ws).unwrap();
        s.put_kv(b"/v", &[3; B + 1]).unwrap();
        let mut cur = s.open_kv_read(b"/v").unwrap();
        let mut buf = [0; B];
        s.read_kv_chunk(&mut cur, &mut buf).unwrap();
        s.put_kv(b"/other", b"unrelated").unwrap();
        assert_eq!(s.read_kv_chunk(&mut cur, &mut buf), Ok(KvChunk::Data { off: B, n: 1 }));
        assert_eq!(buf[0], 3);
    }

    #[test]
    fn read_kv_chunk_reports_changed_on_replace_and_delete() {
        let mut ws = vec![0; workspace_len(32)];
        let mut s = Store::format(Disk::new(32), &mut ws).unwrap();
        s.put_kv(b"/v", &[3; B + 1]).unwrap();
        let mut buf = [0; B];
        for delete in [false, true] {
            let mut cur = s.open_kv_read(b"/v").unwrap();
            s.read_kv_chunk(&mut cur, &mut buf).unwrap();
            if delete { s.delete_kv(b"/v").unwrap(); } else { s.put_kv(b"/v", &[4; B + 1]).unwrap(); }
            assert_eq!(s.read_kv_chunk(&mut cur, &mut buf), Ok(KvChunk::Changed));
        }
    }

    #[test]
    fn read_kv_chunk_empty_value_done() {
        let mut ws = vec![0; workspace_len(32)];
        let mut s = Store::format(Disk::new(32), &mut ws).unwrap();
        s.put_kv(b"/v", &[]).unwrap();
        let mut cur = s.open_kv_read(b"/v").unwrap();
        assert!(cur.is_empty());
        assert_eq!(s.read_kv_chunk(&mut cur, &mut []), Err(HalError::InvalidArg));
        assert_eq!(s.read_kv_chunk(&mut cur, &mut [0; B]), Ok(KvChunk::Done));
    }

    #[test]
    fn kv_extent_reads_a_value_in_whole_blocks() {
        let mut ws = vec![0; workspace_len(64)];
        let mut s = Store::format(Disk::new(64), &mut ws).unwrap();
        let input = value(23, 5 * B + 9);
        s.put_kv(b"/v", &input).unwrap();
        let snap = s.snapshot_kv(b"/v").unwrap();
        let bytes = s.dev.bytes.clone();
        let mut extent = s.kv_extent(&snap, &bytes[..]).unwrap();
        assert_eq!(extent.snapshot(), &snap);
        let mut buf = [0; 3 * B + 5];
        for off in [0, 1, B - 1, B, 2 * B + 7, 3 * B, 5 * B, 5 * B + 8] {
            let at = extent.read_at(off as u64, &mut buf).unwrap();
            let n = (3 * B - off % B).min(input.len() - off);
            assert_eq!((at.start, at.len()), (off % B, n), "offset {off}");
            assert_eq!(buf[at], input[off..off + n]);
        }
        assert_eq!(extent.read_at(input.len() as u64, &mut buf), Ok(0..0));
        assert_eq!(extent.read_at(u64::MAX, &mut buf), Ok(0..0));
        assert_eq!(extent.read_at(0, &mut buf[..B - 1]), Err(HalError::InvalidArg));
        let outside = KvSnapshot { start_block: 62, ..snap };
        assert!(matches!(s.kv_extent(&outside, &bytes[..]), Err(HalError::Corrupt)));
    }

    #[test]
    fn in_transaction_tracks_stage_commit_and_error() {
        let mut ws = vec![0; workspace_len(32)];
        let mut s = Store::format(Disk::new(32), &mut ws).unwrap();
        assert!(!s.in_transaction());
        s.stage_put_kv(b"/v", b"data").unwrap();
        assert!(s.in_transaction());
        s.commit().unwrap();
        assert!(!s.in_transaction());
        s.stage_delete_kv(b"/v").unwrap();
        assert_eq!(s.stage_delete_kv(b"/v"), Err(HalError::NotFound));
        assert!(!s.in_transaction());
        assert!(s.stat_kv(b"/v").unwrap().is_some());
    }

    #[test]
    fn store_cow_kv_power_loss_and_2m_extents() {
        assert_eq!(fnv1a64(b""), 0xCBF2_9CE4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xAF63_DC4C_8601_EC8C, "FNV-1a 64 test vector");

        // --- a 64 MiB disk: boot-slot record first, then the store around it ---------------
        let mut disk = Disk::new(16384);
        let mut ws = vec![0u8; workspace_len(16384)];
        let mut block = vec![0u8; B];
        assert_eq!(read_boot_slot(&mut disk, &mut block), Ok(None), "a blank disk has no boot-slot record");
        assert_eq!(Store::mount(&mut disk, &mut ws).err(), Some(HalError::NotFound), "a blank disk has no store");
        let mut cfg = BootSlotConfig::new_default();
        assert_eq!(write_boot_slot(&mut disk, &cfg, &mut block).map(|r| (r.seq, r.block)), Ok((1, STORE_BOOT_SLOT_A)));
        cfg.stage_pending_slot(SLOT_B, 1, [3; 16]).unwrap();
        assert_eq!(write_boot_slot(&mut disk, &cfg, &mut block).map(|r| (r.seq, r.block)), Ok((2, STORE_BOOT_SLOT_B)), "the next record goes to the other copy");

        let mut store = Store::format(&mut disk, &mut ws).unwrap();
        let sb = *store.superblock();
        assert_eq!((sb.generation, sb.total_blocks, sb.bitmap_block, sb.bitmap_blocks, sb.kv_count, sb.extent_count), (1, 16384, 4, 1, 0, 0));
        assert_eq!(store.free_blocks(), 16384 - 5, "all but the four fixed blocks and the bitmap");
        assert_eq!(store.get_kv(b"/none", &mut []), Err(HalError::NotFound));
        assert_eq!(store.put_kv(b"", b"x"), Err(HalError::InvalidArg));
        assert_eq!(store.put_kv(&[b'k'; STORE_MAX_KEY_LEN + 1], b"x"), Err(HalError::InvalidArg));

        // 50 keys of every block-boundary size; then update the even ones, delete every fifth.
        let key = |i: usize| std::format!("/test/key{i:02}").into_bytes();
        let sizes = [0, 1, 4095, 4096, 4097, 9000, 12288, 70_000];
        let mut model: Model = Default::default();
        for i in 0..50 {
            let v = value(i, sizes[i % sizes.len()]);
            store.put_kv(&key(i), &v).unwrap();
            model.0.insert(key(i), v);
        }
        assert_eq!(snapshot(&mut store), model, "50 keys in");
        assert_eq!(store.superblock().generation, 51, "one generation per transaction");
        for i in (0..50).step_by(2) {
            let v = value(i + 1000, sizes[(i / 2 + 3) % sizes.len()]);
            store.put_kv(&key(i), &v).unwrap();
            model.0.insert(key(i), v);
        }
        assert_eq!(snapshot(&mut store), model, "25 keys replaced");
        for i in (0..50).step_by(5) {
            store.delete_kv(&key(i)).unwrap();
            model.0.remove(&key(i));
        }
        assert_eq!(store.delete_kv(&key(0)), Err(HalError::NotFound), "a deleted key is gone");
        assert_eq!(store.kv_count(), 40);
        assert_eq!(snapshot(&mut store), model, "10 keys deleted");
        let mut prefixed = Vec::new();
        store.for_each_kv(b"/test/key4", |r| prefixed.push(r.key().to_vec())).unwrap();
        prefixed.sort();
        assert_eq!(prefixed, (41..50).filter(|i| i % 5 != 0).map(key).collect::<Vec<_>>(), "a prefix lists exactly its keys");
        let mut short = [0u8; 8];
        assert_eq!(store.get_kv(&key(7), &mut short), Err(HalError::InvalidArg), "a buffer too short is refused, not overrun");

        // 2 MiB extents: aligned start, whole 2 MiB length, no overlap with anything.
        let big = store.alloc_extent(1, 3 << 20, true, EXTENT_KIND_MODEL_WEIGHTS).unwrap();
        let small = store.alloc_extent(2, 5000, false, EXTENT_KIND_JIT_CACHE).unwrap();
        let exact = store.alloc_extent(3, 2 << 20, true, EXTENT_KIND_KERNEL_SLOT).unwrap();
        assert_eq!((big.start_block % 512, big.block_count, big.byte_len, big.align_2m), (0, 1024, 3 << 20, 1), "3 MiB takes two aligned 2 MiB units");
        assert_eq!((exact.start_block % STORE_EXTENT_2M_BLOCKS, exact.block_count), (0, 512));
        assert_eq!((small.block_count, small.align_2m, small.kind), (2, 0, EXTENT_KIND_JIT_CACHE));
        assert_eq!(store.alloc_extent(1, 4096, false, 0), Err(HalError::AlreadyMapped), "an id is used once");
        assert_eq!(store.alloc_extent(9, 1 << 40, true, 0), Err(HalError::NoSpace), "more than the disk holds");
        for e in [big, small, exact] {
            model.1.insert(e.id, e);
        }
        assert_eq!(snapshot(&mut store), model, "extents overlap no KV block and no other extent");
        let pattern = value(77, 2 * B);
        store.write_extent(&big, 1022, &pattern).unwrap();
        let mut back = vec![0u8; 2 * B];
        store.read_extent(&big, 1022, &mut back).unwrap();
        assert_eq!(back, pattern, "extent contents round trip");
        assert_eq!(store.write_extent(&big, 1023, &pattern), Err(HalError::InvalidArg), "a write past the extent's end is refused");
        assert_eq!(store.read_extent(&big, 0, &mut back[..100]), Err(HalError::InvalidArg), "extents are read in whole blocks");
        store.flush().unwrap();
        // More KV traffic after the extents: it must not land inside them.
        for i in 50..60 {
            let v = value(i, 9000);
            store.put_kv(&key(i), &v).unwrap();
            model.0.insert(key(i), v);
        }
        store.free_extent(2).unwrap();
        model.1.remove(&2);
        assert_eq!(snapshot(&mut store), model);
        store.read_extent(&big, 1022, &mut back).unwrap();
        assert_eq!(back, pattern, "KV traffic leaves extent contents alone");

        // --- remount, then a crash in the middle of a commit --------------------------------
        let generation = store.superblock().generation;
        let free = store.free_blocks();
        drop(store);
        let mut store = Store::mount(&mut disk, &mut ws).unwrap();
        assert_eq!((store.superblock().generation, store.free_blocks()), (generation, free), "mount finds the last generation");
        assert_eq!(snapshot(&mut store), model, "everything survives a remount");
        // One more transaction, whose superblock then turns out to be torn: its CRC is wrong.
        store.stage_put_kv(b"/test/lost", &value(5, 5000)).unwrap();
        store.stage_delete_kv(&key(1)).unwrap();
        store.stage_put_kv(&key(2), b"replaced in the lost transaction").unwrap();
        store.commit().unwrap();
        assert_eq!(store.superblock().generation, generation + 1);
        drop(store);
        let newest_slot = ((generation + 1) & 1) as usize;
        disk.bytes[newest_slot * B + 81] ^= 0x40;
        let mut store = Store::mount(&mut disk, &mut ws).unwrap();
        assert_eq!(store.superblock().generation, generation, "the prior generation is mounted");
        assert_eq!((snapshot(&mut store), store.free_blocks()), (model.clone(), free), "and it is 100% intact");
        // The recovered store carries on, over the lost transaction's blocks.
        store.put_kv(b"/test/after", b"recovered").unwrap();
        model.0.insert(b"/test/after".to_vec(), b"recovered".to_vec());
        assert_eq!(snapshot(&mut store), model);
        // An aborted transaction leaves no trace.
        let free = store.free_blocks();
        store.stage_put_kv(b"/test/aborted", &value(1, 20_000)).unwrap();
        store.stage_alloc_extent(40, 4 << 20, true, 0).unwrap();
        store.abort();
        assert_eq!((snapshot(&mut store), store.free_blocks()), (model.clone(), free));
        drop(store);

        // The boot-slot record lived through all of it, and its own A/B commit is atomic.
        let rec = read_boot_slot(&mut disk, &mut block).unwrap().expect("the store never touches blocks 2 and 3");
        assert_eq!((rec.seq, rec.block, rec.config), (2, STORE_BOOT_SLOT_B, cfg));
        assert!(cfg.confirm_boot_healthy(SLOT_B));
        let rec = write_boot_slot(&mut disk, &cfg, &mut block).unwrap();
        assert_eq!((rec.seq, rec.block), (3, STORE_BOOT_SLOT_A), "CommitSlot writes the alternate copy");
        let on_disk = read_boot_slot(&mut disk, &mut block).unwrap().unwrap();
        assert_eq!((on_disk, on_disk.config.active_slot, on_disk.config.flags & SLOT_FLAG_CONFIRMED), (rec, SLOT_B, SLOT_FLAG_CONFIRMED));
        disk.bytes[STORE_BOOT_SLOT_A as usize * B + 13] ^= 1; // the newest copy is torn
        let fallback = read_boot_slot(&mut disk, &mut block).unwrap().unwrap();
        assert_eq!((fallback.seq, fallback.block, fallback.config.pending_tries), (2, STORE_BOOT_SLOT_B, 1), "a torn copy falls back to the one before");

        // --- power cut at every single write of a mixed workload (1 MiB disk) ---------------
        // Whatever write the power dies on, the store mounts to the state before or after the
        // operation that was running, and every earlier operation is there in full.
        type Op = fn(&mut Store<'_, &mut Disk>, &mut Model) -> Result<(), HalError>;
        fn put(s: &mut Store<'_, &mut Disk>, m: &mut Model, k: &[u8], seed: usize, len: usize) -> Result<(), HalError> {
            m.0.insert(k.to_vec(), value(seed, len));
            s.put_kv(k, &value(seed, len))
        }
        let ops: [Op; 12] = [
            |s, m| put(s, m, b"/a", 1, 100),
            |s, m| put(s, m, b"/b", 2, 9000),
            |s, m| put(s, m, b"/a", 3, 5000),
            |s, m| (0..20).try_for_each(|i| put(s, m, std::format!("/many/{i}").as_bytes(), i, 300)),
            |s, m| {
                m.1.insert(7, ExtentEntry { id: 7, start_block: 0, block_count: 0, byte_len: 0, align_2m: 0, kind: 0, _pad: [0; 6] });
                let e = s.alloc_extent(7, 40_000, false, EXTENT_KIND_MEDIA_BLOB)?;
                m.1.insert(7, e);
                Ok(())
            },
            |s, m| {
                m.0.remove(&b"/b"[..]);
                s.delete_kv(b"/b")
            },
            |s, m| put(s, m, b"/many/3", 99, 13_000),
            |s, m| {
                // One transaction of three changes: all or nothing.
                m.0.insert(b"/txn/x".to_vec(), value(8, 700));
                m.0.insert(b"/txn/y".to_vec(), value(9, 4096));
                m.0.remove(&b"/a"[..]);
                s.stage_put_kv(b"/txn/x", &value(8, 700))?;
                s.stage_put_kv(b"/txn/y", &value(9, 4096))?;
                s.stage_delete_kv(b"/a")?;
                s.commit()
            },
            |s, m| (0..20).step_by(2).try_for_each(|i| {
                m.0.remove(std::format!("/many/{i}").as_bytes());
                s.delete_kv(std::format!("/many/{i}").as_bytes())
            }),
            |s, m| {
                m.1.remove(&7);
                s.free_extent(7)
            },
            |s, m| put(s, m, b"/txn/x", 10, 0),
            |s, m| put(s, m, b"/last", 11, 4097),
        ];
        let mut ws = vec![0u8; workspace_len(256)];
        let mut cut = 0;
        loop {
            let mut disk = Disk::new(256);
            let mut store = Store::format(&mut disk, &mut ws).unwrap();
            store.device().writes_until_cut = Some(cut);
            let mut model: Model = Default::default();
            let mut failed = None;
            for (n, op) in ops.iter().enumerate() {
                let before = model.clone();
                // An operation of several transactions is checked one transaction at a time.
                if op(&mut store, &mut model).is_err() {
                    failed = Some((n, before));
                    break;
                }
            }
            drop(store);
            let Some((n, before)) = failed else {
                // The power stayed on: the cut point is past the last write, so every one was tried.
                let mut store = Store::mount(&mut disk, &mut ws).unwrap();
                assert_eq!(snapshot(&mut store), model, "the full workload, no power cut");
                assert!(cut > 60, "the workload is long enough to be a test ({cut} writes)");
                break;
            };
            disk.power_on();
            let mut store = Store::mount(&mut disk, &mut ws).unwrap_or_else(|e| panic!("cut at write {cut} (operation {n}): mount failed with {e:?}"));
            let found = snapshot(&mut store);
            let multi = matches!(n, 3 | 8);
            if multi {
                // Several transactions: every key holds its old or its new value, nothing else exists.
                for (k, v) in &found.0 {
                    assert!(before.0.get(k) == Some(v) || model.0.get(k) == Some(v), "cut at write {cut} (operation {n}): key {:?} has a value from nowhere", std::str::from_utf8(k));
                }
                assert!(before.0.keys().all(|k| found.0.contains_key(k) || !model.0.contains_key(k)), "cut at write {cut} (operation {n}): a key vanished");
            } else if found != before {
                let mut after = model.clone();
                if n == 4 {
                    // The extent's placement is the store's choice; take it from what was found.
                    after.1 = found.1.clone();
                }
                assert!(found == after, "cut at write {cut} (operation {n}): neither the state before nor after");
            }
            // And the survivor is a working store.
            store.put_kv(b"/after/cut", b"still alive").unwrap();
            let mut out = [0u8; 16];
            assert_eq!(store.get_kv(b"/after/cut", &mut out).map(|n| out[..n].to_vec()), Ok(b"still alive".to_vec()));
            cut += 1;
        }

        // A full store says so, loses nothing, and frees space again.
        let mut disk = Disk::new(64);
        let mut ws = vec![0u8; workspace_len(64)];
        let mut store = Store::format(&mut disk, &mut ws).unwrap();
        store.put_kv(b"/keep", &value(1, 10 * B)).unwrap();
        assert_eq!(store.put_kv(b"/huge", &value(2, 60 * B)), Err(HalError::NoSpace));
        let mut filled = 0;
        while store.put_kv(std::format!("/fill/{filled}").as_bytes(), &value(filled, 3 * B)).is_ok() {
            filled += 1;
        }
        // 64 blocks less the 4 fixed ones, the 10 of /keep and a few table and bitmap blocks:
        // the 3-block fillers must use what is left nearly to the last block.
        assert!(filled >= 12, "only {filled} fillers of 3 blocks fit beside 10 blocks on a 64-block device");
        assert!(store.free_blocks() < store.reserve() + 3, "the store stopped with {} blocks left: fragmented, not full", store.free_blocks());
        let mut out = vec![0u8; 10 * B];
        assert_eq!(store.get_kv(b"/keep", &mut out), Ok(10 * B), "a full store still reads");
        assert_eq!(out, value(1, 10 * B));
        store.delete_kv(b"/fill/0").unwrap();
        store.put_kv(b"/fits/again", &value(3, 2 * B)).unwrap();
        let _ = snapshot(&mut store);
    }

    #[test]
    fn file_bundle_round_trip_in_an_extent_and_damage_is_refused() {
        assert_eq!(&STORE_EXTENT_ID_STD_BUNDLE.to_be_bytes(), b"MKPSTD01");
        let big = value(7, 3 * B + 5);
        let files: [(&[u8], &[u8]); 5] =
            [(b"alloc/src/lib.rs", b"pub mod vec;\n"), (b"alloc/src/vec.rs", &big), (b"core/src/empty.rs", b""), (b"core/src/lib.rs", b"#![no_core]"), (b"std/src/lib.rs", b"fn main() {}")];
        let total = bundle_len(files.iter().map(|(p, d)| (p.len(), d.len())));
        let mut image = vec![0u8; total.div_ceil(B) * B];
        assert_eq!(bundle_encode(&files, &mut image), Ok(total));

        // Through a store extent and back, as the disk tool writes it and the kernel reads it.
        let mut disk = Disk::new(64);
        let mut ws = vec![0u8; workspace_len(64)];
        let mut store = Store::format(&mut disk, &mut ws).unwrap();
        let extent = store.alloc_extent(STORE_EXTENT_ID_STD_BUNDLE, total as u64, false, EXTENT_KIND_STD_BUNDLE).unwrap();
        store.write_extent(&extent, 0, &image).unwrap();
        store.flush().unwrap();
        drop(store);
        let mut store = Store::mount(&mut disk, &mut ws).unwrap();
        let found = store.find_extent(STORE_EXTENT_ID_STD_BUNDLE).unwrap().expect("the bundle's extent is found by its id");
        assert_eq!((found.byte_len, found.kind), (total as u64, EXTENT_KIND_STD_BUNDLE));
        let mut head = vec![0u8; B];
        store.read_extent(&found, 0, &mut head).unwrap();
        assert_eq!(Bundle::total_len(&head), Ok(total), "the first block says how much to read");
        let mut read = vec![0u8; found.block_count as usize * B];
        store.read_extent(&found, 0, &mut read).unwrap();

        let bundle = Bundle::parse(&read).expect("the bundle read back parses");
        assert_eq!(bundle.len(), files.len());
        for (i, (path, data)) in files.iter().enumerate() {
            assert_eq!(bundle.find(path), Some(i), "every file is found by its path");
            assert_eq!((bundle.path(i), bundle.data(i)), (*path, *data), "path and bytes come back exactly");
        }
        assert_eq!(bundle.find(b"core/src"), None, "a directory is no file");
        assert_eq!(bundle.find(b"zzz"), None, "a path past the last one is not found");
        let dir = bundle.lower_bound(b"core/");
        assert_eq!((dir, bundle.path(dir).starts_with(b"core/"), bundle.path(dir + 2).starts_with(b"core/")), (2, true, false), "a directory's files are one run");
        assert_eq!(Bundle::parse(&read[..total]).map(|b| b.len()), Ok(files.len()), "the exact length is enough");

        // Damage and bad input.
        assert!(Bundle::parse(&read[..total - 1]).is_err(), "a cut-off bundle is refused");
        let mut bad = read.clone();
        bad[BUNDLE_HEADER_LEN + BUNDLE_ENTRY_LEN + 4] ^= 1; // the second path's length
        assert!(Bundle::parse(&bad).is_err(), "a changed index entry fails the CRC or its bounds");
        let mut bad = read.clone();
        bad[0] = b'X';
        assert!(Bundle::parse(&bad).is_err(), "another magic is refused");
        let mut bad = read.clone();
        let first_path = BUNDLE_HEADER_LEN + files.len() * BUNDLE_ENTRY_LEN;
        bad[first_path] = b'b'; // "blloc/src/lib.rs" sorts after its neighbour
        assert!(Bundle::parse(&bad).is_err(), "paths out of order are refused");
        let unsorted: [(&[u8], &[u8]); 2] = [(b"b", b"1"), (b"a", b"2")];
        assert_eq!(bundle_encode(&unsorted, &mut image), Err(HalError::InvalidArg), "the encoder wants ascending paths");
        assert_eq!(bundle_encode(&files, &mut image[..total - 1]), Err(HalError::InvalidArg), "and room for all of it");
        let none: [(&[u8], &[u8]); 0] = [];
        assert_eq!(bundle_encode(&none, &mut image), Ok(BUNDLE_HEADER_LEN));
        assert_eq!(Bundle::parse(&image[..BUNDLE_HEADER_LEN]).map(|b| b.is_empty()), Ok(true), "an empty bundle is valid");
    }

    #[test]
    fn git_pack_extent_header_roundtrip_and_crc() {
        assert_eq!(&STORE_EXTENT_ID_GIT_PACK.to_be_bytes(), b"MKPGIT01");
        assert_eq!(&STORE_EXTENT_ID_GIT_PACK_COMMERCIAL.to_be_bytes(), b"MKPGIT02");
        assert_eq!(&(STORE_EXTENT_ID_GIT_DELTA_BASE >> 32).to_be_bytes()[4..], b"MKPG");
        assert_eq!(git_delta_extent_id(0), Err(HalError::InvalidArg));
        assert_eq!(git_delta_extent_id(1), Ok(STORE_EXTENT_ID_GIT_DELTA_BASE + 1));

        let head_oid = [0x11u8; 20];
        let tree_oid = [0x22u8; 20];
        let pack_len = 13_337u64;
        let idx_len = 2_048u64;
        let (pack_off, idx_off, total_len) = git_pack_extent_layout(pack_len, idx_len).unwrap();
        assert_eq!(pack_off, GIT_PACK_HEADER_LEN as u64);
        assert_eq!(pack_off % GIT_PACK_ALIGN, 0);
        assert_eq!(idx_off % GIT_IDX_ALIGN, 0);
        assert_eq!(total_len, idx_off + idx_len);

        let hdr = GitPackExtentHeader::new(
            head_oid,
            tree_oid,
            GIT_EXTENT_FLAG_SPARSE_TREE | GIT_EXTENT_FLAG_CONTAINS_STD,
            pack_len,
            idx_len,
            "refs/heads/main",
        )
        .unwrap();
        let mut buf = vec![0u8; (total_len as usize).next_multiple_of(B)];
        let crc = hdr.encode(&mut buf).unwrap();
        assert_ne!(crc, 0);

        // Round-trip through a real in-memory Store extent.
        let mut disk = Disk::new(64);
        let mut ws = vec![0u8; workspace_len(64)];
        let mut store = Store::format(&mut disk, &mut ws).unwrap();
        let ext = store.alloc_extent(STORE_EXTENT_ID_GIT_PACK, total_len, false, EXTENT_KIND_GIT_PACK).unwrap();
        store.write_extent(&ext, 0, &buf).unwrap();
        store.flush().unwrap();
        drop(store);

        let mut store = Store::mount(&mut disk, &mut ws).unwrap();
        let found = store.find_extent(STORE_EXTENT_ID_GIT_PACK).unwrap().expect("git pack extent exists");
        assert_eq!((found.kind, found.byte_len), (EXTENT_KIND_GIT_PACK, total_len));
        let mut first_block = vec![0u8; B];
        store.read_extent(&found, 0, &mut first_block).unwrap();
        let decoded = GitPackExtentHeader::decode(&first_block, found.byte_len).unwrap();
        assert_eq!(decoded.magic, GIT_EXTENT_MAGIC);
        assert_eq!(decoded.version, GIT_EXTENT_VERSION);
        assert_eq!(decoded.flags, GIT_EXTENT_FLAG_SPARSE_TREE | GIT_EXTENT_FLAG_CONTAINS_STD);
        assert_eq!(decoded.head_commit_oid, head_oid);
        assert_eq!(decoded.root_tree_oid, tree_oid);
        assert_eq!((decoded.pack_offset, decoded.pack_len, decoded.idx_offset, decoded.idx_len), (pack_off, pack_len, idx_off, idx_len));
        assert_eq!(decoded.branch_str(), Some("refs/heads/main"));
        assert_eq!(decoded.header_crc32, crc);

        // Corruption rejection across every critical field and CRC.
        for flip_at in [0usize, 8, 16, 36, 56, 64, 72, 80, 88, 96, 150, 184, 188] {
            let mut bad = first_block[..GIT_PACK_HEADER_LEN].to_vec();
            bad[flip_at] ^= 0x01;
            assert_eq!(GitPackExtentHeader::decode(&bad, total_len), Err(HalError::Corrupt), "bit flip at {flip_at} must fail");
        }
        // Truncated extent length must fail bounds check.
        assert_eq!(GitPackExtentHeader::decode(&first_block, total_len - 1), Err(HalError::Corrupt));
        assert_eq!(GitPackExtentHeader::decode(&first_block[..GIT_PACK_HEADER_LEN - 1], total_len), Err(HalError::Corrupt));
        // Overlapping pack and idx ranges must fail validation even with valid CRC.
        let mut overlap = decoded;
        overlap.idx_offset = overlap.pack_offset;
        assert_eq!(overlap.validate(total_len), Err(HalError::Corrupt));
        // Overlong branch name rejected by constructor.
        assert_eq!(
            GitPackExtentHeader::new(head_oid, tree_oid, 0, pack_len, idx_len, "refs/heads/this-branch-name-exceeds-forty-bytes-easily"),
            Err(HalError::InvalidArg)
        );

        // OverlayPackEntry & overlay manifest round-trip and tamper rejection.
        let entries = [
            OverlayPackEntry {
                extent_id: git_delta_extent_id(1).unwrap(),
                pack_sha1: [0xAA; 20],
                _pad0: [0; 4],
                pack_len: 512,
                idx_offset: 704,
                idx_len: 1200,
                obj_count: 3,
                flags: GIT_EXTENT_FLAG_THIN_OVERLAY,
            },
            OverlayPackEntry {
                extent_id: git_delta_extent_id(2).unwrap(),
                pack_sha1: [0xBB; 20],
                _pad0: [0; 4],
                pack_len: 1024,
                idx_offset: 1216,
                idx_len: 1400,
                obj_count: 7,
                flags: GIT_EXTENT_FLAG_THIN_OVERLAY,
            },
        ];
        let mut manifest = vec![0u8; overlay_manifest_len(entries.len())];
        assert_eq!(encode_overlay_manifest(&entries, &mut manifest), Ok(manifest.len()));
        assert_eq!(decode_overlay_manifest_count(&manifest), Ok(2));
        assert_eq!(decode_overlay_manifest_entry(&manifest, 0), Ok(entries[0]));
        assert_eq!(decode_overlay_manifest_entry(&manifest, 1), Ok(entries[1]));
        assert_eq!(decode_overlay_manifest_entry(&manifest, 2), Err(HalError::InvalidArg));

        let mut bad_manifest = manifest.clone();
        bad_manifest[OVERLAY_MANIFEST_HEADER_LEN + 10] ^= 0x80;
        assert_eq!(decode_overlay_manifest_count(&bad_manifest), Err(HalError::Corrupt));
    }
}
