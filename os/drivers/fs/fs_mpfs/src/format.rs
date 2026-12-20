//! All integers, including numeric key components, are little endian.
use crate::{Error, MpfsBlockDevice, Result};

pub const BLOCK_SIZE: usize = 4096;
pub type Block = [u8; BLOCK_SIZE];
pub(crate) const BS: u64 = BLOCK_SIZE as u64;
pub(crate) const SLOTS: u64 = 4;
pub(crate) const FS: u8 = 1;
pub(crate) const FREE: u8 = 2;
pub(crate) const REFS: u8 = 3;
pub(crate) const SNAPS: u8 = 4;

// Same reflected Castagnoli recurrence as libs/webrtc/src/sctp/chunk.rs.
const fn crc_table() -> [u32; 256] {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut r = i as u32;
        let mut bit = 0;
        while bit < 8 {
            r = (r >> 1) ^ (0x82f6_3b78 & 0u32.wrapping_sub(r & 1));
            bit += 1;
        }
        table[i] = r;
        i += 1;
    }
    table
}

static CRC: [u32; 256] = crc_table();

pub(crate) fn crc32c(bytes: &[u8]) -> u32 {
    let mut r = !0u32;
    for &b in bytes {
        r = (r >> 8) ^ CRC[((r as u8) ^ b) as usize];
    }
    !r
}

pub(crate) fn seal(page: &mut Block, at: usize) {
    page[at..at + 4].fill(0);
    let crc = crc32c(page);
    page[at..at + 4].copy_from_slice(&crc.to_le_bytes());
}

pub(crate) fn verify(page: &mut Block, at: usize) -> Result<()> {
    let expected = int32(page, at)?;
    page[at..at + 4].fill(0);
    ensure(crc32c(page) == expected)
}

pub(crate) fn ensure(ok: bool) -> Result<()> {
    if ok { Ok(()) } else { Err(Error::Corrupt) }
}

pub(crate) fn field<const N: usize>(b: &[u8], at: usize) -> Result<[u8; N]> {
    b.get(at..).and_then(|s| s.get(..N)).and_then(|s| s.try_into().ok()).ok_or(Error::Corrupt)
}

pub(crate) fn int16(b: &[u8], at: usize) -> Result<usize> {
    Ok(u16::from_le_bytes(field(b, at)?) as usize)
}

pub(crate) fn int32(b: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(field(b, at)?))
}

pub(crate) fn int(b: &[u8], at: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(field(b, at)?))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Superblock {
    pub uuid: [u8; 16],
    pub txg: u64,
    pub total_blocks: u64,
    pub used_blocks: u64,
    pub next_ino: u64,
    pub fs_tree_root: u64,
    pub alloc_tree_root: u64,
    pub refcount_tree_root: u64,
    pub snap_tree_root: u64,
    pub label: alloc::string::String,
    pub next_snap: u64,
    pub parent_snap: u64,
}

impl Superblock {
    pub(crate) fn encode(&self) -> Block {
        let mut b = [0; BLOCK_SIZE];
        b[..8].copy_from_slice(b"MPFS0001");
        b[8..12].copy_from_slice(&1u32.to_le_bytes());
        b[12..16].copy_from_slice(&(BLOCK_SIZE as u32).to_le_bytes());
        // 16..20 reserved flags
        b[20..36].copy_from_slice(&self.uuid);
        let numbers = [self.txg, self.total_blocks, self.used_blocks, self.next_ino,
            self.fs_tree_root, self.alloc_tree_root, self.refcount_tree_root, self.snap_tree_root];
        for (dst, n) in b[36..100].chunks_exact_mut(8).zip(numbers) {
            dst.copy_from_slice(&n.to_le_bytes());
        }
        b[100..100 + self.label.len()].copy_from_slice(self.label.as_bytes());
        b[164..172].copy_from_slice(&self.next_snap.to_le_bytes());
        b[172..180].copy_from_slice(&self.parent_snap.to_le_bytes());
        seal(&mut b, BLOCK_SIZE - 4);
        b
    }

    pub(crate) fn slot(dev: &mut impl MpfsBlockDevice, slot: u64) -> Result<Self> {
        let mut b = [0; BLOCK_SIZE];
        dev.read_block(slot, &mut b)?;
        ensure(&b[..8] == b"MPFS0001")?;
        verify(&mut b, BLOCK_SIZE - 4)?;
        ensure(int32(&b, 8)? == 1 && int32(&b, 12)? == BLOCK_SIZE as u32 && int32(&b, 16)? == 0)?;
        let label = core::str::from_utf8(&b[100..164]).map_err(|_| Error::Corrupt)?;
        let sb = Self {
            uuid: field(&b, 20)?, txg: int(&b, 36)?, total_blocks: int(&b, 44)?,
            used_blocks: int(&b, 52)?, next_ino: int(&b, 60)?, fs_tree_root: int(&b, 68)?,
            alloc_tree_root: int(&b, 76)?, refcount_tree_root: int(&b, 84)?,
            snap_tree_root: int(&b, 92)?, label: label.trim_end_matches('\0').into(),
            next_snap: int(&b, 164)?, parent_snap: int(&b, 172)?,
        };
        ensure(sb.txg != 0 && sb.txg & 3 == slot && sb.total_blocks <= dev.block_count()
            && sb.used_blocks <= sb.total_blocks && sb.used_blocks >= SLOTS + 4
            && sb.next_ino > 1 && sb.next_snap > 0 && !sb.label.contains('\0'))?;
        for root in [sb.fs_tree_root, sb.alloc_tree_root, sb.refcount_tree_root, sb.snap_tree_root] {
            ensure((SLOTS..sb.total_blocks).contains(&root))?;
        }
        Ok(sb)
    }
}
