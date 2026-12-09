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
//! generation: no scan, no repair pass.
//!
//! Costs, in block transfers (n = keys, e = extents):
//! * `get_kv` / `stat_kv`: n/18 table reads worst case (the directory is one chain of blocks),
//!   then the payload.
//! * `put_kv` of a new key: the same walk, the payload, 1 table write. Replacing or deleting a
//!   key rewrites the chain from its head down to the key's block.
//! * extents: e/102 table reads; reads and writes of extent contents go straight to the device.
//! * `commit`: the whole bitmap (1 block per 128 MiB of disk) and 1 superblock, 2 flushes.
//! * RAM: two bitmaps and one block, supplied by the caller (`workspace_len`).

use crate::abi::{crc32_ieee, Crc32, BootSlotConfig, STORE_MAGIC};
use crate::hal::HalError;

#[cfg(any(test, feature = "alloc"))]
mod index;
pub mod inflight;
pub mod mmap_plan;
#[cfg(any(test, feature = "alloc"))]
mod pins;
mod snapshot;
#[cfg(any(test, feature = "alloc"))]
pub use index::{StoreIndex, StoreIndexStats};
pub use mmap_plan::{file_offset_for_va, plan_cluster, zero_tail_slice, ClusterPlan};
#[cfg(any(test, feature = "alloc"))]
pub use pins::{Pin, PinStats, PinTable};
pub use snapshot::KvSnapshot;

pub const STORE_BLOCK_SIZE: usize = 4096; // 1 block = 4 KiB (8 x 512 B sectors)
pub const STORE_EXTENT_2M_BLOCKS: u64 = 512; // 2 MiB = 512 x 4 KiB blocks
pub const STORE_MAX_KEY_LEN: usize = 192;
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
/// Fixed extent id (`"MKPGIT01"`) for the read-only base sparse git pack shipped in `store.img`.
pub const STORE_EXTENT_ID_GIT_PACK: u64 = 0x4D4B_5047_4954_3031;
/// Fixed extent id (`"MKPGIT02"`) for the optional second read-only sparse git pack, the
/// commercial repository's (`apps/commercial`), in the same `GitPackExtentHeader` format and
/// mounted at `/src/apps/commercial` beside the base pack.
pub const STORE_EXTENT_ID_GIT_PACK_COMMERCIAL: u64 = u64::from_be_bytes(*b"MKPGIT02");
/// Base id range (`"MKPG"` + u32 seq >= 1) for fetched overlay packs persisted on NVMe/SD.
pub const STORE_EXTENT_ID_GIT_DELTA_BASE: u64 = 0x4D4B_5047_0000_0000;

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
    pub kv_root_block: u64,     // head of the KV directory chain (0 = empty)
    pub kv_count: u32,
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
        wr64(block, 48, self.kv_root_block);
        wr32(block, 56, self.kv_count);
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
            kv_root_block: rd64(block, 48),
            kv_count: rd32(block, 56),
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
    rec_len: usize,
    per_block: usize,
    is_free: fn(&[u8]) -> bool,
}

const KV_TABLE: Table = Table { rec_len: KV_LEN, per_block: (B - TABLE_HDR_LEN) / KV_LEN, is_free: |rec| rd16(rec, 8) == 0 || rd16(rec, 10) & KV_FLAG_TOMBSTONE != 0 };
const EXTENT_TABLE: Table = Table { rec_len: EXTENT_LEN, per_block: (B - TABLE_HDR_LEN) / EXTENT_LEN, is_free: |rec| rd64(rec, 16) == 0 };
const _: () = assert!(KV_TABLE.per_block == 18 && EXTENT_TABLE.per_block == 102);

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

pub struct Store<'a, D: BlockDevice> {
    dev: D,
    pins: Option<fn(u64, u64) -> Option<u64>>,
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
    scratch: &'a mut [u8],
    hint: u64,
    free: u64,
    dirty: bool,
    /// Monotonic count of committed transactions (or extent writes) touching keys outside `/cache/`.
    non_cache_commits: u64,
    pending_non_cache: bool,
    /// A superblock write failed: which generation is on disk is unknown until a remount.
    failed: bool,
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
            kv_root_block: 0,
            kv_count: 0,
            extent_root_block: 0,
            extent_count: 0,
            flags: 0,
            crc32: 0,
        };
        sb.encode(scratch);
        dev.write_blocks(sb.generation & 1, scratch)?;
        dev.flush()?;
        let sb = StoreSuperblock { crc32: rd32(scratch, SUPERBLOCK_CRC_AT), ..sb };
        working.copy_from_slice(committed);
        let free = count_free(committed);
        Ok(Self {
            dev, pins: None, sb, kv_root: 0, kv_count: 0, extent_root: 0, extent_count: 0, committed, working, scratch,
            hint: STORE_FIRST_DATA_BLOCK, free, dirty: false, non_cache_commits: 0, pending_non_cache: false, failed: false,
            #[cfg(any(test, feature = "alloc"))]
            index: Default::default(),
        })
    }

    /// Opens the store on `dev`: the valid superblock with the higher generation, then its
    /// bitmap. `NotFound` when neither superblock is one (an unformatted device); `InvalidArg`
    /// when `workspace` is shorter than `workspace_len` of the store.
    pub fn mount(mut dev: D, workspace: &'a mut [u8]) -> Result<Self, HalError> {
        if workspace.len() < B {
            return Err(HalError::InvalidArg);
        }
        let device_blocks = dev.block_count();
        let mut best: Option<StoreSuperblock> = None;
        for slot in [STORE_SUPERBLOCK_A, STORE_SUPERBLOCK_B] {
            dev.read_blocks(slot, &mut workspace[..B])?;
            if let Some(sb) = StoreSuperblock::decode(&workspace[..B], slot, device_blocks) {
                if best.is_none_or(|b| sb.generation > b.generation) {
                    best = Some(sb);
                }
            }
        }
        let sb = best.ok_or(HalError::NotFound)?;
        if workspace.len() < workspace_len(sb.total_blocks) {
            return Err(HalError::InvalidArg);
        }
        let map_len = sb.bitmap_blocks as usize * B;
        let (committed, rest) = workspace.split_at_mut(map_len);
        let (working, rest) = rest.split_at_mut(map_len);
        let scratch = &mut rest[..B];
        dev.read_blocks(sb.bitmap_block, committed)?;
        // The bitmap has no checksum of its own: at least what must be in use has to be.
        let fixed = (0..STORE_FIRST_DATA_BLOCK).chain(sb.bitmap_block..sb.bitmap_block + u64::from(sb.bitmap_blocks));
        let roots = [sb.kv_root_block, sb.extent_root_block];
        if !fixed.chain(roots.into_iter().filter(|&r| r != 0)).all(|block| block < sb.total_blocks && bit(committed, block)) {
            return Err(HalError::Corrupt);
        }
        working.copy_from_slice(committed);
        let free = count_free(committed);
        Ok(Self {
            dev,
            pins: None,
            sb,
            kv_root: sb.kv_root_block,
            kv_count: sb.kv_count,
            extent_root: sb.extent_root_block,
            extent_count: sb.extent_count,
            #[cfg(any(test, feature = "alloc"))]
            index: Default::default(),
            committed,
            working,
            scratch,
            hint: STORE_FIRST_DATA_BLOCK,
            free,
            dirty: false,
            non_cache_commits: 0,
            pending_non_cache: false,
            failed: false,
        })
    }

    /// The committed generation's superblock.
    pub fn superblock(&self) -> &StoreSuperblock {
        &self.sb
    }

    /// Monotonic counter incremented only when a commit or extent write affects data outside `/cache/`.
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

    /// Blocks an allocation can still take, the open transaction's own included.
    pub fn free_blocks(&self) -> u64 {
        self.free
    }

    pub fn kv_count(&self) -> u32 {
        self.kv_count
    }

    pub fn extent_count(&self) -> u32 {
        self.extent_count
    }

    // --- blocks ---------------------------------------------------------------------------

    /// Skip free blocks that a live snapshot still owns, up to the oracle's exclusive end.
    pub fn set_block_pins(&mut self, oracle: Option<fn(start: u64, count: u64) -> Option<u64>>) {
        self.pins = oracle;
    }

    fn used(&self, block: u64) -> bool {
        let (byte, mask) = ((block / 8) as usize, 1u8 << (block % 8));
        (self.committed[byte] | self.working[byte]) & mask != 0
    }

    /// `count` contiguous blocks, free in the committed state and in the open transaction, at a
    /// multiple of `align`. Next-fit for single-aligned runs; a 2 MiB search walks the bitmap
    /// at 512-block stride from the start. Worst case O(blocks on the device).
    fn alloc_run(&mut self, count: u64, align: u64) -> Result<u64, HalError> {
        let total = self.sb.total_blocks;
        if count == 0 || count > self.free {
            return Err(HalError::NoSpace);
        }
        let first = STORE_FIRST_DATA_BLOCK;
        let from = if align == 1 { self.hint.clamp(first, total) } else { first };
        for (lo, hi) in [(from, total), (first, from.saturating_add(count).min(total))] {
            let mut start = lo.next_multiple_of(align);
            'candidate: while start + count <= hi {
                // Backwards, so the used block found skips the most candidates.
                let mut block = start + count;
                while block > start {
                    block -= 1;
                    let byte = (block / 8) as usize;
                    if block % 8 == 7 && block - start >= 7 && (self.committed[byte] | self.working[byte]) == 0 {
                        block -= 7;
                    } else if self.used(block) {
                        start = (block + 1).next_multiple_of(align);
                        continue 'candidate;
                    }
                }
                if let Some(end) = self.pins.and_then(|oracle| oracle(start, count)) {
                    if end <= start { return Err(HalError::NoSpace); }
                    if end >= hi { break 'candidate; }
                    start = end.next_multiple_of(align);
                    continue 'candidate;
                }
                set_bits(self.working, start, count, true);
                self.free -= count;
                if align == 1 {
                    self.hint = start + count;
                }
                return Ok(start);
            }
            if from == first {
                break;
            }
        }
        Err(HalError::NoSpace)
    }

    /// One run for a table or bitmap block. These are short-lived (the next commit that touches
    /// one writes its successor elsewhere and frees it), so they are taken first-fit from the
    /// start of the device, where they reuse each other's holes. Taken next-fit like payloads,
    /// they would leave a hole between every two payloads, too small for the next payload.
    fn alloc_meta(&mut self, count: u64) -> Result<u64, HalError> {
        let hint = core::mem::replace(&mut self.hint, STORE_FIRST_DATA_BLOCK);
        let run = self.alloc_run(count, 1);
        self.hint = hint;
        run
    }

    /// Gives blocks back. Those the committed generation uses stay unavailable until the
    /// transaction commits; the transaction's own are free at once.
    fn free_run(&mut self, start: u64, count: u64) {
        set_bits(self.working, start, count, false);
        self.free += count;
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
        if rd64(self.scratch, 0) != root {
            // The old head was copied, not chained behind a new block: it is superseded.
            self.free_run(root, 1);
        }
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
            (old, new) = (old_next, new_next);
        }
        Ok(new_root)
    }

    // --- key/value ------------------------------------------------------------------------

    fn find_kv(&mut self, key: &[u8]) -> Result<Option<(Hit, KvRecord)>, HalError> {
        check_key(key)?;
        let hash = fnv1a64(key);
        let root = self.kv_root;
        let hit = self.table_find(&KV_TABLE, root, |rec| rd64(rec, 0) == hash && usize::from(rd16(rec, 8)) == key.len() && &rec[32..32 + key.len()] == key)?;
        Ok(hit.map(|hit| (hit, KvRecord::decode(self.record(&KV_TABLE, hit.slot)))))
    }

    #[cfg(not(any(test, feature = "alloc")))]
    fn lookup_kv(&mut self, key: &[u8]) -> Result<Option<KvRecord>, HalError> {
        Ok(self.find_kv(key)?.map(|(_, rec)| rec))
    }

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
        let len = rec.byte_len as usize;
        // A record that names blocks outside the data area (the superblocks, the boot-slot
        // record, past the device) is damage, never a read.
        let in_data_area = rec.start_block >= STORE_FIRST_DATA_BLOCK && rec.start_block.checked_add(u64::from(rec.block_count)).is_some_and(|end| end <= self.sb.total_blocks);
        if u64::from(rec.block_count) != (len as u64).div_ceil(B as u64) || (len != 0 && !in_data_area) {
            return Err(HalError::Corrupt);
        }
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
            for rec in self.index.index.as_ref().unwrap().kv() {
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
        if self.failed {
            return Err(HalError::Io);
        }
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
            let whole = data.len() / B * B;
            if whole != 0 {
                s.dev.write_blocks(start, &data[..whole])?;
            }
            if whole != data.len() {
                s.scratch.fill(0);
                s.scratch[..data.len() - whole].copy_from_slice(&data[whole..]);
                s.dev.write_blocks(start + (whole / B) as u64, s.scratch)?;
            }
            Ok(crc32_ieee(data))
        })
    }

    pub fn stage_put_kv_stream(&mut self, key: &[u8], len: usize, bounce: &mut [u8],
        fill: impl FnMut(usize, &mut [u8]) -> Result<(), HalError>) -> Result<(), HalError> {
        self.stage_put_stream_ident(key, len, bounce, fill).map(|_| ())
    }

    fn stage_put_stream_ident(&mut self, key: &[u8], len: usize, bounce: &mut [u8],
        mut fill: impl FnMut(usize, &mut [u8]) -> Result<(), HalError>) -> Result<u64, HalError> {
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
            }
            Ok(crc.finish())
        })
    }

    pub fn put_kv_stream(&mut self, key: &[u8], len: usize, bounce: &mut [u8],
        fill: impl FnMut(usize, &mut [u8]) -> Result<(), HalError>) -> Result<(), HalError> {
        self.put_kv_stream_ident(key, len, bounce, fill).map(|_| ())
    }

    pub fn put_kv_stream_ident(&mut self, key: &[u8], len: usize, bounce: &mut [u8],
        fill: impl FnMut(usize, &mut [u8]) -> Result<(), HalError>) -> Result<u64, HalError> {
        let ident = self.stage_put_stream_ident(key, len, bounce, fill)?;
        self.commit()?;
        Ok(ident)
    }

    fn stage_put_with(&mut self, key: &[u8], len: usize,
        write: impl FnOnce(&mut Self, u64) -> Result<u32, HalError>) -> Result<u64, HalError> {
        check_key(key)?;
        if len > u32::MAX as usize { return Err(HalError::InvalidArg); }
        self.staged(|s| {
            let old = s.find_kv(key)?;
            let blocks = (len as u64).div_ceil(B as u64);
            let (start, crc) = if blocks == 0 { (0, 0) } else {
                let start = s.alloc_run(blocks, 1)?;
                (start, write(s, start)?)
            };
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
            let root = s.kv_root;
            s.kv_root = match old {
                Some((hit, old)) => {
                    s.free_run(old.start_block, u64::from(old.block_count));
                    s.table_rewrite(&KV_TABLE, root, hit, &rec.encode())?
                }
                None => {
                    s.kv_count += 1;
                    s.table_insert(&KV_TABLE, root, &rec.encode())?
                }
            };
            if !key.starts_with(b"/cache/") { s.pending_non_cache = true; }
            Ok(KvSnapshot { start_block: start, block_count: rec.block_count, byte_len: rec.byte_len, payload_crc32: crc }.ident())
        })
    }

    /// Removes `key` in the open transaction. `NotFound` if there is no such key.
    pub fn stage_delete_kv(&mut self, key: &[u8]) -> Result<(), HalError> {
        check_key(key)?;
        self.staged(|s| {
            let (hit, old) = s.find_kv(key)?.ok_or(HalError::NotFound)?;
            s.free_run(old.start_block, u64::from(old.block_count));
            let tombstone = KvRecord { flags: old.flags | KV_FLAG_TOMBSTONE, byte_len: 0, start_block: 0, block_count: 0, payload_crc32: 0, ..old };
            let root = s.kv_root;
            s.kv_root = s.table_rewrite(&KV_TABLE, root, hit, &tombstone.encode())?;
            s.kv_count -= 1;
            if !key.starts_with(b"/cache/") { s.pending_non_cache = true; }
            Ok(())
        })
    }

    /// One transaction: `stage_put_kv` and `commit`.
    pub fn put_kv(&mut self, key: &[u8], data: &[u8]) -> Result<(), HalError> {
        self.put_kv_ident(key, data).map(|_| ())
    }

    /// Identity of the record constructed by this commit, without another store read.
    pub fn put_kv_ident(&mut self, key: &[u8], data: &[u8]) -> Result<u64, HalError> {
        let ident = self.stage_put_ident(key, data)?;
        self.commit()?;
        Ok(ident)
    }

    /// One transaction: `stage_delete_kv` and `commit`.
    pub fn delete_kv(&mut self, key: &[u8]) -> Result<(), HalError> {
        self.stage_delete_kv(key)?;
        self.commit()
    }

    // --- extents --------------------------------------------------------------------------

    fn find_extent_hit(&mut self, id: u64) -> Result<Option<(Hit, ExtentEntry)>, HalError> {
        let root = self.extent_root;
        let hit = self.table_find(&EXTENT_TABLE, root, |rec| rd64(rec, 0) == id)?;
        Ok(hit.map(|hit| (hit, ExtentEntry::decode(self.record(&EXTENT_TABLE, hit.slot)))))
    }

    pub fn find_extent(&mut self, id: u64) -> Result<Option<ExtentEntry>, HalError> {
        #[cfg(any(test, feature = "alloc"))]
        if self.index_ready() {
            return Ok(self.index.index.as_ref().unwrap().extent_by_id(id).copied());
        }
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
            for e in self.index.index.as_ref().unwrap().extents() { visit(e); }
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
            let entry = ExtentEntry { id, start_block: s.alloc_run(block_count, align)?, block_count, byte_len, align_2m: u8::from(align_2m), kind, _pad: [0; 6] };
            let root = s.extent_root;
            s.extent_root = s.table_insert(&EXTENT_TABLE, root, &entry.encode())?;
            s.extent_count += 1;
            s.pending_non_cache = true;
            Ok(entry)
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
            s.pending_non_cache = true;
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

    fn extent_span(extent: &ExtentEntry, block_offset: u64, len: usize) -> Result<u64, HalError> {
        let blocks = (len / B) as u64;
        if len % B != 0 || block_offset.checked_add(blocks).is_none_or(|end| end > extent.block_count) {
            return Err(HalError::InvalidArg);
        }
        Ok(extent.start_block + block_offset)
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
        // Advance before issuing a validated nonempty in-place write so a partial multi-chunk
        // device failure still invalidates source fences.
        if !data.is_empty() {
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
    /// either generation.
    pub fn commit(&mut self) -> Result<(), HalError> {
        if self.failed {
            return Err(HalError::Io);
        }
        if !self.dirty {
            return Ok(());
        }
        let result = self.commit_inner();
        if result.is_err() {
            self.abort();
        }
        result
    }

    fn commit_inner(&mut self) -> Result<(), HalError> {
        let bitmap_blocks = u64::from(self.sb.bitmap_blocks);
        let bitmap_block = self.alloc_meta(bitmap_blocks)?;
        self.free_run(self.sb.bitmap_block, bitmap_blocks);
        self.dev.write_blocks(bitmap_block, self.working)?;
        self.dev.flush()?;
        let next = StoreSuperblock {
            generation: self.sb.generation + 1,
            bitmap_block,
            kv_root_block: self.kv_root,
            kv_count: self.kv_count,
            extent_root_block: self.extent_root,
            extent_count: self.extent_count,
            ..self.sb
        };
        next.encode(self.scratch);
        self.failed = true;
        self.dev.write_blocks(next.generation & 1, self.scratch)?;
        self.dev.flush()?;
        self.failed = false;
        self.sb = StoreSuperblock { crc32: rd32(self.scratch, SUPERBLOCK_CRC_AT), ..next };
        self.committed.copy_from_slice(self.working);
        self.dirty = false;
        if self.pending_non_cache {
            self.non_cache_commits = self.non_cache_commits.wrapping_add(1);
            self.pending_non_cache = false;
        }
        Ok(())
    }

    /// Forgets the open transaction. The disk still holds the committed generation, untouched.
    pub fn abort(&mut self) {
        self.working.copy_from_slice(self.committed);
        (self.kv_root, self.kv_count) = (self.sb.kv_root_block, self.sb.kv_count);
        (self.extent_root, self.extent_count) = (self.sb.extent_root_block, self.sb.extent_count);
        self.free = count_free(self.committed);
        self.dirty = false;
        self.pending_non_cache = false;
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
/// a disk that has none. `buf` is one block of scratch.
pub fn read_boot_slot<D: BlockDevice>(dev: &mut D, buf: &mut [u8]) -> Result<Option<BootSlotRecord>, HalError> {
    let buf = buf.get_mut(..B).ok_or(HalError::InvalidArg)?;
    let mut best: Option<BootSlotRecord> = None;
    for block in [STORE_BOOT_SLOT_A, STORE_BOOT_SLOT_B] {
        dev.read_blocks(block, buf)?;
        if let Some(rec) = decode_boot_slot(buf, block) {
            if best.is_none_or(|b| rec.seq > b.seq) {
                best = Some(rec);
            }
        }
    }
    Ok(best)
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
mod tests {
    use super::*;
    use crate::abi::{SLOT_B, SLOT_FLAG_CONFIRMED};
    use std::collections::BTreeMap;
    use std::vec;
    use std::vec::Vec;

    /// A disk with a write cache and a power switch: writes are volatile until a flush, and at
    /// a power cut each cached write survives or not, and the write in flight is torn.
    struct Disk {
        bytes: Vec<u8>,
        cache: Vec<(u64, Vec<u8>)>,
        writes_until_cut: Option<usize>,
        dead: bool,
        rng: u64,
        writes: usize,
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
    fn source_generation_ignores_cache_and_tracks_source_and_extents() {
        let mut ws = vec![0; workspace_len(64)];
        let mut store = Store::format(Disk::new(64), &mut ws).unwrap();
        assert_eq!(store.source_generation(), 0);
        store.put_kv(b"/cache/a", b"1").unwrap();
        store.delete_kv(b"/cache/a").unwrap();
        assert_eq!(store.source_generation(), 0, "/cache commits must not advance source_generation");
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
        fn new(blocks: usize) -> Self {
            Self { bytes: vec![0; blocks * B], cache: Vec::new(), writes_until_cut: None, dead: false, rng: 0x9E37_79B9_7F4A_7C15, writes: 0 }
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
        fn power_on(&mut self) {
            (self.dead, self.writes_until_cut) = (false, None);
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
                self.apply(start, &buf[..buf.len() / 2]); // torn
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
            for (at, data) in core::mem::take(&mut self.cache) {
                self.apply(at, &data);
            }
            Ok(())
        }
    }

    type Model = (BTreeMap<Vec<u8>, Vec<u8>>, BTreeMap<u64, ExtentEntry>);

    /// Everything the store holds, read back through its own API, with the structural
    /// invariants checked on the way: counts, CRCs, and no block used twice.
    fn snapshot(store: &mut Store<'_, &mut Disk>) -> Model {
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
        assert!(store.free_blocks() < 2 * 3, "the store stopped with {} blocks left: fragmented, not full", store.free_blocks());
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
