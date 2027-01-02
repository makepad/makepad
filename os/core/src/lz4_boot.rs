#![forbid(unsafe_code)]
//! `MKPLZ401`: LZ4-compressed boot image container decoder and verifier.
//!
//! The reader is strictly `#![no_std]`, allocation-free, and `#![forbid(unsafe_code)]` so the exact same
//! implementation runs in `BOOTX64.EFI`, the kernel, `makepad-kvm`, and host unit tests.
//!
//! Wire format (little-endian):
//! - Header (72 bytes, 8-byte aligned):
//!   - `0..8`   `magic`: `b"MKPLZ401"`
//!   - `8..12`  `version`: `1`
//!   - `12..16` `flags`: `MKPLZ4_FLAG_SHA256 | MKPLZ4_FLAG_BLOCK_CRC`, optional
//!     `MKPLZ4_FLAG_ARM64_BRANCHES` and `MKPLZ4_FLAG_BLOCK_SHA256`
//!   - `16..24` `uncompressed_len`: exact uncompressed payload byte length
//!   - `24..28` `block_size`: power of 2 in `16 KiB..=4 MiB` (default `256 KiB`)
//!   - `28..32` `block_count`: `ceil(uncompressed_len / block_size)` (`0` iff empty)
//!   - `32..64` `payload_sha256`: SHA-256 of the full uncompressed payload
//!   - `64..68` `header_crc32`: IEEE CRC-32 of bytes `[0..64]`
//!   - `68..72` `reserved`: `0`
//! - Block table (`12 * block_count` bytes at offset `72`):
//!   - `+0..+4`  `comp_len`: stored length (`bit 31 = MKPLZ4_COMP_RAW_BIT` for raw uncompressed block)
//!   - `+4..+8`  `raw_len`: uncompressed length of this block (`== block_size` except possibly last)
//!   - `+8..+12` `block_crc32`: IEEE CRC-32 of the stored block bytes
//! - Optional SHA-256 table (`32 * block_count` bytes): digests of the restored blocks, in order.
//! - Block data immediately after the tables: concatenated stored block payloads.

use crate::ota::Sha256;
#[cfg(any(test, feature = "alloc"))]
use alloc::vec::Vec;

pub const MKPLZ4_MAGIC: [u8; 8] = *b"MKPLZ401";
pub const MKPLZ4_VERSION: u32 = 1;
pub const MKPLZ4_HEADER_LEN: usize = 72;
pub const MKPLZ4_BLOCK_ENTRY_LEN: usize = 12;
pub const MKPLZ4_DEFAULT_BLOCK_SIZE: u32 = 256 * 1024;
pub const MKPLZ4_MIN_BLOCK_SIZE: u32 = 16 * 1024;
pub const MKPLZ4_MAX_BLOCK_SIZE: u32 = 4 * 1024 * 1024;
pub const MKPLZ4_FLAG_SHA256: u32 = 1 << 0;
pub const MKPLZ4_FLAG_BLOCK_CRC: u32 = 1 << 1;
/// Compressed blocks store AArch64 B/BL targets in word offsets from the start
/// of the payload. Raw blocks, block CRCs and the final payload SHA are unchanged.
pub const MKPLZ4_FLAG_ARM64_BRANCHES: u32 = 1 << 2;
pub const MKPLZ4_FLAG_BLOCK_SHA256: u32 = 1 << 3;
pub const MKPLZ4_COMP_RAW_BIT: u32 = 0x8000_0000;

/// The resident ELF identity uses this leaf size regardless of its storage format.
pub const ELF_MERKLE_BLOCK_SIZE: usize = 64 * 1024;

fn elf_merkle_prefix(elf_len: u64) -> Sha256 {
    let mut sha = Sha256::new();
    sha.update(b"MKPLZ4_MERKLE_V1");
    sha.update(&elf_len.to_le_bytes());
    sha.update(&(ELF_MERKLE_BLOCK_SIZE as u32).to_le_bytes());
    sha
}

/// Compute the resident identity directly from an unpacked ELF.
pub fn elf_merkle_sha256(elf: &[u8]) -> [u8; 32] {
    let mut sha = elf_merkle_prefix(elf.len() as u64);
    for block in elf.chunks(ELF_MERKLE_BLOCK_SIZE) {
        sha.update(&Sha256::digest(block));
    }
    sha.finalize()
}

/// Compute the same identity from the pinned table. Each block must still be
/// verified against its leaf before any of its contents are used.
pub fn elf_merkle_from_table(elf_len: u64, block_size: u32, block_hashes: &[[u8; 32]]) -> Option<[u8; 32]> {
    if block_size != ELF_MERKLE_BLOCK_SIZE as u32
        || block_hashes.len() as u64 != elf_len.div_ceil(u64::from(block_size))
    {
        return None;
    }
    let mut sha = elf_merkle_prefix(elf_len);
    sha.update(block_hashes.as_flattened());
    Some(sha.finalize())
}

/// OS-specific PT_LOAD flag set by the resident linker. It changes I/O order only.
pub const PF_MAKEPAD_HOT: u32 = 0x0010_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ElfHotPrefix {
    pub blocks: usize,
    pub raw_len: usize,
    /// Includes both tables and the complete final stored block, without device padding.
    pub stored_len: usize,
}

/// Plan from a validated container table and the ELF program headers in its
/// verified first block. BSS needs no I/O. Unmarked images keep just block zero.
pub fn elf_hot_prefix(src: &[u8], hdr: &Lz4BootHeader, segments: &[crate::elf::ElfSegment]) -> Option<ElfHotPrefix> {
    if hdr.block_size as usize != ELF_MERKLE_BLOCK_SIZE || hdr.flags & MKPLZ4_FLAG_BLOCK_SHA256 == 0 {
        return None;
    }
    let mut end = 1u64;
    for seg in segments {
        if seg.flags & PF_MAKEPAD_HOT != 0 && seg.filesz != 0 {
            end = end.max(seg.offset.checked_add(seg.filesz)?);
        }
    }
    if end > hdr.uncompressed_len { return None; }
    let last = blocks(src, hdr).nth(usize::try_from(end - 1).ok()? / ELF_MERKLE_BLOCK_SIZE)?;
    Some(ElfHotPrefix {
        blocks: last.index as usize + 1,
        raw_len: last.raw_off + last.raw_len,
        stored_len: last.comp_off + last.comp_len,
    })
}

/// Remaining work for the sequential loader. A hot prefix already has its
/// verified header block. An eager decode starts at zero and consumes the ELF.
pub fn preload_blocks<'a>(src: &'a [u8], hdr: &Lz4BootHeader, hot: Option<ElfHotPrefix>) -> impl Iterator<Item = BlockEntry> + 'a {
    let (start, end) = hot.map_or((0, hdr.block_count as usize), |p| (1, p.blocks));
    blocks(src, hdr).take(end).skip(start)
}

/// One fault's complete file blocks and the maximal run of pages whose
/// file-backed bytes they cover within the same immutable PT_LOAD.
#[derive(Debug, PartialEq, Eq)]
pub struct ElfPageRun {
    pub blocks: core::ops::Range<usize>,
    pub pages: core::ops::Range<u64>,
    pub prot: u32,
}

/// Plan from a validated segment. Edges outside its file bytes are zeroed,
/// never borrowed from another segment that shares the same file block.
pub fn elf_page_run(seg: &crate::elf::ElfSegment, fault: u64, page: u64) -> Option<ElfPageRun> {
    use crate::{abi::{PAL_PROT_EXEC, PAL_PROT_READ}, elf::{PF_W, PF_X}};
    const BLOCK: u64 = ELF_MERKLE_BLOCK_SIZE as u64;
    if seg.flags & PF_W != 0 || !matches!(page, 4096 | 16384) || seg.filesz == 0 { return None; }
    let file_end = seg.offset.checked_add(seg.filesz)?;
    let va_end = seg.vaddr.checked_add(seg.filesz)?;
    let lo = fault & !(page - 1);
    let hi = lo.checked_add(page)?;
    if hi <= seg.vaddr || lo >= va_end { return None; }
    let first = (seg.offset + lo.saturating_sub(seg.vaddr)) / BLOCK;
    let end = (file_end - va_end.saturating_sub(hi)).div_ceil(BLOCK);
    let start_va = if first * BLOCK <= seg.offset {
        seg.aligned_vaddr(page)
    } else {
        (seg.vaddr + (first * BLOCK - seg.offset)).checked_next_multiple_of(page)?
    };
    let end_va = if end == file_end.div_ceil(BLOCK) {
        va_end.checked_next_multiple_of(page)?
    } else {
        (seg.vaddr + (end * BLOCK - seg.offset)) & !(page - 1)
    };
    Some(ElfPageRun {
        blocks: usize::try_from(first).ok()?..usize::try_from(end).ok()?,
        pages: start_va..end_va,
        prot: PAL_PROT_READ | if seg.flags & PF_X != 0 { PAL_PROT_EXEC } else { 0 },
    })
}

/// Return the zero prefix length and file bytes for a single leaf. `origin`
/// names the first file byte of the verified window (zero for a full ELF).
pub fn elf_page_bytes<'a>(seg: &crate::elf::ElfSegment, va: u64, page: u64, origin: u64, raw: &'a [u8])
    -> Option<(usize, &'a [u8])> {
    let from = va.max(seg.vaddr);
    let to = va.checked_add(page)?.min(seg.vaddr.checked_add(seg.filesz)?);
    if to <= from { return None; }
    let offset = seg.offset.checked_add(from - seg.vaddr)?.checked_sub(origin)?;
    let bytes = raw.get(usize::try_from(offset).ok()?..)?.get(..usize::try_from(to - from).ok()?)?;
    Some((usize::try_from(from - va).ok()?, bytes))
}

/// Uncompressed EFI payload limits, shared by the image builder and the loader.
/// The writable store reserves room for the runtime's cache as well as boot files.
pub const EFI_MAX_KERNEL_BYTES: u64 = 64 << 20;
pub const EFI_MAX_JIT_BYTES: u64 = 256 << 20;
pub const EFI_MAX_STORE_BYTES: u64 = 2 << 30;

const REQUIRED_FLAGS: u32 = MKPLZ4_FLAG_SHA256 | MKPLZ4_FLAG_BLOCK_CRC;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lz4BootHeader {
    pub version: u32,
    pub flags: u32,
    pub uncompressed_len: u64,
    pub block_size: u32,
    pub block_count: u32,
    pub payload_sha256: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lz4BootError {
    BadMagic,
    BadVersion,
    BadFlags,
    HeaderCrcMismatch,
    Truncated,
    InvalidBlockSize,
    InvalidBlockTable,
    OutputTooLarge,
    OutputBufferTooSmall,
    BlockCrcMismatch { block: u32 },
    BlockSha256Mismatch { block: u32 },
    CorruptBlock { block: u32 },
    Sha256Mismatch,
    OutOfMemory,
}

impl Lz4BootHeader {
    /// The empty range at the end of a legacy table also locates the first payload.
    fn hash_range(&self) -> Option<core::ops::Range<usize>> {
        let count = self.block_count as usize;
        let start = MKPLZ4_HEADER_LEN.checked_add(count.checked_mul(MKPLZ4_BLOCK_ENTRY_LEN)?)?;
        let len = if self.flags & MKPLZ4_FLAG_BLOCK_SHA256 != 0 { count.checked_mul(32)? } else { 0 };
        Some(start..start.checked_add(len)?)
    }

    /// Serializes the 72-byte `MKPLZ401` header including its computed `header_crc32`.
    pub fn write_to(&self, out: &mut [u8; MKPLZ4_HEADER_LEN]) {
        out[0..8].copy_from_slice(&MKPLZ4_MAGIC);
        out[8..12].copy_from_slice(&self.version.to_le_bytes());
        out[12..16].copy_from_slice(&self.flags.to_le_bytes());
        out[16..24].copy_from_slice(&self.uncompressed_len.to_le_bytes());
        out[24..28].copy_from_slice(&self.block_size.to_le_bytes());
        out[28..32].copy_from_slice(&self.block_count.to_le_bytes());
        out[32..64].copy_from_slice(&self.payload_sha256);
        let crc = crc32_ieee(&out[0..64]);
        out[64..68].copy_from_slice(&crc.to_le_bytes());
        out[68..72].copy_from_slice(&0u32.to_le_bytes());
    }
}

/// Encodes one 12-byte block table entry into `out`.
pub fn encode_block_entry(comp_len_field: u32, raw_len: u32, block_crc32: u32) -> [u8; MKPLZ4_BLOCK_ENTRY_LEN] {
    let mut entry = [0u8; MKPLZ4_BLOCK_ENTRY_LEN];
    entry[0..4].copy_from_slice(&comp_len_field.to_le_bytes());
    entry[4..8].copy_from_slice(&raw_len.to_le_bytes());
    entry[8..12].copy_from_slice(&block_crc32.to_le_bytes());
    entry
}

/// Fast check without full parse.
#[inline]
pub fn is_mkplz4(data: &[u8]) -> bool {
    data.len() >= MKPLZ4_MAGIC.len() && data[..8] == MKPLZ4_MAGIC
}

#[inline(always)]
fn get_u32_le(src: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([src[off], src[off + 1], src[off + 2], src[off + 3]])
}

#[inline(always)]
fn get_u64_le(src: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        src[off],
        src[off + 1],
        src[off + 2],
        src[off + 3],
        src[off + 4],
        src[off + 5],
        src[off + 6],
        src[off + 7],
    ])
}

// ---------------------------------------------------------------------------------------------
// Slice-by-4 IEEE 802.3 CRC-32 (zero unsafe, 4 KiB const LUT in .rodata, zero stack usage)
// ---------------------------------------------------------------------------------------------

const fn build_crc32_tables() -> [[u32; 256]; 4] {
    let mut t = [[0u32; 256]; 4];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut bit = 0;
        while bit < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
            bit += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut i = 0usize;
    while i < 256 {
        let c1 = t[0][i];
        let c2 = t[0][(c1 & 0xFF) as usize] ^ (c1 >> 8);
        let c3 = t[0][(c2 & 0xFF) as usize] ^ (c2 >> 8);
        t[1][i] = c2;
        t[2][i] = c3;
        t[3][i] = t[0][(c3 & 0xFF) as usize] ^ (c3 >> 8);
        i += 1;
    }
    t
}

static CRC32_T: [[u32; 256]; 4] = build_crc32_tables();

/// Standard IEEE 802.3 CRC-32 using a 4-table slice-by-4 const LUT (zero unsafe).
pub fn crc32_ieee(data: &[u8]) -> u32 {
    let t0 = &CRC32_T[0];
    let t1 = &CRC32_T[1];
    let t2 = &CRC32_T[2];
    let t3 = &CRC32_T[3];
    let mut c = 0xFFFF_FFFFu32;
    let mut chunks = data.chunks_exact(4);
    for chunk in &mut chunks {
        c ^= u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        c = t3[(c & 0xFF) as usize]
            ^ t2[((c >> 8) & 0xFF) as usize]
            ^ t1[((c >> 16) & 0xFF) as usize]
            ^ t0[(c >> 24) as usize];
    }
    for &b in chunks.remainder() {
        c = t0[((c ^ u32::from(b)) & 0xFF) as usize] ^ (c >> 8);
    }
    c ^ 0xFFFF_FFFF
}

/// CRC of the validated prefix followed by the declared stored blocks. This
/// checks both tables against the KV record before trusting offsets or leaves.
/// Each block must still pass its own CRC and decoded SHA when fetched.
pub fn declared_crc32(prefix: &[u8], hdr: &Lz4BootHeader) -> Option<u32> {
    // Appending n bytes advances the previous CRC by x^(8*n) modulo the
    // reflected IEEE polynomial, then XORs in the appended bytes' CRC.
    const fn multiply(mut a: u32, mut b: u32) -> u32 {
        let mut product = 0;
        while a != 0 {
            if a >> 31 != 0 { product ^= b; }
            a <<= 1;
            b = (b >> 1) ^ if b & 1 != 0 { 0xedb8_8320 } else { 0 };
        }
        product
    }
    const POWERS: [u32; 32] = {
        let mut p = [0; 32];
        p[0] = 1 << (31 - 8);
        let mut i = 1;
        while i < p.len() {
            p[i] = multiply(p[i - 1], p[i - 1]);
            i += 1;
        }
        p
    };
    let mut crc = crc32_ieee(prefix.get(..hdr.hash_range()?.end)?);
    for block in blocks(prefix, hdr) {
        let mut len = block.comp_len;
        while len != 0 {
            crc = multiply(POWERS[len.trailing_zeros() as usize], crc);
            len &= len - 1;
        }
        crc ^= block.crc;
    }
    Some(crc)
}

// ---------------------------------------------------------------------------------------------
// Header & block-table validation
// ---------------------------------------------------------------------------------------------

/// Parse and CRC-verify the 72-byte header and validate block table lengths against `src.len()`.
pub fn parse_header(src: &[u8], max_uncompressed: u64) -> Result<Lz4BootHeader, Lz4BootError> {
    parse_header_prefix(src, src.len(), max_uncompressed)
}

fn fixed_header(src: &[u8], max_uncompressed: u64) -> Result<Lz4BootHeader, Lz4BootError> {
    if src.len() >= MKPLZ4_MAGIC.len() && src[..8] != MKPLZ4_MAGIC {
        return Err(Lz4BootError::BadMagic);
    }
    if src.len() < MKPLZ4_HEADER_LEN {
        return Err(Lz4BootError::Truncated);
    }
    let stored_crc = get_u32_le(src, 64);
    if crc32_ieee(&src[..64]) != stored_crc {
        return Err(Lz4BootError::HeaderCrcMismatch);
    }
    let reserved = get_u32_le(src, 68);
    if reserved != 0 {
        return Err(Lz4BootError::BadFlags);
    }
    let version = get_u32_le(src, 8);
    if version != MKPLZ4_VERSION {
        return Err(Lz4BootError::BadVersion);
    }
    let flags = get_u32_le(src, 12);
    if flags & !(MKPLZ4_FLAG_ARM64_BRANCHES | MKPLZ4_FLAG_BLOCK_SHA256) != REQUIRED_FLAGS {
        return Err(Lz4BootError::BadFlags);
    }
    let uncompressed_len = get_u64_le(src, 16);
    let block_size = get_u32_le(src, 24);
    let block_count = get_u32_le(src, 28);

    if !block_size.is_power_of_two() || !(MKPLZ4_MIN_BLOCK_SIZE..=MKPLZ4_MAX_BLOCK_SIZE).contains(&block_size) {
        return Err(Lz4BootError::InvalidBlockSize);
    }
    if uncompressed_len > max_uncompressed || usize::try_from(uncompressed_len).is_err() {
        return Err(Lz4BootError::OutputTooLarge);
    }

    let expected_blocks = if uncompressed_len == 0 {
        0u64
    } else {
        uncompressed_len.div_ceil(u64::from(block_size))
    };
    if u64::from(block_count) != expected_blocks {
        return Err(Lz4BootError::InvalidBlockTable);
    }

    let mut payload_sha256 = [0u8; 32];
    payload_sha256.copy_from_slice(&src[32..64]);
    Ok(Lz4BootHeader { version, flags, uncompressed_len, block_size, block_count, payload_sha256 })
}

/// Validate the fixed header alone and size the prefix needed by `parse_header_prefix`.
pub fn prefix_len(src: &[u8], max_uncompressed: u64) -> Result<usize, Lz4BootError> {
    let hdr = fixed_header(src, max_uncompressed)?;
    Ok(hdr.hash_range().ok_or(Lz4BootError::InvalidBlockTable)?.end)
}

/// Validate the header and complete tables before the payload has all arrived.
/// `total_comp_len` is the exact length of the container, including the prefix.
pub fn parse_header_prefix(src: &[u8], total_comp_len: usize, max_uncompressed: u64) -> Result<Lz4BootHeader, Lz4BootError> {
    let hdr = fixed_header(src, max_uncompressed)?;
    let Lz4BootHeader { block_size, block_count, uncompressed_len, .. } = hdr;
    let data_offset = hdr.hash_range().ok_or(Lz4BootError::InvalidBlockTable)?.end;
    if src.len() < data_offset {
        return Err(Lz4BootError::Truncated);
    }

    let mut total_raw = 0u64;
    let mut total_comp = 0u64;
    for idx in 0..block_count {
        let entry_off = MKPLZ4_HEADER_LEN + (idx as usize) * MKPLZ4_BLOCK_ENTRY_LEN;
        let comp_field = get_u32_le(src, entry_off);
        let raw_len = get_u32_le(src, entry_off + 4);
        let is_raw = (comp_field & MKPLZ4_COMP_RAW_BIT) != 0;
        let stored_len = comp_field & !MKPLZ4_COMP_RAW_BIT;

        if raw_len == 0 || raw_len > block_size {
            return Err(Lz4BootError::InvalidBlockTable);
        }
        if idx + 1 < block_count && raw_len != block_size {
            return Err(Lz4BootError::InvalidBlockTable);
        }
        if is_raw {
            if stored_len != raw_len {
                return Err(Lz4BootError::InvalidBlockTable);
            }
        } else if stored_len == 0 || stored_len > block_size {
            return Err(Lz4BootError::InvalidBlockTable);
        }

        total_raw = total_raw
            .checked_add(u64::from(raw_len))
            .ok_or(Lz4BootError::InvalidBlockTable)?;
        total_comp = total_comp
            .checked_add(u64::from(stored_len))
            .ok_or(Lz4BootError::InvalidBlockTable)?;
    }

    if total_raw != uncompressed_len {
        return Err(Lz4BootError::InvalidBlockTable);
    }
    let expected_total = (data_offset as u64)
        .checked_add(total_comp)
        .ok_or(Lz4BootError::InvalidBlockTable)?;
    let src_len = total_comp_len as u64;
    if src_len < expected_total {
        return Err(Lz4BootError::Truncated);
    }
    if src_len != expected_total || src.len() > total_comp_len {
        return Err(Lz4BootError::InvalidBlockTable);
    }

    Ok(hdr)
}

/// Borrow the optional leaf table from a complete, validated container prefix.
pub fn block_hashes<'a>(src: &'a [u8], hdr: &Lz4BootHeader) -> Option<&'a [[u8; 32]]> {
    if hdr.flags & MKPLZ4_FLAG_BLOCK_SHA256 == 0 { return None; }
    Some(src.get(hdr.hash_range()?)?.as_chunks::<32>().0)
}

// ---------------------------------------------------------------------------------------------
// Fast safe LZ4 block decoder (#![forbid(unsafe_code)])
// ---------------------------------------------------------------------------------------------

#[inline(always)]
fn read_extra_len(src: &[u8], in_pos: &mut usize, initial: usize, max_len: usize) -> Result<usize, ()> {
    let mut len = initial;
    loop {
        let b = *src.get(*in_pos).ok_or(())? as usize;
        *in_pos += 1;
        len = len.checked_add(b).ok_or(())?;
        if len > max_len {
            return Err(());
        }
        if b != 255 {
            return Ok(len);
        }
    }
}

/// Decode one raw LZ4 block (`src` -> `dst`), strictly safe Rust, exact output length required.
/// Returns `Ok(written)` or `Err(())` on any OOB literal, zero offset, `offset > out_pos`,
/// or overflow.
pub fn decompress_lz4_block(src: &[u8], dst: &mut [u8]) -> Result<usize, ()> {
    let src_len = src.len();
    let dst_len = dst.len();
    if src_len == 0 {
        return Ok(0);
    }

    let mut in_pos = 0usize;
    let mut out_pos = 0usize;

    loop {
        if in_pos >= src_len {
            return Err(());
        }
        let token = src[in_pos];
        in_pos += 1;

        let lit_token = (token >> 4) as usize;
        let match_token = (token & 0x0F) as usize;

        // 1. Literals: fast fixed 16-byte copy when short and slack is available, avoiding memcpy calls.
        if lit_token < 15 && in_pos + 16 <= src_len && out_pos + 16 <= dst_len {
            let chunk: [u8; 16] = src[in_pos..in_pos + 16].try_into().map_err(|_| ())?;
            dst[out_pos..out_pos + 16].copy_from_slice(&chunk);
            in_pos += lit_token;
            out_pos += lit_token;
        } else {
            let lit_len = if lit_token == 15 {
                read_extra_len(src, &mut in_pos, 15, dst_len - out_pos)?
            } else {
                lit_token
            };
            let next_in = in_pos.checked_add(lit_len).ok_or(())?;
            let next_out = out_pos.checked_add(lit_len).ok_or(())?;
            if next_in > src_len || next_out > dst_len {
                return Err(());
            }
            if lit_len != 0 {
                dst[out_pos..next_out].copy_from_slice(&src[in_pos..next_in]);
            }
            in_pos = next_in;
            out_pos = next_out;

            // End-of-block: last sequence ends immediately after literals (and has match_token == 0).
            if in_pos == src_len {
                return if match_token == 0 { Ok(out_pos) } else { Err(()) };
            }
        }

        // 2. Match offset (u16 LE, 1..=out_pos).
        if in_pos + 2 > src_len {
            return Err(());
        }
        let offset = u16::from_le_bytes([src[in_pos], src[in_pos + 1]]) as usize;
        in_pos += 2;
        if offset == 0 || offset > out_pos {
            return Err(());
        }
        let match_start = out_pos - offset;

        // 3. Fast path for short matches (4..=18 bytes) with offset >= 8 and output headroom.
        if match_token < 15 && offset >= 8 && out_pos + 18 <= dst_len {
            let match_len = match_token + 4;
            if offset >= 16 {
                let m: [u8; 16] = dst[match_start..match_start + 16].try_into().map_err(|_| ())?;
                dst[out_pos..out_pos + 16].copy_from_slice(&m);
            } else {
                let a: [u8; 8] = dst[match_start..match_start + 8].try_into().map_err(|_| ())?;
                dst[out_pos..out_pos + 8].copy_from_slice(&a);
                let b: [u8; 8] = dst[match_start + 8..match_start + 16].try_into().map_err(|_| ())?;
                dst[out_pos + 8..out_pos + 16].copy_from_slice(&b);
            }
            if match_len > 16 {
                dst[out_pos + 16] = dst[match_start + 16];
                dst[out_pos + 17] = dst[match_start + 17];
            }
            out_pos += match_len;
            continue;
        }

        // 4. General match length and copy.
        let match_len = if match_token == 15 {
            read_extra_len(src, &mut in_pos, 19, dst_len - out_pos)?
        } else {
            match_token + 4
        };
        let next_out = out_pos.checked_add(match_len).ok_or(())?;
        if next_out > dst_len {
            return Err(());
        }

        if offset >= match_len {
            // Non-overlapping match (~85% of LZ4 matches): compiles directly to memmove/memcpy.
            dst.copy_within(match_start..match_start + match_len, out_pos);
        } else if offset == 1 {
            // Single-byte RLE fill: compiles directly to memset.
            let byte = dst[match_start];
            dst[out_pos..next_out].fill(byte);
        } else {
            // Overlapping periodic RLE copy (including offset == 2, 4, 8 and any general offset < match_len):
            // copy initial `offset` bytes, then double via non-overlapping `copy_within` (O(log(match_len))).
            dst.copy_within(match_start..match_start + offset, out_pos);
            let mut copied = offset;
            while copied < match_len {
                let step = copied.min(match_len - copied);
                dst.copy_within(out_pos..out_pos + step, out_pos + copied);
                copied += step;
            }
        }
        out_pos = next_out;
    }
}

// ---------------------------------------------------------------------------------------------
// Container decompression + CRC-32 + optional/full SHA-256 verification
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockEntry {
    pub index: u32,
    pub comp_off: usize,
    pub comp_len: usize,
    pub raw_off: usize,
    pub raw_len: usize,
    pub crc: u32,
    pub raw: bool,
    pub arm64_branches: bool,
    pub sha256: Option<[u8; 32]>,
}

pub struct BlockIter<'a> {
    table: core::slice::ChunksExact<'a, u8>,
    hashes: &'a [[u8; 32]],
    arm64_branches: bool,
    index: u32,
    comp_off: usize,
    raw_off: usize,
}

/// Walk the validated tables. Only the complete prefix needs to be resident in `src`.
pub fn blocks<'a>(src: &'a [u8], hdr: &Lz4BootHeader) -> BlockIter<'a> {
    let range = hdr.hash_range().unwrap_or(0..0);
    // A truncated hash table must never yield a block with its digest omitted.
    let prefix = src.get(..range.end).unwrap_or_default();
    let table = prefix.get(MKPLZ4_HEADER_LEN..range.start).unwrap_or_default();
    BlockIter {
        table: table.chunks_exact(MKPLZ4_BLOCK_ENTRY_LEN),
        hashes: block_hashes(prefix, hdr).unwrap_or_default(),
        arm64_branches: hdr.flags & MKPLZ4_FLAG_ARM64_BRANCHES != 0,
        index: 0, comp_off: range.end, raw_off: 0,
    }
}

impl Iterator for BlockIter<'_> {
    type Item = BlockEntry;

    fn next(&mut self) -> Option<BlockEntry> {
        let entry = self.table.next()?;
        let field = get_u32_le(entry, 0);
        let block = BlockEntry {
            index: self.index,
            comp_off: self.comp_off,
            comp_len: (field & !MKPLZ4_COMP_RAW_BIT) as usize,
            raw_off: self.raw_off,
            raw_len: get_u32_le(entry, 4) as usize,
            crc: get_u32_le(entry, 8),
            raw: field & MKPLZ4_COMP_RAW_BIT != 0,
            arm64_branches: self.arm64_branches,
            sha256: self.hashes.get(self.index as usize).copied(),
        };
        self.comp_off = self.comp_off.checked_add(block.comp_len)?;
        self.raw_off = self.raw_off.checked_add(block.raw_len)?;
        self.index += 1;
        Some(block)
    }
}

/// Convert B/BL displacements to absolute word indices for compression, or
/// back to displacements after decompression. The opcode stays intact, so
/// this also round-trips matching words in data and ignores any trailing bytes.
pub fn arm64_branches(block: &mut [u8], raw_off: usize, encode: bool) {
    const IMM26: u32 = 0x03ff_ffff;
    for (i, bytes) in block.chunks_exact_mut(4).enumerate() {
        let word = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if word & 0x7c00_0000 == 0x1400_0000 {
            let pc = ((raw_off / 4) + i) as u32;
            let target = if encode { word.wrapping_add(pc) } else { word.wrapping_sub(pc) };
            bytes.copy_from_slice(&((word & !IMM26) | (target & IMM26)).to_le_bytes());
        }
    }
}

/// Verify and decode one block from the available container prefix into its exact output slice.
pub fn decode_block(e: &BlockEntry, src: &[u8], dst: &mut [u8]) -> Result<(), Lz4BootError> {
    let end = e.comp_off.checked_add(e.comp_len).ok_or(Lz4BootError::InvalidBlockTable)?;
    let block_src = src.get(e.comp_off..end).ok_or(Lz4BootError::Truncated)?;
    decode_stored_block(e, block_src, dst)
}

/// Verify and decode the exact stored bytes of one block. Publish `dst` only on success.
pub fn decode_stored_block(e: &BlockEntry, stored: &[u8], dst: &mut [u8]) -> Result<(), Lz4BootError> {
    if stored.len() < e.comp_len { return Err(Lz4BootError::Truncated); }
    if dst.len() < e.raw_len { return Err(Lz4BootError::OutputBufferTooSmall); }
    if stored.len() != e.comp_len || dst.len() != e.raw_len || (e.raw && e.comp_len != e.raw_len) {
        return Err(Lz4BootError::InvalidBlockTable);
    }
    if crc32_ieee(stored) != e.crc {
        return Err(Lz4BootError::BlockCrcMismatch { block: e.index });
    }
    if e.raw {
        dst.copy_from_slice(stored);
    } else if decompress_lz4_block(stored, dst) != Ok(e.raw_len) {
        return Err(Lz4BootError::CorruptBlock { block: e.index });
    } else if e.arm64_branches {
        arm64_branches(dst, e.raw_off, false);
    }
    if e.sha256.is_some_and(|sha| Sha256::digest(dst) != sha) {
        return Err(Lz4BootError::BlockSha256Mismatch { block: e.index });
    }
    Ok(())
}

/// Full container decode + per-block CRC-32 + optional full uncompressed SHA-256 verification.
///
/// Header CRC-32, block CRC-32 and any block SHA-256 digests are always verified.
/// `verify_sha256` controls the additional full-payload hash check.
pub fn decompress_image_with_options(
    src: &[u8],
    dst: &mut [u8],
    max_uncompressed: u64,
    verify_sha256: bool,
) -> Result<(Lz4BootHeader, usize), Lz4BootError> {
    let hdr = parse_header(src, max_uncompressed)?;
    let out_len = usize::try_from(hdr.uncompressed_len).map_err(|_| Lz4BootError::OutputTooLarge)?;
    if dst.len() < out_len {
        return Err(Lz4BootError::OutputBufferTooSmall);
    }

    let mut sha = if verify_sha256 { Some(Sha256::new()) } else { None };
    for e in blocks(src, &hdr) {
        let block_dst = &mut dst[e.raw_off..e.raw_off + e.raw_len];
        decode_block(&e, src, block_dst)?;
        if let Some(ref mut hasher) = sha {
            hasher.update(block_dst);
        }
    }

    if let Some(hasher) = sha {
        if hasher.finalize() != hdr.payload_sha256 {
            return Err(Lz4BootError::Sha256Mismatch);
        }
    }

    Ok((hdr, out_len))
}

/// Full container decode + per-block CRC-32 + full uncompressed SHA-256 verification.
/// Writes exactly `hdr.uncompressed_len as usize` bytes into `dst[..n]` and returns `Ok((hdr, n))`.
pub fn decompress_image(
    src: &[u8],
    dst: &mut [u8],
    max_uncompressed: u64,
) -> Result<(Lz4BootHeader, usize), Lz4BootError> {
    decompress_image_with_options(src, dst, max_uncompressed, true)
}

/// Restore an image that may be packed, and release the packed copy. Bytes without the magic are
/// a plain image. A container that fails any check is an error, never a plain image.
#[cfg(any(test, feature = "alloc"))]
pub fn unpack(image: Vec<u8>, max_uncompressed: u64) -> Result<Vec<u8>, Lz4BootError> {
    if !is_mkplz4(&image) {
        return Ok(image);
    }
    let hdr = parse_header(&image, max_uncompressed)?;
    let mut raw = zeroed(hdr.uncompressed_len as usize)?;
    decompress_image(&image, &mut raw, max_uncompressed)?;
    Ok(raw)
}

#[cfg(any(test, feature = "alloc"))]
fn zeroed(len: usize) -> Result<Vec<u8>, Lz4BootError> {
    let mut out = Vec::new();
    out.try_reserve_exact(len).map_err(|_| Lz4BootError::OutOfMemory)?;
    out.resize(len, 0);
    Ok(out)
}

/// Write a container. `compress` gets each block, after any branch filter. A block it declines or
/// does not shrink is stored raw. `extra_flags` adds to the required digests.
#[cfg(any(test, feature = "alloc"))]
pub fn encode_image(raw: &[u8], block_size: u32, extra_flags: u32, mut compress: impl FnMut(&[u8]) -> Option<Vec<u8>>) -> Vec<u8> {
    assert!(
        block_size.is_power_of_two() && (MKPLZ4_MIN_BLOCK_SIZE..=MKPLZ4_MAX_BLOCK_SIZE).contains(&block_size),
        "invalid MKPLZ401 block_size {block_size}"
    );
    const ALLOWED_EXTRA: u32 = MKPLZ4_FLAG_SHA256 | MKPLZ4_FLAG_BLOCK_CRC | MKPLZ4_FLAG_ARM64_BRANCHES | MKPLZ4_FLAG_BLOCK_SHA256;
    assert!(extra_flags & !ALLOWED_EXTRA == 0, "unknown MKPLZ401 flags {extra_flags:#x}");
    let bs = block_size as usize;
    let hdr = Lz4BootHeader {
        version: MKPLZ4_VERSION,
        flags: REQUIRED_FLAGS | extra_flags,
        uncompressed_len: raw.len() as u64,
        block_size,
        block_count: raw.len().div_ceil(bs) as u32,
        payload_sha256: Sha256::digest(raw),
    };
    let mut head = [0; MKPLZ4_HEADER_LEN];
    hdr.write_to(&mut head);
    let mut out = head.to_vec();
    let mut data = Vec::new();
    let mut filtered = Vec::new();
    for (index, chunk) in raw.chunks(bs).enumerate() {
        let input = if extra_flags & MKPLZ4_FLAG_ARM64_BRANCHES != 0 {
            filtered.clear();
            filtered.extend_from_slice(chunk);
            arm64_branches(&mut filtered, index * bs, true);
            &filtered
        } else {
            chunk
        };
        let packed = compress(input).filter(|p| !p.is_empty() && p.len() < chunk.len());
        let (stored, flag) = packed.as_deref().map_or((chunk, MKPLZ4_COMP_RAW_BIT), |p| (p, 0));
        out.extend_from_slice(&encode_block_entry(stored.len() as u32 | flag, chunk.len() as u32, crc32_ieee(stored)));
        data.extend_from_slice(stored);
    }
    if extra_flags & MKPLZ4_FLAG_BLOCK_SHA256 != 0 {
        for chunk in raw.chunks(bs) {
            out.extend_from_slice(&Sha256::digest(chunk));
        }
    }
    out.extend_from_slice(&data);
    out
}

/// Pack an image that is written once and booted many times: plain LZ4 without a filter, the
/// smallest parse, checked by the boot reader before it is returned.
#[cfg(any(test, feature = "alloc"))]
pub fn pack(raw: &[u8]) -> Result<Vec<u8>, Lz4BootError> {
    let mut packer = relax_pool_wire::frame::Lz4Optimal::default();
    let image = encode_image(raw, MKPLZ4_DEFAULT_BLOCK_SIZE, 0, |block| {
        let mut out = Vec::new();
        packer.encode(block, &[], &mut out).ok().map(|_| out)
    });
    let mut check = zeroed(raw.len())?;
    decompress_image(&image, &mut check, raw.len() as u64)?;
    if check != raw { return Err(Lz4BootError::Sha256Mismatch); }
    Ok(image)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    #[test]
    fn elf_page_runs_cover_only_authenticated_bytes_at_both_granules() {
        use crate::{abi::{PAL_PROT_EXEC, PAL_PROT_READ}, elf::{ElfSegment, PF_R, PF_W, PF_X}};
        let b = ELF_MERKLE_BLOCK_SIZE as u64;
        for page in [4096, 16384] {
            let mut s = ElfSegment { vaddr: 2 * b + 5, offset: b + 5, filesz: b * 2 + 13, memsz: b * 4,
                flags: PF_R | PF_X, ..Default::default() };
            for i in 0..b / page {
                let run = elf_page_run(&s, 2 * b + i * page, page).unwrap();
                assert_eq!(run.pages, 2 * b..3 * b);
                assert_eq!(run.blocks, 1..2);
                assert_eq!(run.prot, PAL_PROT_READ | PAL_PROT_EXEC);
            }
            s.flags = PF_R;
            let tail = elf_page_run(&s, 4 * b, page).unwrap();
            assert_eq!(tail.pages, 4 * b..4 * b + page);
            assert_eq!(tail.blocks, 3..4);
            assert_eq!(tail.prot, PAL_PROT_READ);
            assert_eq!(elf_page_run(&s, 4 * b + page, page), None);
            assert_eq!(elf_page_run(&s, 2 * b - 1, page), None);
            s.offset += 1;
            let split = elf_page_run(&s, 3 * b - 1, page).unwrap();
            assert_eq!(split.blocks, 1..3);
            assert_eq!(split.pages, 2 * b..4 * b - page);
            assert_eq!(elf_page_run(&s, 2 * b, page).unwrap().pages, 2 * b..3 * b - page);
            assert_eq!(elf_page_run(&s, 3 * b, page).unwrap().pages, 3 * b..4 * b - page);
            for flags in [PF_R | PF_W, PF_W | PF_X] {
                s.flags = flags;
                assert_eq!(elf_page_run(&s, s.vaddr, page), None);
            }
        }
    }

    #[test]
    fn skewed_segment_faults_restore_exact_bytes_including_partial_last_leaf() {
        use crate::elf::{ElfSegment, PF_R};
        let b = ELF_MERKLE_BLOCK_SIZE;
        let elf = synthetic_elf(2 * b + 15);
        let seg = ElfSegment { vaddr: (2 * b + 11) as u64, offset: (b - 12) as u64, filesz: (b + 27) as u64,
            memsz: (b * 2) as u64, flags: PF_R, ..Default::default() };
        let packed = test_encode_with_flags(&elf, b as u32, REQUIRED_FLAGS | MKPLZ4_FLAG_ARM64_BRANCHES | MKPLZ4_FLAG_BLOCK_SHA256);
        let hdr = parse_header(&packed, elf.len() as u64).unwrap();
        let table: Vec<_> = blocks(&packed, &hdr).collect();
        for page in [4096, 16384] {
            let base = seg.aligned_vaddr(page);
            let end = (seg.vaddr + seg.filesz).next_multiple_of(page);
            for fault in (base..end).step_by(page as usize) {
                let run = elf_page_run(&seg, fault, page).unwrap();
                assert!(run.pages.contains(&fault));
                let origin = run.blocks.start * b;
                let mut bytes = vec![0; (run.blocks.end * b).min(elf.len()) - origin];
                for e in &table[run.blocks] {
                    let dst = &mut bytes[e.raw_off - origin..][..e.raw_len];
                    decode_stored_block(e, &packed[e.comp_off..][..e.comp_len], dst).unwrap();
                }
                for va in run.pages.step_by(page as usize) {
                    let (head, src) = elf_page_bytes(&seg, va, page, origin as u64, &bytes).unwrap();
                    let from = (b - 12) + va.saturating_sub(seg.vaddr) as usize;
                    assert_eq!(head, if va == base { 11 } else { 0 });
                    assert_eq!(src, &elf[from..(from + page as usize - head).min(elf.len())]);
                }
            }
        }
    }

    /// Minimal safe LZ4 block compressor for host unit tests inside zero-dependency `makepad-os-core`.
    fn test_compress_lz4_block(input: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(input.len() + input.len() / 255 + 16);
        if input.is_empty() {
            out.push(0);
            return out;
        }
        if input.len() < 13 {
            emit_literals(&mut out, input, 0);
            return out;
        }

        const HASH_BITS: usize = 14;
        const HASH_SIZE: usize = 1 << HASH_BITS;
        let mut table = vec![u32::MAX; HASH_SIZE];
        let hash4 = |data: &[u8], p: usize| -> usize {
            let v = u32::from_le_bytes([data[p], data[p + 1], data[p + 2], data[p + 3]]);
            ((v.wrapping_mul(2_654_435_761)) >> (32 - HASH_BITS)) as usize
        };

        let mf_limit = input.len() - 12;
        let match_limit = input.len() - 5;
        let mut anchor = 0usize;
        let mut pos = 0usize;

        while pos <= mf_limit {
            let h = hash4(input, pos);
            let cand = table[h];
            table[h] = pos as u32;

            if cand != u32::MAX {
                let mpos = cand as usize;
                let offset = pos - mpos;
                if offset > 0 && offset <= 65_535 && input[mpos..mpos + 4] == input[pos..pos + 4] {
                    let mut mlen = 4usize;
                    while pos + mlen < match_limit && input[mpos + mlen] == input[pos + mlen] {
                        mlen += 1;
                    }
                    let lit = &input[anchor..pos];
                    let match_code = mlen - 4;
                    let tok_lit = lit.len().min(15);
                    let tok_mat = match_code.min(15);
                    out.push(((tok_lit << 4) | tok_mat) as u8);
                    push_extra_len(&mut out, lit.len());
                    out.extend_from_slice(lit);
                    out.extend_from_slice(&(offset as u16).to_le_bytes());
                    push_extra_len(&mut out, match_code);
                    pos += mlen;
                    anchor = pos;
                    continue;
                }
            }
            pos += 1;
        }

        emit_literals(&mut out, &input[anchor..], 0);
        out
    }

    fn push_extra_len(out: &mut Vec<u8>, len: usize) {
        if len < 15 {
            return;
        }
        let mut rem = len - 15;
        while rem >= 255 {
            out.push(255);
            rem -= 255;
        }
        out.push(rem as u8);
    }

    fn emit_literals(out: &mut Vec<u8>, lit: &[u8], match_nibble: u8) {
        let tok_lit = lit.len().min(15) as u8;
        out.push((tok_lit << 4) | (match_nibble & 0x0F));
        push_extra_len(out, lit.len());
        out.extend_from_slice(lit);
    }

    /// Packs a full `MKPLZ401` container using the test compressor (with raw fallback).
    pub(crate) fn test_encode_container(raw: &[u8], block_size: u32) -> Vec<u8> {
        test_encode_with_flags(raw, block_size, REQUIRED_FLAGS)
    }

    fn test_encode_with_flags(raw: &[u8], block_size: u32, flags: u32) -> Vec<u8> {
        encode_image(raw, block_size, flags & !REQUIRED_FLAGS, |block| Some(test_compress_lz4_block(block)))
    }

    fn synthetic_elf(size: usize) -> Vec<u8> {
        let mut buf = vec![0u8; size];
        // ELF header + repetitive x86_64 code/rodata patterns + occasional high-entropy tables.
        if size >= 4 {
            buf[..4].copy_from_slice(b"\x7FELF");
        }
        let pattern: &[u8] = b"\x55\x48\x89\xe5\x48\x83\xec\x20\x48\x8b\x45\xf8\x48\x89\xc7\xe8\x00\x00\x00\x00\x48\x83\xc4\x20\x5d\xc3\x90\x90\x0f\x1f\x40\x00";
        let mut i = 64usize;
        let mut seq = 0u32;
        while i < size {
            let rem = size - i;
            if seq % 11 == 0 {
                // Zero-filled .bss/padding run.
                let n = rem.min(256);
                i += n;
            } else if seq % 7 == 0 {
                // Slightly varied literals.
                let n = rem.min(48);
                for k in 0..n {
                    buf[i + k] = ((seq.wrapping_mul(31) + k as u32 * 17) ^ (k as u32 >> 1)) as u8;
                }
                i += n;
            } else {
                let n = rem.min(pattern.len());
                buf[i..i + n].copy_from_slice(&pattern[..n]);
                if n >= 20 {
                    buf[i + 16] = (seq & 0xFF) as u8;
                }
                i += n;
            }
            seq = seq.wrapping_add(1);
        }
        buf
    }

    #[test]
    fn lz4_boot_roundtrip_empty_and_small() {
        let sizes = [0usize, 1, 13, 4096, MKPLZ4_DEFAULT_BLOCK_SIZE as usize + 1];
        for &sz in &sizes {
            let mut raw = vec![0u8; sz];
            for (i, b) in raw.iter_mut().enumerate() {
                *b = if i % 32 < 24 { (i % 7) as u8 } else { ((i * 37) & 0xFF) as u8 };
            }
            let packed = test_encode_container(&raw, MKPLZ4_DEFAULT_BLOCK_SIZE);
            assert!(is_mkplz4(&packed));
            let mut out = vec![0xAAu8; sz];
            let (hdr, written) = decompress_image(&packed, &mut out, 64 << 20).expect("roundtrip decode");
            assert_eq!(written, sz);
            assert_eq!(hdr.uncompressed_len, sz as u64);
            assert_eq!(hdr.payload_sha256, Sha256::digest(&raw));
            assert_eq!(out, raw, "mismatch at payload size {sz}");
        }
    }

    /// Headers of the two guest kernels before a compressible body and an incompressible tail.
    fn guest_kernels() -> [Vec<u8>; 2] {
        let block = MKPLZ4_DEFAULT_BLOCK_SIZE as usize;
        let mut elf = synthetic_elf(2 * block);
        let mut x = 0x9E37_79B9u32;
        for _ in 0..block + 77 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            elf.push(x as u8);
        }
        let mut arm = elf.clone();
        let header = crate::arm64::ImageHeader { code0: 0, text_offset: 0, image_size: 1 << 20, flags: 0xa };
        arm[..crate::arm64::IMAGE_HEADER_LEN].copy_from_slice(&header.encode());
        [elf, arm]
    }

    #[test]
    fn guest_kernels_pack_without_filters_and_keep_incompressible_blocks_raw() {
        for raw in guest_kernels() {
            let packed = pack(&raw).unwrap();
            assert!(packed.len() < raw.len());
            let hdr = parse_header(&packed, raw.len() as u64).unwrap();
            assert_eq!((hdr.flags, hdr.block_size, hdr.block_count), (REQUIRED_FLAGS, MKPLZ4_DEFAULT_BLOCK_SIZE, 4));
            assert_eq!(blocks(&packed, &hdr).map(|b| b.raw).collect::<Vec<_>>(), [false, false, true, true]);
            assert_eq!(unpack(packed.clone(), raw.len() as u64).unwrap(), raw);
            assert_eq!(unpack(packed, raw.len() as u64 - 1), Err(Lz4BootError::OutputTooLarge));
            // A plain kernel passes through, whatever the limit for restored bytes.
            assert_eq!(unpack(raw.clone(), 0).unwrap(), raw);
        }
    }

    #[test]
    fn a_damaged_container_is_never_a_plain_image() {
        let raw = &guest_kernels()[0];
        let good = pack(raw).unwrap();
        let limit = raw.len() as u64;
        let bad = |edit: &dyn Fn(&mut Vec<u8>)| {
            let mut image = good.clone();
            edit(&mut image);
            unpack(image, limit).unwrap_err()
        };
        let reseal = |image: &mut Vec<u8>| {
            let crc = crc32_ieee(&image[..64]);
            image[64..68].copy_from_slice(&crc.to_le_bytes());
        };
        for len in [8, MKPLZ4_HEADER_LEN - 1, MKPLZ4_HEADER_LEN, MKPLZ4_HEADER_LEN + 47, good.len() - 1] {
            assert_eq!(bad(&|i| i.truncate(len)), Lz4BootError::Truncated, "{len}");
        }
        assert_eq!(bad(&|i| i.push(0)), Lz4BootError::InvalidBlockTable);
        assert_eq!(bad(&|i| i[20] ^= 1), Lz4BootError::HeaderCrcMismatch);
        assert_eq!(bad(&|i| *i.last_mut().unwrap() ^= 1), Lz4BootError::BlockCrcMismatch { block: 3 });
        for flags in [0, MKPLZ4_FLAG_SHA256, REQUIRED_FLAGS | 1 << 4] {
            assert_eq!(bad(&|i| { i[12..16].copy_from_slice(&flags.to_le_bytes()); reseal(i); }), Lz4BootError::BadFlags);
        }
        assert_eq!(bad(&|i| { i[8] = 2; reseal(i); }), Lz4BootError::BadVersion);
        assert_eq!(bad(&|i| { i[40] ^= 1; reseal(i); }), Lz4BootError::Sha256Mismatch);
    }

    #[test]
    fn lz4_boot_rle_overlapping_offsets() {
        for &offset in &[1usize, 2, 3, 4, 7, 8, 15] {
            for &extra in &[0usize, 1, 5, 17, 131] {
                let match_len = offset * 12 + extra;
                assert!(match_len > offset * 10);
                // Seed bytes of length `offset`, then an overlapping match of `match_len`, then 5 trailing literals.
                let seed: Vec<u8> = (0..offset).map(|i| 0x41 + (i as u8)).collect();
                let tail = b"END!!";

                let mut expected = Vec::with_capacity(offset + match_len + tail.len());
                expected.extend_from_slice(&seed);
                for i in 0..match_len {
                    expected.push(seed[i % offset]);
                }
                expected.extend_from_slice(tail);

                // Hand-encode a single valid LZ4 block containing the exact overlapping match.
                let mut blk = Vec::new();
                let match_code = match_len - 4;
                let tok = ((offset.min(15) << 4) | match_code.min(15)) as u8;
                blk.push(tok);
                push_extra_len(&mut blk, offset);
                blk.extend_from_slice(&seed);
                blk.extend_from_slice(&(offset as u16).to_le_bytes());
                push_extra_len(&mut blk, match_code);
                emit_literals(&mut blk, tail, 0);

                // Direct block decode test.
                let mut out = vec![0u8; expected.len()];
                let written = decompress_lz4_block(&blk, &mut out).expect("overlapping match block");
                assert_eq!(written, expected.len());
                assert_eq!(out, expected, "offset={offset} match_len={match_len}");

                // Also wrap inside a full MKPLZ401 container to verify CRC + SHA-256 end-to-end.
                let hdr = Lz4BootHeader {
                    version: MKPLZ4_VERSION,
                    flags: REQUIRED_FLAGS,
                    uncompressed_len: expected.len() as u64,
                    block_size: MKPLZ4_DEFAULT_BLOCK_SIZE,
                    block_count: 1,
                    payload_sha256: Sha256::digest(&expected),
                };
                let mut container = Vec::new();
                let mut hb = [0u8; MKPLZ4_HEADER_LEN];
                hdr.write_to(&mut hb);
                container.extend_from_slice(&hb);
                container.extend_from_slice(&encode_block_entry(
                    blk.len() as u32,
                    expected.len() as u32,
                    crc32_ieee(&blk),
                ));
                container.extend_from_slice(&blk);

                let mut out2 = vec![0u8; expected.len()];
                let (_, n2) = decompress_image(&container, &mut out2, 1 << 20).expect("container rle");
                assert_eq!(n2, expected.len());
                assert_eq!(out2, expected);
            }
        }
    }

    #[test]
    fn blocks_decode_equals_decompress_image() {
        let bs = MKPLZ4_MIN_BLOCK_SIZE;
        let mut raw = vec![0x7f; bs as usize];
        raw.extend_from_slice(b"tail");
        let src = test_encode_container(&raw, bs);
        let table_end = MKPLZ4_HEADER_LEN + 2 * MKPLZ4_BLOCK_ENTRY_LEN;
        let prefix = &src[..table_end];
        let limit = raw.len() as u64;
        let hdr = parse_header_prefix(prefix, src.len(), limit).unwrap();
        let record_crc = crc32_ieee(&src);
        assert_eq!(declared_crc32(prefix, &hdr), Some(record_crc));
        assert_eq!(parse_header_prefix(&prefix[..table_end - 1], src.len(), limit), Err(Lz4BootError::Truncated));
        assert_eq!(parse_header_prefix(prefix, src.len() - 1, limit), Err(Lz4BootError::Truncated));
        assert_eq!(parse_header_prefix(prefix, src.len() + 1, limit), Err(Lz4BootError::InvalidBlockTable));
        let mut reference = vec![0; raw.len()];
        assert_eq!(decompress_image(&src, &mut reference, limit), Ok((hdr, raw.len())));
        let mut streamed = vec![0; raw.len()];
        let mut entries = blocks(prefix, &hdr);
        let first = entries.next().unwrap();
        let last = entries.next().unwrap();
        assert_eq!(entries.next(), None);
        assert_eq!((first.index, first.comp_off, first.raw_off, first.raw, first.raw_len), (0, table_end, 0, false, bs as usize));
        assert_eq!((last.index, last.comp_off, last.raw_off, last.raw, last.raw_len), (1, table_end + first.comp_len, bs as usize, true, 4));
        for e in [first, last] {
            let dst = &mut streamed[e.raw_off..e.raw_off + e.raw_len];
            let end = e.comp_off + e.comp_len;
            assert_eq!(decode_block(&e, &src[..end - 1], dst), Err(Lz4BootError::Truncated));
            decode_block(&e, &src[..end], dst).unwrap();
        }
        assert_eq!(decode_block(&last, &src, &mut [0; 3]), Err(Lz4BootError::OutputBufferTooSmall));
        assert_eq!(decode_block(&last, &src, &mut [0; 5]), Err(Lz4BootError::InvalidBlockTable));
        assert_eq!(decode_block(&BlockEntry { comp_off: usize::MAX, ..last }, &src, &mut [0; 4]),
            Err(Lz4BootError::InvalidBlockTable));
        assert_eq!(streamed, reference);
        assert_eq!(streamed, raw);
    }

    #[test]
    fn elf_identity_binds_domain_length_leaf_size_and_order() {
        let bs = ELF_MERKLE_BLOCK_SIZE as u32;
        assert_eq!(elf_merkle_from_table(0, bs, &[]), Some(elf_merkle_sha256(&[])));
        let elf = synthetic_elf(65537);
        let hashes = [Sha256::digest(&elf[..65536]), Sha256::digest(&elf[65536..])];
        let mut bytes = b"MKPLZ4_MERKLE_V1".to_vec();
        bytes.extend_from_slice(&65537u64.to_le_bytes());
        bytes.extend_from_slice(&65536u32.to_le_bytes());
        bytes.extend_from_slice(hashes.as_flattened());
        let root = Sha256::digest(&bytes);
        assert_eq!(elf_merkle_sha256(&elf), root);
        assert_eq!(elf_merkle_from_table(65537, bs, &hashes), Some(root));
        assert_eq!(elf_merkle_from_table(65537, bs / 2, &hashes), None);
        assert_eq!(elf_merkle_from_table(65537, bs, &hashes[..1]), None);
        assert_eq!(elf_merkle_from_table(65536, bs, &hashes), None);
        assert_ne!(elf_merkle_from_table(65538, bs, &hashes).unwrap(), root);
    }

    #[test]
    fn hot_prefix_verifies_each_leaf_and_keeps_the_complete_elf_identity() {
        use crate::elf::{ElfSegment, PF_R, PF_W, PF_X};
        let b = ELF_MERKLE_BLOCK_SIZE;
        let mut elf = synthetic_elf(4 * b + 37);
        for offset in [b, 2 * b, 3 * b] {
            elf[offset..offset + 4].copy_from_slice(&0x9400_0123u32.to_le_bytes());
        }
        let flags = REQUIRED_FLAGS | MKPLZ4_FLAG_ARM64_BRANCHES | MKPLZ4_FLAG_BLOCK_SHA256;
        let src = test_encode_with_flags(&elf, b as u32, flags);
        let len = elf.len() as u64;
        let table = &src[..prefix_len(&src, len).unwrap()];
        let hdr = parse_header_prefix(table, src.len(), len).unwrap();
        let hashes = block_hashes(table, &hdr).unwrap();
        assert_eq!(declared_crc32(table, &hdr), Some(crc32_ieee(&src)));
        assert_eq!(elf_merkle_from_table(len, hdr.block_size, hashes), Some(elf_merkle_sha256(&elf)));
        let first = blocks(table, &hdr).next().unwrap();
        let mut out = vec![0; b];
        decode_block(&first, &src[..first.comp_off + first.comp_len], &mut out).unwrap();

        let text = ElfSegment { flags: PF_MAKEPAD_HOT | PF_R | PF_X, offset: b as u64, filesz: (2 * b) as u64,
            memsz: (2 * b) as u64, ..Default::default() };
        let data = ElfSegment { flags: PF_MAKEPAD_HOT | PF_R | PF_W, offset: (3 * b) as u64, filesz: 7, ..text };
        let cold = ElfSegment { flags: PF_R, offset: (4 * b) as u64, filesz: 37, ..text };
        let hot = elf_hot_prefix(table, &hdr, &[text, data, cold]).unwrap();
        assert_eq!((hot.blocks, hot.raw_len), (4, 4 * b));
        assert_eq!(hot.stored_len, blocks(table, &hdr).last().unwrap().comp_off);
        let stored = &src[..hot.stored_len];
        out.resize(hot.raw_len, 0);
        let mut visited = [true, false, false, false];
        for lane in 0..2 {
            for entry in preload_blocks(table, &hdr, Some(hot)).skip(lane).step_by(2) {
                assert!(!core::mem::replace(&mut visited[entry.index as usize], true));
                let dst = &mut out[entry.raw_off..][..entry.raw_len];
                decode_block(&entry, &stored[..entry.comp_off + entry.comp_len], dst).unwrap();
            }
        }
        assert_eq!(visited, [true; 4]);
        assert_eq!(out, &elf[..hot.raw_len]);
        for mut entry in blocks(table, &hdr).take(hot.blocks) {
            // Even with a correct stored CRC, every restored block needs its own leaf.
            entry.sha256.as_mut().unwrap()[0] ^= 1;
            let dst = &mut out[entry.raw_off..][..entry.raw_len];
            assert_eq!(decode_block(&entry, stored, dst), Err(Lz4BootError::BlockSha256Mismatch { block: entry.index }));
        }
        let unmarked = elf_hot_prefix(table, &hdr, &[cold]).unwrap();
        assert_eq!(unmarked.blocks, 1);
        assert_eq!(preload_blocks(table, &hdr, Some(unmarked)).count(), 0);
        assert!(preload_blocks(table, &hdr, None).eq(blocks(table, &hdr)));
        let marked_tail = ElfSegment { flags: PF_MAKEPAD_HOT | PF_R, ..cold };
        let full = elf_hot_prefix(table, &hdr, &[marked_tail]).unwrap();
        assert_eq!((full.raw_len, full.stored_len), (elf.len(), src.len()));
        assert_eq!(elf_hot_prefix(table, &hdr, &[ElfSegment { filesz: 38, ..marked_tail }]), None);
    }

    #[test]
    fn arm64_leaf_hashes_cover_restored_bytes_and_raw_tail() {
        let bs = ELF_MERKLE_BLOCK_SIZE as u32;
        let flags = REQUIRED_FLAGS | MKPLZ4_FLAG_ARM64_BRANCHES;
        let mut elf = Vec::new();
        for i in 0..bs / 2 {
            let bl = 0x9400_0000 | (5u32.wrapping_sub(i) & 0x03ff_ffff);
            elf.extend_from_slice(&bl.to_le_bytes());
        }
        elf.extend_from_slice(&[0x01, 0x02, 0x03, 0x14, 0xab]);
        let limit = elf.len() as u64;
        let mut dst = vec![0; elf.len()];
        let legacy = test_encode_with_flags(&elf, bs, flags);
        let (old, _) = decompress_image(&legacy, &mut dst, limit).unwrap();
        assert_eq!(dst, elf);
        assert_eq!(block_hashes(&legacy, &old), None);
        let src = test_encode_with_flags(&elf, bs, flags | MKPLZ4_FLAG_BLOCK_SHA256);
        let header = &src[..MKPLZ4_HEADER_LEN];
        let start = MKPLZ4_HEADER_LEN + 3 * MKPLZ4_BLOCK_ENTRY_LEN;
        let end = prefix_len(header, limit).unwrap();
        assert_eq!(end, start + 3 * 32);
        assert_eq!(prefix_len(header, limit - 1), Err(Lz4BootError::OutputTooLarge));
        let prefix = &src[..end];
        let hdr = parse_header_prefix(prefix, src.len(), limit).unwrap();
        let record_crc = crc32_ieee(&src);
        assert_eq!(declared_crc32(prefix, &hdr), Some(record_crc));
        assert_eq!(parse_header_prefix(&src[..end - 1], src.len(), limit), Err(Lz4BootError::Truncated));
        assert_eq!(blocks(&src[..end - 1], &hdr).next(), None);
        assert_eq!(hdr.payload_sha256, old.payload_sha256);
        let hashes = block_hashes(prefix, &hdr).unwrap();
        let root = elf_merkle_sha256(&elf);
        assert_eq!(elf_merkle_from_table(limit, bs, hashes), Some(root));
        dst.fill(0);
        for e in blocks(prefix, &hdr) {
            let stored = &src[e.comp_off..e.comp_off + e.comp_len];
            let out = &mut dst[e.raw_off..e.raw_off + e.raw_len];
            assert_eq!(e.raw, e.index == 2);
            assert_eq!(e.sha256, Some(hashes[e.index as usize]));
            assert_eq!(decode_stored_block(&e, &stored[1..], out), Err(Lz4BootError::Truncated));
            let mut bad = stored.to_vec();
            bad[0] ^= 1;
            assert_eq!(decode_stored_block(&e, &bad, out), Err(Lz4BootError::BlockCrcMismatch { block: e.index }));
            if e.raw {
                let forged = BlockEntry { crc: crc32_ieee(&bad), ..e };
                assert_eq!(decode_stored_block(&forged, &bad, out), Err(Lz4BootError::BlockSha256Mismatch { block: e.index }));
            }
            decode_stored_block(&e, stored, out).unwrap();
        }
        assert_eq!(dst, elf);
        assert_eq!(decompress_image(&src, &mut dst, limit), Ok((hdr, elf.len())));
        assert_eq!(dst, elf);
        let mut bad = src;
        for i in start..end {
            bad[i] ^= 1;
            let changed = block_hashes(&bad, &hdr).unwrap();
            assert_ne!(declared_crc32(&bad[..end], &hdr), Some(record_crc));
            assert_ne!(elf_merkle_from_table(limit, bs, changed).unwrap(), root);
            bad[i] ^= 1;
        }
        bad[start + 32] ^= 1;
        assert_eq!(decompress_image_with_options(&bad, &mut dst, limit, false),
            Err(Lz4BootError::BlockSha256Mismatch { block: 1 }));
    }

    #[test]
    fn lz4_boot_incompressible_raw_block_fallback() {
        // 300 KiB xorshift64* PRNG buffer (> 1 block of 256 KiB).
        let len = 300 * 1024;
        let mut raw = vec![0u8; len];
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        for chunk in raw.chunks_mut(8) {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            let v = x.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes();
            chunk.copy_from_slice(&v[..chunk.len()]);
        }

        let packed = test_encode_container(&raw, MKPLZ4_DEFAULT_BLOCK_SIZE);
        let hdr = parse_header(&packed, 16 << 20).expect("valid header");
        assert_eq!(hdr.block_count, 2);

        // Both incompressible blocks must set MKPLZ4_COMP_RAW_BIT and store exact raw_len (zero expansion).
        for idx in 0..hdr.block_count {
            let entry_off = MKPLZ4_HEADER_LEN + (idx as usize) * MKPLZ4_BLOCK_ENTRY_LEN;
            let comp_field = get_u32_le(&packed, entry_off);
            let raw_len = get_u32_le(&packed, entry_off + 4);
            assert_ne!(comp_field & MKPLZ4_COMP_RAW_BIT, 0, "block {idx} must use raw fallback");
            assert_eq!(comp_field & !MKPLZ4_COMP_RAW_BIT, raw_len, "zero expansion on block {idx}");
        }
        assert_eq!(packed.len(), MKPLZ4_HEADER_LEN + 2 * MKPLZ4_BLOCK_ENTRY_LEN + len);

        let mut out = vec![0u8; len];
        let (_, written) = decompress_image(&packed, &mut out, 16 << 20).expect("decode raw fallback");
        assert_eq!(written, len);
        assert_eq!(out, raw);
    }

    #[test]
    fn arm64_branches_preserve_opcodes_and_wrap_displacements() {
        let mut words = [0x17ff_ffffu32, 0x9400_0001, 0xd65f_03c0].map(u32::to_le_bytes).concat();
        words.extend_from_slice(&[0x97, 0x12, 0x34]);
        let raw = words.clone();
        arm64_branches(&mut words, 16, true);
        assert_eq!(get_u32_le(&words, 0), 0x1400_0003);
        assert_eq!(get_u32_le(&words, 4), 0x9400_0006);
        assert_eq!(&words[8..], &raw[8..]);
        arm64_branches(&mut words, 16, false);
        assert_eq!(words, raw);
    }

    #[test]
    fn lz4_boot_rejects_corrupt_header_crc() {
        let raw = synthetic_elf(32 * 1024);
        let packed = test_encode_container(&raw, MKPLZ4_DEFAULT_BLOCK_SIZE);

        // Flip bits across header payload and header CRC field.
        for &byte_idx in &[8usize, 12, 16, 24, 32, 63, 64, 67] {
            let mut bad = packed.clone();
            bad[byte_idx] ^= 0x01;
            let mut out = vec![0u8; raw.len()];
            assert_eq!(
                decompress_image(&bad, &mut out, 16 << 20),
                Err(Lz4BootError::HeaderCrcMismatch),
                "expected HeaderCrcMismatch when flipping byte {byte_idx}"
            );
        }

        for flags in [MKPLZ4_FLAG_ARM64_BRANCHES, REQUIRED_FLAGS | 0x8000_0000] {
            let mut bad = packed.clone();
            bad[12..16].copy_from_slice(&flags.to_le_bytes());
            let crc = crc32_ieee(&bad[..64]);
            bad[64..68].copy_from_slice(&crc.to_le_bytes());
            assert_eq!(parse_header(&bad, 16 << 20), Err(Lz4BootError::BadFlags));
        }

        // Bad magic.
        let mut bad_magic = packed.clone();
        bad_magic[0] ^= 0xFF;
        assert_eq!(parse_header(&bad_magic, 16 << 20), Err(Lz4BootError::BadMagic));

        // Bad version with recomputed valid header CRC.
        let mut bad_ver = packed.clone();
        bad_ver[8..12].copy_from_slice(&2u32.to_le_bytes());
        let crc = crc32_ieee(&bad_ver[..64]);
        bad_ver[64..68].copy_from_slice(&crc.to_le_bytes());
        assert_eq!(parse_header(&bad_ver, 16 << 20), Err(Lz4BootError::BadVersion));

        // Non-zero reserved field.
        let mut bad_res = packed.clone();
        bad_res[68] = 1;
        assert_eq!(parse_header(&bad_res, 16 << 20), Err(Lz4BootError::BadFlags));

        // Truncated header.
        assert_eq!(parse_header(&packed[..40], 16 << 20), Err(Lz4BootError::Truncated));
    }

    #[test]
    fn lz4_boot_rejects_corrupt_block_crc() {
        let raw = synthetic_elf(MKPLZ4_DEFAULT_BLOCK_SIZE as usize + 65_536);
        let packed = test_encode_container(&raw, MKPLZ4_DEFAULT_BLOCK_SIZE);
        let hdr = parse_header(&packed, 16 << 20).expect("valid header");
        assert_eq!(hdr.block_count, 2);

        let table_end = MKPLZ4_HEADER_LEN + 2 * MKPLZ4_BLOCK_ENTRY_LEN;
        let blk0_len = (get_u32_le(&packed, MKPLZ4_HEADER_LEN) & !MKPLZ4_COMP_RAW_BIT) as usize;

        // Flip a bit in block 0 payload.
        let mut bad0 = packed.clone();
        bad0[table_end + 1] ^= 0x80;
        let mut out = vec![0u8; raw.len()];
        assert_eq!(
            decompress_image(&bad0, &mut out, 16 << 20),
            Err(Lz4BootError::BlockCrcMismatch { block: 0 })
        );

        // Flip a bit in block 1 payload.
        let mut bad1 = packed.clone();
        bad1[table_end + blk0_len + 1] ^= 0x04;
        assert_eq!(
            decompress_image(&bad1, &mut out, 16 << 20),
            Err(Lz4BootError::BlockCrcMismatch { block: 1 })
        );
    }

    #[test]
    fn lz4_boot_rejects_corrupt_sha256() {
        let raw = synthetic_elf(64 * 1024);
        let mut packed = test_encode_container(&raw, MKPLZ4_DEFAULT_BLOCK_SIZE);

        // Flip a bit in payload_sha256 and recompute header_crc32 so header CRC passes.
        packed[32] ^= 0x01;
        let crc = crc32_ieee(&packed[..64]);
        packed[64..68].copy_from_slice(&crc.to_le_bytes());

        let mut out = vec![0u8; raw.len()];
        assert_eq!(
            decompress_image(&packed, &mut out, 16 << 20),
            Err(Lz4BootError::Sha256Mismatch)
        );
        // Fast path with verify_sha256=false succeeds (header + block CRCs are valid).
        assert!(decompress_image_with_options(&packed, &mut out, 16 << 20, false).is_ok());
    }

    #[test]
    fn lz4_boot_rejects_oob_offset_and_zipbomb() {
        // 1. Direct block-level malformed streams.
        let mut out = [0u8; 64];
        // Zero offset after 4 literals.
        assert_eq!(decompress_lz4_block(&[0x40, b'a', b'b', b'c', b'd', 0x00, 0x00], &mut out), Err(()));
        // Offset > out_pos (offset = 5 when out_pos = 4).
        assert_eq!(decompress_lz4_block(&[0x40, b'a', b'b', b'c', b'd', 0x05, 0x00], &mut out), Err(()));
        // Truncated literals.
        assert_eq!(decompress_lz4_block(&[0x50, b'a', b'b'], &mut out), Err(()));
        // Truncated match offset.
        assert_eq!(decompress_lz4_block(&[0x40, b'a', b'b', b'c', b'd', 0x01], &mut out), Err(()));
        // Non-zero match nibble at EOF.
        assert_eq!(decompress_lz4_block(&[0x41, b'a', b'b', b'c', b'd'], &mut out), Err(()));
        // Match length overflows dst.
        let mut tiny = [0u8; 6];
        assert_eq!(decompress_lz4_block(&[0x4F, b'a', b'b', b'c', b'd', 0x01, 0x00, 0x00], &mut tiny), Err(()));

        // 2. Corrupt block inside a container with valid block CRC -> CorruptBlock { block: 0 }.
        let bad_blk = [0x40u8, b'a', b'b', b'c', b'd', 0x09, 0x00]; // OOB offset
        let hdr = Lz4BootHeader {
            version: MKPLZ4_VERSION,
            flags: REQUIRED_FLAGS,
            uncompressed_len: 16,
            block_size: MKPLZ4_DEFAULT_BLOCK_SIZE,
            block_count: 1,
            payload_sha256: [0; 32],
        };
        let mut bad_container = Vec::new();
        let mut hb = [0u8; MKPLZ4_HEADER_LEN];
        hdr.write_to(&mut hb);
        bad_container.extend_from_slice(&hb);
        bad_container.extend_from_slice(&encode_block_entry(bad_blk.len() as u32, 16, crc32_ieee(&bad_blk)));
        bad_container.extend_from_slice(&bad_blk);
        assert_eq!(
            decompress_image(&bad_container, &mut out, 1 << 20),
            Err(Lz4BootError::CorruptBlock { block: 0 })
        );

        // 3. Zip-bomb header (uncompressed_len exceeds max_uncompressed).
        let bomb_hdr = Lz4BootHeader {
            version: MKPLZ4_VERSION,
            flags: REQUIRED_FLAGS,
            uncompressed_len: 1024 << 20, // 1 GiB
            block_size: MKPLZ4_DEFAULT_BLOCK_SIZE,
            block_count: 4096,
            payload_sha256: [0; 32],
        };
        let mut bomb = [0u8; MKPLZ4_HEADER_LEN];
        bomb_hdr.write_to(&mut bomb);
        assert_eq!(parse_header(&bomb, 512 << 20), Err(Lz4BootError::OutputTooLarge));

        // 4. Output buffer too small.
        let small_raw = synthetic_elf(4096);
        let packed = test_encode_container(&small_raw, MKPLZ4_DEFAULT_BLOCK_SIZE);
        let mut too_small = vec![0u8; 4095];
        assert_eq!(
            decompress_image(&packed, &mut too_small, 16 << 20),
            Err(Lz4BootError::OutputBufferTooSmall)
        );

        // 5. Trailing garbage after valid container -> InvalidBlockTable.
        let mut trailing = packed.clone();
        trailing.push(0);
        assert_eq!(parse_header(&trailing, 16 << 20), Err(Lz4BootError::InvalidBlockTable));
    }

    #[test]
    fn lz4_boot_forbid_unsafe() {
        // Cross-check slice-by-4 CRC-32 against abi::crc32_ieee across edge lengths and 64 KiB.
        for len in 0..=129usize {
            let data: Vec<u8> = (0..len).map(|i| ((i * 73 + 19) & 0xFF) as u8).collect();
            assert_eq!(crc32_ieee(&data), crate::abi::crc32_ieee(&data), "crc32 mismatch at len {len}");
        }
        let sample = synthetic_elf(65_537);
        assert_eq!(crc32_ieee(&sample), crate::abi::crc32_ieee(&sample));

        // 16 MiB synthetic ELF decode throughput benchmark (#![forbid(unsafe_code)]).
        let size = 16 * 1024 * 1024;
        let raw = synthetic_elf(size);
        let packed = test_encode_container(&raw, MKPLZ4_DEFAULT_BLOCK_SIZE);
        assert!(packed.len() < raw.len() / 2, "synthetic ELF should compress well ({} -> {})", raw.len(), packed.len());

        let mut out = vec![0u8; size];
        // Warm-up + correctness check (full SHA-256).
        let (hdr, written) = decompress_image(&packed, &mut out, 64 << 20).expect("16 MiB decode");
        assert_eq!(written, size);
        assert_eq!(out, raw);

        // Measure pure LZ4 block decode throughput (without SHA-256 / CRC overhead, then full container with CRC).
        let iters = if cfg!(debug_assertions) { 1 } else { 8 };
        let table_end = MKPLZ4_HEADER_LEN + (hdr.block_count as usize) * MKPLZ4_BLOCK_ENTRY_LEN;

        let t0 = std::time::Instant::now();
        for _ in 0..iters {
            let mut data_pos = table_end;
            let mut out_pos = 0usize;
            for idx in 0..hdr.block_count {
                let off = MKPLZ4_HEADER_LEN + (idx as usize) * MKPLZ4_BLOCK_ENTRY_LEN;
                let comp_field = get_u32_le(&packed, off);
                let raw_len = get_u32_le(&packed, off + 4) as usize;
                let stored_len = (comp_field & !MKPLZ4_COMP_RAW_BIT) as usize;
                let blk_src = &packed[data_pos..data_pos + stored_len];
                data_pos += stored_len;
                let blk_dst = &mut out[out_pos..out_pos + raw_len];
                if comp_field & MKPLZ4_COMP_RAW_BIT != 0 {
                    blk_dst.copy_from_slice(blk_src);
                } else {
                    let n = decompress_lz4_block(blk_src, blk_dst).expect("bench block");
                    assert_eq!(n, raw_len);
                }
                out_pos += raw_len;
            }
        }
        let dt_block = t0.elapsed();
        let block_gbs = ((size * iters) as f64) / dt_block.as_secs_f64() / 1e9;

        let t1 = std::time::Instant::now();
        for _ in 0..iters {
            let (_, n) = decompress_image_with_options(&packed, &mut out, 64 << 20, false).expect("bench container");
            assert_eq!(n, size);
        }
        let dt_container = t1.elapsed();
        let container_gbs = ((size * iters) as f64) / dt_container.as_secs_f64() / 1e9;

        std::eprintln!(
            "lz4_boot 16 MiB synthetic ELF: {} -> {} bytes ({:.2}x), block decode {:.2} GB/s, container+CRC32 {:.2} GB/s",
            raw.len(),
            packed.len(),
            raw.len() as f64 / packed.len() as f64,
            block_gbs,
            container_gbs
        );

        #[cfg(not(debug_assertions))]
        assert!(
            block_gbs >= 1.5,
            "release LZ4 block decode throughput {:.2} GB/s is below 1.5 GB/s gate",
            block_gbs
        );
    }
}
