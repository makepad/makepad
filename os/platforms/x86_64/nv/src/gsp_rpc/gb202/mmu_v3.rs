//! NV_MMU_VER3 for one or more contiguous 2 MiB GPU VA windows under a single
//! PD0 page, per nvidia.gb202-gsp r19. Populate and sync before
//! SET_PAGE_DIRECTORY. Keep all table pages alive until the device has stopped
//! using the directory.

use crate::gsp_boot::{validate_dma, PAGE};
use crate::{DmaBuf, NvError, NvTransport};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{fence, Ordering};

const WINDOW: u64 = 1 << 21;
const PD0_SLOTS: usize = 256;
pub(crate) const PHYS_LIMIT: u64 = 1 << 52;
pub(crate) const SPARSE_VA_LIMIT: u64 = 1 << 38; // 256 GiB under a single PD2 slot
// PD1 entries above the SM local and shared windows are dedicated to user VRAM frames.
pub(crate) const LARGE_VA_BASE: u64 = 8 << 30;
const PAGE_MASK: u64 = PAGE as u64 - 1;
const COHERENT_PDE: u64 = (2 << 1) | (1 << 3); // uncached, ATS allowed

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Aperture {
    /// Pitch-linear GDDR7 VRAM (`PTE KIND = 0x0`, `vram_phys | 0x081`).
    Vram,
    /// Block-linear GDDR7 VRAM (`PTE KIND = 0x6` `NV_MMU_PTE_KIND_GENERIC_MEMORY`, `vram_phys | 0x681`).
    VramBlockLinear,
    /// Read-only pitch GDDR7 VRAM (`PCF = 0x14`, `vram_phys | 0x0a1`).
    VramRo,
    /// Privileged RW GR context buffer in VRAM (`PCF = 0x12`, `vram_phys | 0x091`).
    VramPrivRw,
    /// Privileged RO GR context buffer in VRAM (`PCF = 0x16`, `vram_phys | 0x0b1`).
    VramPrivRo,
    /// Coherent host SYSMEM uncached-ACD (`host_phys | 0x08d`).
    Coherent,
}

impl Aperture {
    const fn pte_flags(self) -> u64 {
        match self {
            Aperture::Coherent => 1 | (2 << 1) | (0x11 << 3),
            Aperture::Vram => 1 | (0x10 << 3),
            Aperture::VramBlockLinear => 1 | (0x10 << 3) | (0x6 << 8),
            Aperture::VramRo => 1 | (0x14 << 3),
            Aperture::VramPrivRw => 1 | (0x12 << 3),
            Aperture::VramPrivRo => 1 | (0x16 << 3),
        }
    }

    const fn is_coherent(self) -> bool {
        matches!(self, Aperture::Coherent)
    }
}

pub struct PageTables<'a, T: NvTransport> {
    base: u64,
    dir: [DmaBuf<'a, T>; 5], // PGD, PD3, PD2, PD1, PD0
    spts: Vec<DmaBuf<'a, T>>,
}

impl<'a, T: NvTransport> PageTables<'a, T> {
    pub fn new(tx: &'a T, window_base: u64) -> Result<Self, NvError> {
        Self::new_windows(tx, window_base, 1)
    }

    pub fn new_windows(tx: &'a T, window_base: u64, windows: usize) -> Result<Self, NvError> {
        let first_pd0 = ((window_base >> 21) & 255) as usize;
        if window_base >= 1 << 57 || window_base % WINDOW != 0
            || windows == 0 || first_pd0 + windows > PD0_SLOTS
        {
            return Err(NvError::Mmu("invalid VER3 VA window"));
        }
        let alloc = || DmaBuf::new(tx, PAGE, 0);
        let dir = [alloc()?, alloc()?, alloc()?, alloc()?, alloc()?];
        let mut spts = Vec::with_capacity(windows);
        for _ in 0..windows {
            spts.push(alloc()?);
        }
        validate_dma(&tx.pci_desc(), dir.iter().chain(&spts))?;
        if dir.iter().chain(&spts).any(|page| page.len() != PAGE || page.dma() >= PHYS_LIMIT) {
            return Err(NvError::Mmu("invalid VER3 table page"));
        }
        for page in dir.iter().chain(&spts) {
            page.fill(0, PAGE, 0)?;
        }
        let offsets = [
            (window_base >> 56) * 8,
            ((window_base >> 47) & 511) * 8,
            ((window_base >> 38) & 511) * 8,
            ((window_base >> 29) & 511) * 8,
        ];
        for (pair, offset) in dir.windows(2).zip(offsets) {
            pair[0].write_u64(offset as usize, pair[1].dma() | COHERENT_PDE)?;
        }
        for (i, spt) in spts.iter().enumerate() {
            // Dual PDE: SPT sits in the upper half of each 16-byte PD0 slot.
            let offset = (first_pd0 + i) * 16 + 8;
            dir[4].write_u64(offset, spt.dma() | COHERENT_PDE)?;
        }
        Ok(Self { base: window_base, dir, spts })
    }

    pub fn buffers(&self) -> Vec<&DmaBuf<'a, T>> {
        self.dir.iter().chain(&self.spts).collect()
    }

    pub fn root_dma(&self) -> u64 {
        self.dir[0].dma()
    }

    fn span_bytes(&self) -> u64 {
        (self.spts.len() as u64) * WINDOW
    }

    /// Map whole pages, rejecting any VA overlap or same-aperture physical alias
    /// before writing the first PTE. Coherent mappings must exclude the tables.
    pub fn map(&mut self, va: u64, phys: u64, bytes: usize, aperture: Aperture) -> Result<(), NvError> {
        let len = bytes as u64;
        if bytes == 0 || bytes % PAGE != 0 || (va | phys) & PAGE_MASK != 0 || phys == 0
            || va < self.base || va.checked_add(len).is_none_or(|end| end > self.base + self.span_bytes())
            || phys.checked_add(len).is_none_or(|end| end > PHYS_LIMIT)
        {
            return Err(NvError::Mmu("invalid VER3 mapping range"));
        }
        let physical = phys..phys + len;
        if aperture == Aperture::Coherent
            && self.dir.iter().chain(&self.spts).any(|page| physical.contains(&page.dma()))
        {
            return Err(NvError::Mmu("VER3 mapping overlaps page tables"));
        }
        let first = (va - self.base) as usize / PAGE;
        let indices = first..first + bytes / PAGE;
        let flags = aperture.pte_flags();
        let slots_per_spt = PAGE / 8;
        for (w, spt) in self.spts.iter().enumerate() {
            let base_index = w * slots_per_spt;
            for local in 0..slots_per_spt {
                let pte = spt.read_u64(local * 8)?;
                if pte == 0 { continue; }
                let global = base_index + local;
                if indices.contains(&global) {
                    return Err(NvError::Mmu("VER3 mapping overlaps a live VA"));
                }
                if (pte & 6) == (flags & 6) && physical.contains(&(pte & !PAGE_MASK)) {
                    return Err(NvError::Mmu("VER3 mapping aliases a physical page"));
                }
            }
        }
        for (i, global) in indices.enumerate() {
            let spt = &self.spts[global / slots_per_spt];
            let local = global % slots_per_spt;
            spt.write_u64(local * 8, (phys + (i * PAGE) as u64) | flags)?;
        }
        Ok(())
    }

    pub fn sync(&self) -> Result<(), NvError> {
        for spt in &self.spts {
            spt.sync()?;
        }
        for page in self.dir.iter().rev() {
            page.sync()?;
        }
        fence(Ordering::SeqCst);
        Ok(())
    }
}

struct LargeDirectory<'a, T: NvTransport> {
    page: DmaBuf<'a, T>,
    used: usize,
}

// Dirty entries sort from leaves to the root. A link is published only after
// the whole page it addresses, including unused zeroes, has reached the GPU.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DirtyPage {
    Spt(u64),
    Pd0(usize),
    Large(usize),
    Pd1,
    Pd2,
    Pd3,
    Pgd,
}

/// On-demand multi-PD0 NV_MMU_VER3 page tables covering `[0x0020_0000, 1 << 38)`.
/// Allocates PD0 and 2 MiB SPT pages lazily so widely aligned GR0 context
/// buffers (such as `ATTRIBUTE_CB`) consume no page tables for unmapped gaps.
pub struct SparsePageTables<'a, T: NvTransport> {
    tx: &'a T,
    top: [DmaBuf<'a, T>; 4], // PGD, PD3, PD2, PD1
    pd0s: BTreeMap<usize, DmaBuf<'a, T>>,
    spts: BTreeMap<u64, DmaBuf<'a, T>>,
    large: BTreeMap<usize, LargeDirectory<'a, T>>,
    dirty: BTreeSet<DirtyPage>,
    // Guest imports can be a long scatter list of independent 4 KiB
    // frames. Disjoint ordered intervals need just one predecessor check.
    mappings: BTreeMap<u64, (u64, u64, bool)>, // VA -> (end, physical, coherent)
    physical: [BTreeMap<u64, u64>; 2], // physical -> end, per aperture
    directories: BTreeSet<u64>,
}

impl<'a, T: NvTransport> SparsePageTables<'a, T> {
    pub fn new(tx: &'a T) -> Result<Self, NvError> {
        let alloc = || -> Result<DmaBuf<'a, T>, NvError> {
            let page = DmaBuf::new(tx, PAGE, 0)?;
            if page.len() != PAGE || page.dma() == 0 || page.dma() >= PHYS_LIMIT {
                return Err(NvError::Mmu("invalid sparse VER3 table page"));
            }
            page.fill(0, PAGE, 0)?;
            Ok(page)
        };
        let top = [alloc()?, alloc()?, alloc()?, alloc()?];
        validate_dma(&tx.pci_desc(), top.iter())?;
        for pair in top.windows(2) {
            pair[0].write_u64(0, pair[1].dma() | COHERENT_PDE)?;
        }
        let dirty = [DirtyPage::Pgd, DirtyPage::Pd3, DirtyPage::Pd2, DirtyPage::Pd1].into();
        let directories = top.iter().map(DmaBuf::dma).collect();
        Ok(Self { tx, top, dirty, pd0s: BTreeMap::new(), spts: BTreeMap::new(), large: BTreeMap::new(),
            mappings: BTreeMap::new(), physical: Default::default(), directories })
    }

    pub fn root_dma(&self) -> u64 {
        self.top[0].dma()
    }

    pub fn buffers(&self) -> Vec<&DmaBuf<'a, T>> {
        self.top.iter().chain(self.pd0s.values()).chain(self.spts.values()).chain(self.large.values().map(|d| &d.page)).collect()
    }

    pub(crate) fn table_bytes(&self) -> u64 { self.directories.len() as u64 * PAGE as u64 }

    pub(crate) fn extra_table_bytes(&self, va: u64, bytes: u64) -> Result<u64, NvError> {
        let end = va.checked_add(bytes).filter(|&n| n <= SPARSE_VA_LIMIT && n > va)
            .ok_or(NvError::Mmu("bad VER3 reservation"))? - 1;
        let small = ((va >> 21)..=(end >> 21)).filter(|n| !self.spts.contains_key(n)).count();
        let pd = ((va >> 29) as usize..=(end >> 29) as usize).filter(|n| !self.pd0s.contains_key(n)).count();
        Ok((small + pd) as u64 * PAGE as u64)
    }

    fn alloc_table_page(&self) -> Result<DmaBuf<'a, T>, NvError> {
        let page = DmaBuf::new(self.tx, PAGE, 0)?;
        if page.len() != PAGE || page.dma() == 0 || page.dma() >= PHYS_LIMIT {
            return Err(NvError::Mmu("invalid sparse VER3 table page"));
        }
        validate_dma(&self.tx.pci_desc(), core::iter::once(&page))?;
        if self.directories.contains(&page.dma())
            || self.physical[1].range(..=page.dma()).next_back().is_some_and(|(_, &end)| end > page.dma()) {
            return Err(NvError::Mmu("sparse VER3 page table aliases a mapped page"));
        }
        page.fill(0, PAGE, 0)?;
        Ok(page)
    }

    fn ensure_spt(&mut self, slot_2m: u64) -> Result<(), NvError> {
        if self.spts.contains_key(&slot_2m) {
            return Ok(());
        }
        let pd1_idx = (slot_2m >> 8) as usize;
        let pd0_idx = (slot_2m & 255) as usize;
        if pd1_idx >= 512 {
            return Err(NvError::Mmu("sparse VER3 VA past PD1"));
        }
        if !self.pd0s.contains_key(&pd1_idx) {
            let pd0 = self.alloc_table_page()?;
            self.top[3].write_u64(pd1_idx * 8, pd0.dma() | COHERENT_PDE)?;
            self.directories.insert(pd0.dma());
            self.pd0s.insert(pd1_idx, pd0);
            self.dirty.insert(DirtyPage::Pd1);
            self.dirty.insert(DirtyPage::Pd0(pd1_idx));
        }
        let spt = self.alloc_table_page()?;
        let pd0 = self.pd0s.get(&pd1_idx).ok_or(NvError::Mmu("missing sparse PD0"))?;
        pd0.write_u64(pd0_idx * 16 + 8, spt.dma() | COHERENT_PDE)?;
        self.directories.insert(spt.dma());
        self.spts.insert(slot_2m, spt);
        self.dirty.insert(DirtyPage::Pd0(pd1_idx));
        self.dirty.insert(DirtyPage::Spt(slot_2m));
        Ok(())
    }

    /// Prepare all directories before publishing any terminal PTE. A request
    /// that exhausts DMA memory leaves the live tree untouched.
    pub(crate) fn prepare_large(&mut self, va: u64, frames: &[u64]) -> Result<(), NvError> {
        let len = frames.len() as u64 * WINDOW;
        if frames.is_empty() || va < LARGE_VA_BASE || va % WINDOW != 0
            || va.checked_add(len).is_none_or(|end| end > SPARSE_VA_LIMIT)
            || frames.iter().any(|&p| p == 0 || p % WINDOW != 0 || p >= 1 << 40)
        {
            return Err(NvError::Mmu("invalid VER3 2 MiB mapping"));
        }
        let mut new = Vec::new();
        for index in (va >> 29) as usize..=((va + len - 1) >> 29) as usize {
            if self.pd0s.contains_key(&index) { return Err(NvError::Mmu("VER3 directory already in use for small pages")); }
            if !self.large.contains_key(&index) {
                let page = self.alloc_table_page()?;
                new.push((index, LargeDirectory { page, used: 0 }));
            }
        }
        self.directories.extend(new.iter().map(|(_, dir)| dir.page.dma()));
        self.large.extend(new);
        Ok(())
    }

    /// nvidia.gb202-gsp r23. The caller owns these VA slots and physical frames. A VER3 terminal
    /// PTE occupies the low word of a dual PD0 slot; its SPT half stays zero.
    /// Repeatable after a DMA sync failure. Keep emptied directories until the
    /// caller has invalidated the TLB, including paging-structure caches.
    pub(crate) fn write_large(&mut self, va: u64, frames: &[u64], aperture: Aperture, valid: bool) -> Result<(), NvError> {
        if !matches!(aperture, Aperture::Vram | Aperture::VramBlockLinear) {
            return Err(NvError::Mmu("unsupported large VER3 aperture"));
        }
        let mut start = 0;
        while start < frames.len() {
            let at = va + start as u64 * WINDOW;
            let index = (at >> 29) as usize;
            let slot = ((at >> 21) & 255) as usize;
            let count = (PD0_SLOTS - slot).min(frames.len() - start);
            let dir = self.large.get_mut(&index).ok_or(NvError::Mmu("missing large VER3 directory"))?;
            let mut changed = false;
            for (i, &phys) in frames[start..start + count].iter().enumerate() {
                let off = (slot + i) * 16;
                let old = dir.page.read_u64(off)?;
                let pte = if valid { phys | aperture.pte_flags() } else { 0 };
                if old == pte { continue; }
                dir.page.write_u64(off, pte)?;
                dir.used = dir.used - usize::from(old != 0) + usize::from(valid);
                changed = true;
            }
            if changed { self.dirty.insert(DirtyPage::Large(index)); }
            let child = if dir.used == 0 { 0 } else { dir.page.dma() | COHERENT_PDE };
            if self.top[3].read_u64(index * 8)? != child {
                self.top[3].write_u64(index * 8, child)?;
                self.dirty.insert(DirtyPage::Pd1);
            }
            start += count;
        }
        self.sync()
    }

    pub(crate) fn reclaim_large(&mut self) {
        self.large.retain(|_, dir| {
            if dir.used == 0 { self.directories.remove(&dir.page.dma()); }
            dir.used != 0
        });
    }

    pub(crate) fn large_physical(&self, va: u64) -> Option<u64> {
        let dir = self.large.get(&((va >> 29) as usize))?;
        let pte = dir.page.read_u64((((va >> 21) & 255) * 16) as usize).ok()?;
        (pte & 1 != 0).then(|| (pte & !PAGE_MASK) + (va % WINDOW))
    }

    pub fn map(&mut self, va: u64, phys: u64, bytes: usize, aperture: Aperture) -> Result<(), NvError> {
        let len = bytes as u64;
        if bytes == 0 || bytes % PAGE != 0 || (va | phys) & PAGE_MASK != 0 || phys == 0 || va < WINDOW
            || va.checked_add(len).is_none_or(|end| end > SPARSE_VA_LIMIT)
            || phys.checked_add(len).is_none_or(|end| end > PHYS_LIMIT)
        {
            return Err(NvError::Mmu("invalid sparse VER3 mapping range"));
        }
        let directories = (va >> 29) as usize..=((va + len - 1) >> 29) as usize;
        if self.large.range(directories).next().is_some() {
            return Err(NvError::Mmu("VER3 directory in use for large pages"));
        }
        let va_range = va..va + len;
        let phys_range = phys..phys + len;
        let is_coh = aperture.is_coherent();
        if is_coh && self.directories.range(phys_range.clone()).next().is_some() {
            return Err(NvError::Mmu("sparse VER3 mapping overlaps page tables"));
        }
        if self.mappings.range(..va_range.end).next_back().is_some_and(|(_, &(end, _, _))| end > va) {
            return Err(NvError::Mmu("sparse VER3 mapping overlaps a live VA"));
        }
        if self.physical[is_coh as usize].range(..phys_range.end).next_back().is_some_and(|(_, &end)| end > phys) {
            return Err(NvError::Mmu("sparse VER3 mapping aliases a physical page"));
        }
        let first_slot = va >> 21;
        let last_slot = (va + len - 1) >> 21;
        for slot in first_slot..=last_slot {
            self.ensure_spt(slot)?;
        }
        if is_coh && self.directories.range(phys_range.clone()).next().is_some() {
            return Err(NvError::Mmu("sparse VER3 mapping overlaps new page tables"));
        }
        self.write_small(va, bytes, phys | aperture.pte_flags())?;
        self.mappings.insert(va, (va_range.end, phys, is_coh));
        self.physical[is_coh as usize].insert(phys, phys_range.end);
        Ok(())
    }

    // A nonzero first entry maps consecutive frames. Zero clears the range.
    fn write_small(&mut self, mut va: u64, bytes: usize, mut pte: u64) -> Result<(), NvError> {
        let end = va + bytes as u64;
        while va < end {
            let slot = va >> 21;
            let spt = self.spts.get(&slot).ok_or(NvError::Mmu("missing sparse SPT"))?;
            let limit = end.min((slot + 1) << 21);
            let mut changed = false;
            while va < limit {
                let off = ((va >> 12) & 511) as usize * 8;
                if spt.read_u64(off)? != pte {
                    spt.write_u64(off, pte)?;
                    changed = true;
                }
                va += PAGE as u64;
                if pte != 0 { pte += PAGE as u64; }
            }
            if changed { self.dirty.insert(DirtyPage::Spt(slot)); }
        }
        Ok(())
    }

    /// Change the aperture/PCF flags of mapped pages, e.g. upgrading a zeroed
    /// GR0 context buffer to `VramPrivRw` or `VramPrivRo`.
    /// Caller must `sync()` and flush the GPU MMU TLB before GPU use.
    pub fn remap_aperture(&mut self, va: u64, bytes: usize, aperture: Aperture) -> Result<(), NvError> {
        let len = bytes as u64;
        if bytes == 0 || bytes % PAGE != 0 || va & PAGE_MASK != 0 {
            return Err(NvError::Mmu("invalid sparse VER3 remap range"));
        }
        let va_range = va..va.checked_add(len).ok_or(NvError::Mmu("remap range wraps"))?;
        let (&start, &(end, base, coherent)) = self.mappings.range(..=va).next_back()
            .ok_or(NvError::Mmu("remap range not mapped"))?;
        if end < va_range.end { return Err(NvError::Mmu("remap range not mapped")); }
        if coherent != aperture.is_coherent() {
            return Err(NvError::Mmu("remap cannot switch between SYSMEM and VRAM"));
        }
        let phys = base + (va - start);
        self.write_small(va, bytes, phys | aperture.pte_flags())
    }

    /// Zero all PTEs of an exact previously mapped range and remove it from the
    /// active alias table. Caller must `sync()` and flush the GPU MMU TLB.
    pub fn unmap(&mut self, va: u64, bytes: usize) -> Result<(), NvError> {
        let len = bytes as u64;
        let va_range = va..va.checked_add(len).ok_or(NvError::Mmu("unmap range wraps"))?;
        let &(_, phys, coherent) = self.mappings.get(&va).filter(|&&(end, _, _)| end == va_range.end)
            .ok_or(NvError::Mmu("unmap range not mapped"))?;
        self.write_small(va, bytes, 0)?;
        self.mappings.remove(&va);
        self.physical[coherent as usize].remove(&phys);
        Ok(())
    }

    pub fn sync(&mut self) -> Result<(), NvError> {
        self.sync_with(DmaBuf::sync)
    }

    fn sync_with(&mut self, mut publish: impl FnMut(&DmaBuf<'a, T>) -> Result<(), NvError>) -> Result<(), NvError> {
        if self.dirty.is_empty() { return Ok(()); }
        while let Some(&entry) = self.dirty.first() {
            let page = match entry {
                DirtyPage::Spt(i) => &self.spts[&i],
                DirtyPage::Pd0(i) => &self.pd0s[&i],
                DirtyPage::Large(i) => &self.large[&i].page,
                DirtyPage::Pd1 => &self.top[3],
                DirtyPage::Pd2 => &self.top[2],
                DirtyPage::Pd3 => &self.top[1],
                DirtyPage::Pgd => &self.top[0],
            };
            publish(page)?;
            // A failed sync leaves this page and its parents pending.
            self.dirty.pop_first();
        }
        fence(Ordering::SeqCst);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SimNvTransport;

    fn word(tx: &SimNvTransport, dma: u64) -> u64 {
        let mut bytes = [0; 8];
        assert!(tx.sys_read(dma, &mut bytes));
        u64::from_le_bytes(bytes)
    }

    // Follow device addresses only, including the SPT half of the dual PDE.
    fn walk(tx: &SimNvTransport, mut table: u64, va: u64) -> u64 {
        for (shift, mask) in [(56, 1u64), (47, 511), (38, 511), (29, 511), (21, 255)] {
            let index = (va >> shift) & mask;
            let offset = if shift == 21 { index * 16 + 8 } else { index * 8 };
            let pde = word(tx, table + offset);
            assert_eq!(pde & 0xfff, 0x0c);
            table = pde & !0xfff;
        }
        word(tx, table + ((va >> 12) & 511) * 8)
    }

    #[test]
    fn copy_window_walks_all_eight_buffers_and_leaves_every_other_entry_zero() {
        let tx = SimNvTransport::default();
        let base = 0x20_0000;
        let mut tables = PageTables::new(&tx, base).unwrap();
        assert_eq!(tx.live_dma_allocs(), 6);
        let mut expected = [0u64; 512];
        for (i, first) in [0, 16, 32, 48, 64, 65, 66, 67].into_iter().enumerate() {
            let count = if i < 4 { 16 } else { 1 };
            let (phys, aperture, flags) = if i < 2 {
                (0x0200_0000 + i as u64 * 0x10_0000, Aperture::Vram, 0x81)
            } else {
                (0x2_0000_0000 + i as u64 * 0x10_0000, Aperture::Coherent, 0x8d)
            };
            tables.map(base + (first * PAGE) as u64, phys, count * PAGE, aperture).unwrap();
            for page in 0..count {
                expected[first + page] = (phys + (page * PAGE) as u64) | flags;
            }
        }
        tables.sync().unwrap();
        let pages = tables.buffers();
        for (pair, used) in pages.windows(2).zip([0, 0, 0, 0, 24]) {
            for offset in (0..4096).step_by(8) {
                let expected = if offset == used { pair[1].dma() | 0x0c } else { 0 };
                assert_eq!(pair[0].read_u64(offset).unwrap(), expected);
            }
        }
        for (i, pte) in expected.into_iter().enumerate() {
            assert_eq!(walk(&tx, tables.root_dma(), base + (i * PAGE) as u64), pte);
        }
        drop(tables);
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn multi_window_maps_24mib_vram_across_contiguous_spts() {
        let tx = SimNvTransport::default();
        let base = 0x20_0000;
        let mut tables = PageTables::new_windows(&tx, base, 13).unwrap();
        assert_eq!(tx.live_dma_allocs(), 18);
        let fb_va = base + WINDOW;
        let fb_phys = 0x0400_0000u64;
        let fb_bytes = 24 * 1024 * 1024;
        tables.map(fb_va, fb_phys, fb_bytes, Aperture::Vram).unwrap();
        tables.sync().unwrap();
        assert_eq!(walk(&tx, tables.root_dma(), fb_va), fb_phys | 0x81);
        assert_eq!(walk(&tx, tables.root_dma(), fb_va + 0x00b4_0000), (fb_phys + 0x00b4_0000) | 0x81);
        assert_eq!(walk(&tx, tables.root_dma(), fb_va + fb_bytes as u64 - PAGE as u64),
            (fb_phys + fb_bytes as u64 - PAGE as u64) | 0x81);
        assert_eq!(walk(&tx, tables.root_dma(), base), 0);
        assert!(PageTables::new_windows(&tx, base, 0).is_err());
        assert!(PageTables::new_windows(&tx, base, 256).is_err());
        drop(tables);
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn vram_block_linear_sets_kind_6_and_rejects_vram_alias() {
        let tx = SimNvTransport::default();
        let base = 0x20_0000;
        let mut tables = PageTables::new(&tx, base).unwrap();
        let bl_phys = 0x0400_0000u64;
        tables.map(base, bl_phys, 2 * PAGE, Aperture::VramBlockLinear).unwrap();
        // Same VRAM physical page under Pitch must be rejected as a physical alias.
        assert!(tables.map(base + 4 * PAGE as u64, bl_phys, PAGE, Aperture::Vram).is_err());
        tables.sync().unwrap();
        assert_eq!(walk(&tx, tables.root_dma(), base), bl_phys | 0x681);
        assert_eq!(walk(&tx, tables.root_dma(), base + PAGE as u64), (bl_phys + PAGE as u64) | 0x681);
    }

    #[test]
    fn high_va_indices_and_last_physical_page() {
        let tx = SimNvTransport::default();
        let mixed = (1u64 << 56) | (37 << 47) | (202 << 38) | (412 << 29) | (91 << 21);
        for base in [mixed, (1 << 57) - WINDOW] {
            let mut tables = PageTables::new(&tx, base).unwrap();
            let va = base + WINDOW - PAGE as u64;
            let phys = PHYS_LIMIT - PAGE as u64;
            tables.map(va, phys, PAGE, Aperture::Coherent).unwrap();
            tables.sync().unwrap();
            assert_eq!(walk(&tx, tables.root_dma(), va + 4095), phys | 0x8d);
            assert_eq!(walk(&tx, tables.root_dma(), base), 0);
        }
    }

    #[test]
    fn rejects_bad_geometry_and_aliases_without_partial_mapping() {
        let tx = SimNvTransport::default();
        let base = 0x20_0000;
        let phys = 0x400_0000;
        assert!(PageTables::new(&tx, base + 4096).is_err());
        assert!(PageTables::new(&tx, 1 << 57).is_err());
        let mut tables = PageTables::new(&tx, base).unwrap();
        tables.map(base + 4096, phys, PAGE, Aperture::Coherent).unwrap();
        for (va, pa, len) in [
            (base - 4096, phys + 4096, PAGE),
            (base + WINDOW - 4096, phys + 4096, PAGE * 2),
            (base + 1, phys + 4096, PAGE),
            (base, phys + 1, PAGE),
            (base, 0, PAGE),
            (base, phys + 4096, 0),
            (base, phys + 4096, PAGE - 1),
            (base, PHYS_LIMIT - 4096, PAGE * 2),
            (base, u64::MAX - 4095, PAGE),
            (u64::MAX - 4095, phys + 4096, PAGE),
            (base, tables.root_dma(), PAGE),
            (base, phys + 4096, PAGE * 2),
            (base + 8192, phys - 4096, PAGE * 2),
        ] {
            assert!(tables.map(va, pa, len, Aperture::Coherent).is_err());
        }
        assert_eq!(walk(&tx, tables.root_dma(), base), 0);
        assert_eq!(walk(&tx, tables.root_dma(), base + 4096), phys | 0x8d);
        assert_eq!(walk(&tx, tables.root_dma(), base + 8192), 0);
        tables.map(base, phys, PAGE, Aperture::Vram).unwrap();
        assert_eq!(walk(&tx, tables.root_dma(), base), phys | 0x81);
    }

    #[test]
    fn large_vram_terminal_entries_cross_directories_and_retire() {
        let tx = SimNvTransport::default();
        let mut pt = SparsePageTables::new(&tx).unwrap();
        let va = LARGE_VA_BASE + (255 << 21);
        let frames = [80 << 30, 2 << 30, (96 << 30) - WINDOW];
        assert!(pt.prepare_large(va, &[1 << 40]).is_err());
        pt.prepare_large(va, &frames).unwrap();
        pt.write_large(va, &frames, Aperture::Vram, true).unwrap();
        for (i, &physical) in frames.iter().enumerate() {
            let at = va + i as u64 * WINDOW;
            let mut table = pt.root_dma();
            for shift in [56, 47, 38, 29] {
                let pde = word(&tx, table + ((at >> shift) & 511) * 8);
                assert_eq!(pde & 0xfff, 0x0c);
                table = pde & !0xfff;
            }
            let entry = table + ((at >> 21) & 255) * 16;
            assert_eq!(word(&tx, entry), physical | 0x81);
            assert_eq!(word(&tx, entry + 8), 0);
            assert_eq!(pt.large_physical(at + WINDOW - 1), Some(physical + WINDOW - 1));
        }
        assert_eq!(tx.live_dma_allocs(), 6);
        pt.write_large(va, &frames[..1], Aperture::Vram, false).unwrap();
        pt.write_large(va, &frames[..1], Aperture::Vram, false).unwrap();
        pt.reclaim_large();
        assert_eq!(tx.live_dma_allocs(), 5);
        assert!(pt.large_physical(va).is_none());
        assert_eq!(pt.large_physical(va + WINDOW), Some(frames[1]));
        pt.write_large(va + WINDOW, &frames[1..], Aperture::Vram, false).unwrap();
        pt.reclaim_large();
        assert_eq!(tx.live_dma_allocs(), 4);
        drop(pt);
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn large_blocklinear_entries_share_a_directory_with_pitch_frames() {
        let tx = SimNvTransport::default();
        let mut pt = SparsePageTables::new(&tx).unwrap();
        let va = LARGE_VA_BASE;
        let frames = [0x0400_0000, 0x0600_0000, 0x0800_0000];
        pt.prepare_large(va, &frames).unwrap();
        assert!(pt.write_large(va, &frames, Aperture::Coherent, true).is_err());
        pt.write_large(va, &frames[..1], Aperture::Vram, true).unwrap();
        pt.write_large(va + WINDOW, &frames[1..], Aperture::VramBlockLinear, true).unwrap();
        let dir = word(&tx, pt.top[3].dma() + (va >> 29) * 8) & !PAGE_MASK;
        assert_eq!(word(&tx, dir), frames[0] | 0x081);
        for i in 1..3 {
            assert_eq!(word(&tx, dir + i * 16), frames[i as usize] | 0x681);
            assert_eq!(word(&tx, dir + i * 16 + 8), 0);
            assert_eq!(pt.large_physical(va + (i + 1) * WINDOW - 1), Some(frames[i as usize] + WINDOW - 1));
        }
        pt.sync_with(|_| panic!("already published")).unwrap();
        pt.write_large(va, &frames, Aperture::VramBlockLinear, false).unwrap();
        pt.reclaim_large();
        assert_eq!(tx.live_dma_allocs(), 4);
    }

    #[test]
    fn sparse_scatter_alias_rejection_and_table_charge() {
        let tx = SimNvTransport::default();
        let mut pt = SparsePageTables::new(&tx).unwrap();
        let va = (128 << 30) - PAGE as u64;
        let pa = 0x4000_0000;
        let n = 2 * PAGE;
        assert_eq!(pt.table_bytes(), (4 * PAGE) as u64);
        assert_eq!(pt.extra_table_bytes(va, n as u64).unwrap(), (4 * PAGE) as u64);
        pt.map(va, pa, n, Aperture::Coherent).unwrap();
        assert_eq!(pt.table_bytes(), (8 * PAGE) as u64);
        assert_eq!(pt.extra_table_bytes(va, n as u64).unwrap(), 0);
        for &page in &pt.directories.clone() {
            assert!(pt.map(va + 8192, page, PAGE, Aperture::Coherent).is_err());
        }
        for bad in [pa - 4096, pa, pa + 4096] {
            assert!(pt.map(va + 8192, bad, n, Aperture::Coherent).is_err());
        }
        assert!(pt.remap_aperture(va, PAGE, Aperture::Vram).is_err());
        assert!(pt.unmap(va, PAGE).is_err());
        pt.unmap(va, n).unwrap();
        pt.map(va + 8192, pa, n, Aperture::Coherent).unwrap();
        assert_eq!(pt.table_bytes(), (8 * PAGE) as u64);
    }

    #[test]
    fn sparse_sync_only_publishes_changes_and_retries_failed_pages() {
        let tx = SimNvTransport::default();
        let mut pt = SparsePageTables::new(&tx).unwrap();
        let va = 2 * WINDOW - PAGE as u64;
        pt.map(va, 0x0400_0000, 2 * PAGE, Aperture::Vram).unwrap();
        let mut pages = Vec::new();
        pt.sync_with(|p| { pages.push(p.dma()); p.sync() }).unwrap();
        assert_eq!(pages.len(), 7); // two SPTs, one PD0 and four top levels
        assert_eq!(pages[0], pt.spts[&1].dma());
        assert_eq!(pages[1], pt.spts[&2].dma());
        assert_eq!(pages[6], pt.root_dma());
        pt.remap_aperture(va, 2 * PAGE, Aperture::Vram).unwrap();
        pt.sync_with(|_| panic!("unchanged table")).unwrap();
        pt.remap_aperture(va, PAGE, Aperture::VramRo).unwrap();
        let mut changed = Vec::new();
        pt.sync_with(|p| { changed.push(p.dma()); p.sync() }).unwrap();
        assert_eq!(changed, &pages[..1]);
        pt.unmap(va, 2 * PAGE).unwrap();
        changed.clear();
        assert!(pt.sync_with(|p| {
            changed.push(p.dma());
            if changed.len() == 2 { Err(NvError::Mmu("test DMA failure")) } else { p.sync() }
        }).is_err());
        pt.sync_with(|p| { changed.push(p.dma()); p.sync() }).unwrap();
        assert_eq!(changed, [pages[0], pages[1], pages[1]]);
        pt.sync_with(|_| panic!("clean after retry")).unwrap();
    }

    #[test]
    fn sparse_tables_map_priv_remap_and_unmap_across_multiple_pd0s() {
        let tx = SimNvTransport::default();
        let mut tables = SparsePageTables::new(&tx).unwrap();
        assert_eq!(tx.live_dma_allocs(), 4);
        // Low PD0 (slot 0) + second PD0 (slot 1 at 512 MiB + 64 MiB aligned for ATTRIBUTE_CB).
        tables.map(0x0020_0000, 0x0500_0000, 2 * PAGE, Aperture::Vram).unwrap();
        tables.map(0x2400_0000, 0x0600_0000, 2 * PAGE, Aperture::VramPrivRw).unwrap();
        tables.map(0x2800_0000, 0x0700_0000, PAGE, Aperture::VramPrivRo).unwrap();
        tables.remap_aperture(0x0020_0000, 2 * PAGE, Aperture::VramPrivRo).unwrap();
        tables.sync().unwrap();
        assert_eq!(walk(&tx, tables.root_dma(), 0x0020_0000), 0x0500_0000 | 0xb1);
        assert_eq!(walk(&tx, tables.root_dma(), 0x0020_1000), 0x0500_1000 | 0xb1);
        // Sub-range remap inside a larger VRAM heap mapping preserves physical offset + updates only sub-range PTEs.
        tables.remap_aperture(0x0020_1000, PAGE, Aperture::VramBlockLinear).unwrap();
        tables.sync().unwrap();
        assert_eq!(walk(&tx, tables.root_dma(), 0x0020_0000), 0x0500_0000 | 0xb1);
        assert_eq!(walk(&tx, tables.root_dma(), 0x0020_1000), 0x0500_1000 | 0x681);
        assert!(tables.remap_aperture(0x0020_1000, 2 * PAGE, Aperture::VramBlockLinear).is_err());
        assert_eq!(walk(&tx, tables.root_dma(), 0x2400_0000), 0x0600_0000 | 0x91);
        assert_eq!(walk(&tx, tables.root_dma(), 0x2800_0000), 0x0700_0000 | 0xb1);
        // Unmap frees the VA and physical alias cleanly.
        tables.unmap(0x2800_0000, PAGE).unwrap();
        tables.sync().unwrap();
        assert_eq!(walk(&tx, tables.root_dma(), 0x2800_0000), 0);
        tables.map(0x2800_0000, 0x0700_0000, PAGE, Aperture::VramRo).unwrap();
        tables.sync().unwrap();
        assert_eq!(walk(&tx, tables.root_dma(), 0x2800_0000), 0x0700_0000 | 0xa1);
        drop(tables);
        assert_eq!(tx.live_dma_allocs(), 0);
    }
}
