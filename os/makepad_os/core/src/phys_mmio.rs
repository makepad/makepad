//! Single audited volatile MMIO implementation for bare-metal kernels (`feature = "phys-mmio"`).
//!
//! Hardware driver crates under `os/makepad_os/drivers/` are `#![forbid(unsafe_code)]` and must
//! never enable `phys-mmio`. Only the kernel constructs [`PhysMmio`] over mapped Device memory
//! and hands bounded [`crate::drv::MmioBar`] capabilities down to drivers.
#![deny(unsafe_op_in_unsafe_fn)]

use crate::drv::{Mmio, MmioBar};

/// A mapped device register block: `base` is the virtual address mapped with Device memory
/// attributes (`Device-nGnRnE` on AArch64, UC on x86_64) and `len` is its size in bytes.
#[derive(Clone, Copy, Debug)]
pub struct PhysMmio {
    base: usize,
    len: usize,
    wide64: bool,
}

impl PhysMmio {
    /// Creates a bounded volatile MMIO capability with standard 32-bit-pair `r64`/`w64` semantics.
    ///
    /// # Safety
    /// `base..base + len` must be a live Device-memory mapping for the lifetime of this value,
    /// and nothing else may alias mutable ownership of the same register block.
    pub const unsafe fn new(base: usize, len: usize) -> Self {
        Self { base, len, wide64: false }
    }

    /// Creates a bounded volatile MMIO capability whose `r64`/`w64` perform a single atomic
    /// 64-bit volatile access (required by Apple Silicon ASC mailbox and NVMMU registers).
    ///
    /// # Safety
    /// Same contract as [`Self::new`], and the mapped device must support 64-bit bus transactions.
    pub const unsafe fn new_wide64(base: usize, len: usize) -> Self {
        Self { base, len, wide64: true }
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Narrows this mapping to a sub-window `[off, off + len)` without requiring `unsafe`.
    pub const fn sub_window(&self, off: usize, len: usize) -> Option<Self> {
        let Some(end) = off.checked_add(len) else { return None };
        if end > self.len {
            return None;
        }
        let Some(base) = self.base.checked_add(off) else { return None };
        if base.checked_add(len).is_none() {
            return None;
        }
        Some(Self { base, len, wide64: self.wide64 })
    }

    /// Wraps this mapping in a checked [`MmioBar`] if its length fits `u32`.
    pub fn into_bar(self) -> Option<MmioBar<Self>> {
        let len = u32::try_from(self.len).ok()?;
        Some(MmioBar::new(self, len))
    }

    #[inline]
    fn addr(&self, off: u32, size: usize) -> usize {
        let off = off as usize;
        let end = off.checked_add(size).expect("MMIO offset overflow");
        assert!(end <= self.len && off % size == 0, "MMIO access out of range or unaligned");
        let va = self.base.checked_add(off).expect("MMIO virtual address overflow");
        assert!(va % size == 0, "MMIO base address unaligned for access width");
        va
    }
}

impl Mmio for PhysMmio {
    #[inline]
    fn r8(&self, off: u32) -> u8 {
        // SAFETY: range and alignment checked in `addr`; mapping validity is `new`'s contract.
        unsafe { core::ptr::read_volatile(self.addr(off, 1) as *const u8) }
    }
    #[inline]
    fn r16(&self, off: u32) -> u16 {
        // SAFETY: as above.
        unsafe { core::ptr::read_volatile(self.addr(off, 2) as *const u16) }
    }
    #[inline]
    fn r32(&self, off: u32) -> u32 {
        // SAFETY: as above.
        unsafe { core::ptr::read_volatile(self.addr(off, 4) as *const u32) }
    }
    #[inline]
    fn w8(&self, off: u32, v: u8) {
        // SAFETY: as above.
        unsafe { core::ptr::write_volatile(self.addr(off, 1) as *mut u8, v) }
    }
    #[inline]
    fn w16(&self, off: u32, v: u16) {
        // SAFETY: as above.
        unsafe { core::ptr::write_volatile(self.addr(off, 2) as *mut u16, v) }
    }
    #[inline]
    fn w32(&self, off: u32, v: u32) {
        // SAFETY: as above.
        unsafe { core::ptr::write_volatile(self.addr(off, 4) as *mut u32, v) }
    }
    #[inline]
    fn r64(&self, off: u32) -> u64 {
        if self.wide64 {
            // SAFETY: range and 8-byte alignment checked in `addr`.
            unsafe { core::ptr::read_volatile(self.addr(off, 8) as *const u64) }
        } else {
            u64::from(self.r32(off)) | (u64::from(self.r32(off.checked_add(4).expect("MMIO r64 overflow"))) << 32)
        }
    }
    #[inline]
    fn w64(&self, off: u32, v: u64) {
        if self.wide64 {
            // SAFETY: range and 8-byte alignment checked in `addr`.
            unsafe { core::ptr::write_volatile(self.addr(off, 8) as *mut u64, v) }
        } else {
            self.w32(off, v as u32);
            self.w32(off.checked_add(4).expect("MMIO w64 overflow"), (v >> 32) as u32);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drv::MmioFault;

    #[test]
    fn phys_mmio_32_wide64_subwindow_and_bar() {
        let mut backing = [0u64; 8];
        let base = backing.as_mut_ptr() as usize;
        let len = core::mem::size_of_val(&backing);

        // Standard 32-bit-pair mode wrapped in MmioBar.
        let bar = unsafe { PhysMmio::new(base, len) }.into_bar().unwrap();
        bar.w32(0, 0x1122_3344).unwrap();
        bar.w64(8, 0xAABB_CCDD_EEFF_0011).unwrap();
        assert_eq!(bar.r32(0), Ok(0x1122_3344));
        assert_eq!(bar.r64(8), Ok(0xAABB_CCDD_EEFF_0011));
        assert_eq!(bar.r32(64), Err(MmioFault::OutOfBounds { off: 64, width: 4, len: 64 }));
        assert_eq!(bar.r32(2), Err(MmioFault::Unaligned { off: 2, align: 4 }));

        // Wide 64-bit mode and sub_window narrowing.
        let wide = unsafe { PhysMmio::new_wide64(base, len) };
        let sub = wide.sub_window(16, 16).unwrap();
        assert!(wide.sub_window(56, 16).is_none());
        sub.w64(0, 0x0102_0304_0506_0708);
        assert_eq!(sub.r64(0), 0x0102_0304_0506_0708);
        assert_eq!(wide.r64(16), 0x0102_0304_0506_0708);
    }
}
