//! Quiescent nested page-table operations for exclusive PCI assignment.
//! The caller owns the physical device, its BAR layout and the VM lifecycle.

use super::*;
use crate::paging::{PTE_PCD, PTE_PWT};
use alloc::vec::Vec;
use core::ops::Range;

/// A contiguous run in both guest and host physical address spaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NestedRange {
    pub gpa: u64,
    pub hpa: PhysAddr,
    pub len: u64,
}

#[derive(Clone, Copy)]
enum Edit {
    Withdraw,
    Restore,
    Revoke,
    Rollback,
}

fn overlaps(a: u64, len_a: u64, b: u64, len_b: u64) -> bool {
    a < b + len_b && b < a + len_a
}

impl NestedPageTable {
    fn check_extent(&self, gpa: u64, len: u64) -> Result<(), HalError> {
        if self.root_pa.0 == 0 || !(32..=52).contains(&self.phys_addr_bits) || len == 0
            || (gpa | len) % SIZE_4K != 0 || gpa.checked_add(len).is_none_or(|end| end > self.max_gpa()) {
            return Err(HalError::InvalidArg);
        }
        Ok(())
    }

    fn check_mmio_ranges(&self, ranges: &[NestedRange]) -> Result<(), HalError> {
        if ranges.is_empty() { return Err(HalError::InvalidArg); }
        for (i, r) in ranges.iter().enumerate() {
            self.check_extent(r.gpa, r.len)?;
            if r.hpa.0 == 0 || r.hpa.0 % SIZE_4K != 0
                || r.hpa.0.checked_add(r.len).is_none_or(|end| end > 1 << self.phys_addr_bits) {
                return Err(HalError::InvalidArg);
            }
            // A PCI function has few BARs. Check both address spaces without
            // allocating scratch storage, including on the revocation path.
            if ranges[..i].iter().any(|p| overlaps(p.gpa, p.len, r.gpa, r.len)
                || overlaps(p.hpa.0, p.len, r.hpa.0, r.len)) {
                return Err(HalError::AlreadyMapped);
            }
        }
        Ok(())
    }

    fn mmio_flags(&self) -> u64 {
        NPT_EPT_SHARED | NPT_EPT_READONLY | match self.format {
            // MakepadOS PAT slot 3 is UC. EPT type zero is UC and IPAT
            // prevents the guest PAT from changing that memory type.
            NestedPtFormat::AmdNpt => PTE_PRESENT | PTE_WRITABLE | PTE_USER | PTE_NX | PTE_PCD | PTE_PWT,
            NestedPtFormat::IntelEpt => EPT_READ | EPT_WRITE | EPT_IPAT,
        }
    }

    /// Visit every existing physical extent, including table storage (no GPA).
    /// This also catches aliases outside the requested guest memory slot.
    #[allow(unsafe_code)]
    unsafe fn visit_backing<M: PageTableMem>(&self, mem: &M, table: PhysAddr, level: usize, base: u64,
        check: &mut impl FnMut(Option<u64>, PhysAddr, u64) -> Result<(), HalError>) -> Result<(), HalError> {
        check(None, table, SIZE_4K)?;
        let size = 1u64 << (12 + 9 * level);
        // SAFETY: the live root and all descendants are quiescent for the walk.
        for (slot, &entry) in unsafe { mem.table_ref(table) }.iter().enumerate() {
            if entry == 0 { continue; }
            if !self.entry_present(entry) || (level > 1 && self.entry_huge(entry)) {
                return Err(HalError::Unsupported);
            }
            let gpa = base + slot as u64 * size;
            let pa = PhysAddr(entry & PTE_ADDR_MASK);
            if level == 0 || self.entry_huge(entry) {
                check(Some(gpa), pa, size)?;
            } else {
                if entry & self.non_leaf_bits() != self.non_leaf_bits() { return Err(HalError::InvalidArg); }
                // SAFETY: a present non-leaf references a live child of this table.
                unsafe { self.visit_backing(mem, pa, level - 1, gpa, check)?; }
            }
        }
        Ok(())
    }

    /// Install disjoint, writable, NX and uncached BAR extents, using huge
    /// leaves only when both addresses and the remaining length allow it.
    /// On any error the original tree is restored, including its table pages.
    ///
    /// # Safety
    /// Own the live root and exclude all hardware and software walkers through
    /// return. Supply approved device memory outside host RAM, split around
    /// all trapped pages (including MSI-X table and PBA). Keep the assignment
    /// exclusive until successful revocation. The callback must synchronously
    /// invalidate this root on every CPU before admission can reopen.
    #[allow(unsafe_code)]
    pub unsafe fn map_mmio_ranges<M: AtomicPageTableMem>(&mut self, mem: &mut M, ranges: &[NestedRange],
        allow_2m: bool, shootdown: impl FnOnce() -> Result<(), HalError>) -> Result<(), HalError> {
        self.check_mmio_ranges(ranges)?;
        // SAFETY: no mappings can change between the preflight and installation.
        unsafe {
            self.visit_backing(mem, self.root_pa, 3, 0, &mut |gpa, pa, size| {
                if ranges.iter().any(|r| overlaps(r.hpa.0, r.len, pa.0, size)
                    || gpa.is_some_and(|at| overlaps(r.gpa, r.len, at, size))) {
                    return Err(HalError::AlreadyMapped);
                }
                Ok(())
            })?;
        }

        // Journal only new intermediate tables. The ranges and committed
        // prefix identify every new leaf, independent of the chosen sizes.
        let flags = self.mmio_flags();
        let mut created = Vec::new();
        let mut mapped = 0;
        let result = (|| {
            for r in ranges {
                let mut offset = 0;
                while offset < r.len {
                    let gpa = r.gpa + offset;
                    let pa = PhysAddr(r.hpa.0 + offset);
                    let mut huge = allow_2m && (gpa | pa.0) % SIZE_2M == 0 && r.len - offset >= SIZE_2M;
                    loop {
                        let bits = if huge { flags | PTE_HUGE } else { flags };
                        // SAFETY: the checked ranges are vacant and this root is exclusive.
                        let published = unsafe {
                            self.map_leaf(mem, gpa, pa, bits, |new| {
                                if new.iter().any(|&(_, _, page)| ranges.iter().any(|r| overlaps(r.hpa.0, r.len, page.0, SIZE_4K))) {
                                    return Err(HalError::InvalidArg);
                                }
                                created.try_reserve(new.len()).map_err(|_| HalError::OutOfMemory)?;
                                created.extend_from_slice(new);
                                Ok(())
                            })
                        };
                        // An existing, empty PT can occupy an otherwise vacant PDE.
                        if huge && published == Err(HalError::AlreadyMapped) {
                            huge = false;
                            continue;
                        }
                        published?;
                        break;
                    }
                    let size = if huge { SIZE_2M } else { SIZE_4K };
                    offset += size;
                    mapped += size;
                }
            }
            shootdown()
        })();
        if result.is_err() {
            // No walker could have cached these new mappings or branches.
            // SAFETY: the prefix comprises exactly the successfully linked leaves.
            unsafe {
                for r in ranges {
                    if mapped == 0 { break; }
                    let len = mapped.min(r.len);
                    self.edit_mmio(mem, self.root_pa, 3, r.gpa..r.gpa + len, Edit::Rollback);
                    mapped -= len;
                }
                Self::rollback_created(mem, &created);
            }
        }
        result
    }

    /// Withdraw whole, physically matching BAR leaves without allocating.
    /// Failure leaves the original mappings in place and the device held.
    /// Success permits device release only after separately draining DMA.
    ///
    /// # Safety
    /// Supply the assigned ranges. As for `map_mmio_ranges`, keep the entire
    /// root quiescent and invalidate every cached translation synchronously.
    #[allow(unsafe_code)]
    pub unsafe fn revoke_mmio_ranges<M: AtomicPageTableMem>(&mut self, mem: &mut M, ranges: &[NestedRange],
        shootdown: impl FnOnce() -> Result<(), HalError>) -> Result<(), HalError> {
        self.check_mmio_ranges(ranges)?;
        for r in ranges {
            let mut offset = 0;
            while offset < r.len {
                // SAFETY: the assigned tree is live and excluded from other walks.
                let (pa, flags, size) = unsafe { self.whole_leaf(mem, r.gpa + offset, r.len - offset)? };
                if flags != self.mmio_flags() || pa.0 != r.hpa.0 + offset { return Err(HalError::NotMapped); }
                offset += size;
            }
        }
        let mut edit = |action| {
            for r in ranges {
                // SAFETY: the preflight proved these are disjoint whole leaves.
                unsafe { self.edit_mmio(mem, self.root_pa, 3, r.gpa..r.gpa + r.len, action); }
            }
        };
        edit(Edit::Withdraw);
        let result = shootdown();
        edit(if result.is_ok() { Edit::Revoke } else { Edit::Restore });
        result
    }

    // The address, size and A/D bits survive withdrawal. A failed
    // invalidation can restore the exact original entries without a journal.
    #[allow(unsafe_code)]
    unsafe fn edit_mmio<M: PageTableMem>(&self, mem: &mut M, table: PhysAddr, level: usize, range: Range<u64>, action: Edit) {
        let span = 1u64 << (12 + 9 * level);
        let mask = match self.format {
            NestedPtFormat::AmdNpt => PTE_PRESENT,
            NestedPtFormat::IntelEpt => EPT_READ | EPT_WRITE,
        };
        let mut at = range.start;
        while at < range.end {
            let next = range.end.min((at | (span - 1)) + 1);
            let slot = pt_index(at, level);
            // SAFETY: every path to a preflighted leaf remains exclusively
            // owned. Only successful invalidation permits pruning empty tables.
            unsafe {
                let entry = mem.table_ref(table)[slot];
                if level == 0 || self.entry_huge(entry) {
                    mem.table_mut(table)[slot] = match action {
                        Edit::Withdraw => entry & !mask,
                        Edit::Restore => entry | mask,
                        Edit::Revoke | Edit::Rollback => 0,
                    };
                } else {
                    let child = PhysAddr(entry & PTE_ADDR_MASK);
                    self.edit_mmio(mem, child, level - 1, at..next, action);
                    if matches!(action, Edit::Revoke) && mem.table_ref(child).iter().all(|&e| e == 0) {
                        mem.table_mut(table)[slot] = 0;
                        mem.free_pt_frame(child);
                    }
                }
            }
            at = next;
        }
    }

    // Return the stable flags, excluding page size and hardware A/D updates.
    #[allow(unsafe_code)]
    unsafe fn whole_leaf<M: AtomicPageTableMem>(&self, mem: &M, gpa: u64, remaining: u64) -> Result<(PhysAddr, u64, u64), HalError> {
        // SAFETY: all tables remain alive and stable for the caller's walk.
        let leaf = unsafe { self.find_leaf(mem, gpa) }.ok_or(HalError::NotMapped)?;
        if leaf.level > 1 { return Err(HalError::Unsupported); }
        let size = if leaf.level == 1 { SIZE_2M } else { SIZE_4K };
        let pa = PhysAddr(leaf.entry & PTE_ADDR_MASK);
        if gpa % size != 0 || remaining < size { return Err(HalError::UnalignedAddress); }
        if pa.0 == 0 || pa.0 % size != 0 || pa.0 + size > 1 << self.phys_addr_bits {
            return Err(HalError::InvalidArg);
        }
        let ad = match self.format {
            NestedPtFormat::AmdNpt => (1 << 5) | (1 << 6),
            NestedPtFormat::IntelEpt => (1 << 8) | (1 << 9),
        };
        let flags = leaf.entry & !(PTE_ADDR_MASK | ad | if leaf.level == 1 { PTE_HUGE } else { 0 });
        Ok((pa, flags, size))
    }

    /// Resolve an entire approved memory slot into ordered physical DMA runs.
    /// Reject holes, partial huge pages, non-private or non-writable memory,
    /// and aliases anywhere in this root, including the paging structures.
    ///
    /// # Safety
    /// Supply a kernel-owned RAM slot of a never-frozen private VM. The root
    /// must be quiescent and all backing must stay pinned and unchanged until
    /// the device is fenced and the DMA mappings have been invalidated.
    #[allow(unsafe_code)]
    pub unsafe fn private_ram_ranges<M: AtomicPageTableMem>(&self, mem: &M, gpa: u64, len: u64) -> Result<Vec<NestedRange>, HalError> {
        self.check_extent(gpa, len)?;
        let rw = self.encode_leaf(NestedPerms::RW, false)?;
        let rwx = self.encode_leaf(NestedPerms::RWX, false)?;
        let mut runs: Vec<NestedRange> = Vec::new();
        let mut at = gpa;
        while at < gpa + len {
            // SAFETY: the caller holds the entire approved RAM slot stable.
            let (hpa, flags, size) = unsafe { self.whole_leaf(mem, at, gpa + len - at)? };
            if flags != rw && flags != rwx { return Err(HalError::InvalidArg); }
            if let Some(last) = runs.last_mut().filter(|r| r.hpa.0 + r.len == hpa.0) {
                last.len += size;
            } else {
                runs.try_reserve(1).map_err(|_| HalError::OutOfMemory)?;
                runs.push(NestedRange { gpa: at, hpa, len: size });
            }
            at += size;
        }

        // A physical address must identify exactly one guest byte. Sorting
        // the coalesced runs avoids a per-page ownership bitmap.
        runs.sort_unstable_by_key(|r| r.hpa);
        if runs.windows(2).any(|w| w[0].hpa.0 + w[0].len > w[1].hpa.0) {
            return Err(HalError::AlreadyMapped);
        }
        // SAFETY: this is the same quiescent tree as the slot walk above.
        unsafe {
            self.visit_backing(mem, self.root_pa, 3, 0, &mut |guest, pa, size| {
                let i = runs.partition_point(|r| r.hpa.0 + r.len <= pa.0);
                if let Some(r) = runs.get(i).filter(|r| r.hpa.0 < pa.0 + size) {
                    if pa.0 < r.hpa.0 || pa.0 + size > r.hpa.0 + r.len || guest != Some(r.gpa + (pa.0 - r.hpa.0)) {
                        return Err(HalError::AlreadyMapped);
                    }
                }
                Ok(())
            })?;
        }
        runs.sort_unstable_by_key(|r| r.gpa);
        Ok(runs)
    }
}
