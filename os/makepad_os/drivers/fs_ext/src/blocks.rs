use crate::inode::{ExtInode, EXTENTS};
use crate::superblock::Superblock;
use alloc::vec::Vec;
use fs_common::binary::{read_u16_le as u16le, read_u32_le as u32le};
use fs_common::cache::BlockCache;
use fs_common::{BlockReader, FsError};

enum BlockMapping {
    Data { phys_block: u64, run_blocks: u64 },
    Hole { run_blocks: u64 },
}

fn extent<B: BlockReader>(
    cache: &mut BlockCache<B>,
    sb: &Superblock,
    inode: &ExtInode,
    logical: u64,
) -> Result<BlockMapping, FsError> {
    let mut limit = 1u64 << 32;
    if logical >= limit {
        return Err(FsError::Corrupt);
    }
    let mut node = &inode.map[..];
    let mut child = Vec::new();
    let mut expected = None;
    loop {
        let count = usize::from(u16le(node, 2)?);
        let capacity = usize::from(u16le(node, 4)?);
        let depth = u16le(node, 6)?;
        if u16le(node, 0)? != 0xf30a
            || count > capacity
            || 12 + capacity * 12 > node.len()
            || depth > 5
            || expected.is_some_and(|d| d != depth)
            || (count == 0 && depth != 0)
        {
            return Err(FsError::Corrupt);
        }
        let mut lo = 0;
        let mut hi = count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if u64::from(u32le(node, 12 + mid * 12)?) <= logical {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo < count {
            limit = limit.min(u64::from(u32le(node, 12 + lo * 12)?));
        }
        let gap = limit.checked_sub(logical).filter(|&n| n != 0).ok_or(FsError::Corrupt)?;
        if lo == 0 {
            return Ok(BlockMapping::Hole { run_blocks: gap });
        }
        let entry = lo * 12;
        if depth == 0 {
            let start = u64::from(u32le(node, entry)?);
            let len = u16le(node, entry + 4)?;
            let unwritten = len > 0x8000;
            let blocks = u64::from(if unwritten { len - 0x8000 } else { len });
            let phys = u64::from(u32le(node, entry + 8)?) | (u64::from(u16le(node, entry + 6)?) << 32);
            if blocks == 0 || start + blocks > limit || phys == 0 || phys + blocks > sb.stats.total_blocks {
                return Err(FsError::Corrupt);
            }
            let delta = logical.checked_sub(start).ok_or(FsError::Corrupt)?;
            if delta >= blocks {
                return Ok(BlockMapping::Hole { run_blocks: gap });
            }
            let run_blocks = blocks - delta;
            return if unwritten {
                Ok(BlockMapping::Hole { run_blocks })
            } else {
                Ok(BlockMapping::Data { phys_block: phys + delta, run_blocks })
            };
        }
        let phys = u64::from(u32le(node, entry + 4)?) | (u64::from(u16le(node, entry + 8)?) << 32);
        expected = Some(depth - 1);
        child.resize(sb.stats.block_size as usize, 0);
        cache.read_meta_at(sb.block_offset(phys)?, &mut child)?;
        node = &child;
    }
}

fn indirect<B: BlockReader>(
    cache: &mut BlockCache<B>,
    sb: &Superblock,
    inode: &ExtInode,
    logical: u64,
    requested: u64,
) -> Result<BlockMapping, FsError> {
    let fanout = sb.stats.block_size / 4;
    let (mut slot, mut index, mut span) = if logical < 12 {
        (logical, 0, 1)
    } else {
        let mut index = logical - 12;
        let mut slot = 12;
        let mut span = fanout;
        while index >= span {
            if slot == 14 {
                return Err(FsError::Corrupt);
            }
            index -= span;
            slot += 1;
            span *= fanout;
        }
        (slot, index, span)
    };
    let mut ptr = u64::from(u32le(&inode.map, slot as usize * 4)?);
    let mut table = None;
    while span > 1 {
        if ptr == 0 {
            return Ok(BlockMapping::Hole { run_blocks: span - index });
        }
        span /= fanout;
        slot = index / span;
        index %= span;
        let base = sb.block_offset(ptr)?;
        table = Some(base);
        let mut word = [0; 4];
        cache.read_meta_at(base + 4 * slot, &mut word)?;
        ptr = u64::from(u32::from_le_bytes(word));
    }
    if ptr == 0 {
        return Ok(BlockMapping::Hole { run_blocks: 1 });
    }
    sb.block_offset(ptr)?;
    // Coalesce adjacent data pointers for direct streaming through BlockCache.
    let mut run_blocks = 1;
    let end = if table.is_some() { fanout } else { 12 };
    while run_blocks < requested && slot + run_blocks < end {
        let offset = 4 * (slot + run_blocks);
        let next = if let Some(base) = table {
            let mut word = [0; 4];
            cache.read_meta_at(base + offset, &mut word)?;
            u32::from_le_bytes(word)
        } else {
            u32le(&inode.map, offset as usize)?
        };
        if u64::from(next) != ptr + run_blocks || u64::from(next) >= sb.stats.total_blocks {
            break;
        }
        run_blocks += 1;
    }
    Ok(BlockMapping::Data { phys_block: ptr, run_blocks })
}

pub(crate) fn read<B: BlockReader>(
    cache: &mut BlockCache<B>,
    sb: &Superblock,
    inode: &ExtInode,
    offset: u64,
    dst: &mut [u8],
) -> Result<usize, FsError> {
    inode.readable()?;
    let size = sb.stats.block_size;
    let len = inode.stat.size.saturating_sub(offset).min(dst.len() as u64) as usize;
    let mut done = 0;
    while done < len {
        let pos = offset + done as u64;
        let logical = pos / size;
        let within = pos % size;
        let mapping = if inode.flags & EXTENTS != 0 {
            extent(cache, sb, inode, logical)?
        } else {
            let last_logical = (offset + len as u64 - 1) / size;
            indirect(cache, sb, inode, logical, last_logical - logical + 1)?
        };
        let (phys, run) = match mapping {
            BlockMapping::Data { phys_block, run_blocks } => (Some(phys_block), run_blocks),
            BlockMapping::Hole { run_blocks } => (None, run_blocks),
        };
        let n = (run * size - within).min((len - done) as u64) as usize;
        let part = &mut dst[done..done + n];
        if let Some(block) = phys {
            cache.read_data_at(sb.block_offset(block)? + within, part)?;
        } else {
            part.fill(0);
        }
        done += n;
    }
    Ok(done)
}
