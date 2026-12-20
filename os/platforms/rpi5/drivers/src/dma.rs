//! Device addresses at the MakepadOS allocator boundary. Underlying buffers
//! must be NormalNcDma (or coherent), with bus() returning the CPU PA.
//! Core drivers use bus() for nested pointers as well as register writes.

use makepad_os_core::drv::{DmaAlloc, DmaMem};
use makepad_os_core::hal::HalError;
use crate::pcie::{Rp1DmaAddr, Window};

/// A buffer whose device-visible address was checked for the entire allocation.
pub struct Mapped<B, T> {
    raw: B,
    addr: T,
}

impl<B: DmaMem, T: Copy + Into<u64>> DmaMem for Mapped<B, T> {
    fn bus(&self) -> u64 { self.addr.into() }
    fn len(&self) -> usize { self.raw.len() }
    fn read(&self, off: usize, dst: &mut [u8]) { self.raw.read(off, dst); }
    fn write(&self, off: usize, src: &[u8]) { self.raw.write(off, src); }
    fn r32(&self, off: usize) -> u32 { self.raw.r32(off) }
    fn w32(&self, off: usize, v: u32) { self.raw.w32(off, v); }
    fn r64(&self, off: usize) -> u64 { self.raw.r64(off) }
    fn w64(&self, off: usize, v: u64) { self.raw.w64(off, v); }
}

fn allocate<A: DmaAlloc, T: Copy + Into<u64>>(
    pool: &mut A, bytes: usize, below_4g: bool, translate: impl FnOnce(u64, u64) -> Option<T>,
) -> Result<(A::Buf, T), HalError> {
    if bytes == 0 {
        return Err(HalError::InvalidArg);
    }
    let raw = pool.alloc(bytes, below_4g)?;
    let len = raw.len() as u64;
    let addr = translate(raw.bus(), len).filter(|a| {
        raw.len() >= bytes && (!below_4g || (*a).into().checked_add(len).is_some_and(|end| end <= 1 << 32))
    });
    let Some(addr) = addr else {
        pool.free(raw);
        return Err(HalError::NotMapped);
    };
    Ok((raw, addr))
}

pub(crate) fn alloc_rp1<A: DmaAlloc>(pool: &mut A, bytes: usize) -> Result<(A::Buf, Rp1DmaAddr), HalError> {
    allocate(pool, bytes, false, |pa, len| {
        let addr = Rp1DmaAddr::from_cpu(pa)?;
        addr.checked_add(len.checked_sub(1)?)?;
        Some(addr)
    })
}

/// For both RP1 xHCI hosts. Construct after verifying the PCIe2 inbound window.
pub struct Rp1Dma<A>(A);

impl<A> Rp1Dma<A> {
    pub fn new(allocator: A) -> Self { Self(allocator) }
    pub fn inner(&self) -> &A { &self.0 }
    pub fn into_inner(self) -> A { self.0 }
}

impl<A: DmaAlloc> DmaAlloc for Rp1Dma<A> {
    type Buf = Mapped<A::Buf, Rp1DmaAddr>;

    fn alloc(&mut self, bytes: usize, below_4g: bool) -> Result<Self::Buf, HalError> {
        if below_4g {
            return Err(HalError::Unsupported);
        }
        let (raw, addr) = alloc_rp1(&mut self.0, bytes)?;
        Ok(Mapped { raw, addr })
    }

    fn free(&mut self, buf: Self::Buf) { self.0.free(buf.raw); }
}

/// PCIe1 has its own DTB dma-ranges. Only the verified NVMe probe constructs this adapter.
pub struct NvmeDma<A> {
    pub(crate) pool: A,
    pub(crate) window: Window,
}

impl<A> NvmeDma<A> {
    pub fn into_inner(self) -> A { self.pool }
}

impl<A: DmaAlloc> DmaAlloc for NvmeDma<A> {
    type Buf = Mapped<A::Buf, u64>;

    fn alloc(&mut self, bytes: usize, below_4g: bool) -> Result<Self::Buf, HalError> {
        let (raw, addr) = allocate(&mut self.pool, bytes, below_4g, |pa, len| self.window.cpu_to_bus(pa, len))?;
        Ok(Mapped { raw, addr })
    }

    fn free(&mut self, buf: Self::Buf) { self.pool.free(buf.raw); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::Pool;
    use crate::pcie::RP1_INBOUND_DMA_OFFSET;

    #[test]
    fn only_mapped_64_bit_buffers_reach_rp1() {
        let mut dma = Rp1Dma::new(Pool::new(RP1_INBOUND_DMA_OFFSET - 4096));
        assert!(matches!(dma.alloc(1, true), Err(HalError::Unsupported)));
        assert!(dma.inner().buffers.is_empty());
        let last = dma.alloc(128, false).unwrap();
        assert_eq!(last.bus(), 2 * RP1_INBOUND_DMA_OFFSET - 4096);
        last.w64(0, last.bus());
        assert_eq!(dma.inner().buffers[0].r64(0), last.bus());
        dma.free(last);
        assert!(matches!(dma.alloc(128, false), Err(HalError::NotMapped)));
        assert_eq!(dma.inner().freed, [RP1_INBOUND_DMA_OFFSET - 4096, RP1_INBOUND_DMA_OFFSET]);
        let mut dma = Rp1Dma::new(Pool::new(RP1_INBOUND_DMA_OFFSET - 4096));
        assert!(matches!(dma.alloc(4097, false), Err(HalError::NotMapped)));
        assert_eq!(dma.inner().freed.len(), 1);
    }
}
