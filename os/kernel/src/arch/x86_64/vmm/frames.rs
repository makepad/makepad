// SPDX-License-Identifier: MIT OR Apache-2.0
//! Per-VM ownership of shared BAR pages. The token sequence outlives VM
//! slots, so reusing both a physical page and a VM ID cannot revive a pin.
#![forbid(unsafe_code)]

use alloc::vec::Vec;
use core::ops::Range;
use core::sync::atomic::{AtomicU64, Ordering};
use makepad_os_core::{
    abi::VA_HHDM_BASE,
    hal::{HalError, PhysAddr},
    hv::HvSharedFrame,
};

const PAGE: u64 = 4096;
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

struct Pin {
    pa: u64,
    token: u64,
    imported: bool,
}

// Keep a sparse sorted directory of 2 MiB physical regions. Inserting or
// freeing one page only shifts records in its region, and growth is fallible.
#[derive(Default)]
pub(super) struct Frames {
    regions: Vec<(u64, Vec<Pin>)>,
}

pub(super) fn check_range(bar: &Range<u64>, gpa: u64, len: u64) -> Result<(), HalError> {
    if len == 0 || (gpa | len) % PAGE != 0 || gpa < bar.start || len > bar.end.saturating_sub(gpa) {
        return Err(HalError::InvalidArg);
    }
    Ok(())
}

impl Frames {
    pub(super) fn is_empty(&self) -> bool { self.regions.is_empty() }

    pub(super) fn insert(&mut self, pa: PhysAddr, bits: u32, limit: u64) -> Result<HvSharedFrame, HalError> {
        let pa = pa.0;
        if pa == 0 || pa % PAGE != 0 || pa >= 1u64.checked_shl(bits).ok_or(HalError::InvalidArg)?
            || pa.checked_add(PAGE).is_none_or(|end| end > limit) {
            return Err(HalError::InvalidArg);
        }
        let host_va = VA_HHDM_BASE.checked_add(pa).ok_or(HalError::InvalidArg)?;
        let token = NEXT_TOKEN.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| HalError::NoSpace)?;
        let pin = Pin { pa, token, imported: false };
        let region = pa >> 21;
        match self.regions.binary_search_by_key(&region, |r| r.0) {
            Ok(i) => {
                let pins = &mut self.regions[i].1;
                let index = pins.binary_search_by_key(&pa, |p| p.pa).err().ok_or(HalError::AlreadyMapped)?;
                pins.try_reserve(1).map_err(|_| HalError::OutOfMemory)?;
                pins.insert(index, pin);
            }
            Err(i) => {
                let mut pins = Vec::new();
                pins.try_reserve(1).map_err(|_| HalError::OutOfMemory)?;
                pins.push(pin);
                self.regions.try_reserve(1).map_err(|_| HalError::OutOfMemory)?;
                self.regions.insert(i, (region, pins));
            }
        }
        Ok(HvSharedFrame { token, pa, host_va, ipa: 0, len: PAGE })
    }

    fn find(&self, pa: u64) -> Option<(usize, usize)> {
        let i = self.regions.binary_search_by_key(&(pa >> 21), |r| r.0).ok()?;
        Some((i, self.regions[i].1.binary_search_by_key(&pa, |p| p.pa).ok()?))
    }

    fn exclusive(&self, frame: HvSharedFrame) -> Result<(usize, usize), HalError> {
        let (i, j) = self.find(frame.pa).ok_or(HalError::InvalidArg)?;
        let pin = &self.regions[i].1[j];
        if frame.token != pin.token || frame.host_va != VA_HHDM_BASE + pin.pa || frame.len != PAGE {
            return Err(HalError::InvalidArg);
        }
        if pin.imported { return Err(HalError::AlreadyMapped); }
        Ok((i, j))
    }

    pub(super) fn import(&mut self, bar: &Range<u64>, frame: HvSharedFrame,
        publish: impl FnOnce(PhysAddr) -> Result<(), HalError>) -> Result<(), HalError> {
        check_range(bar, frame.ipa, frame.len)?;
        let (i, j) = self.exclusive(frame)?;
        let pin = &mut self.regions[i].1[j];
        publish(PhysAddr(pin.pa))?;
        pin.imported = true;
        Ok(())
    }

    /// Called only for a successfully invalidated, previously imported leaf.
    pub(super) fn revoked(&mut self, pa: PhysAddr) {
        if let Some((i, j)) = self.find(pa.0) {
            self.regions[i].1[j].imported = false;
        }
    }

    pub(super) fn free(&mut self, frame: HvSharedFrame, release: impl FnOnce(PhysAddr) -> Result<(), HalError>)
        -> Result<(), HalError> {
        if frame.ipa != 0 { return Err(HalError::InvalidArg); }
        let (i, j) = self.exclusive(frame)?;
        let pins = &mut self.regions[i].1;
        release(PhysAddr(pins[j].pa))?;
        pins.remove(j);
        if pins.is_empty() { self.regions.remove(i); }
        Ok(())
    }

    pub(super) fn into_pages(self) -> impl Iterator<Item = PhysAddr> {
        self.regions.into_iter().flat_map(|(_, pins)| pins.into_iter().map(|p| PhysAddr(p.pa)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::hv::shared_frame_bar;

    #[test]
    fn frame_token_binds_vm_page_and_lifetime() {
        let bar = shared_frame_bar(10 << 30, 40).unwrap();
        let mut a = Frames::default();
        let mut b = Frames::default();
        let pin = a.insert(PhysAddr(PAGE), 40, 4 * PAGE).unwrap();
        let other = b.insert(PhysAddr(2 * PAGE), 40, 4 * PAGE).unwrap();
        let view = HvSharedFrame { ipa: bar.start, ..pin };
        assert_eq!(b.import(&bar, view, |_| panic!()), Err(HalError::InvalidArg));
        for bad in [
            HvSharedFrame { token: other.token, ..view }, HvSharedFrame { token: 0, ..view },
            HvSharedFrame { pa: other.pa, ..view }, HvSharedFrame { host_va: other.host_va, ..view },
            HvSharedFrame { ipa: bar.end, ..view }, HvSharedFrame { ipa: bar.start + 1, ..view },
            HvSharedFrame { ipa: bar.start - PAGE, ..view }, HvSharedFrame { len: PAGE * 2, ..view },
        ] {
            assert_eq!(a.import(&bar, bad, |_| panic!()), Err(HalError::InvalidArg));
        }
        assert_eq!(a.import(&bar, view, |_| Err(HalError::OutOfMemory)), Err(HalError::OutOfMemory));
        a.import(&bar, view, |pa| { assert_eq!(pa.0, pin.pa); Ok(()) }).unwrap();
        assert_eq!(a.free(pin, |_| panic!()), Err(HalError::AlreadyMapped));
        assert_eq!(a.import(&bar, HvSharedFrame { ipa: bar.end - PAGE, ..view }, |_| panic!()), Err(HalError::AlreadyMapped));
        a.revoked(PhysAddr(pin.pa));
        assert_eq!(a.free(view, |_| panic!()), Err(HalError::InvalidArg));
        assert_eq!(a.free(pin, |_| Err(HalError::Io)), Err(HalError::Io));
        a.free(pin, |_| Ok(())).unwrap();
        assert!(a.is_empty());
        let replacement = a.insert(PhysAddr(pin.pa), 40, 4 * PAGE).unwrap();
        assert_ne!(replacement.token, pin.token);
        assert_eq!(a.free(pin, |_| panic!()), Err(HalError::InvalidArg));
        assert_eq!(a.import(&bar, view, |_| panic!()), Err(HalError::InvalidArg));
        assert_eq!(a.into_pages().collect::<Vec<_>>(), [PhysAddr(pin.pa)]);
    }

    #[test]
    fn frame_limits_and_teardown_include_unmapped_and_imported_pins_once() {
        let mut frames = Frames::default();
        let bar = shared_frame_bar(0, 40).unwrap();
        for pa in [0, 1, 1 << 40, (1 << 40) - PAGE] {
            assert_eq!(frames.insert(PhysAddr(pa), 40, (1 << 40) - PAGE), Err(HalError::InvalidArg));
        }
        for (addr, len) in [(0, PAGE), (bar.start, 0), (bar.start, 1), (bar.end - PAGE, 2 * PAGE), (u64::MAX - PAGE + 1, PAGE)] {
            assert_eq!(check_range(&bar, addr, len), Err(HalError::InvalidArg));
        }
        for pa in [1 << 27, 2 * PAGE, PAGE] {
            let pin = frames.insert(PhysAddr(pa), 40, 1 << 40).unwrap();
            if pa == PAGE {
                frames.import(&bar, HvSharedFrame { ipa: bar.end - PAGE, ..pin }, |_| Ok(())).unwrap();
            }
        }
        assert_eq!(frames.into_pages().collect::<Vec<_>>(), [PhysAddr(PAGE), PhysAddr(2 * PAGE), PhysAddr(1 << 27)]);
    }
}
