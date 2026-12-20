//! The DART driver: stream modes, the 16 KiB page-table tree, TLB invalidation and faults.

use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{fence, Ordering};
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem};
use makepad_os_core::hal::HalError;

use crate::layout::{t8020, t8110, table_index, DartGen, PARAMS1, PARAMS1_PAGE_SHIFT_SHIFT, PARAMS2, PARAMS2_BYPASS_SUPPORT, PARAMS3, PARAMS3_VA_WIDTH_SHIFT, PARAMS3_WIDTH_MASK, PTE_VALID, DART_PAGE_SHIFT, DART_PAGE_SIZE, PTES_PER_TABLE};
use crate::mmio::{poll, MmioBus};

/// How long a TLB invalidation may keep the DART busy.
pub const TLB_TIMEOUT_NS: u64 = 10_000_000;
const TLB_POLL_NS: u64 = 1_000;
const TABLE_BYTES: usize = PTES_PER_TABLE * 8;

/// Access the device gets to a mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoProt {
    pub read: bool,
    pub write: bool,
}

impl IoProt {
    pub const RW: IoProt = IoProt { read: true, write: true };
    pub const RO: IoProt = IoProt { read: true, write: false };
    pub const WO: IoProt = IoProt { read: false, write: true };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamMode {
    Disabled,
    /// The device's addresses are physical addresses.
    Bypass,
    /// Translated through the tree rooted at `root` (a bus address).
    Translate { root: u64 },
    /// Remapped to another stream's translation table (`T8110` `TCR_REMAP_ENABLE`).
    Remap { target: u16 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultKind {
    NoTtbr,
    /// A missing table at an inner level (`NO_PGD` / `NO_PMD`).
    NoTable,
    NoPte,
    ReadProtection,
    WriteProtection,
    /// A status the decoder does not name; the raw word is in `DartFault::raw`.
    Other,
}

/// One decoded translation fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DartFault {
    pub sid: u16,
    pub kind: FaultKind,
    pub iova: u64,
    pub raw: u32,
}

/// Decodes an error status word of `gen`; None when its flag bit is clear.
pub fn decode_fault(gen: DartGen, status: u32, iova: u64) -> Option<DartFault> {
    let (flag, sid, kind) = match gen {
        DartGen::T8020 | DartGen::T6000 => {
            let kind = if status & t8020::ERROR_NO_TTBR != 0 {
                FaultKind::NoTtbr
            } else if status & t8020::ERROR_NO_PMD != 0 {
                FaultKind::NoTable
            } else if status & t8020::ERROR_NO_PTE != 0 {
                FaultKind::NoPte
            } else if status & t8020::ERROR_WRITE_FAULT != 0 {
                FaultKind::WriteProtection
            } else if status & t8020::ERROR_READ_FAULT != 0 {
                FaultKind::ReadProtection
            } else {
                FaultKind::Other
            };
            (status & t8020::ERROR_FLAG, (status >> t8020::ERROR_STREAM_SHIFT) & t8020::ERROR_STREAM_MASK, kind)
        }
        DartGen::T8110 => {
            let kind = if status & t8110::ERROR_NO_TTBR != 0 {
                FaultKind::NoTtbr
            } else if status & (t8110::ERROR_NO_PGD | t8110::ERROR_NO_PMD) != 0 {
                FaultKind::NoTable
            } else if status & t8110::ERROR_NO_PTE != 0 {
                FaultKind::NoPte
            } else if status & t8110::ERROR_WRITE_FAULT != 0 {
                FaultKind::WriteProtection
            } else if status & t8110::ERROR_READ_FAULT != 0 {
                FaultKind::ReadProtection
            } else {
                FaultKind::Other
            };
            (status & t8110::ERROR_FLAG, (status >> t8110::ERROR_STREAM_SHIFT) & t8110::ERROR_STREAM_MASK, kind)
        }
    };
    (flag != 0).then_some(DartFault { sid: sid as u16, kind, iova, raw: status })
}

/// One DART instance.
pub struct Dart<M: MmioBus, A: DmaAlloc, C: Clock> {
    mmio: M,
    dma: Option<A>,
    clock: C,
    gen: DartGen,
    /// The tree of this instance (`DartGen::table_shape`): depth, IOVA bits, TCR translate value.
    levels: u32,
    ias_bits: u32,
    tcr_translate: u32,
    num_sids: u16,
    bypass_supported: bool,
    locked: bool,
    modes: Vec<StreamMode>,
    /// Failed invalidation. Retain the old tree and permit only a confirmed disable.
    quarantine: Vec<bool>,
    /// Every table this driver allocated, by bus address.
    tables: BTreeMap<u64, A::Buf>,
}

impl<M: MmioBus, A: DmaAlloc, C: Clock> Dart<M, A, C> {
    /// Probes the block: refuses a DART not built for 16 KiB pages, reads the stream count,
    /// bypass support, the lock and (T8110) the IOVA width that sets the tree depth, and clears
    /// a stale error.
    pub fn new(mmio: M, dma: A, clock: C, gen: DartGen) -> Result<Self, HalError> {
        let page_shift = (mmio.r32(PARAMS1) >> PARAMS1_PAGE_SHIFT_SHIFT) & 0xf;
        if page_shift != DART_PAGE_SHIFT {
            return Err(HalError::Unsupported);
        }
        let bypass_supported = mmio.r32(PARAMS2) & PARAMS2_BYPASS_SUPPORT != 0;
        let (num_sids, locked) = match gen {
            DartGen::T8020 | DartGen::T6000 => (t8020::NUM_SIDS, mmio.r32(t8020::CONFIG) & t8020::CONFIG_LOCK != 0),
            DartGen::T8110 => ((mmio.r32(t8110::PARAMS4) & t8110::PARAMS4_NUM_SIDS_MASK) as u16, mmio.r32(t8110::CONFIG) & t8110::CONFIG_LOCK != 0),
        };
        // T8110's ENABLE_STREAMS bitmap (0xc00..0xc20) and TLB_CMD stream field cap it at 256.
        if num_sids == 0 || (gen == DartGen::T8110 && num_sids > 256) {
            return Err(HalError::Unsupported);
        }
        let va_bits = match gen {
            DartGen::T8110 => (mmio.r32(PARAMS3) >> PARAMS3_VA_WIDTH_SHIFT) & PARAMS3_WIDTH_MASK,
            DartGen::T8020 | DartGen::T6000 => 0,
        };
        let (levels, ias_bits, tcr_translate) = gen.table_shape(va_bits).ok_or(HalError::Unsupported)?;
        let modes = vec![StreamMode::Disabled; num_sids as usize];
        let dart = Self { mmio, dma: Some(dma), clock, gen, levels, ias_bits, tcr_translate, num_sids, bypass_supported, locked, modes, quarantine: vec![false; num_sids as usize], tables: BTreeMap::new() };
        dart.clear_fault();
        Ok(dart)
    }

    pub fn gen(&self) -> DartGen {
        self.gen
    }
    pub fn num_sids(&self) -> u16 {
        self.num_sids
    }
    /// Depth of this instance's translation trees.
    pub fn levels(&self) -> u32 {
        self.levels
    }
    /// Width of this instance's IOVA space: IOVAs run below `1 << ias_bits()`.
    pub fn ias_bits(&self) -> u32 {
        self.ias_bits
    }
    pub fn bypass_supported(&self) -> bool {
        self.bypass_supported
    }
    /// iBoot locked this DART (a display or boot-critical master): its streams keep iBoot's set-up.
    pub fn is_locked(&self) -> bool {
        self.locked
    }
    pub fn mode(&self, sid: u16) -> Option<StreamMode> {
        self.modes.get(sid as usize).copied()
    }
    pub fn table_count(&self) -> usize {
        self.tables.len()
    }
    pub fn mmio(&self) -> &M {
        &self.mmio
    }

    fn check_sid(&self, sid: u16) -> Result<(), HalError> {
        if sid >= self.num_sids {
            return Err(HalError::InvalidArg);
        }
        if self.quarantine[sid as usize] {
            return Err(HalError::Io);
        }
        if self.locked {
            return Err(HalError::Unsupported);
        }
        Ok(())
    }

    fn enable_stream(&self, sid: u16) {
        let (reg, bit) = self.gen.sid_enable(sid);
        match self.gen {
            // A plain bitmap: read-modify-write.
            DartGen::T8020 | DartGen::T6000 => self.mmio.w32(reg, self.mmio.r32(reg) | bit),
            // Write-one-to-set.
            DartGen::T8110 => self.mmio.w32(reg, bit),
        }
    }

    fn disable_stream(&self, sid: u16) {
        let (reg, bit) = self.gen.sid_enable(sid);
        match self.gen {
            DartGen::T8020 | DartGen::T6000 => self.mmio.w32(reg, self.mmio.r32(reg) & !bit),
            DartGen::T8110 => self.mmio.w32(t8110::DISABLE_STREAMS + (reg - t8110::ENABLE_STREAMS), bit),
        }
    }

    fn alloc_table(&mut self) -> Result<u64, HalError> {
        let buf = self.dma.as_mut().unwrap().alloc(TABLE_BYTES, false)?;
        let bus = buf.bus();
        if bus % DART_PAGE_SIZE != 0 || bus >= self.gen.pte_format().pa_limit() || buf.len() < TABLE_BYTES {
            self.dma.as_mut().unwrap().free(buf);
            return Err(HalError::UnalignedAddress);
        }
        // Zeroed by the allocator's contract; cleared again so a reused pool page holds no stale entry.
        for i in 0..PTES_PER_TABLE {
            buf.w64(i * 8, 0);
        }
        self.tables.insert(bus, buf);
        Ok(bus)
    }

    /// Translates `sid` through a fresh, empty tree (or the one it already has).
    ///
    /// A stream iBoot may have left live is first stopped, then gets its TTBR/TCR, then a TLB
    /// flush, and only then is enabled again: it never walks a half-written set-up or a stale
    /// cached translation. A failed flush leaves the disabled stream holding its tree.
    pub fn enable_translation(&mut self, sid: u16) -> Result<(), HalError> {
        self.check_sid(sid)?;
        self.wait_idle()?;
        let (root, fresh) = match self.modes[sid as usize] {
            StreamMode::Translate { root } => (root, false),
            _ => (self.alloc_table()?, true),
        };
        if fresh {
            self.disable_stream(sid);
        }
        self.mmio.w32(self.gen.ttbr(sid), self.gen.ttbr_value(root));
        self.mmio.w32(self.gen.tcr(sid), self.tcr_translate);
        // A post-command timeout can leave the root cached, even with a disabled stream.
        // Keep ownership until a later disable has acknowledged its invalidation.
        self.modes[sid as usize] = StreamMode::Translate { root };
        self.invalidate_tlb(sid)?;
        self.enable_stream(sid);
        Ok(())
    }

    /// Lets `sid` use physical addresses directly. Its tree, if any, is freed.
    pub fn set_bypass(&mut self, sid: u16) -> Result<(), HalError> {
        self.check_sid(sid)?;
        if !self.bypass_supported {
            return Err(HalError::Unsupported);
        }
        self.disable_stream(sid);
        self.mmio.w32(self.gen.ttbr(sid), 0);
        self.mmio.w32(self.gen.tcr(sid), self.gen.tcr_bypass());
        self.invalidate_tlb(sid)?;
        self.drop_tree(sid);
        self.modes[sid as usize] = StreamMode::Bypass;
        self.enable_stream(sid);
        Ok(())
    }

    /// Remaps `src_sid` onto `dst_sid`'s translation table (`T8110` `TCR_REMAP_ENABLE`).
    /// Any prior private tree on `src_sid` is freed.
    pub fn remap_stream(&mut self, src_sid: u16, dst_sid: u16) -> Result<(), HalError> {
        if self.gen != DartGen::T8110 {
            return Err(HalError::Unsupported);
        }
        self.check_sid(src_sid)?;
        self.check_sid(dst_sid)?;
        self.disable_stream(src_sid);
        self.mmio.w32(self.gen.ttbr(src_sid), 0);
        let tcr = t8110::TCR_REMAP_ENABLE
            | ((u32::from(dst_sid) & t8110::TCR_REMAP_SID_MASK) << t8110::TCR_REMAP_SID_SHIFT);
        self.mmio.w32(self.gen.tcr(src_sid), tcr);
        self.invalidate_tlb(src_sid)?;
        self.enable_stream(src_sid);
        self.drop_tree(src_sid);
        self.modes[src_sid as usize] = StreamMode::Remap { target: dst_sid };
        Ok(())
    }

    /// Stops `sid`: every access from it faults. Its tree, if any, is freed.
    pub fn disable(&mut self, sid: u16) -> Result<(), HalError> {
        if sid >= self.num_sids {
            return Err(HalError::InvalidArg);
        }
        if self.locked {
            return Err(HalError::Unsupported);
        }
        self.disable_stream(sid);
        self.mmio.w32(self.gen.tcr(sid), 0);
        self.mmio.w32(self.gen.ttbr(sid), 0);
        self.invalidate_tlb(sid)?;
        self.quarantine[sid as usize] = false;
        self.drop_tree(sid);
        self.modes[sid as usize] = StreamMode::Disabled;
        Ok(())
    }

    fn drop_tree(&mut self, sid: u16) {
        let StreamMode::Translate { root } = self.modes[sid as usize] else { return };
        let mut stack = vec![(root, 0u32)];
        let fmt = self.gen.pte_format();
        let leaf_level = self.levels - 1;
        while let Some((bus, level)) = stack.pop() {
            let Some(buf) = self.tables.remove(&bus) else { continue };
            if level < leaf_level {
                for i in 0..PTES_PER_TABLE {
                    let pte = buf.r64(i * 8);
                    if pte & PTE_VALID != 0 {
                        stack.push((fmt.paddr(pte), level + 1));
                    }
                }
            }
            self.dma.as_mut().unwrap().free(buf);
        }
    }

    fn root(&self, sid: u16) -> Result<u64, HalError> {
        self.check_sid(sid)?;
        match self.modes.get(sid as usize) {
            Some(StreamMode::Translate { root }) => Ok(*root),
            Some(_) => Err(HalError::Unsupported),
            None => Err(HalError::InvalidArg),
        }
    }

    /// Reserve missing tables without publishing any links. The journal spans table
    /// boundaries, not individual pages, and is empty when reusing an existing tree.
    fn reserve_tables(&mut self, root: u64, iova: u64, len: u64) -> Result<(), HalError> {
        let fmt = self.gen.pte_format();
        let mut fresh = BTreeMap::new();
        let span = PTES_PER_TABLE as u64 * DART_PAGE_SIZE;
        for va in ((iova & !(span - 1))..iova + len).step_by(span as usize) {
            let mut table = root;
            for level in 0..self.levels - 1 {
                let idx = table_index(self.levels, va, level);
                let pte = self.tables[&table].r64(idx * 8);
                table = if pte & PTE_VALID != 0 {
                    fmt.paddr(pte)
                } else if let Some(&next) = fresh.get(&(table, idx)) {
                    next
                } else {
                    match self.alloc_table() {
                        Ok(next) => {
                            fresh.insert((table, idx), next);
                            next
                        }
                        Err(e) => {
                            for bus in fresh.into_values() {
                                if let Some(buf) = self.tables.remove(&bus) {
                                    self.dma.as_mut().unwrap().free(buf);
                                }
                            }
                            return Err(e);
                        }
                    }
                };
            }
        }
        if !fresh.is_empty() {
            fence(Ordering::SeqCst);
            for ((table, idx), next) in fresh {
                self.tables[&table].w64(idx * 8, fmt.table(next));
            }
        }
        Ok(())
    }

    /// The range was reserved or verified mapped before this pass.
    fn write_leaf(&self, root: u64, va: u64, value: u64) {
        let fmt = self.gen.pte_format();
        let mut table = root;
        for level in 0..self.levels - 1 {
            table = fmt.paddr(self.tables[&table].r64(table_index(self.levels, va, level) * 8));
        }
        self.tables[&table].w64(table_index(self.levels, va, self.levels - 1) * 8, value);
    }

    fn check_range(&self, iova: u64, len: u64) -> Result<u64, HalError> {
        if len == 0 || iova % DART_PAGE_SIZE != 0 || len % DART_PAGE_SIZE != 0 {
            return Err(HalError::UnalignedAddress);
        }
        let end = iova.checked_add(len).ok_or(HalError::InvalidArg)?;
        if end > 1u64 << self.ias_bits {
            return Err(HalError::InvalidArg);
        }
        Ok(len / DART_PAGE_SIZE)
    }

    /// Maps `len` bytes of `iova` to `pa` for `sid`, 16 KiB-aligned. Nothing is changed when any
    /// page of the range is already mapped (`AlreadyMapped`). One TLB invalidation at the end.
    /// On `Io`, keep the physical pages pinned until `disable` succeeds.
    pub fn map_iova(&mut self, sid: u16, iova: u64, pa: u64, len: u64, prot: IoProt) -> Result<(), HalError> {
        let root = self.root(sid)?;
        let pages = self.check_range(iova, len)?;
        let fmt = self.gen.pte_format();
        if pa % DART_PAGE_SIZE != 0 {
            return Err(HalError::UnalignedAddress);
        }
        if pa.checked_add(len).is_none_or(|end| end > fmt.pa_limit()) {
            return Err(HalError::InvalidArg);
        }
        for n in 0..pages {
            if self.translate(sid, iova + n * DART_PAGE_SIZE).is_some() {
                return Err(HalError::AlreadyMapped);
            }
        }
        self.reserve_tables(root, iova, len)?;
        for n in 0..pages {
            self.write_leaf(root, iova + n * DART_PAGE_SIZE, fmt.leaf(pa + n * DART_PAGE_SIZE, prot.read, prot.write));
        }
        if let Err(e) = self.invalidate_tlb(sid) {
            for n in 0..pages {
                self.write_leaf(root, iova + n * DART_PAGE_SIZE, 0);
            }
            return Err(e);
        }
        Ok(())
    }

    /// Unmaps `len` bytes of `iova` for `sid`. Nothing is changed when any page of the range is
    /// not mapped (`NotMapped`). Inner tables stay for later mappings.
    pub fn unmap_iova(&mut self, sid: u16, iova: u64, len: u64) -> Result<(), HalError> {
        let root = self.root(sid)?;
        let pages = self.check_range(iova, len)?;
        for n in 0..pages {
            if self.translate(sid, iova + n * DART_PAGE_SIZE).is_none() {
                return Err(HalError::NotMapped);
            }
        }
        for n in 0..pages {
            self.write_leaf(root, iova + n * DART_PAGE_SIZE, 0);
        }
        self.invalidate_tlb(sid)
    }

    /// The physical address `iova` of `sid` reaches and its protection, by a software walk.
    pub fn translate(&self, sid: u16, iova: u64) -> Option<(u64, IoProt)> {
        let StreamMode::Translate { root } = *self.modes.get(sid as usize)? else { return None };
        if self.quarantine[sid as usize] || iova >= 1u64 << self.ias_bits {
            return None;
        }
        let fmt = self.gen.pte_format();
        let mut table = root;
        for level in 0..self.levels {
            let pte = self.tables.get(&table)?.r64(table_index(self.levels, iova, level) * 8);
            if pte & PTE_VALID == 0 {
                return None;
            }
            if level == self.levels - 1 {
                let (read, write) = fmt.prot(pte);
                return Some((fmt.paddr(pte) | (iova & (DART_PAGE_SIZE - 1)), IoProt { read, write }));
            }
            table = fmt.paddr(pte);
        }
        None
    }

    fn wait_idle(&self) -> Result<(), HalError> {
        let (reg, busy) = match self.gen {
            DartGen::T8020 | DartGen::T6000 => (t8020::STREAM_COMMAND, t8020::STREAM_COMMAND_BUSY),
            DartGen::T8110 => (t8110::TLB_CMD, t8110::TLB_CMD_BUSY),
        };
        poll(&self.clock, TLB_TIMEOUT_NS, TLB_POLL_NS, || self.mmio.r32(reg) & busy == 0)
    }

    fn flush(&self, sid: Option<u16>) -> Result<(), HalError> {
        fence(Ordering::SeqCst);
        self.wait_idle()?;
        match self.gen {
            DartGen::T8020 | DartGen::T6000 => {
                self.mmio.w32(t8020::STREAM_SELECT, sid.map_or((1 << self.num_sids) - 1, |s| 1 << s));
                self.mmio.w32(t8020::STREAM_COMMAND, t8020::STREAM_COMMAND_INVALIDATE);
            }
            DartGen::T8110 => {
                let cmd = sid.map_or(0, |s| (t8110::TLB_CMD_OP_INVALIDATE_SID << t8110::TLB_CMD_OP_SHIFT) | u32::from(s));
                self.mmio.w32(t8110::TLB_CMD, cmd);
            }
        }
        self.wait_idle()?;
        fence(Ordering::SeqCst);
        Ok(())
    }

    /// Flushes all translation caches, including remapped SIDs.
    pub fn invalidate_all(&mut self) -> Result<(), HalError> {
        if let Err(e) = self.flush(None) {
            self.quarantine.fill(true);
            return Err(e);
        }
        Ok(())
    }

    /// Drops `sid`'s cached translations and waits until the DART finished.
    pub fn invalidate_tlb(&mut self, sid: u16) -> Result<(), HalError> {
        if sid >= self.num_sids {
            return Err(HalError::InvalidArg);
        }
        // Remapped streams can cache entries from the same translation tree.
        let has_alias = self.modes.contains(&StreamMode::Remap { target: sid });
        if let Err(e) = self.flush((!has_alias).then_some(sid)) {
            self.disable_stream(sid);
            self.quarantine[sid as usize] = true;
            return Err(e);
        }
        Ok(())
    }

    /// The pending fault, decoded and acknowledged (the status register is write-one-to-clear).
    pub fn take_fault(&self) -> Option<DartFault> {
        let (status_reg, lo, hi) = self.gen.error_regs();
        let status = self.mmio.r32(status_reg);
        let iova = u64::from(self.mmio.r32(lo)) | u64::from(self.mmio.r32(hi)) << 32;
        let fault = decode_fault(self.gen, status, iova)?;
        self.mmio.w32(status_reg, status);
        Some(fault)
    }

    fn clear_fault(&self) {
        let (status_reg, _, _) = self.gen.error_regs();
        let status = self.mmio.r32(status_reg);
        if status != 0 {
            self.mmio.w32(status_reg, status);
        }
    }
}

impl<M: MmioBus, A: DmaAlloc, C: Clock> Drop for Dart<M, A, C> {
    fn drop(&mut self) {
        // Only an acknowledged disable/remap/bypass may reclaim a published tree.
        // DART registers may already be powered off when its owner is abandoned.
        if !self.tables.is_empty() {
            core::mem::forget(core::mem::take(&mut self.tables));
            core::mem::forget(self.dma.take());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{PteFormat, LEVEL_BITS};
    use crate::mmio::mock::{FakeClock, MockDma, MockMmio};

    const DMA_BASE: u64 = 0x8_0000_0000;

    /// A DART block of `gen` whose PARAMS say 16 KiB pages and bypass support, and whose TLB
    /// command stays busy for two reads after each invalidation.
    fn hw(gen: DartGen) -> MockMmio {
        let mmio = MockMmio::new();
        mmio.set(PARAMS1, 14 << PARAMS1_PAGE_SHIFT_SHIFT);
        mmio.set(PARAMS2, PARAMS2_BYPASS_SUPPORT);
        if gen == DartGen::T8110 {
            mmio.set(t8110::PARAMS4, 64);
        }
        let (cmd, busy) = match gen {
            DartGen::T8110 => (t8110::TLB_CMD, t8110::TLB_CMD_BUSY),
            _ => (t8020::STREAM_COMMAND, t8020::STREAM_COMMAND_BUSY),
        };
        let countdown = alloc::rc::Rc::new(core::cell::Cell::new(0u32));
        let c = countdown.clone();
        mmio.on_write(move |regs, off, v| {
            if off == cmd {
                regs.set(off, v | busy);
                c.set(2);
                return true;
            }
            false
        });
        mmio.on_read(move |regs, off| {
            if off == cmd && countdown.get() > 0 {
                countdown.set(countdown.get() - 1);
                if countdown.get() == 0 {
                    let v = regs.get(off) & !busy;
                    regs.set(off, v);
                }
            }
            None
        });
        mmio
    }

    fn dart(gen: DartGen) -> (Dart<MockMmio, MockDma, FakeClock>, MockMmio, MockDma) {
        let mmio = hw(gen);
        let dma = MockDma::new(DMA_BASE);
        let dart = Dart::new(mmio.clone(), dma.clone(), FakeClock::default(), gen).expect("the DART probes");
        (dart, mmio, dma)
    }

    /// Walks `iova` the way the hardware does: from the TTBR register through DMA memory.
    fn hw_walk(gen: DartGen, mmio: &MockMmio, dma: &MockDma, sid: u16, iova: u64) -> Option<u64> {
        hw_walk_tree(gen, gen.levels(), mmio, dma, sid, iova).map(|(pa, _)| pa)
    }

    /// The hardware walk through a `levels`-deep tree: the physical address and the leaf entry.
    fn hw_walk_tree(gen: DartGen, levels: u32, mmio: &MockMmio, dma: &MockDma, sid: u16, iova: u64) -> Option<(u64, u64)> {
        let ttbr = mmio.get(gen.ttbr(sid));
        let mut table = match gen {
            DartGen::T8110 => {
                if ttbr & t8110::TTBR_VALID == 0 {
                    return None;
                }
                u64::from(ttbr >> t8110::TTBR_ADDR_FIELD_SHIFT) << t8110::TTBR_ADDR_SHIFT
            }
            _ => {
                if ttbr & t8020::TTBR_VALID == 0 {
                    return None;
                }
                u64::from(ttbr & !t8020::TTBR_VALID) << t8020::TTBR_SHIFT
            }
        };
        let fmt = gen.pte_format();
        let mut pte = 0;
        for level in 0..levels {
            pte = dma.r64(table + 8 * table_index(levels, iova, level) as u64);
            if pte & PTE_VALID == 0 {
                return None;
            }
            table = fmt.paddr(pte);
        }
        Some((table | (iova & (DART_PAGE_SIZE - 1)), pte))
    }

    #[test]
    fn register_layouts_of_the_three_generations() {
        assert_eq!(DartGen::from_compatible("apple,t8020-dart"), Some(DartGen::T8020));
        assert_eq!(DartGen::from_compatible("apple,t6000-dart"), Some(DartGen::T6000));
        assert_eq!(DartGen::from_compatible("apple,t8110-dart"), Some(DartGen::T8110));
        for m4_m5 in ["apple,t8132-dart", "apple,t6040-dart", "apple,t6050-dart", "apple,t6051-dart"] {
            assert_eq!(DartGen::from_compatible(m4_m5), Some(DartGen::T8110), "{m4_m5}: an M4/M5 DART has the T8110 layout");
        }
        assert_eq!(DartGen::from_compatible("apple,t8103-pcie"), None, "a non-DART node is not matched");
        for gen in DartGen::ALL {
            assert_eq!(DartGen::from_compatible(gen.compatible()), Some(gen), "{gen:?}: its own compatible round-trips");
        }

        assert_eq!((DartGen::T8020.tcr(0), DartGen::T8020.tcr(15)), (0x100, 0x13c), "T8020 TCRs: one word per stream from 0x100");
        assert_eq!((DartGen::T8020.ttbr(0), DartGen::T8020.ttbr(3)), (0x200, 0x230), "T8020 TTBRs: four words per stream from 0x200");
        assert_eq!(DartGen::T6000.tcr(5), DartGen::T8020.tcr(5), "T6000 shares T8020's register map");
        assert_eq!((DartGen::T8110.tcr(0), DartGen::T8110.tcr(255)), (0x1000, 0x13fc), "T8110 TCRs from 0x1000");
        assert_eq!((DartGen::T8110.ttbr(0), DartGen::T8110.ttbr(2)), (0x1400, 0x1408), "T8110 TTBRs: one word per stream from 0x1400");
        assert_eq!(DartGen::T8110.sid_enable(37), (0xc04, 1 << 5), "T8110 stream 37: second enable word, bit 5");
        assert_eq!(DartGen::T8020.sid_enable(9), (0xfc, 1 << 9));

        assert_eq!(DartGen::T8020.ttbr_value(0x8_1234_4000), 0x0081_2344 | (1 << 31), "T8020 TTBR: PA >> 12 with VALID in bit 31");
        assert_eq!(DartGen::T8110.ttbr_value(0x8_1234_4000), (0x8_1234_4000u64 >> 14) as u32 * 4 | 1, "T8110 TTBR: PA >> 14 in bits 29:2, VALID bit 0");
        assert_eq!(DartGen::T8020.tcr_translate(), 1 << 7);
        assert_eq!(DartGen::T8110.tcr_translate(), 1);

        assert_eq!([DartGen::T8020.levels(), DartGen::T6000.levels(), DartGen::T8110.levels()], [2, 3, 4], "2-, 3- and 4-level trees");
        assert_eq!([DartGen::T8020.ias_bits(), DartGen::T6000.ias_bits(), DartGen::T8110.ias_bits()], [36, 47, 48]);
        assert_eq!(PTES_PER_TABLE, 2048, "16 KiB tables of 8-byte entries");
        assert_eq!(LEVEL_BITS, 11);
    }

    #[test]
    fn page_table_index_math_for_16k_granules() {
        let iova: u64 = (3 << 47) | (0x5a5 << 36) | (0x123 << 25) | (0x7ff << 14) | 0x1234;
        assert_eq!(DartGen::T8110.index(iova, 3), 0x7ff, "the leaf index is bits 24:14");
        assert_eq!(DartGen::T8110.index(iova, 2), 0x123, "level 2 is bits 35:25");
        assert_eq!(DartGen::T8110.index(iova, 1), 0x5a5, "level 1 is bits 46:36");
        assert_eq!(DartGen::T8110.index(iova, 0), 3, "the 4-level root is bits 57:47");
        assert_eq!(DartGen::T8020.index(iova, 0), 0x123, "a 2-level root indexes bits 35:25");
        assert_eq!(DartGen::T6000.index(iova, 0), 0x5a5, "a 3-level root indexes bits 46:36");
    }

    #[test]
    fn pte_formats_round_trip_address_and_protection() {
        let pa = 0x8_2468_c000;
        let v1 = PteFormat::V1.leaf(pa, true, false);
        assert_eq!(PteFormat::V1.paddr(v1), pa, "V1 keeps the address in place");
        assert_eq!(PteFormat::V1.prot(v1), (true, false), "V1 read-only leaf");
        assert_eq!(PteFormat::V1.subpage(v1), Some((0, 0xfff)), "V1 leaves open the whole page");
        assert_eq!(v1 & (1 << 7), 1 << 7, "V1 NO_WRITE is bit 7");
        let v2 = PteFormat::V2.leaf(0x3ff_ffff_c000, false, true);
        assert_eq!(PteFormat::V2.paddr(v2), 0x3ff_ffff_c000, "V2 reaches a 42-bit PA");
        assert_eq!(v2 & 0b1111, 0b1001, "V2 write-only leaf: VALID and NO_READ (bit 3)");
        assert_eq!(PteFormat::V2.table(0x8_0000_4000), (0x8_0000_4000 >> 4) | 1, "V2 table descriptor: PA >> 4 | VALID");
        assert_eq!(PteFormat::V2.subpage(v2), Some((0, 0xfff)), "V2 leaves open the whole page too");
    }

    #[test]
    fn probe_refuses_4k_darts_and_reads_stream_count() {
        let mmio = MockMmio::new();
        mmio.set(PARAMS1, 12 << PARAMS1_PAGE_SHIFT_SHIFT);
        assert!(matches!(Dart::new(mmio, MockDma::new(DMA_BASE), FakeClock::default(), DartGen::T8020), Err(HalError::Unsupported)), "a 4 KiB DART is not driven");

        let (d, _, _) = dart(DartGen::T8110);
        assert_eq!(d.num_sids(), 64, "T8110 stream count comes from PARAMS4");
        let (d, _, _) = dart(DartGen::T6000);
        assert_eq!(d.num_sids(), 16);
        assert!(d.bypass_supported());

        let locked = hw(DartGen::T8020);
        locked.set(t8020::CONFIG, t8020::CONFIG_LOCK);
        let mut d = Dart::new(locked, MockDma::new(DMA_BASE), FakeClock::default(), DartGen::T8020).unwrap();
        assert!(d.is_locked());
        assert_eq!(d.enable_translation(0), Err(HalError::Unsupported), "a locked DART keeps iBoot's configuration");
    }

    #[test]
    fn map_walk_unmap_on_every_generation() {
        for gen in DartGen::ALL {
            let (mut d, mmio, dma) = dart(gen);
            let sid = 3;
            d.enable_translation(sid).unwrap();
            assert_eq!(mmio.get(gen.tcr(sid)), gen.tcr_translate(), "{gen:?}: TCR enables translation");
            let (en_reg, en_bit) = gen.sid_enable(sid);
            assert_eq!(mmio.get(en_reg) & en_bit, en_bit, "{gen:?}: the stream is enabled");

            // Three pages straddling a leaf-table boundary (each leaf table covers 32 MiB).
            let iova = (1 << 25) - DART_PAGE_SIZE;
            let pa = 0x9_0000_0000;
            d.map_iova(sid, iova, pa, 3 * DART_PAGE_SIZE, IoProt::RW).unwrap();
            for n in 0..3 {
                let at = iova + n * DART_PAGE_SIZE + 0x10;
                assert_eq!(hw_walk(gen, &mmio, &dma, sid, at), Some(pa + n * DART_PAGE_SIZE + 0x10), "{gen:?}: hardware walk of page {n}");
                assert_eq!(d.translate(sid, at), Some((pa + n * DART_PAGE_SIZE + 0x10, IoProt::RW)), "{gen:?}: software walk of page {n}");
            }
            // root + (levels - 2) inner tables + 2 leaf tables.
            assert_eq!(d.table_count() as u32, 1 + (gen.levels() - 2) + 2, "{gen:?}: tables allocated for a range over two leaf tables");

            assert_eq!(d.map_iova(sid, iova + DART_PAGE_SIZE, 0x1000_0000, DART_PAGE_SIZE, IoProt::RO), Err(HalError::AlreadyMapped), "{gen:?}: an overlapping map is refused");
            assert_eq!(d.map_iova(sid, 0x2000, pa, DART_PAGE_SIZE, IoProt::RW), Err(HalError::UnalignedAddress), "{gen:?}: IOVAs are 16 KiB aligned");
            assert_eq!(d.map_iova(sid, 1 << gen.ias_bits(), pa, DART_PAGE_SIZE, IoProt::RW), Err(HalError::InvalidArg), "{gen:?}: past the IOVA space");

            d.unmap_iova(sid, iova + DART_PAGE_SIZE, DART_PAGE_SIZE).unwrap();
            assert_eq!(hw_walk(gen, &mmio, &dma, sid, iova + DART_PAGE_SIZE), None, "{gen:?}: the middle page is gone");
            assert!(hw_walk(gen, &mmio, &dma, sid, iova).is_some(), "{gen:?}: its neighbours stay");
            assert_eq!(d.unmap_iova(sid, iova, 3 * DART_PAGE_SIZE), Err(HalError::NotMapped), "{gen:?}: unmapping a hole changes nothing");
            assert!(d.translate(sid, iova).is_some(), "{gen:?}: a refused unmap left the mapping");

            d.disable(sid).unwrap();
            assert_eq!(dma.live_count(), 0, "{gen:?}: disabling a stream frees its whole tree");
            assert_eq!(mmio.get(gen.tcr(sid)), 0);
        }
    }

    #[test]
    fn high_iova_uses_the_upper_levels_of_a_4_level_tree() {
        let gen = DartGen::T8110;
        let (mut d, mmio, dma) = dart(gen);
        d.enable_translation(1).unwrap();
        let iova = (1u64 << 47) | (7 << 36) | (5 << 25);
        d.map_iova(1, iova, 0xa_0000_0000, DART_PAGE_SIZE, IoProt::WO).unwrap();
        let root = match d.mode(1) {
            Some(StreamMode::Translate { root }) => root,
            other => panic!("stream 1 translates, got {other:?}"),
        };
        assert_ne!(dma.r64(root + 8), 0, "root entry 1 (IOVA bit 47) is a table");
        assert_eq!(hw_walk(gen, &mmio, &dma, 1, iova), Some(0xa_0000_0000));
        assert_eq!(d.translate(1, iova).map(|t| t.1), Some(IoProt::WO));
    }

    #[test]
    fn tlb_invalidation_commands_and_busy_wait() {
        let (mut d, mmio, _) = dart(DartGen::T8020);
        d.enable_translation(5).unwrap();
        mmio.clear_writes();
        d.map_iova(5, 0, 0x8_8000_0000, DART_PAGE_SIZE, IoProt::RW).unwrap();
        assert_eq!(mmio.writes(), [(t8020::STREAM_SELECT, 1 << 5), (t8020::STREAM_COMMAND, t8020::STREAM_COMMAND_INVALIDATE)], "T8020: select the stream, then invalidate");
        assert_eq!(mmio.get(t8020::STREAM_COMMAND) & t8020::STREAM_COMMAND_BUSY, 0, "the driver waited until BUSY cleared");

        let (mut d, mmio, _) = dart(DartGen::T8110);
        d.enable_translation(42).unwrap();
        mmio.clear_writes();
        d.unmap_iova(42, 0, DART_PAGE_SIZE).unwrap_err();
        assert!(mmio.writes().is_empty(), "a refused unmap sends no invalidation");
        d.invalidate_tlb(42).unwrap();
        assert_eq!(mmio.writes(), [(t8110::TLB_CMD, (1 << 8) | 42)], "T8110: one TLB_CMD with op INVALIDATE_SID and the stream");

        let stuck = hw(DartGen::T8110);
        stuck.on_read(|_, off| (off == t8110::TLB_CMD).then_some(t8110::TLB_CMD_BUSY));
        let mut d = Dart::new(stuck, MockDma::new(DMA_BASE), FakeClock::default(), DartGen::T8110).unwrap();
        assert_eq!(d.invalidate_tlb(0), Err(HalError::Io), "a DART that never finishes times out");
    }

    #[test]
    fn dart_set_bypass_flushes_before_free_test() {
        let (mut d, mmio, dma) = dart(DartGen::T8110);
        d.enable_translation(2).unwrap();
        d.map_iova(2, 0, DMA_BASE, DART_PAGE_SIZE, IoProt::RW).unwrap();
        let live = dma.live_count();
        mmio.clear_writes();
        let probe = dma.clone();
        mmio.on_read(move |regs, off| {
            if off == t8110::TLB_CMD && regs.get(off) & t8110::TLB_CMD_BUSY != 0 {
                assert_eq!(probe.live_count(), live, "tree must survive through acknowledgement");
                regs.set(off, 0);
            }
            None
        });
        d.set_bypass(2).unwrap();
        assert_eq!(dma.live_count(), 0);
        let writes = mmio.writes();
        let pos = |reg| writes.iter().position(|&(off, _)| off == reg).unwrap();
        assert!(pos(DartGen::T8110.ttbr(2)) < pos(t8110::TLB_CMD));
        assert!(pos(t8110::TLB_CMD) < pos(t8110::ENABLE_STREAMS));

        let (mut d, mmio, dma) = dart(DartGen::T8110);
        d.enable_translation(2).unwrap();
        d.map_iova(2, 0, DMA_BASE, DART_PAGE_SIZE, IoProt::RW).unwrap();
        mmio.on_read(|_, _| None); // The write hook asserts BUSY, with no acknowledgement.
        assert_eq!(d.set_bypass(2), Err(HalError::Io));
        assert_eq!(d.table_count(), live);
        assert_eq!(d.map_iova(2, DART_PAGE_SIZE, DMA_BASE, DART_PAGE_SIZE, IoProt::RW), Err(HalError::Io));
        drop(d);
        assert_eq!(dma.live_count(), live, "abandoning a timed-out DART must quarantine its tree");
    }

    #[test]
    fn dart_post_command_timeout_reclaims_only_after_acknowledged_disable() {
        let (mut d, mmio, dma) = dart(DartGen::T8110);
        mmio.on_read(|_, _| None);
        assert_eq!(d.enable_translation(2), Err(HalError::Io));
        assert_eq!(dma.live_count(), 1);
        assert_eq!(d.disable(2), Err(HalError::Io));
        assert_eq!(dma.live_count(), 1);
        mmio.on_read(|_, off| (off == t8110::TLB_CMD).then_some(0));
        d.disable(2).unwrap();
        assert_eq!(dma.live_count(), 0);
        d.enable_translation(2).unwrap();
        d.remap_stream(3, 2).unwrap();
        mmio.clear_writes();
        d.set_bypass(2).unwrap();
        assert!(mmio.writes().contains(&(t8110::TLB_CMD, 0)), "include remapped streams in the invalidation");
        assert_eq!(dma.live_count(), 0);
    }

    #[test]
    fn map_oom_across_leaf_tables_never_publishes_partial_mapping() {
        struct Limited(MockDma);
        impl DmaAlloc for Limited {
            type Buf = crate::mmio::mock::MockBuf;
            fn alloc(&mut self, bytes: usize, low: bool) -> Result<Self::Buf, HalError> {
                if self.0.live_count() == 2 { return Err(HalError::OutOfMemory); }
                self.0.alloc(bytes, low)
            }
            fn free(&mut self, buf: Self::Buf) { self.0.free(buf); }
        }
        let gen = DartGen::T8020;
        let mmio = hw(gen);
        let dma = MockDma::new(DMA_BASE);
        let mut d = Dart::new(mmio.clone(), Limited(dma.clone()), FakeClock::default(), gen).unwrap();
        d.enable_translation(0).unwrap();
        let va = (1 << 25) - DART_PAGE_SIZE;
        assert_eq!(d.map_iova(0, va, DMA_BASE, 2 * DART_PAGE_SIZE, IoProt::RW), Err(HalError::OutOfMemory));
        assert_eq!(dma.live_count(), 1);
        assert_eq!(hw_walk(gen, &mmio, &dma, 0, va), None);
        assert_eq!(hw_walk(gen, &mmio, &dma, 0, va + DART_PAGE_SIZE), None);
    }

    #[test]
    fn bypass_mode_and_unsupported_bypass() {
        let (mut d, mmio, dma) = dart(DartGen::T6000);
        d.enable_translation(2).unwrap();
        d.map_iova(2, 0, 0x8_4000_0000, DART_PAGE_SIZE, IoProt::RW).unwrap();
        d.set_bypass(2).unwrap();
        assert_eq!(mmio.get(DartGen::T6000.tcr(2)), t8020::TCR_BYPASS_DART | t8020::TCR_BYPASS_DAPF);
        assert_eq!(mmio.get(DartGen::T6000.ttbr(2)), 0, "bypass clears the TTBR");
        assert_eq!(d.mode(2), Some(StreamMode::Bypass));
        assert_eq!(dma.live_count(), 0, "bypass frees the old tree");
        assert_eq!(d.map_iova(2, 0, 0, DART_PAGE_SIZE, IoProt::RW), Err(HalError::Unsupported), "a bypassed stream has no tree to map into");

        let mmio = hw(DartGen::T8110);
        mmio.set(PARAMS2, 0);
        let mut d = Dart::new(mmio, MockDma::new(DMA_BASE), FakeClock::default(), DartGen::T8110).unwrap();
        assert_eq!(d.set_bypass(0), Err(HalError::Unsupported), "no bypass on a DART without BYPASS_SUPPORT");
        assert_eq!(d.enable_translation(64), Err(HalError::InvalidArg), "stream ids stop at PARAMS4's count");
    }

    #[test]
    fn fault_decoding_and_acknowledge() {
        assert_eq!(decode_fault(DartGen::T8020, t8020::ERROR_WRITE_FAULT, 0), None, "no flag, no fault");
        let f = decode_fault(DartGen::T8020, t8020::ERROR_FLAG | (7 << 24) | t8020::ERROR_NO_PTE, 0x1234_0000).unwrap();
        assert_eq!((f.sid, f.kind, f.iova), (7, FaultKind::NoPte, 0x1234_0000));
        let f = decode_fault(DartGen::T6000, t8020::ERROR_FLAG | t8020::ERROR_NO_TTBR, 0).unwrap();
        assert_eq!(f.kind, FaultKind::NoTtbr);
        let f = decode_fault(DartGen::T8110, t8110::ERROR_FLAG | (200 << 20) | t8110::ERROR_WRITE_FAULT, 0).unwrap();
        assert_eq!((f.sid, f.kind), (200, FaultKind::WriteProtection), "T8110 carries an 8-bit stream id");
        let f = decode_fault(DartGen::T8110, t8110::ERROR_FLAG | t8110::ERROR_NO_PGD, 0).unwrap();
        assert_eq!(f.kind, FaultKind::NoTable);
        assert_eq!(decode_fault(DartGen::T8110, t8110::ERROR_FLAG | (1 << 12), 0).unwrap().kind, FaultKind::Other);

        let (d, mmio, _) = dart(DartGen::T8110);
        let status = t8110::ERROR_FLAG | (9 << 20) | t8110::ERROR_READ_FAULT;
        mmio.set(t8110::ERROR, status);
        mmio.set(t8110::ERROR_ADDR_LO, 0x8000_4000);
        mmio.set(t8110::ERROR_ADDR_HI, 0x3);
        mmio.clear_writes();
        let f = d.take_fault().expect("a pending fault");
        assert_eq!((f.sid, f.kind, f.iova, f.raw), (9, FaultKind::ReadProtection, 0x3_8000_4000, status));
        assert_eq!(mmio.writes(), [(t8110::ERROR, status)], "the status is acknowledged by writing it back");
    }

    #[test]
    fn t8110_params3_36bit_and_42bit_subpage_end_and_lock() {
        let gen = DartGen::T8110;
        // (IOVA width in PARAMS3, tables per walk, TCR value): M2..M5 report 36 or 42 bits.
        for (va_bits, levels, tcr) in [(36u32, 2u32, 1u32), (42, 3, 9)] {
            let mmio = hw(gen);
            mmio.set(PARAMS3, (42 << 24) | (va_bits << 16));
            let dma = MockDma::new(DMA_BASE);
            let mut d = Dart::new(mmio.clone(), dma.clone(), FakeClock::default(), gen).expect("the DART probes");
            assert_eq!((d.levels(), d.ias_bits()), (levels, va_bits), "{va_bits}-bit: tree depth and IOVA width come from PARAMS3");
            d.enable_translation(4).unwrap();
            assert_eq!(mmio.get(gen.tcr(4)), tcr, "{va_bits}-bit: TCR = TRANSLATE_ENABLE{}", if levels == 3 { " | 3LEVEL" } else { "" });

            // The top page of the IOVA space reaches every level's highest index bits.
            let iova = (1u64 << va_bits) - DART_PAGE_SIZE;
            let pa = 0x9_8000_4000;
            d.map_iova(4, iova, pa, DART_PAGE_SIZE, IoProt::RW).unwrap();
            let (walked, leaf) = hw_walk_tree(gen, levels, &mmio, &dma, 4, iova + 0x3ffc).expect("the hardware walk reaches the page");
            assert_eq!(walked, pa + 0x3ffc, "{va_bits}-bit: a {levels}-table hardware walk resolves the last word of the page");
            assert_eq!(d.translate(4, iova + 0x3ffc), Some((pa + 0x3ffc, IoProt::RW)), "{va_bits}-bit: the software walk agrees");
            assert_eq!(leaf >> 40, 0xfff, "{va_bits}-bit: the leaf opens the sub-page window to its end (SP_END)");
            assert_eq!(d.table_count() as u32, levels, "{va_bits}-bit: one table per level");
            assert_eq!(d.map_iova(4, 1 << va_bits, pa, DART_PAGE_SIZE, IoProt::RW), Err(HalError::InvalidArg), "{va_bits}-bit: past the reported IOVA space");
        }

        let wide = hw(gen);
        wide.set(PARAMS3, (42 << 24) | (48 << 16));
        assert!(matches!(Dart::new(wide, MockDma::new(DMA_BASE), FakeClock::default(), gen), Err(HalError::Unsupported)), "an IOVA width past 47 bits is refused");

        let locked = hw(gen);
        locked.set(t8110::CONFIG, t8110::CONFIG_LOCK);
        let mut d = Dart::new(locked, MockDma::new(DMA_BASE), FakeClock::default(), gen).unwrap();
        assert!(d.is_locked(), "T8110 CONFIG (0x200) bit 0 is the lock");
        assert_eq!(d.enable_translation(1), Err(HalError::Unsupported), "a locked T8110 keeps iBoot's configuration");
    }

    #[test]
    fn live_stream_is_stopped_flushed_then_enabled_and_wide_t8110_refused() {
        let gen = DartGen::T8110;
        let (mut d, mmio, dma) = dart(gen);
        let (en_reg, bit) = gen.sid_enable(7);
        let dis_reg = t8110::DISABLE_STREAMS + (en_reg - t8110::ENABLE_STREAMS);
        mmio.clear_writes();
        d.enable_translation(7).unwrap();
        let w = mmio.writes();
        let at = |reg: u32| w.iter().position(|&(off, _)| off == reg).unwrap_or_else(|| panic!("register {reg:#x} written"));
        assert!(at(dis_reg) < at(gen.ttbr(7)), "an iBoot-live stream is stopped before its TTBR changes");
        assert!(at(gen.ttbr(7)) < at(gen.tcr(7)) && at(gen.tcr(7)) < at(t8110::TLB_CMD), "TTBR, TCR, then the TLB flush");
        assert!(at(t8110::TLB_CMD) < at(en_reg), "the stream is enabled only after the flush");
        assert_eq!(w[at(en_reg)].1, bit);
        assert!(matches!(d.mode(7), Some(StreamMode::Translate { .. })));

        // A wedged command at entry prevents the driver from publishing any root.
        let stuck = hw(gen);
        stuck.on_read(|_, off| (off == t8110::TLB_CMD).then_some(t8110::TLB_CMD_BUSY));
        let sdma = MockDma::new(DMA_BASE);
        let mut s = Dart::new(stuck.clone(), sdma.clone(), FakeClock::default(), gen).unwrap();
        stuck.clear_writes();
        assert_eq!(s.enable_translation(3), Err(HalError::Io), "BUSY is polled before TLB_CMD is written");
        assert!(stuck.writes().iter().all(|&(off, _)| off != t8110::TLB_CMD && off != gen.sid_enable(3).0), "no command and no enable while BUSY");
        assert_eq!((s.mode(3), sdma.live_count()), (Some(StreamMode::Disabled), 0));
        assert_eq!(stuck.get(gen.tcr(3)), 0);
        let _ = dma;

        let wide = hw(gen);
        wide.set(t8110::PARAMS4, 257);
        assert!(matches!(Dart::new(wide, MockDma::new(DMA_BASE), FakeClock::default(), gen), Err(HalError::Unsupported)), "T8110 caps streams at 256");
        let full = hw(gen);
        full.set(t8110::PARAMS4, 256);
        assert_eq!(Dart::new(full, MockDma::new(DMA_BASE), FakeClock::default(), gen).unwrap().num_sids(), 256);
    }

    #[test]
    fn t8110_remap_stream_programs_tcr_clears_ttbr_and_frees_old_tree() {
        let (mut d, mmio, dma) = dart(DartGen::T8110);
        d.enable_translation(0).unwrap();
        d.enable_translation(1).unwrap();
        d.map_iova(1, 0x100_0000_0000, 0x9_0000_0000, DART_PAGE_SIZE, IoProt::RW).unwrap();
        let tables_before = dma.live_count();
        assert!(tables_before > 1);

        d.remap_stream(1, 0).unwrap();
        assert_eq!(mmio.get(DartGen::T8110.ttbr(1)), 0);
        assert_eq!(mmio.get(DartGen::T8110.tcr(1)), t8110::TCR_REMAP_ENABLE);
        assert_eq!(d.mode(1), Some(StreamMode::Remap { target: 0 }));
        assert_eq!(dma.live_count(), 1, "remapping frees the old source-stream tree");

        d.remap_stream(2, 5).unwrap();
        assert_eq!(mmio.get(DartGen::T8110.tcr(2)), t8110::TCR_REMAP_ENABLE | (5 << t8110::TCR_REMAP_SID_SHIFT));
        assert_eq!(d.mode(2), Some(StreamMode::Remap { target: 5 }));

        let (mut d_old, _, _) = dart(DartGen::T8020);
        assert_eq!(d_old.remap_stream(1, 0), Err(HalError::Unsupported));
    }
}
