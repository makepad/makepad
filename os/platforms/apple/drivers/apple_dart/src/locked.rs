//! Attach to the T8110 translation tree that iBoot left active. The caller grants exclusive
//! access to unused window slots and supplies coherent DMA memory for new leaf tables.
#![forbid(unsafe_code)]

use alloc::{collections::BTreeMap, vec::Vec};
use core::sync::atomic::{fence, Ordering};
use makepad_os_core::{drv::{Clock, DmaAlloc, DmaMem}, hal::HalError};
use crate::{dart::TLB_TIMEOUT_NS, layout::{self, t8110::*, PTE_VALID}, mmio::poll,
    DartGen, IoProt, MmioBus, PteFormat, DART_PAGE_SIZE as PAGE, PTES_PER_TABLE};

const TABLE_BYTES: usize = PTES_PER_TABLE * 8;
const SLOT: u64 = PAGE * PTES_PER_TABLE as u64;
const FORMAT: PteFormat = PteFormat::V2;

/// Physical access to iBoot's pre-allocated page-table carveout.
pub trait PtWindow {
    fn contains(&self, pa: u64) -> bool;
    fn r64(&self, pa: u64) -> Option<u64>;
    fn w64(&mut self, pa: u64, v: u64) -> Option<()>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Owner { Firmware, Stage2 }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachError {
    NotLocked, InvalidConfig, NotTranslating, SplitStream, TableOutOfWindow, InvalidWindow,
    LeakedSlot { slot: u16, target_pa: u64 },
}

#[must_use = "release the stream to verify restoration and reclaim its DMA memory"]
pub struct LockedStream<M: MmioBus, W: PtWindow, A: DmaAlloc, C: Clock> {
    instances: Vec<M>,
    win: W,
    dma: Option<A>,
    clock: C,
    sids: Vec<u16>,
    levels: u32,
    root: u64,
    table: u64,
    base: u64,
    end: u64,
    snapshot: Vec<u64>,
    owned: BTreeMap<usize, A::Buf>,
    // After an unconfirmed detach or invalidate, only release can establish a known state.
    release_only: bool,
}

impl<M: MmioBus, W: PtWindow, A: DmaAlloc, C: Clock> core::fmt::Debug for LockedStream<M, W, A, C> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LockedStream").field("sids", &self.sids).field("levels", &self.levels)
            .field("root", &self.root).field("table", &self.table).field("window", &self.window())
            .field("owned_slots", &self.owned.len()).field("release_only", &self.release_only).finish_non_exhaustive()
    }
}

fn slot(va: u64) -> usize { layout::table_index(2, va, 0) }
fn offset(va: u64) -> usize { 8 * layout::table_index(2, va, 1) }

impl<M: MmioBus, W: PtWindow, A: DmaAlloc, C: Clock> LockedStream<M, W, A, C> {
    pub fn attach(instances: Vec<M>, win: W, dma: A, clock: C, sids: &[u16],
        vm_base: u64, vm_size: u64, os_ram: (u64, u64)) -> Result<Self, AttachError> {
        use AttachError::*;
        if instances.is_empty() || sids.is_empty() { return Err(InvalidConfig); }
        let regs = |m: &M, sid| (m.r32(DartGen::T8110.tcr(sid)), m.r32(DartGen::T8110.ttbr(sid)));
        let mut config = None;
        let mut width = None;
        let mut remaps = alloc::vec![false; sids.len() - 1];
        let remap_tcr = TCR_REMAP_ENABLE | (u32::from(sids[0]) << TCR_REMAP_SID_SHIFT);
        for (i, m) in instances.iter().enumerate() {
            let count = m.r32(PARAMS4) & PARAMS4_NUM_SIDS_MASK;
            if (m.r32(layout::PARAMS1) >> layout::PARAMS1_PAGE_SHIFT_SHIFT) & 15 != layout::DART_PAGE_SHIFT
                || !(1..=256).contains(&count) || sids.iter().any(|&s| u32::from(s) >= count) { return Err(InvalidConfig); }
            if m.r32(CONFIG) & CONFIG_LOCK == 0 { return Err(NotLocked); }
            let bits = (m.r32(layout::PARAMS3) >> layout::PARAMS3_VA_WIDTH_SHIFT) & layout::PARAMS3_WIDTH_MASK;
            if bits > 48 || width.replace(bits).is_some_and(|prev| prev != bits) { return Err(InvalidConfig); }
            let primary = regs(m, sids[0]);
            if primary.0 & TCR_TRANSLATE_ENABLE == 0 || primary.1 & TTBR_VALID == 0 { return Err(NotTranslating); }
            if config.replace(primary).is_some_and(|prev| prev != primary) { return Err(SplitStream); }
            for (&sid, mode) in sids[1..].iter().zip(&mut remaps) {
                let (tcr, ttbr) = regs(m, sid);
                // In remap mode the invalid TTBR's address field is uninitialized.
                let remapped = tcr == remap_tcr && ttbr & TTBR_VALID == 0;
                if !remapped {
                    if tcr & TCR_TRANSLATE_ENABLE == 0 || ttbr & TTBR_VALID == 0 { return Err(NotTranslating); }
                    if (tcr, ttbr) != primary { return Err(SplitStream); }
                }
                if i != 0 && *mode != remapped { return Err(SplitStream); }
                *mode = remapped;
            }
            // Refuse any unmasked SID on this DART that shares our root table or remaps into `sids`:
            // otherwise its TLB/walk cache would not be invalidated on unmap or release.
            let primary_root = (primary.1 >> TTBR_ADDR_FIELD_SHIFT) & 0x0fff_ffff;
            for sid in (0..count as u16).filter(|s| !sids.contains(s)) {
                let (tcr, ttbr) = regs(m, sid);
                let shares_root = ttbr & TTBR_VALID != 0 && ((ttbr >> TTBR_ADDR_FIELD_SHIFT) & 0x0fff_ffff) == primary_root;
                let remaps_in = tcr & TCR_REMAP_ENABLE != 0
                    && sids.contains(&(((tcr >> TCR_REMAP_SID_SHIFT) & 0xff) as u16));
                if shares_root || remaps_in { return Err(SplitStream); }
            }
        }
        let (tcr, ttbr) = config.ok_or(InvalidConfig)?;
        let levels = if tcr & TCR_3LEVEL != 0 { 3 } else { 2 };
        let va_bits = width.ok_or(InvalidConfig)?;
        let max_bits = if va_bits != 0 { va_bits } else { 14 + 11 * levels };
        let max_end = if max_bits >= 64 { u64::MAX } else { 1u64 << max_bits };
        let end = vm_base.checked_add(vm_size).ok_or(InvalidWindow)?;
        if vm_size == 0 || vm_size > 1u64 << 36 || (vm_base | vm_size) % PAGE != 0 || end > max_end
            || vm_base >> 36 != (end - 1) >> 36 { return Err(InvalidWindow); }
        let root = u64::from((ttbr >> TTBR_ADDR_FIELD_SHIFT) & 0x0fff_ffff) << TTBR_ADDR_SHIFT;
        if !win.contains(root) { return Err(TableOutOfWindow); }
        let table = if levels == 3 {
            let l1 = win.r64(root + 8 * layout::table_index(levels, vm_base, 0) as u64)
                .filter(|e| e & PTE_VALID != 0).ok_or(TableOutOfWindow)?;
            FORMAT.paddr(l1)
        } else { root };
        if !win.contains(table) { return Err(TableOutOfWindow); }
        let ram_end = os_ram.0.checked_add(os_ram.1).ok_or(InvalidWindow)?;
        let mut snapshot = Vec::with_capacity(PTES_PER_TABLE);
        for slot in 0..PTES_PER_TABLE {
            let entry = win.r64(table + 8 * slot as u64).ok_or(TableOutOfWindow)?;
            let target_pa = FORMAT.paddr(entry);
            if entry & PTE_VALID != 0 && (os_ram.0..ram_end).contains(&target_pa) {
                return Err(LeakedSlot { slot: slot as u16, target_pa });
            }
            snapshot.push(entry);
        }
        Ok(Self { instances, win, dma: Some(dma), clock, sids: sids.to_vec(), levels, root, table,
            base: vm_base, end, snapshot, owned: BTreeMap::new(), release_only: false })
    }

    pub fn levels(&self) -> u32 { self.levels }
    pub fn root_table(&self) -> u64 { self.root }
    pub fn window_table(&self) -> u64 { self.table }
    pub fn sids(&self) -> &[u16] { &self.sids }
    /// The IOVA aperture as (base, size).
    pub fn window(&self) -> (u64, u64) { (self.base, self.end - self.base) }
    pub fn firmware_slot_count(&self) -> usize { self.snapshot.iter().filter(|e| *e & PTE_VALID != 0).count() }
    pub fn stage2_slot_count(&self) -> usize { self.owned.len() }

    pub fn error_status(&self) -> Option<(usize, u32, u64)> {
        self.instances.iter().enumerate().find_map(|(idx, m)| {
            let err = m.r32(ERROR);
            (err != 0).then(|| (idx, err, (u64::from(m.r32(ERROR_ADDR_HI)) << 32) | u64::from(m.r32(ERROR_ADDR_LO))))
        })
    }

    /// Highest run of wholly unused 32 MiB slots within the aperture. The caller claims it with map.
    pub fn alloc_iova(&self, len: u64) -> Option<u64> {
        if self.release_only || len == 0 { return None; }
        let mut run = 0;
        for i in (self.base.div_ceil(SLOT)..self.end / SLOT).rev() {
            let va = i * SLOT;
            let s = slot(va);
            if self.snapshot[s] & PTE_VALID != 0 || self.owned.contains_key(&s) { run = 0; continue; }
            run += SLOT;
            if run >= len { return Some(va); }
        }
        None
    }

    fn pages(&self, va: u64, len: u64) -> Result<core::iter::StepBy<core::ops::Range<u64>>, HalError> {
        if self.release_only { return Err(HalError::Io); }
        if len == 0 || (va | len) % PAGE != 0 { return Err(HalError::UnalignedAddress); }
        let end = va.checked_add(len).filter(|&e| e <= self.end && va >= self.base).ok_or(HalError::InvalidArg)?;
        Ok((va..end).step_by(PAGE as usize))
    }

    fn invalidate(&self) -> Result<(), HalError> {
        fence(Ordering::SeqCst);
        for m in &self.instances {
            let idle = || poll(&self.clock, TLB_TIMEOUT_NS, 1_000, || m.r32(TLB_CMD) & TLB_CMD_BUSY == 0);
            for &sid in &self.sids {
                idle()?;
                m.w32(TLB_CMD, TLB_CMD_OP_INVALIDATE_SID << TLB_CMD_OP_SHIFT | u32::from(sid));
                idle()?;
            }
        }
        fence(Ordering::SeqCst);
        Ok(())
    }

    fn write_slot(&mut self, s: usize, entry: u64) -> Result<(), HalError> {
        let pa = self.table + 8 * s as u64;
        self.win.w64(pa, entry).ok_or(HalError::Io)?;
        (self.win.r64(pa) == Some(entry)).then_some(()).ok_or(HalError::Io)
    }

    fn detach(&mut self, s: usize) -> Result<(), HalError> {
        self.write_slot(s, 0)?;
        // An invalid firmware descriptor may still carry software bits.
        if self.snapshot[s] != 0 { self.write_slot(s, self.snapshot[s])?; }
        Ok(())
    }

    fn new_leaf(&mut self) -> Result<A::Buf, HalError> {
        let dma = self.dma.as_mut().unwrap();
        let buf = dma.alloc(TABLE_BYTES, false)?;
        if buf.len() < TABLE_BYTES || buf.bus() % PAGE != 0 || buf.bus() >= FORMAT.pa_limit() {
            dma.free(buf);
            return Err(HalError::InvalidArg);
        }
        for i in 0..PTES_PER_TABLE { buf.w64(8 * i, 0); }
        Ok(buf)
    }

    pub fn map(&mut self, iova: u64, pa: u64, len: u64, prot: IoProt) -> Result<(), HalError> {
        let pages = self.pages(iova, len)?;
        if pa % PAGE != 0 { return Err(HalError::UnalignedAddress); }
        if pa.checked_add(len).is_none_or(|end| end > FORMAT.pa_limit()) { return Err(HalError::InvalidArg); }
        for va in pages.clone() {
            let s = slot(va);
            if self.snapshot[s] & PTE_VALID != 0 || self.owned.get(&s).is_some_and(|b| b.r64(offset(va)) & PTE_VALID != 0) {
                return Err(HalError::AlreadyMapped);
            }
        }
        let mut fresh = BTreeMap::new();
        for s in slot(iova)..=slot(iova + len - 1) {
            if self.owned.contains_key(&s) { continue; }
            match self.new_leaf() {
                Ok(buf) => { fresh.insert(s, buf); }
                Err(e) => { for buf in fresh.into_values() { self.dma.as_mut().unwrap().free(buf); } return Err(e); }
            }
        }
        // All overlap and allocation checks precede the first device-visible change.
        for va in pages.clone() {
            let b = fresh.get(&slot(va)).unwrap_or_else(|| &self.owned[&slot(va)]);
            b.w64(offset(va), FORMAT.leaf(pa + (va - iova), prot.read, prot.write));
        }
        fence(Ordering::SeqCst);
        let publish = fresh.iter().try_for_each(|(&s, b)| self.write_slot(s, FORMAT.table(b.bus())));
        if let Err(e) = publish.and_then(|()| self.invalidate()) {
            // Undo only these leaves. A failed rollback pins every potentially visible table.
            for va in pages {
                let b = fresh.get(&slot(va)).unwrap_or_else(|| &self.owned[&slot(va)]);
                b.w64(offset(va), 0);
            }
            if fresh.keys().try_for_each(|&s| self.detach(s)).and_then(|()| self.invalidate()).is_ok() {
                for b in fresh.into_values() { self.dma.as_mut().unwrap().free(b); }
            } else {
                self.owned.append(&mut fresh);
                self.release_only = true;
            }
            return Err(e);
        }
        self.owned.append(&mut fresh);
        Ok(())
    }

    pub fn unmap(&mut self, iova: u64, len: u64) -> Result<(), HalError> {
        let pages = self.pages(iova, len)?;
        for va in pages.clone() {
            if !self.owned.get(&slot(va)).is_some_and(|b| b.r64(offset(va)) & PTE_VALID != 0) { return Err(HalError::NotMapped); }
        }
        self.release_only = true;
        for va in pages { self.owned[&slot(va)].w64(offset(va), 0); }
        let empty: Vec<_> = (slot(iova)..=slot(iova + len - 1))
            .filter(|s| (0..PTES_PER_TABLE).all(|i| self.owned[s].r64(8 * i) == 0)).collect();
        for &s in &empty { self.detach(s)?; }
        self.invalidate()?;
        for s in empty { self.dma.as_mut().unwrap().free(self.owned.remove(&s).unwrap()); }
        self.release_only = false;
        Ok(())
    }

    pub fn translate(&self, iova: u64) -> Option<(u64, IoProt, Owner)> {
        if self.release_only || !(self.base..self.end).contains(&iova) { return None; }
        let s = slot(iova);
        let (pte, owner) = if let Some(b) = self.owned.get(&s) {
            (b.r64(offset(iova)), Owner::Stage2)
        } else {
            let entry = self.snapshot[s];
            let leaf = FORMAT.paddr(entry);
            if entry & PTE_VALID == 0 || !self.win.contains(leaf) { return None; }
            (self.win.r64(leaf + offset(iova) as u64)?, Owner::Firmware)
        };
        let (read, write) = FORMAT.prot(pte);
        (pte & PTE_VALID != 0).then(|| (FORMAT.paddr(pte) | (iova % PAGE), IoProt { read, write }, owner))
    }

    /// Returns the allocator only after every instance is idle and the full snapshot matches.
    /// On error the returned stream retains its DMA buffers and release can be retried.
    pub fn release(mut self) -> Result<A, (Self, HalError)> {
        self.release_only = true;
        let slots: Vec<_> = self.owned.keys().copied().collect();
        if let Err(e) = slots.into_iter().try_for_each(|s| self.detach(s)).and_then(|()| self.invalidate()) { return Err((self, e)); }
        for (s, &old) in self.snapshot.iter().enumerate() {
            if self.win.r64(self.table + 8 * s as u64) != Some(old) { return Err((self, HalError::Io)); }
        }
        let mut dma = self.dma.take().unwrap();
        for b in core::mem::take(&mut self.owned).into_values() { dma.free(b); }
        Ok(dma)
    }
}

impl<M: MmioBus, W: PtWindow, A: DmaAlloc, C: Clock> Drop for LockedStream<M, W, A, C> {
    fn drop(&mut self) {
        // Even a buffer with a freeing destructor must survive an abandoned active stream.
        if !self.owned.is_empty() {
            core::mem::forget(core::mem::take(&mut self.owned));
            core::mem::forget(self.dma.take());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mmio::mock::{FakeClock, MockDma, MockMmio};
    use alloc::{rc::Rc, vec};
    use core::cell::Cell;

    const ROOT: u64 = 0x103ffe8c000;
    const DMA: u64 = 0x10002000000;
    const SIDS: [u16; 2] = [23, 27];
    const FW: u64 = ROOT + 2 * PAGE;
    const APERTURE: u64 = 1 << 36;
    type Stream = LockedStream<MockMmio, Window, MockDma, FakeClock>;

    struct Window {
        words: Vec<u64>,
        writes: Vec<(u64, u64)>,
        ignore_once: Option<u64>,
    }
    impl PtWindow for Window {
        fn contains(&self, pa: u64) -> bool { (ROOT..ROOT + 3 * PAGE).contains(&pa) }
        fn r64(&self, pa: u64) -> Option<u64> { self.words.get(pa.checked_sub(ROOT)? as usize / 8).copied() }
        fn w64(&mut self, pa: u64, v: u64) -> Option<()> {
            self.writes.push((pa, v));
            if self.ignore_once == Some(pa) { self.ignore_once = None; return Some(()); }
            *self.words.get_mut(pa.checked_sub(ROOT)? as usize / 8)? = v;
            Some(())
        }
    }

    struct Rig { blocks: Vec<MockMmio>, win: Window, dma: MockDma, va: u64 }
    impl Rig {
        fn new(three: bool) -> Self {
            let blocks = vec![MockMmio::new(), MockMmio::new()];
            for m in &blocks {
                m.set(layout::PARAMS1, 14 << 24);
                m.set(PARAMS4, 64);
                m.set(CONFIG, CONFIG_LOCK);
                for sid in SIDS {
                    m.set(DartGen::T8110.tcr(sid), TCR_TRANSLATE_ENABLE | if three { TCR_3LEVEL } else { 0 });
                    m.set(DartGen::T8110.ttbr(sid), DartGen::T8110.ttbr_value(ROOT));
                }
            }
            let mut words = vec![0; 3 * PTES_PER_TABLE];
            let va = if three { 1 << 40 } else { 0 };
            let table = if three {
                words[(va >> 36) as usize] = FORMAT.table(ROOT + PAGE);
                PTES_PER_TABLE
            } else { 0 };
            words[table] = FORMAT.table(FW);
            words[table + PTES_PER_TABLE - 1] = FORMAT.table(ROOT + 10 * PAGE);
            words[table + 1] = 0x100; // invalid but part of the exact snapshot
            words[2 * PTES_PER_TABLE] = FORMAT.leaf(DMA, true, false);
            Self { blocks, win: Window { words, writes: vec![], ignore_once: None }, dma: MockDma::new(DMA), va }
        }
        fn attach(self) -> Result<Stream, AttachError> {
            Stream::attach(self.blocks, self.win, self.dma, FakeClock::default(), &SIDS, self.va, APERTURE, (DMA, 1 << 30))
        }
    }

    #[test]
    fn locked_attach_m4_2level_1tib_with_hw_remap_sids() {
        let m4 = || {
            let mut r = Rig::new(false);
            r.va = 0x100_0000_0000;
            for (m, garbage) in r.blocks.iter().zip([0x28042040, 0x2080c104]) {
                m.set(PARAMS4, 32);
                m.set(layout::PARAMS3, 0x2a2a0202);
                m.set(DartGen::T8110.tcr(27), 0x1780);
                m.set(DartGen::T8110.ttbr(27), garbage);
            }
            r
        };
        let mut s = m4().attach().unwrap();
        let snapshot = s.snapshot.clone();
        assert_eq!((s.window(), s.levels()), ((0x100_0000_0000, 0x10_0000_0000), 2));
        assert_eq!(s.translate(s.base), Some((DMA, IoProt::RO, Owner::Firmware)));
        let iova = s.alloc_iova(PAGE).unwrap();
        s.map(iova, DMA + PAGE, PAGE, IoProt::RW).unwrap();
        assert_eq!(s.translate(iova), Some((DMA + PAGE, IoProt::RW, Owner::Stage2)));
        s.unmap(iova, PAGE).unwrap();
        assert_eq!(s.translate(iova), None);
        assert_eq!(s.error_status(), None);
        assert_eq!(s.win.words[..PTES_PER_TABLE], snapshot);
        s.instances[1].set(ERROR, 8);
        s.instances[1].set(ERROR_ADDR_HI, 0x100);
        s.instances[1].set(ERROR_ADDR_LO, 0xc000);
        assert_eq!(s.error_status(), Some((1, 8, 0x100_0000_c000)));
        s.instances[1].set(ERROR, 0);
        assert_eq!(s.release().unwrap().live_count(), 0);

        let r = m4();
        r.blocks[1].set(DartGen::T8110.tcr(27), 0x1680);
        assert_eq!(r.attach().err(), Some(AttachError::NotTranslating));
        let r = m4();
        r.blocks[1].set(DartGen::T8110.tcr(27), 1);
        r.blocks[1].set(DartGen::T8110.ttbr(27), DartGen::T8110.ttbr_value(ROOT));
        assert_eq!(r.attach().err(), Some(AttachError::SplitStream));
        for bits in [0x2a290202, 0x2a310202] {
            let r = m4();
            r.blocks[1].set(layout::PARAMS3, bits);
            assert_eq!(r.attach().err(), Some(AttachError::InvalidConfig));
        }
    }

    #[test]
    fn locked_attach_writes_nothing() {
        let s = Rig::new(true).attach().unwrap();
        assert!(s.win.writes.is_empty() && s.instances.iter().all(|m| m.writes().is_empty()));
        assert_eq!((s.firmware_slot_count(), s.stage2_slot_count()), (2, 0));
        assert_eq!(s.sids(), SIDS);
        for (off, value, error) in [(PARAMS4, 0, AttachError::InvalidConfig), (PARAMS4, 257, AttachError::InvalidConfig),
            (PARAMS4, 27, AttachError::InvalidConfig), (layout::PARAMS1, 12 << 24, AttachError::InvalidConfig),
            (CONFIG, 0, AttachError::NotLocked), (DartGen::T8110.tcr(27), 0, AttachError::NotTranslating),
            (DartGen::T8110.ttbr(23), 0, AttachError::NotTranslating)] {
            let rig = Rig::new(false);
            rig.blocks[1].set(off, value);
            assert_eq!(rig.attach().err(), Some(error));
        }
    }

    #[test]
    fn locked_attach_two_and_three_level_shapes() {
        for three in [false, true] {
            let s = Rig::new(three).attach().unwrap();
            let base = s.window().0;
            assert_eq!(s.levels(), if three { 3 } else { 2 });
            assert_eq!((s.root_table(), s.window_table()), (ROOT, if three { ROOT + PAGE } else { ROOT }));
            assert_eq!(s.alloc_iova(SLOT + 1), Some(base + APERTURE - 3 * SLOT));
            assert_eq!(s.translate(base + 7), Some((DMA + 7, IoProt::RO, Owner::Firmware)));
            assert_eq!(s.translate(base + APERTURE - SLOT), None, "outside the carveout");
        }
        let mut rig = Rig::new(true);
        rig.va += PAGE;
        assert_eq!(rig.attach().err(), Some(AttachError::InvalidWindow));
    }

    #[test]
    fn locked_attach_refuses_split_remap_sids() {
        for reg in [DartGen::T8110.ttbr(27), DartGen::T8110.tcr(23)] {
            let r = Rig::new(true);
            r.blocks[1].set(reg, r.blocks[1].get(reg) ^ 8);
            assert_eq!(r.attach().err(), Some(AttachError::SplitStream));
        }
    }

    #[test]
    fn locked_attach_refuses_leaked_slot_in_os_ram() {
        let mut r = Rig::new(true);
        r.win.words[PTES_PER_TABLE + 1234] = FORMAT.table(DMA);
        assert_eq!(r.attach().err(), Some(AttachError::LeakedSlot { slot: 1234, target_pa: DMA }));
    }

    #[test]
    fn locked_map_never_writes_firmware_slots() {
        let mut s = Rig::new(false).attach().unwrap();
        assert_eq!(s.map(SLOT - PAGE, DMA, 2 * PAGE, IoProt::RW), Err(HalError::AlreadyMapped));
        assert_eq!(s.unmap(0, PAGE), Err(HalError::NotMapped));
        assert!(s.win.writes.is_empty());
        s.win.ignore_once = Some(ROOT + 16);
        let va = 2 * SLOT - PAGE;
        assert_eq!(s.map(va, DMA, 2 * PAGE, IoProt::RW), Err(HalError::Io));
        assert_eq!((s.win.r64(ROOT + 8), s.stage2_slot_count()), (Some(0x100), 0));
        s.map(va, DMA, 2 * PAGE, IoProt::WO).unwrap();
        assert_eq!(s.translate(va + PAGE + 3), Some((DMA + PAGE + 3, IoProt::WO, Owner::Stage2)));
        assert_eq!(s.map(va - PAGE, DMA, 2 * PAGE, IoProt::RW), Err(HalError::AlreadyMapped));
        assert_eq!(s.translate(va - PAGE), None);
        assert_eq!(s.unmap(va - PAGE, 2 * PAGE), Err(HalError::NotMapped));
        s.unmap(va, 2 * PAGE).unwrap();
        assert_eq!(s.win.r64(ROOT + 8), Some(0x100));
        assert_eq!(s.stage2_slot_count(), 0);
        assert!(s.win.writes.iter().all(|&(p, _)| p == ROOT + 8 || p == ROOT + 16));
    }

    #[test]
    fn locked_release_restores_snapshot_and_invalidates_every_sid_before_free() {
        let rig = Rig::new(true);
        let blocks = rig.blocks.clone();
        let dma = rig.dma.clone();
        let mut s = rig.attach().unwrap();
        let base = s.window().0;
        s.map(base + SLOT, DMA, PAGE, IoProt::RW).unwrap();
        let last = s.alloc_iova(PAGE).unwrap();
        s.map(last, DMA, PAGE, IoProt::RW).unwrap();
        s.win.ignore_once = Some(s.window_table() + 8);
        let (mut s, e) = s.release().err().unwrap();
        assert_eq!((e, dma.live_count()), (HalError::Io, 2), "failed clear readback pins every buffer");
        // An unrelated changed entry prevents freeing even after a successful invalidation.
        s.win.words[PTES_PER_TABLE + 5] = 0x80;
        let (mut s, e) = s.release().err().unwrap();
        assert_eq!((e, dma.live_count()), (HalError::Io, 2));
        s.win.words[PTES_PER_TABLE + 5] = 0;
        for m in &blocks {
            m.clear_writes();
            let live = dma.clone();
            m.on_read(move |_, off| { if off == TLB_CMD { assert_eq!(live.live_count(), 2); } None });
        }
        assert_eq!(s.release().unwrap().live_count(), 0);
        for m in blocks { assert_eq!(m.writes(), SIDS.map(|sid| (TLB_CMD, 0x100 | u32::from(sid)))); }
    }

    #[test]
    fn locked_stuck_tlb_frees_nothing() {
        let mut s = Rig::new(false).attach().unwrap();
        s.map(SLOT, DMA, PAGE, IoProt::RW).unwrap();
        let dma = s.dma.as_ref().unwrap().clone();
        let stuck = Rc::new(Cell::new(true));
        let flag = stuck.clone();
        s.instances[1].on_read(move |_, off| (off == TLB_CMD && flag.get()).then_some(TLB_CMD_BUSY));
        assert_eq!(s.unmap(SLOT, PAGE), Err(HalError::Io));
        let (s, e) = s.release().err().unwrap();
        assert_eq!((e, dma.live_count()), (HalError::Io, 1));
        stuck.set(false);
        assert_eq!(s.release().unwrap().live_count(), 0);
    }

    #[test]
    fn locked_rejects_stray_sid_sharing_root_or_remapping_into_stream() {
        // SID 16 sharing the primary SID's TTBR root outside `sids` must be refused.
        let rig = Rig::new(false);
        let ttbr = rig.blocks[0].r32(DartGen::T8110.ttbr(SIDS[0]));
        rig.blocks[0].w32(DartGen::T8110.tcr(16), TCR_TRANSLATE_ENABLE);
        rig.blocks[0].w32(DartGen::T8110.ttbr(16), ttbr);
        assert_eq!(rig.attach().unwrap_err(), AttachError::SplitStream);

        // SID 18 remapping to a member SID outside `sids` must also be refused.
        let rig = Rig::new(false);
        rig.blocks[0].w32(DartGen::T8110.tcr(18), TCR_REMAP_ENABLE | (u32::from(SIDS[0]) << TCR_REMAP_SID_SHIFT));
        assert_eq!(rig.attach().unwrap_err(), AttachError::SplitStream);

        // SID 16 with a distinct root PA and SID 18 remapping to SID 16 (live M4 dart-disp layout) is accepted.
        let rig = Rig::new(false);
        rig.blocks[0].w32(DartGen::T8110.tcr(16), TCR_TRANSLATE_ENABLE);
        rig.blocks[0].w32(DartGen::T8110.ttbr(16), ttbr.wrapping_add(0x40));
        rig.blocks[0].w32(DartGen::T8110.tcr(18), TCR_REMAP_ENABLE | (16 << TCR_REMAP_SID_SHIFT));
        assert!(rig.attach().is_ok());
    }
}
