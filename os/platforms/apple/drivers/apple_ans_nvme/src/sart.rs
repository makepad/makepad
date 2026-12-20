//! SART, the DMA allowlist in front of ANS2/ANS3: the coprocessor may only reach physical memory a
//! SART entry allows. iBoot fills the first entries with its own carve-outs (the coprocessor's
//! firmware and buffers); this driver records all boot-populated slots as protected, never touches
//! them, and adds exactly one entry of its own for the kernel's ANS DMA arena, removing it on
//! shutdown.
//!
//! Registers, 16 entries `i`, 4 KiB granules:
//! - SARTv3 (M1 Pro and every SoC after M1, including M4 ANS3): `CONFIG(i) = 4 i` (flags; `0xFF`
//!   allows all access), `PADDR(i) = 0x40 + 4 i` (`pa >> 12`), `SIZE(i) = 0x80 + 4 i`
//!   (`pages` when `exclusive-bounds` is set, else `pages - 1`). On M4 (`t8132`), an optional
//!   `sart_canary` register (`reg[1]`) receives `0xabfedeed` before the first OS slot is enabled.
//! - SARTv2 (M1, t8103): `CONFIG(i) = 4 i` holds the flags in bits 31:24 and `len >> 12` in
//!   bits 23:0; `PADDR(i) = 0x40 + 4 i`.
//!
//! An entry is free when its `CONFIG` word (or low byte for V3) is 0 and it was not populated at
//! boot. Address and size are written first and `CONFIG` last, so the hardware never sees a live
//! entry with a stale range; removal clears `CONFIG` first.
//! Cost: at most 16 register reads to find a slot, three writes to fill it (+1 optional canary).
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
/// Magic written once to `sart_canary` (`sart-ans reg[1]`) on M4 (`t8132`) before the first
/// guarded OS SART region is enabled (`docs/hw-specs/apple-m4-el2-gxf-sptm.md` §5.4.4 / §9.3.2).
pub const SART_CANARY_MAGIC: u32 = 0xabfe_deed;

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
    canary: Option<M>,
    gen: SartGen,
    exclusive_bounds: bool,
    canary_written: bool,
    protected_mask: u16,
    os_slot: Option<usize>,
}

impl<M: MmioBus> AppleSart<M> {
    /// Creates a SART handle with legacy defaults (`exclusive_bounds = true`, no canary) and
    /// snapshots all currently non-zero firmware-protected slots.
    pub fn new(mmio: M, gen: SartGen) -> Self {
        Self::with_options(mmio, gen, None, true)
    }

    /// Creates a SART handle with explicit `canary` MMIO (`sart-ans reg[1]` on M4 `t8132`) and
    /// `exclusive_bounds` (`true` -> write `pages`, `false` -> write `pages - 1` on SARTv3).
    pub fn with_options(mmio: M, gen: SartGen, canary: Option<M>, exclusive_bounds: bool) -> Self {
        let mut protected_mask = 0u16;
        for i in 0..SART_MAX_ENTRIES {
            let v = mmio.r32(config_reg(i));
            let active = match gen {
                SartGen::V3 => (v & 0xff) != 0,
                SartGen::V2 => v != 0,
            };
            if active {
                protected_mask |= 1u16 << i;
            }
        }
        Self {
            mmio,
            canary,
            gen,
            exclusive_bounds,
            canary_written: false,
            protected_mask,
            os_slot: None,
        }
    }

    pub fn gen(&self) -> SartGen {
        self.gen
    }

    pub fn exclusive_bounds(&self) -> bool {
        self.exclusive_bounds
    }

    /// Bitmask of slots `0..16` that were already non-zero at probe time (firmware-protected).
    pub fn protected_mask(&self) -> u16 {
        self.protected_mask
    }

    /// The entry `add_region` installed, if any.
    pub fn os_slot(&self) -> Option<usize> {
        self.os_slot
    }

    /// Allows ANS DMA over `[pa, pa + len)` in the first free, unprotected entry (boot-populated
    /// firmware entries are never written) and returns its index. Writes [`SART_CANARY_MAGIC`] to
    /// `canary` (if present) on the first map. `UnalignedAddress` for a range not on 4 KiB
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
        if self.os_slot.is_some()
            || pages == 0
            || pages > size_limit
            || page > u64::from(u32::MAX)
            || pa.checked_add(len).is_none()
        {
            return Err(HalError::InvalidArg);
        }
        let slot = (0..SART_MAX_ENTRIES)
            .find(|&i| {
                if (self.protected_mask & (1u16 << i)) != 0 {
                    return false;
                }
                let v = self.mmio.r32(config_reg(i));
                match self.gen {
                    SartGen::V3 => (v & 0xff) == 0,
                    SartGen::V2 => v == 0,
                }
            })
            .ok_or(HalError::OutOfMemory)?;
        if !self.canary_written {
            if let Some(canary) = &self.canary {
                canary.w32(0, SART_CANARY_MAGIC);
                self.canary_written = true;
            }
        }
        self.mmio.w32(paddr_reg(slot), page as u32);
        let config = match self.gen {
            SartGen::V3 => {
                let encoded = if self.exclusive_bounds { pages } else { pages - 1 };
                self.mmio.w32(size_reg(slot), encoded as u32);
                SART_FLAGS_ALLOW
            }
            SartGen::V2 => SART_FLAGS_ALLOW << 24 | pages as u32,
        };
        self.mmio.w32(config_reg(slot), config);
        self.os_slot = Some(slot);
        Ok(slot)
    }

    /// Clears only the entry `add_region` installed; firmware-protected entries stay untouched.
    pub fn remove_os_region(&mut self) {
        let Some(slot) = self.os_slot.take() else { return };
        if (self.protected_mask & (1u16 << slot)) != 0 {
            return;
        }
        self.mmio.w32(config_reg(slot), 0);
        if self.gen == SartGen::V3 {
            self.mmio.w32(size_reg(slot), 0);
        }
        self.mmio.w32(paddr_reg(slot), 0);
    }
}
