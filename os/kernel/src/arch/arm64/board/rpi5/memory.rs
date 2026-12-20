//! BCM2712 physical ranges, docs/hw-specs/rpi5-bcm2712-soc.md §§2.8, 3.
#![forbid(unsafe_code)]

use super::crash_ring;
use makepad_os_core::{
    arm64::PAGE_SIZE, dtb::{DtbFramebuffer, DtbMemRegion as Region}, hal::HalError,
};

pub const GIB: u64 = 1 << 30;
pub const AXI: u64 = 0x10_0000_0000;

pub fn contains(regions: &[Region], span: Region) -> bool {
    regions.iter().any(|r| r.base <= span.base &&
        span.base.checked_add(span.size).is_some_and(|end| end <= r.base.saturating_add(r.size)))
}

pub fn validate_banks(banks: &[Region]) -> Result<(), HalError> {
    for (i, bank) in banks.iter().enumerate() {
        let end = bank.base.checked_add(bank.size).ok_or(HalError::InvalidArg)?;
        if end > AXI || banks[..i].iter().any(|b| b.base < end && bank.base < b.base + b.size) {
            return Err(HalError::InvalidArg);
        }
    }
    Ok(())
}

pub fn overlaps(a: Region, b: Region) -> bool {
    a.size != 0 && b.size != 0 && a.base < b.base.saturating_add(b.size) && b.base < a.base.saturating_add(a.size)
}

/// Highest whole slot below 1 GiB, after *all* firmware and boot reservations.
pub fn ring_slot(free: &[Region]) -> Option<Region> {
    let size = crash_ring::BYTES as u64;
    free.iter().filter_map(|r| {
        let end = r.base.checked_add(r.size)?.min(GIB);
        let base = end.checked_sub(size)? & !(size - 1);
        (base >= r.base && base != 0).then_some(Region { base, size })
    }).max_by_key(|r| r.base)
}

pub fn pages(span: Region) -> Option<Region> {
    let base = span.base.checked_next_multiple_of(PAGE_SIZE)?;
    let end = span.base.checked_add(span.size)? & !(PAGE_SIZE - 1);
    (base < end).then(|| Region { base, size: end - base })
}

pub fn scanout(fb: DtbFramebuffer) -> Result<Region, HalError> {
    let bytes = u64::from(fb.height) * u64::from(fb.stride_bytes);
    let bpp = fb.bpp / 8;
    if !matches!(bpp, 2 | 4) || fb.width == 0 || bytes == 0 || fb.stride_bytes % bpp != 0
        || fb.width > fb.stride_bytes / bpp || fb.phys_base % PAGE_SIZE != 0 || bytes > fb.size
        || fb.phys_base.checked_add(fb.size).is_none_or(|end| end > AXI) {
        return Err(HalError::InvalidArg);
    }
    Ok(Region { base: fb.phys_base, size: bytes })
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::{abi::PixelFormat, arm64::{block_desc, desc_pa, PteFlags}};

    #[test]
    fn disjoint_high_ram_and_register_blocks_keep_high_bits() {
        let low = Region { base: 0, size: 4 * GIB };
        let high = Region { base: 4 * GIB, size: 12 * GIB };
        assert_eq!(validate_banks(&[high, low]), Ok(()));
        assert!(validate_banks(&[low, low]).is_err());
        assert!(validate_banks(&[Region { base: AXI, size: 4096 }]).is_err());
        assert!(validate_banks(&[Region { base: u64::MAX, size: 1 }]).is_err());
        for pa in [high.base, AXI, 0x10_7c00_0000, 0x1f_0000_0000] {
            assert_eq!(desc_pa(block_desc(pa, PteFlags::DeviceMmio)), pa);
        }
    }

    #[test]
    fn retained_log_stays_in_free_low_ram() {
        let size = crash_ring::BYTES as u64;
        let high = Region { base: 4 * GIB, size: 12 * GIB };
        let hole = Region { base: GIB - size, size };
        let small = Region { base: GIB - size + 8, size };
        let low = Region { base: 0, size: GIB - size };
        assert_eq!(ring_slot(&[high, small]), None);
        let log = ring_slot(&[low, high]).unwrap();
        assert_eq!(log.base, GIB - 2 * size);
        assert!(contains(&[low], log));
        assert!(!overlaps(hole, log));
        assert_eq!(pages(Region { base: 1, size: 8192 }), Some(Region { base: 4096, size: 4096 }));
    }

    #[test]
    fn padded_scanout_fits_and_never_extends_into_registers() {
        let fb = DtbFramebuffer { phys_base: GIB, size: 4096, width: 63, height: 16,
            stride_bytes: 256, format: PixelFormat::Bgrx8888, bpp: 32 };
        assert_eq!(scanout(fb).unwrap().size, 4096);
        for bad in [DtbFramebuffer { phys_base: AXI, ..fb }, DtbFramebuffer { height: 17, ..fb },
            DtbFramebuffer { width: 65, ..fb }, DtbFramebuffer { stride_bytes: 255, ..fb }] {
            assert!(scanout(bad).is_err());
        }
    }
}
