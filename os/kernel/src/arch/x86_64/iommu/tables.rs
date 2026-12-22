// SPDX-License-Identifier: MIT OR Apache-2.0
//! Device-owned DMA walks and host-owned interrupt routes, built while the
//! endpoint and remapper are quiescent. docs/hw-specs/x86-pci-assignment.md
#![forbid(unsafe_code)]

use super::{Page, Platform};
use alloc::vec::Vec;
use core::sync::atomic::{fence, Ordering};
use makepad_os_core::{hal::HalError, hv::NestedRange, pci::{PciDeviceDesc, PCI_BAR_IO}};

pub(super) const PAGE: u64 = 4096;
const MSI: u64 = 0xfee0_0000;
const AMD_RW: u64 = 3 << 61;
// Domain IDs are local to the unit. This unit is exclusive and is flushed
// before use and again before release.
pub(super) const DID: u64 = 1;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Mode {
    Intel { levels: u8, extended: bool, restore_cfi: bool },
    Amd { off_control: u64 },
}

impl Mode {
    fn levels(self) -> u8 {
        match self { Self::Intel { levels, .. } => levels, Self::Amd { .. } => 4 }
    }

    fn entry(self, address: u64, next: u8) -> u64 {
        match self {
            Self::Intel { .. } => address | 3,
            Self::Amd { .. } => address | AMD_RW | u64::from(next) << 9 | 1,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Profile {
    pub mode: Mode,
    pub host_bits: u8,
    pub guest_bits: u8,
    pub requester: u16,
}

pub(super) fn intersects_msi(start: u64, end: u64) -> bool {
    start < MSI + (1 << 20) && end > MSI
}

// The VMM already proved private ownership of these runs, including aliases
// outside the slot. Order by HPA as well to check across slots and against
// every device-visible allocation (queue and completion words included).
pub(super) struct Pool<'a, P> {
    hardware: &'a P,
    ranges: Vec<NestedRange>,
    limit: u64,
}

impl<'a, P: Platform> Pool<'a, P> {
    pub fn new(hardware: &'a P, device: &PciDeviceDesc, profile: Profile, ram: &[NestedRange]) -> Result<Self, HalError> {
        if ram.is_empty() || !(32..=52).contains(&profile.host_bits)
            || !(3..=4).contains(&profile.mode.levels())
            || !(32..=12 + profile.mode.levels() * 9).contains(&profile.guest_bits) {
            return Err(HalError::InvalidArg);
        }
        let limit = 1 << profile.host_bits;
        let mut ranges = Vec::new();
        ranges.try_reserve_exact(ram.len()).map_err(|_| HalError::OutOfMemory)?;
        let mut previous_end = 0;
        for &r in ram {
            let end = r.gpa.checked_add(r.len).ok_or(HalError::InvalidArg)?;
            let hpa = r.hpa.0;
            let host_end = hpa.checked_add(r.len).ok_or(HalError::InvalidArg)?;
            if r.len == 0 || hpa == 0 || (r.gpa | hpa | r.len) % PAGE != 0
                || end > 1 << profile.guest_bits || host_end > limit
                || intersects_msi(r.gpa, end) || intersects_msi(hpa, host_end)
                || !hardware.is_ram(hpa, host_end) || device.bars.iter().any(|bar|
                    bar.flags & PCI_BAR_IO == 0 && bar.size != 0 && bar.phys < host_end
                    && bar.phys.saturating_add(bar.size) > hpa) {
                return Err(HalError::InvalidArg);
            }
            if r.gpa < previous_end { return Err(HalError::AlreadyMapped); }
            previous_end = end;
            ranges.push(r);
        }
        ranges.sort_unstable_by_key(|r| r.hpa);
        if ranges.windows(2).any(|p| p[0].hpa.0 + p[0].len > p[1].hpa.0) {
            return Err(HalError::AlreadyMapped);
        }
        Ok(Self { hardware, ranges, limit })
    }

    pub fn alloc(&self, order: usize) -> Result<P::Block, HalError> {
        let block = self.hardware.alloc(order, self.limit)?;
        let start = block.pa();
        let end = start.checked_add(PAGE << order).ok_or(HalError::InvalidArg)?;
        let i = self.ranges.partition_point(|r| r.hpa.0 + r.len <= start);
        if start == 0 || start % PAGE != 0 || end > self.limit || intersects_msi(start, end)
            || self.ranges.get(i).is_some_and(|r| r.hpa.0 < end) {
            return Err(HalError::InvalidArg);
        }
        Ok(block)
    }

    // GPAs are strictly increasing. Keep the path to the last PT and allocate
    // a child only when its index prefix changes. One write per 4 KiB leaf,
    // with no per-leaf lookup, allocation, or contiguous-memory requirement.
    fn walk(&self, mode: Mode, ram: &[NestedRange]) -> Result<Vec<P::Block>, HalError> {
        let mut tables = Vec::new();
        tables.try_reserve(1).map_err(|_| HalError::OutOfMemory)?;
        tables.push(self.alloc(0)?);
        let mut path = [0usize; 4];
        let mut previous = u64::MAX;
        for r in ram {
            let mut at = r.gpa;
            while at < r.gpa + r.len {
                for level in (1..usize::from(mode.levels())).rev() {
                    let shift = 12 + level * 9;
                    let prefix = at >> shift;
                    if prefix != previous >> shift {
                        tables.try_reserve(1).map_err(|_| HalError::OutOfMemory)?;
                        let child = self.alloc(0)?;
                        tables[path[level]].write((prefix as usize & 511) * 8, mode.entry(child.pa(), level as u8));
                        path[level - 1] = tables.len();
                        tables.push(child);
                    }
                }
                let leaf = &tables[path[0]];
                let offset = (at >> 12) as usize & 511;
                let count = (512 - offset).min(((r.gpa + r.len - at) / PAGE) as usize);
                previous = at;
                for i in offset..offset + count {
                    leaf.write(i * 8, mode.entry(r.hpa.0 + (at - r.gpa), 0));
                    at += PAGE;
                }
            }
        }
        Ok(tables)
    }
}

pub(super) struct Tables<B> {
    pub root: B,
    context: Option<B>,
    pub irq: B,
    walk: Vec<B>,
    profile: Profile,
    count: usize,
}

impl<B: Page> Tables<B> {
    pub fn build<P: Platform<Block = B>>(pool: &Pool<P>, profile: Profile, ram: &[NestedRange],
        apic: u8, vectors: &[u8]) -> Result<Self, HalError> {
        if apic == 255 || vectors.is_empty() { return Err(HalError::InvalidArg); }
        let mut used = [false; 256];
        for &v in vectors {
            if !(32..=254).contains(&v) || core::mem::replace(&mut used[usize::from(v)], true) {
                return Err(HalError::InvalidArg);
            }
        }
        let walk = pool.walk(profile.mode, ram)?;
        let irq = pool.alloc(0)?;
        let rid = profile.requester;
        let (root, context) = match profile.mode {
            Mode::Intel { levels, extended, .. } => {
                let root = pool.alloc(0)?;
                let context = pool.alloc(0)?;
                for (i, &v) in vectors.iter().enumerate() {
                    let destination = u64::from(apic) << if extended { 32 } else { 40 };
                    irq.write(i * 16 + 8, 1 << 18 | u64::from(rid));
                    irq.write(i * 16, destination | u64::from(v) << 16 | 1);
                }
                let at = usize::from(rid & 255) * 16;
                context.write(at + 8, DID << 8 | u64::from(levels - 2));
                context.write(at, walk[0].pa() | 1);
                root.write(usize::from(rid >> 8) * 16, context.pa() | 1);
                (root, Some(context))
            }
            Mode::Amd { .. } => {
                // One unsegmented table covers all 16-bit DeviceIDs. A zero
                // DTE passes traffic through. Keep both validity bits set
                // and all rights clear for every unused requester.
                let root = pool.alloc(9)?;
                let at = usize::from(rid) * 32;
                for n in 0..=u16::MAX {
                    if n == rid { continue; }
                    let offset = usize::from(n) * 32;
                    root.write(offset + 8, 2);
                    root.write(offset, 1);
                    root.write(offset + 16, 1);
                }
                for (i, pair) in vectors.chunks(2).enumerate() {
                    let irte = |v: u8| u64::from(v) << 16 | u64::from(apic) << 8 | 1;
                    irq.write(i * 8, irte(pair[0]) | pair.get(1).map_or(0, |&v| irte(v) << 32));
                }
                let length = vectors.len().next_power_of_two().trailing_zeros();
                root.write(at + 8, DID);
                let translation = walk[0].pa() | AMD_RW | 4 << 9 | 2;
                let interrupts = irq.pa() | 2 << 60 | u64::from(length) << 1;
                root.write(at, translation);
                root.write(at + 16, interrupts);
                fence(Ordering::Release);
                root.write(at, translation | 1);
                root.write(at + 16, interrupts | 1);
                (root, None)
            }
        };
        Ok(Self { root, context, irq, walk, profile, count: vectors.len() })
    }

    pub fn message(&self, index: usize) -> Result<(u64, u32), HalError> {
        if index >= self.count { return Err(HalError::InvalidArg); }
        Ok(match self.profile.mode {
            // At most one handle per distinct host vector, so handle bit 15
            // and the subhandle-valid bit are both clear.
            Mode::Intel { .. } => (MSI | (index as u64) << 5 | 1 << 4, 0),
            Mode::Amd { .. } => (MSI, index as u32),
        })
    }

    pub fn withdraw(&self) {
        let rid = self.profile.requester;
        if let Some(context) = &self.context {
            context.write(usize::from(rid & 255) * 16, 0);
            for i in 0..self.count { self.irq.write(i * 16, 0); }
        } else {
            // IV stays set. IntCtl=abort blocks even a stale MSI-X message.
            let at = usize::from(rid) * 32;
            self.root.write(at + 16, self.root.read(at + 16) & !(3 << 60));
            self.root.write(at, self.root.read(at) & !AMD_RW);
        }
        for i in 0..512 { self.walk[0].write(i * 8, 0); }
    }
}
