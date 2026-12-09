//! SART, the DMA allowlist in front of ANS2: the coprocessor may only reach physical memory a
//! SART entry allows. iBoot fills the first entries with its own carve-outs (the coprocessor's
//! firmware and buffers); this driver never touches those and adds exactly one entry of its
//! own, for the kernel's ANS DMA arena, which it removes again on shutdown.
//!
//! Registers, 16 entries `i`, 4 KiB granules:
//! - SARTv3 (M1 Pro and every SoC after M1): `CONFIG(i) = 4 i` (flags; `0xFF` allows all
//!   access), `PADDR(i) = 0x40 + 4 i` (`pa >> 12`), `SIZE(i) = 0x80 + 4 i` (`len >> 12`).
//! - SARTv2 (M1, t8103): `CONFIG(i) = 4 i` holds the flags in bits 31:24 and `len >> 12` in
//!   bits 23:0; `PADDR(i) = 0x40 + 4 i`.
//!
//! An entry is free when its `CONFIG` word is 0. Address and size are written first and
//! `CONFIG` last, so the hardware never sees a live entry with a stale range; removal clears
//! `CONFIG` first. Cost: at most 16 register reads to find a slot, three writes to fill it.
#![forbid(unsafe_code)]

use makepad_os_core::hal::HalError;

use crate::mmio::MmioBus;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SartGen {
    V2,
    V3,
}

pub const SART_MAX_ENTRIES: usize = 16;
pub const SART_PAGE_SIZE: u64 = 4096;
pub const SART_FLAGS_ALLOW: u32 = 0xFF;
const PADDR_BASE: u32 = 0x40;
const SIZE_BASE: u32 = 0x80;
const V2_SIZE_MASK: u32 = 0x00FF_FFFF;

pub const fn config_reg(i: usize) -> u32 {
    4 * i as u32
}
pub const fn paddr_reg(i: usize) -> u32 {
    PADDR_BASE + 4 * i as u32
}
pub const fn size_reg(i: usize) -> u32 {
    SIZE_BASE + 4 * i as u32
}

pub struct AppleSart<M: MmioBus> {
    mmio: M,
    gen: SartGen,
    os_slot: Option<usize>,
}

impl<M: MmioBus> AppleSart<M> {
    pub fn new(mmio: M, gen: SartGen) -> Self {
        Self { mmio, gen, os_slot: None }
    }

    pub fn gen(&self) -> SartGen {
        self.gen
    }

    /// The entry `add_region` installed, if any.
    pub fn os_slot(&self) -> Option<usize> {
        self.os_slot
    }

    /// Allows ANS2 DMA over `[pa, pa + len)` in the first free entry (an entry iBoot uses is
    /// never written) and returns its index. `UnalignedAddress` for a range not on 4 KiB
    /// granules, `InvalidArg` for an empty or unencodable one or a second region, `OutOfMemory`
    /// when all 16 entries are taken.
    pub fn add_region(&mut self, pa: u64, len: u64) -> Result<usize, HalError> {
        if pa % SART_PAGE_SIZE != 0 || len % SART_PAGE_SIZE != 0 {
            return Err(HalError::UnalignedAddress);
        }
        let (page, pages) = (pa / SART_PAGE_SIZE, len / SART_PAGE_SIZE);
        let size_limit = match self.gen {
            SartGen::V2 => u64::from(V2_SIZE_MASK),
            SartGen::V3 => u64::from(u32::MAX),
        };
        if self.os_slot.is_some() || pages == 0 || pages > size_limit || page > u64::from(u32::MAX) || pa.checked_add(len).is_none() {
            return Err(HalError::InvalidArg);
        }
        let slot = (0..SART_MAX_ENTRIES).find(|&i| self.mmio.r32(config_reg(i)) == 0).ok_or(HalError::OutOfMemory)?;
        self.mmio.w32(paddr_reg(slot), page as u32);
        let config = match self.gen {
            SartGen::V3 => {
                self.mmio.w32(size_reg(slot), pages as u32);
                SART_FLAGS_ALLOW
            }
            SartGen::V2 => SART_FLAGS_ALLOW << 24 | pages as u32,
        };
        self.mmio.w32(config_reg(slot), config);
        self.os_slot = Some(slot);
        Ok(slot)
    }

    /// Clears only the entry `add_region` installed; iBoot's entries stay as they are.
    pub fn remove_os_region(&mut self) {
        let Some(slot) = self.os_slot.take() else { return };
        self.mmio.w32(config_reg(slot), 0);
        self.mmio.w32(paddr_reg(slot), 0);
        if self.gen == SartGen::V3 {
            self.mmio.w32(size_reg(slot), 0);
        }
    }
}
