//! Mock-only DART group. A SID owns one three-table walk (36, 25, 14),
//! shared by all three TRADs. Only a complete transaction releases pages.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use alloc::vec::Vec;
use apple_dart::dart::decode_fault;
use apple_dart::layout::{t8110, table_index, PTE_VALID};
use apple_dart::{DartFault, DartGen, IoProt, PteFormat, DART_PAGE_SIZE, PTES_PER_TABLE};
use core::ops::Range;
use crate::topology::{AneTopology, TRANSLATING_SIDS};

const GEN: DartGen = DartGen::T8110;
const PTE: PteFormat = PteFormat::V2;
const LEVELS: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trad {
    Llt,
    Brd,
    Bwr,
}

const TRADS: [Trad; 3] = [Trad::Llt, Trad::Brd, Trad::Bwr];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BusEvent {
    /// Simulated publication of all modified table lines before invalidation.
    Publish(u8),
    Write(Trad, u64, u32),
    WriteFailed(Trad, u64, u32),
    Ack(Trad, u8),
    SampleFault(Trad),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BusFailure {
    Busy(Trad),
    /// Reject a write at the specified register offset.
    Write(Trad, u32),
    MissingAck(Trad),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupError {
    ProtectedStream,
    InvalidPage,
    AlreadyMapped,
    NotMapped,
    OutOfTableSpace,
    Bus(BusFailure),
    InvalidFence,
    InvalidFault,
    DmaActive,
    Quarantined,
}

/// Boot ownership is fixed before binding the bus to a group.
#[derive(Default)]
pub struct MockMmioBus {
    pub locked: [bool; 3],
    pub firmware_owned: [u32; 3],
    bases: [u64; 3],
    failure: Option<BusFailure>,
    pending: [Option<DartFault>; 3],
    events: Vec<BusEvent>,
}

impl MockMmioBus {
    fn write(&mut self, trad: Trad, reg: u32, value: u32) -> Result<(), GroupError> {
        let failure = BusFailure::Write(trad, reg);
        let address = self.bases[trad as usize] + u64::from(reg);
        if self.failure == Some(failure) {
            self.events.push(BusEvent::WriteFailed(trad, address, value));
            return Err(GroupError::Bus(failure));
        }
        self.events.push(BusEvent::Write(trad, address, value));
        Ok(())
    }

    fn mirror(&mut self, reg: u32, value: u32) -> Result<(), GroupError> {
        for trad in TRADS {
            self.write(trad, reg, value)?;
        }
        Ok(())
    }

    fn invalidate(&mut self, sid: u8) -> Result<(), GroupError> {
        let op = t8110::TLB_CMD_OP_INVALIDATE_SID << t8110::TLB_CMD_OP_SHIFT;
        self.mirror(t8110::TLB_CMD, op | u32::from(sid))?;
        let mut result = Ok(());
        for trad in TRADS {
            let failure = BusFailure::MissingAck(trad);
            if self.failure == Some(failure) {
                result = Err(GroupError::Bus(failure));
            } else {
                self.events.push(BusEvent::Ack(trad, sid));
            }
        }
        result
    }
}

pub struct TripleTradGroup {
    bus: MockMmioBus,
    vm: Range<u64>,
    reserved: [Range<u64>; 2],
    roots: BTreeMap<u8, u64>,
    tables: BTreeMap<u64, Vec<u64>>,
    // Data pages stay pinned even if their PTE has already been cleared.
    pinned: BTreeSet<u64>,
    in_flight: BTreeSet<u64>,
    faults: [Option<DartFault>; 3],
    quarantined: bool,
}

impl TripleTradGroup {
    pub fn new(topology: &AneTopology, mut bus: MockMmioBus) -> Self {
        let dart = topology.dart();
        bus.bases = dart.trads.map(|r| r.base);
        let [before, after] = topology.description().regs;
        let fpag = dart.fpag_reg;
        Self {
            bus,
            vm: dart.vm_base..dart.vm_base + dart.vm_size,
            // Neither the ANE aperture (including its shared page) nor the
            // shared clock bank may back a DMA buffer or a translation table.
            reserved: [before.base..after.base + after.size, fpag.base..fpag.base + fpag.size],
            roots: BTreeMap::new(),
            tables: BTreeMap::new(),
            pinned: BTreeSet::new(),
            in_flight: BTreeSet::new(),
            faults: [None; 3],
            quarantined: false,
        }
    }

    pub fn events(&self) -> &[BusEvent] { &self.bus.events }
    pub fn inject_failure(&mut self, failure: BusFailure) { self.bus.failure = Some(failure); }
    pub fn is_quarantined(&self) -> bool { self.quarantined }
    pub fn is_pinned(&self, pa: u64) -> bool { self.pinned.contains(&pa) }
    pub fn faults(&self) -> &[Option<DartFault>; 3] { &self.faults }

    fn owns(&self, sid: u8) -> bool {
        TRANSLATING_SIDS.contains(&sid) && !self.bus.locked.contains(&true)
            && self.bus.firmware_owned.iter().all(|mask| mask & (1 << sid) == 0)
    }

    pub fn inject_fault(&mut self, trad: Trad, status: u32, iova: u64) -> Result<(), GroupError> {
        let pending = &mut self.bus.pending[trad as usize];
        if self.quarantined || pending.is_some() {
            return Err(GroupError::InvalidFault);
        }
        *pending = Some(decode_fault(GEN, status, iova).ok_or(GroupError::InvalidFault)?);
        Ok(())
    }

    /// Terminal until reset. Sample every instance before the first W1C.
    /// Preserve boot-owned fault latches and any unsuccessful clears.
    pub fn quarantine(&mut self) {
        if self.quarantined { return; }
        self.quarantined = true;
        for trad in TRADS {
            self.bus.events.push(BusEvent::SampleFault(trad));
            self.faults[trad as usize] = self.bus.pending[trad as usize];
        }
        for trad in TRADS {
            let Some(fault) = self.faults[trad as usize] else { continue };
            if self.owns(fault.sid as u8) && self.bus.write(trad, t8110::ERROR, fault.raw).is_ok() {
                self.bus.pending[trad as usize] = None;
            }
        }
    }

    fn ready(&mut self) -> Result<(), GroupError> {
        if self.bus.pending.iter().any(Option::is_some) { self.quarantine(); }
        if self.quarantined { return Err(GroupError::Quarantined); }
        if let Some(failure @ BusFailure::Busy(_)) = self.bus.failure {
            self.quarantine();
            return Err(GroupError::Bus(failure));
        }
        Ok(())
    }

    pub fn begin_dma(&mut self, fence: u64) -> Result<(), GroupError> {
        self.ready()?;
        if !self.in_flight.insert(fence) { return Err(GroupError::InvalidFence); }
        Ok(())
    }

    /// Retire only a positively acknowledged completion or cancellation.
    pub fn complete_dma(&mut self, fence: u64) -> Result<(), GroupError> {
        self.ready()?;
        if !self.in_flight.remove(&fence) { return Err(GroupError::InvalidFence); }
        Ok(())
    }

    fn check_page(&mut self, sid: u8, iova: u64) -> Result<(), GroupError> {
        self.ready()?;
        if !self.in_flight.is_empty() { return Err(GroupError::DmaActive); }
        if !self.owns(sid) { return Err(GroupError::ProtectedStream); }
        if !self.vm.contains(&iova) || iova % DART_PAGE_SIZE != 0 {
            return Err(GroupError::InvalidPage);
        }
        Ok(())
    }

    fn valid_page(&self, pa: u64) -> bool {
        pa % DART_PAGE_SIZE == 0 && pa < PTE.pa_limit() && !self.reserved.iter().any(|r| r.contains(&pa))
    }

    // Allocate synthetic table addresses downwards, avoiding even pinned
    // data pages that have no current translation.
    fn alloc_table(&mut self) -> Result<u64, GroupError> {
        let mut pa = self.tables.first_key_value().map_or(PTE.pa_limit(), |(&pa, _)| pa);
        loop {
            pa = pa.checked_sub(DART_PAGE_SIZE).ok_or(GroupError::OutOfTableSpace)?;
            if self.valid_page(pa) && !self.pinned.contains(&pa) {
                self.tables.insert(pa, vec![0; PTES_PER_TABLE]);
                return Ok(pa);
            }
        }
    }

    fn leaf(&self, sid: u8, iova: u64) -> Option<(u64, usize, u64)> {
        let mut table = *self.roots.get(&sid)?;
        for level in 0..LEVELS {
            let index = table_index(LEVELS, iova, level);
            let entry = self.tables[&table][index];
            if entry & PTE_VALID == 0 { return None; }
            if level == LEVELS - 1 { return Some((table, index, entry)); }
            table = PTE.paddr(entry);
        }
        None
    }

    pub fn translate(&self, sid: u8, iova: u64) -> Option<u64> {
        if self.quarantined || !self.vm.contains(&iova) { return None; }
        let (_, _, entry) = self.leaf(sid, iova)?;
        Some(PTE.paddr(entry) | (iova & (DART_PAGE_SIZE - 1)))
    }

    pub(crate) fn readable(&self, sid: u8, iova: u64) -> bool {
        self.vm.contains(&iova) && self.leaf(sid, iova).is_some_and(|(_, _, entry)| PTE.prot(entry).0)
    }

    fn transaction(&mut self, op: impl FnOnce(&mut Self) -> Result<(), GroupError>) -> Result<(), GroupError> {
        let result = op(self);
        if result.is_err() { self.quarantine(); }
        result
    }

    /// First use publishes one root to all TRADs while the stream is disabled.
    pub fn map_page(&mut self, sid: u8, iova: u64, pa: u64, prot: IoProt) -> Result<(), GroupError> {
        self.check_page(sid, iova)?;
        if !self.valid_page(pa) || !(prot.read || prot.write) {
            return Err(GroupError::InvalidPage);
        }
        if self.leaf(sid, iova).is_some() || self.tables.contains_key(&pa) || !self.pinned.insert(pa) {
            return Err(GroupError::AlreadyMapped);
        }
        self.transaction(|group| {
            let fresh = !group.roots.contains_key(&sid);
            if fresh {
                let root = group.alloc_table()?;
                group.roots.insert(sid, root);
            }
            let root = group.roots[&sid];
            let mut table = root;
            for level in 0..LEVELS - 1 {
                let index = table_index(LEVELS, iova, level);
                let entry = group.tables[&table][index];
                table = if entry & PTE_VALID == 0 {
                    let child = group.alloc_table()?;
                    group.tables.get_mut(&table).unwrap()[index] = PTE.table(child);
                    child
                } else {
                    PTE.paddr(entry)
                };
            }
            let index = table_index(LEVELS, iova, LEVELS - 1);
            group.tables.get_mut(&table).unwrap()[index] = PTE.leaf(pa, prot.read, prot.write);
            let bus = &mut group.bus;
            bus.events.push(BusEvent::Publish(sid));
            if fresh {
                bus.mirror(t8110::DISABLE_STREAMS, 1 << sid)?;
                bus.mirror(GEN.ttbr(sid.into()), GEN.ttbr_value(root))?;
                bus.mirror(GEN.tcr(sid.into()), t8110::TCR_TRANSLATE_ENABLE | t8110::TCR_3LEVEL)?;
            }
            bus.invalidate(sid)?;
            if fresh {
                bus.mirror(t8110::ENABLE_STREAMS, 1 << sid)?;
            }
            Ok(())
        })
    }

    pub fn unmap_page(&mut self, sid: u8, iova: u64) -> Result<u64, GroupError> {
        self.check_page(sid, iova)?;
        let (table, index, entry) = self.leaf(sid, iova).ok_or(GroupError::NotMapped)?;
        self.tables.get_mut(&table).unwrap()[index] = 0;
        self.bus.events.push(BusEvent::Publish(sid));
        self.transaction(|group| group.bus.invalidate(sid))?;
        let pa = PTE.paddr(entry);
        self.pinned.remove(&pa);
        Ok(pa)
    }

    /// Shutdown preserves every page and table until all owned SIDs detach.
    pub fn quiesce(&mut self) -> Result<(), GroupError> {
        self.ready()?;
        if !self.in_flight.is_empty() {
            self.quarantine();
            return Err(GroupError::DmaActive);
        }
        self.transaction(|group| {
            for &sid in group.roots.keys() {
                group.bus.mirror(t8110::DISABLE_STREAMS, 1 << sid)?;
                group.bus.mirror(GEN.tcr(sid.into()), 0)?;
                group.bus.mirror(GEN.ttbr(sid.into()), 0)?;
                group.bus.invalidate(sid)?;
            }
            Ok(())
        })?;
        self.roots.clear();
        self.tables.clear();
        self.pinned.clear();
        Ok(())
    }

    pub fn can_warm_kexec(&self) -> bool {
        !self.quarantined && self.in_flight.is_empty() && self.roots.is_empty()
            && !matches!(self.bus.failure, Some(BusFailure::Busy(_)))
            && self.bus.pending.iter().all(Option::is_none)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::topology::{test_topology, VM_BASE, VM_SIZE};

    const PA: u64 = 0x80_0000;

    fn group() -> TripleTradGroup {
        TripleTradGroup::new(&test_topology(), MockMmioBus::default())
    }

    #[test]
    fn one_root_per_sid_and_full_v2_leaves_across_table_boundaries() {
        let mut g = group();
        let last = VM_BASE + VM_SIZE - DART_PAGE_SIZE;
        for (i, sid) in TRANSLATING_SIDS.into_iter().enumerate() {
            let pa = PA + i as u64 * DART_PAGE_SIZE;
            g.map_page(sid, VM_BASE, pa, IoProt::RO).unwrap();
            let (_, _, leaf) = g.leaf(sid, VM_BASE).unwrap();
            assert_eq!(PTE.subpage(leaf), Some((0, 0xfff)));
            assert_eq!(PTE.prot(leaf), (true, false));
            assert_eq!(g.translate(sid, VM_BASE + 0x3fff), Some(pa + 0x3fff));
        }
        assert_eq!(g.tables.len(), 9);
        let root = g.roots[&0];
        g.map_page(0, last, 0, IoProt::RW).unwrap();
        assert_eq!(g.roots[&0], root);
        assert_eq!(g.tables.len(), 11);
        assert_eq!(g.translate(0, last), Some(0));
        assert_eq!(g.translate(11, last), None);
        assert!(!g.can_warm_kexec());
        g.quiesce().unwrap();
        assert!(g.can_warm_kexec());
        assert!(g.tables.is_empty() && g.pinned.is_empty());
    }

    #[test]
    fn mirrored_configuration_then_three_acks_before_enable_and_reuse() {
        let mut g = group();
        g.map_page(11, VM_BASE, PA, IoProt::RW).unwrap();
        let bases = test_topology().dart().trads.map(|r| r.base);
        let writes = |reg: u32, value| TRADS.map(|t| BusEvent::Write(t, bases[t as usize] + u64::from(reg), value));
        let mut expected = vec![BusEvent::Publish(11)];
        expected.extend(writes(t8110::DISABLE_STREAMS, 1 << 11));
        expected.extend(writes(GEN.ttbr(11), GEN.ttbr_value(g.roots[&11])));
        expected.extend(writes(GEN.tcr(11), 9));
        expected.extend(writes(t8110::TLB_CMD, 0x10b));
        expected.extend(TRADS.map(|t| BusEvent::Ack(t, 11)));
        expected.extend(writes(t8110::ENABLE_STREAMS, 1 << 11));
        assert_eq!(g.events(), expected.as_slice());
        assert_eq!(g.map_page(11, VM_BASE, 0, IoProt::RW), Err(GroupError::AlreadyMapped));
        assert_eq!(g.map_page(0, VM_BASE, PA, IoProt::RW), Err(GroupError::AlreadyMapped));
        assert_eq!(g.unmap_page(11, VM_BASE), Ok(PA));
        expected.push(BusEvent::Publish(11));
        expected.extend(writes(t8110::TLB_CMD, 0x10b));
        expected.extend(TRADS.map(|t| BusEvent::Ack(t, 11)));
        assert_eq!(g.events(), expected.as_slice());
        assert!(!g.is_pinned(PA));
        g.map_page(11, VM_BASE, PA, IoProt::RO).unwrap();
    }

    #[test]
    fn protected_streams_and_invalid_addresses_cause_no_writes() {
        let mut bus = MockMmioBus::default();
        bus.firmware_owned[1] = 1 << 15;
        let mut g = TripleTradGroup::new(&test_topology(), bus);
        for sid in [10, 15, 255] {
            assert_eq!(g.map_page(sid, VM_BASE, PA, IoProt::RW), Err(GroupError::ProtectedStream));
        }
        for (iova, pa) in [
            (VM_BASE - DART_PAGE_SIZE, PA), (VM_BASE + VM_SIZE, PA),
            (VM_BASE + 1, PA), (VM_BASE, PA + 1), (VM_BASE, PTE.pa_limit()),
            (VM_BASE, 0x5_0165_c000), (VM_BASE, 0x5_0181_0000), (VM_BASE, 0x3_8079_c000),
        ] {
            assert_eq!(g.map_page(0, iova, pa, IoProt::RW), Err(GroupError::InvalidPage));
        }
        assert!(g.events().is_empty());
        let mut bus = MockMmioBus::default();
        bus.locked[2] = true;
        let mut g = TripleTradGroup::new(&test_topology(), bus);
        assert_eq!(g.map_page(11, VM_BASE, PA, IoProt::RW), Err(GroupError::ProtectedStream));
        assert!(g.events().is_empty());
    }

    #[test]
    fn partial_configuration_retains_the_tree_and_page() {
        for offset in [GEN.ttbr(0), GEN.tcr(0), t8110::TLB_CMD, t8110::ENABLE_STREAMS] {
            let mut g = group();
            let failure = BusFailure::Write(Trad::Brd, offset);
            g.inject_failure(failure);
            assert_eq!(g.map_page(0, VM_BASE, PA, IoProt::RW), Err(GroupError::Bus(failure)));
            assert!(g.is_quarantined() && g.is_pinned(PA));
            assert_eq!(g.tables.len(), 3);
            assert_eq!(g.translate(0, VM_BASE), None);
            assert!(!g.can_warm_kexec());
        }
    }

    #[test]
    fn a_busy_peer_blocks_all_writes_and_partial_shutdown_releases_nothing() {
        let mut g = group();
        let busy = BusFailure::Busy(Trad::Bwr);
        g.inject_failure(busy);
        assert!(!g.can_warm_kexec());
        assert_eq!(g.map_page(0, VM_BASE, PA, IoProt::RO), Err(GroupError::Bus(busy)));
        assert_eq!(g.events(), &TRADS.map(BusEvent::SampleFault));

        let mut g = group();
        g.map_page(0, VM_BASE, PA, IoProt::RO).unwrap();
        g.map_page(15, VM_BASE, 0, IoProt::RW).unwrap();
        let failure = BusFailure::Write(Trad::Bwr, GEN.tcr(15));
        g.inject_failure(failure);
        assert_eq!(g.quiesce(), Err(GroupError::Bus(failure)));
        assert!(g.is_pinned(PA) && g.is_pinned(0));
        assert!(g.is_quarantined() && !g.can_warm_kexec());
    }

    #[test]
    fn any_missing_ack_quarantines_even_a_removed_mapping() {
        for trad in TRADS {
            let mut g = group();
            g.map_page(0, VM_BASE, PA, IoProt::RW).unwrap();
            let failure = BusFailure::MissingAck(trad);
            g.inject_failure(failure);
            assert_eq!(g.unmap_page(0, VM_BASE), Err(GroupError::Bus(failure)));
            assert!(g.is_pinned(PA));
            assert_eq!(g.map_page(0, VM_BASE, 0, IoProt::RW), Err(GroupError::Quarantined));
            assert_eq!(g.map_page(11, VM_BASE, PA, IoProt::RO), Err(GroupError::Quarantined));
            assert_eq!(g.quiesce(), Err(GroupError::Quarantined));
            assert!(!g.can_warm_kexec());
        }
    }

    #[test]
    fn fault_snapshot_precedes_any_clear_and_preserves_boot_latches() {
        let mut g = group();
        for (trad, sid) in TRADS.into_iter().zip([11u32, 10, 15]) {
            let status = t8110::ERROR_FLAG | (sid << t8110::ERROR_STREAM_SHIFT) | t8110::ERROR_NO_PTE;
            g.inject_fault(trad, status, VM_BASE + u64::from(sid)).unwrap();
        }
        g.inject_failure(BusFailure::Write(Trad::Llt, t8110::ERROR));
        g.quarantine();
        assert_eq!(&g.events()[..3], &TRADS.map(BusEvent::SampleFault));
        assert_eq!(g.events().len(), 5);
        assert!(matches!(g.events()[3], BusEvent::WriteFailed(Trad::Llt, ..)));
        assert!(matches!(g.events()[4], BusEvent::Write(Trad::Bwr, ..)));
        for (snapshot, sid) in g.faults().iter().zip([11, 10, 15]) {
            let fault = snapshot.unwrap();
            assert_eq!(fault.sid, sid);
            assert_eq!(fault.iova, VM_BASE + u64::from(sid));
            assert_eq!(fault.kind, apple_dart::FaultKind::NoPte);
        }
        assert_eq!(g.bus.pending, [g.faults()[0], g.faults()[1], None]);
        assert!(!g.can_warm_kexec());
    }

    #[test]
    fn unresolved_dma_prevents_reuse_and_shutdown() {
        let mut g = group();
        g.map_page(0, VM_BASE, PA, IoProt::RW).unwrap();
        g.begin_dma(5).unwrap();
        g.begin_dma(7).unwrap();
        assert_eq!(g.begin_dma(5), Err(GroupError::InvalidFence));
        g.complete_dma(7).unwrap();
        assert_eq!(g.complete_dma(7), Err(GroupError::InvalidFence));
        assert_eq!(g.unmap_page(0, VM_BASE), Err(GroupError::DmaActive));
        assert_eq!(g.quiesce(), Err(GroupError::DmaActive));
        assert_eq!(g.complete_dma(5), Err(GroupError::Quarantined));
        assert!(g.is_pinned(PA) && !g.can_warm_kexec());
    }
}
