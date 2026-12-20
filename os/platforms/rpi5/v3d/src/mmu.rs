//! Single-level V3D 7.1 translation, GPU card §2. All sizes are bytes.
use alloc::collections::BTreeMap;
use crate::{poll, regs::*, Error, Result, V3dMmio};

pub const PAGE: usize = 4096;
pub const ENTRIES: usize = 1 << 20;
pub const TABLE_SIZE: usize = ENTRIES * 4;
pub const SUPERPAGE: u32 = 1 << 31;
pub const WRITEABLE: u32 = 1 << 29;
pub const VALID: u32 = 1 << 28;

/// Owns a contiguous, page-aligned Normal-NC mapping until dropped. The CPU
/// slices may be used only while the region is idle. No cached aliases.
pub trait Dma {
    fn pa(&self) -> u64;
    fn bytes(&self) -> &[u8];
    fn bytes_mut(&mut self) -> &mut [u8];
}

pub trait V3dPhysAlloc {
    type Block: Dma;
    fn allocate(&mut self, bytes: usize) -> Result<Self::Block>;
}

pub fn pte(pa: u64, writable: bool) -> Result<u32> {
    if pa >= 1 << 40 || pa & 4095 != 0 {
        return Err(Error::InvalidField);
    }
    Ok((pa >> 12) as u32 | VALID | if writable { WRITEABLE } else { 0 })
}

pub fn flush(io: &mut impl V3dMmio) -> Result<()> {
    io.barrier();
    let ctl = poll(io, MMU_CTL, |v| v & TLB_CLEARING == 0)?;
    io.write(MMU_CTL, ctl | TLB_CLEAR);
    io.write(MMUC_CONTROL, MMUC_FLUSH | MMUC_ENABLE);
    poll(io, MMU_CTL, |v| v & TLB_CLEARING == 0)?;
    poll(io, MMUC_CONTROL, |v| v & MMUC_FLUSHING == 0)?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Buffer {
    va: u32,
    len: usize,
}

impl Buffer {
    pub fn va(self) -> u32 { self.va }
    pub fn size(self) -> usize { self.len }
    pub fn mapped_size(self) -> usize { self.len.next_multiple_of(PAGE) }
}

/// Free extents are in pages so the exclusive end fits even at 4 GiB.
pub struct VaSpace {
    free: BTreeMap<u32, u32>,
    used: BTreeMap<u32, usize>,
}

impl Default for VaSpace {
    fn default() -> Self {
        Self { free: BTreeMap::from([(1, ENTRIES as u32 - 1)]), used: BTreeMap::new() }
    }
}

impl VaSpace {
    pub fn reserve(&mut self, len: usize) -> Result<Buffer> {
        if len == 0 { return Err(Error::InvalidField); }
        let pages = u32::try_from(len.div_ceil(PAGE)).map_err(|_| Error::OutOfMemory)?;
        let (&start, &available) = self.free.iter().find(|(_, &n)| n >= pages)
            .ok_or(Error::OutOfMemory)?;
        self.free.remove(&start);
        if available > pages {
            self.free.insert(start + pages, available - pages);
        }
        self.used.insert(start, len);
        Ok(Buffer { va: start << 12, len })
    }

    pub fn release(&mut self, buf: Buffer) -> Result<()> {
        let mut start = buf.va >> 12;
        if self.used.get(&start) != Some(&buf.len) { return Err(Error::InvalidField); }
        self.used.remove(&start);
        let mut count = buf.len.div_ceil(PAGE) as u32;
        if let Some(after) = self.free.remove(&(start + count)) {
            count += after;
        }
        if let Some((&prev, &n)) = self.free.range(..start).next_back() {
            if prev + n == start {
                self.free.remove(&prev);
                start = prev;
                count += n;
            }
        }
        self.free.insert(start, count);
        Ok(())
    }
}

fn check_range(pa: u64, size: usize) -> Result<()> {
    pte(pa, false)?;
    if size as u64 > (1 << 40) - pa { return Err(Error::InvalidField); }
    Ok(())
}

pub(crate) struct Memory<A: V3dPhysAlloc> {
    alloc: A,
    table: A::Block,
    va: VaSpace,
    blocks: BTreeMap<u32, A::Block>,
    dirty: bool,
}

impl<A: V3dPhysAlloc> Memory<A> {
    pub fn new(mut alloc: A) -> Result<Self> {
        let mut table = alloc.allocate(TABLE_SIZE)?;
        check_range(table.pa(), TABLE_SIZE)?;
        table.bytes_mut().get_mut(..TABLE_SIZE).ok_or(Error::InvalidField)?.fill(0);
        Ok(Self { alloc, table, va: VaSpace::default(), blocks: BTreeMap::new(), dirty: true })
    }

    pub fn install(&mut self, io: &mut impl V3dMmio) -> Result<()> {
        io.barrier();
        io.write(MMU_PT_PA_BASE, (self.table.pa() >> 12) as u32);
        io.write(MMU_CTL, MMU_ENABLE);
        io.write(MMUC_CONTROL, MMUC_ENABLE | MMUC_CLEAR);
        self.dirty = true;
        self.sync(io)
    }

    pub fn sync(&mut self, io: &mut impl V3dMmio) -> Result<()> {
        if self.dirty {
            flush(io)?;
            self.dirty = false;
        } else {
            io.barrier();
        }
        Ok(())
    }

    pub fn map(&mut self, pa: u64, size: usize, writable: bool) -> Result<Buffer> {
        let bytes = size.checked_next_multiple_of(PAGE).ok_or(Error::OutOfMemory)?;
        check_range(pa, bytes)?;
        let first = pte(pa, writable)?;
        let buf = self.va.reserve(size)?;
        let at = (buf.va as usize >> 12) * 4;
        let entries = &mut self.table.bytes_mut()[at..at + bytes / PAGE * 4];
        for (i, dst) in entries.chunks_exact_mut(4).enumerate() {
            dst.copy_from_slice(&(first + i as u32).to_le_bytes());
        }
        self.dirty = true;
        Ok(buf)
    }

    pub fn insert(&mut self, block: A::Block, size: usize, writable: bool) -> Result<Buffer> {
        if block.bytes().len() / PAGE < size.div_ceil(PAGE) {
            return Err(Error::InvalidField);
        }
        let buf = self.map(block.pa(), size, writable)?;
        self.blocks.insert(buf.va, block);
        Ok(buf)
    }

    pub fn create(&mut self, size: usize, writable: bool) -> Result<Buffer> {
        if size == 0 || size > (ENTRIES - 1) * PAGE { return Err(Error::InvalidField); }
        let bytes = size.next_multiple_of(PAGE);
        let mut block = self.alloc.allocate(bytes)?;
        block.bytes_mut().get_mut(..bytes).ok_or(Error::InvalidField)?.fill(0);
        self.insert(block, size, writable)
    }

    pub fn bytes(&self, buf: Buffer) -> Result<&[u8]> {
        self.blocks.get(&buf.va).and_then(|b| b.bytes().get(..buf.len)).ok_or(Error::InvalidField)
    }

    pub fn bytes_mut(&mut self, buf: Buffer) -> Result<&mut [u8]> {
        self.blocks.get_mut(&buf.va).and_then(|b| b.bytes_mut().get_mut(..buf.len)).ok_or(Error::InvalidField)
    }

    // Only while both CTs are idle. Flush all accumulated edits before the
    // next launch, including when a VA was immediately reused.
    pub fn free(&mut self, buf: Buffer) -> Result<()> {
        self.va.release(buf)?;
        let at = (buf.va as usize >> 12) * 4;
        self.table.bytes_mut()[at..at + buf.mapped_size() / PAGE * 4].fill(0);
        self.dirty = true;
        self.blocks.remove(&buf.va);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::Allocator;

    #[test]
    fn entire_va_and_coalescing() {
        let mut va = VaSpace::default();
        let a = va.reserve(1).unwrap();
        let b = va.reserve((ENTRIES - 3) * PAGE).unwrap();
        let c = va.reserve(PAGE).unwrap();
        assert_eq!((a.va(), b.va(), c.va()), (4096, 8192, 0xffff_f000));
        assert_eq!(va.reserve(1), Err(Error::OutOfMemory));
        va.release(a).unwrap();
        va.release(c).unwrap();
        va.release(b).unwrap();
        assert_eq!(va.release(b), Err(Error::InvalidField));
        assert_eq!(va.reserve((1usize << 32) - PAGE).unwrap().va(), 4096);
    }

    #[test]
    fn guard_and_full_pfn() {
        assert_eq!(pte(0xff_ffff_f000, true), Ok(0x3fff_ffff));
        assert_eq!(pte(0x1_0000_0000, false), Ok(0x1010_0000));
        assert!(pte(0x100_0000_0000, false).is_err());
        assert!(pte(1, false).is_err());
        let mut mem = Memory::new(Allocator::default()).unwrap();
        assert_eq!(mem.table.bytes().len(), 4 << 20);
        assert!(mem.map(0xff_ffff_f000, 4097, true).is_err());
        let buf = mem.map(0xff_ffff_e000, 4097, true).unwrap();
        assert_eq!(&mem.table.bytes()[..12], &[0,0,0,0,254,255,255,63,255,255,255,63]);
        mem.free(buf).unwrap();
        assert_eq!(&mem.table.bytes()[..12], &[0; 12]);
    }
}
