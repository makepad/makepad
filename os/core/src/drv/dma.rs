//! Typed DMA ownership: who may touch a device-visible range, which cache maintenance each
//! handoff needs, the evidence that it ran, and what happens when a teardown is uncertain.
//!
//! A [`DmaLedger`] records every granted range with its device, generation, direction, cache
//! policy and owner (CPU, device, or quarantined). Handing a range across takes
//! [`CoherencyEvidence`] that only the ledger constructs, after running exactly the maintenance
//! the table in [`Maintenance::required`] names; each piece of evidence is good for one handoff.
//! A teardown that timed out quarantines the device's leases: they stay owned, and nothing
//! returns them for freeing until a reset that stops the device's DMA clears the domain.
//!
//! The ledger is cold, per-batch state behind the device's own lock: every check is an
//! integer compare. The hot path never calls it; it consumes [`DmaLease::range`] directly.
//!
//! Direct rings carry data between devices, or between the CPU and a device on unified
//! memory, with no copy: [`PeerRingContract`] validates a NIC→GPU peer BAR ring or a UMA ring
//! into a [`DirectRingLease`] with producer/consumer fence epochs, [`RingCursors`] is the shared
//! header both sides publish into, and [`ComputeRingSpec`] describes a GPU-resident persistent
//! compute or inference queue with zero-wakeup completions, parked KV-slot leases
//! ([`KvSlotTable`]) and reserved tool-gate tokens.
#![forbid(unsafe_code)]

use super::lifecycle::{DmaRetired, ResetScope, ResetToken};
use super::resources::{AccessWidth, DeviceId, DmaCoherency, DmaWindow, Generation, WindowFault};
use super::{DriverFlight, FlightKind};
use core::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmaDirection {
    HostToDevice,
    DeviceToHost,
    Bidirectional,
    /// Device to device; the CPU never touches the bytes.
    PeerToPeer,
    /// CPU and device share coherent unified memory (Apple M-series UMA).
    UnifiedCoherent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CachePolicy {
    /// Snooped by the interconnect: ordering only.
    Coherent,
    /// Cached write-back memory the device does not snoop.
    NonCoherentWriteBack,
    /// Uncached, write-combined: buffered CPU writes need a flush before the device reads.
    WriteCombining,
}

/// Who owns a granted range. A free slot is no lease at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmaState {
    CpuOwned,
    DeviceOwned,
    /// The device's stop was never proved; the range stays owned until a reset clears it.
    Quarantined,
}

/// A device-visible byte range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmaRange {
    pub bus: u64,
    pub len: u64,
}

impl DmaRange {
    /// One past the last byte, or `None` when the range wraps.
    pub const fn end(&self) -> Option<u64> {
        self.bus.checked_add(self.len)
    }

    pub fn overlaps(&self, other: &DmaRange) -> bool {
        self.bus < other.bus.saturating_add(other.len) && other.bus < self.bus.saturating_add(self.len)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handoff {
    ToDevice,
    ToCpu,
}

/// The cache work a handoff runs before its publication barrier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Maintenance {
    BarrierOnly,
    Clean,
    Invalidate,
    CleanInvalidate,
    WcFlush,
}

impl Maintenance {
    /// What handing `direction` memory under `policy` across `handoff` needs.
    pub const fn required(direction: DmaDirection, policy: CachePolicy, handoff: Handoff) -> Self {
        use CachePolicy::*;
        use DmaDirection::*;
        match (handoff, direction, policy) {
            (_, PeerToPeer | UnifiedCoherent, _) | (_, _, Coherent) => Self::BarrierOnly,
            (Handoff::ToDevice, _, WriteCombining) => Self::WcFlush,
            (Handoff::ToDevice, HostToDevice, NonCoherentWriteBack) => Self::Clean,
            // Dirty lines must not be written back over what the device writes.
            (Handoff::ToDevice, DeviceToHost | Bidirectional, NonCoherentWriteBack) => Self::CleanInvalidate,
            (Handoff::ToCpu, DeviceToHost | Bidirectional, NonCoherentWriteBack) => Self::Invalidate,
            (Handoff::ToCpu, _, _) => Self::BarrierOnly,
        }
    }
}

/// The platform's cache maintenance, statically dispatched. It maps each bus range to its CPU
/// alias; `barrier` orders everything before it against the device.
pub trait CacheOps {
    fn clean(&mut self, range: DmaRange);
    fn invalidate(&mut self, range: DmaRange);
    fn clean_invalidate(&mut self, range: DmaRange);
    fn barrier(&mut self);
    fn wc_flush(&mut self);
}

fn run(maintenance: Maintenance, range: DmaRange, ops: &mut impl CacheOps) {
    match maintenance {
        Maintenance::BarrierOnly => {}
        Maintenance::Clean => ops.clean(range),
        Maintenance::Invalidate => ops.invalidate(range),
        Maintenance::CleanInvalidate => ops.clean_invalidate(range),
        Maintenance::WcFlush => ops.wc_flush(),
    }
    ops.barrier();
}

/// Proof that one lease's maintenance ran for one handoff. Only the ledger constructs it, and
/// the handoff it was prepared for spends it.
#[must_use]
#[derive(Debug, PartialEq, Eq)]
pub struct CoherencyEvidence {
    slot: u16,
    epoch: u32,
    sequence: u32,
    maintenance: Maintenance,
    handoff: Handoff,
}

impl CoherencyEvidence {
    pub const fn maintenance(&self) -> Maintenance {
        self.maintenance
    }

    pub const fn handoff(&self) -> Handoff {
        self.handoff
    }
}

/// A granted range. Dropping the handle never frees the memory: only the ledger does.
#[must_use]
#[derive(Debug, PartialEq, Eq)]
pub struct DmaLease {
    slot: u16,
    epoch: u32,
    device: DeviceId,
    generation: Generation,
    bus: u64,
    len: u64,
}

impl DmaLease {
    pub const fn device(&self) -> DeviceId {
        self.device
    }

    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// What the native driver programs into its descriptors.
    #[inline]
    pub const fn range(&self) -> DmaRange {
        DmaRange { bus: self.bus, len: self.len }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmaError {
    Window(WindowFault),
    /// The range is empty, wraps, or lies outside the device's window.
    OutsideWindow { range: DmaRange },
    /// Coherent policy or unified memory on an interconnect that does not snoop.
    NotCoherent,
    /// Unified memory is mapped coherent, nothing else.
    PolicyMismatch,
    /// The maintenance granule is not a power of two.
    BadGranule,
    /// Non-coherent write-back memory must start and end on the maintenance granule, so a
    /// partial line never invalidates unrelated CPU bytes.
    Unaligned { granule: u64 },
    /// Another live or quarantined lease already owns part of the range.
    Overlap { device: DeviceId },
    Full,
    /// The handle names a freed or reused slot.
    StaleLease,
    WrongState { state: DmaState },
    /// The evidence is for another lease or handoff, or was already spent.
    StaleEvidence,
}

/// Leases of one device that keep a generation from retiring.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DmaOutstanding {
    pub cpu_owned: u32,
    pub device_owned: u32,
    pub quarantined: u32,
}

impl DmaOutstanding {
    pub const fn is_empty(&self) -> bool {
        self.cpu_owned == 0 && self.device_owned == 0 && self.quarantined == 0
    }
}

/// Whether a reset of this scope stops every DMA the device could still issue.
pub const fn reset_stops_dma(scope: ResetScope) -> bool {
    matches!(scope, ResetScope::Function | ResetScope::PowerDomain | ResetScope::PhysicalDevice | ResetScope::Machine)
}

#[derive(Clone, Copy, Debug)]
struct Grant {
    device: DeviceId,
    generation: Generation,
    range: DmaRange,
    direction: DmaDirection,
    policy: CachePolicy,
    state: DmaState,
}

#[derive(Clone, Copy, Debug)]
struct Slot {
    grant: Option<Grant>,
    /// Bumped when the slot is freed: older handles go stale.
    epoch: u32,
    /// Bumped by every handoff and quarantine: older evidence goes stale.
    handoffs: u32,
}

const FREE: Slot = Slot { grant: None, epoch: 0, handoffs: 0 };

/// Every granted range of the devices behind one owner, in `N` fixed slots.
pub struct DmaLedger<const N: usize> {
    slots: [Slot; N],
}

impl<const N: usize> DmaLedger<N> {
    pub const fn new() -> Self {
        assert!(N <= 1 << 16);
        Self { slots: [FREE; N] }
    }

    fn grants(&self) -> impl Iterator<Item = &Grant> + '_ {
        self.slots.iter().filter_map(|s| s.grant.as_ref())
    }

    fn find(&self, lease: &DmaLease) -> Result<(usize, Grant), DmaError> {
        let index = usize::from(lease.slot);
        match self.slots.get(index) {
            Some(&Slot { grant: Some(grant), epoch, .. }) if epoch == lease.epoch => Ok((index, grant)),
            _ => Err(DmaError::StaleLease),
        }
    }

    /// Grants `range` to `device` once the window reaches it and the policy fits the
    /// interconnect. The lease starts CPU-owned.
    pub fn grant(
        &mut self,
        device: DeviceId,
        generation: Generation,
        window: &DmaWindow,
        range: DmaRange,
        direction: DmaDirection,
        policy: CachePolicy,
        granule: u64,
    ) -> Result<DmaLease, DmaError> {
        window.validate().map_err(DmaError::Window)?;
        if !window.contains(range.bus, range.len) {
            return Err(DmaError::OutsideWindow { range });
        }
        let coherent = window.coherency == DmaCoherency::Coherent;
        if (policy == CachePolicy::Coherent || direction == DmaDirection::UnifiedCoherent) && !coherent {
            return Err(DmaError::NotCoherent);
        }
        if direction == DmaDirection::UnifiedCoherent && policy != CachePolicy::Coherent {
            return Err(DmaError::PolicyMismatch);
        }
        if !granule.is_power_of_two() {
            return Err(DmaError::BadGranule);
        }
        if policy == CachePolicy::NonCoherentWriteBack && (range.bus | range.len) & (granule - 1) != 0 {
            return Err(DmaError::Unaligned { granule });
        }
        if let Some(owner) = self.grants().find(|g| g.range.overlaps(&range)) {
            return Err(DmaError::Overlap { device: owner.device });
        }
        let index = self.slots.iter().position(|s| s.grant.is_none()).ok_or(DmaError::Full)?;
        let slot = &mut self.slots[index];
        slot.grant = Some(Grant { device, generation, range, direction, policy, state: DmaState::CpuOwned });
        Ok(DmaLease { slot: index as u16, epoch: slot.epoch, device, generation, bus: range.bus, len: range.len })
    }

    fn prepare(&self, lease: &DmaLease, ops: &mut impl CacheOps, handoff: Handoff) -> Result<CoherencyEvidence, DmaError> {
        let (index, grant) = self.find(lease)?;
        let from = match handoff {
            Handoff::ToDevice => DmaState::CpuOwned,
            Handoff::ToCpu => DmaState::DeviceOwned,
        };
        if grant.state != from {
            return Err(DmaError::WrongState { state: grant.state });
        }
        let maintenance = Maintenance::required(grant.direction, grant.policy, handoff);
        run(maintenance, grant.range, ops);
        Ok(CoherencyEvidence { slot: lease.slot, epoch: lease.epoch, sequence: self.slots[index].handoffs, maintenance, handoff })
    }

    fn hand(&mut self, lease: &DmaLease, evidence: CoherencyEvidence, handoff: Handoff, from: DmaState, to: DmaState) -> Result<(), DmaError> {
        let (index, grant) = self.find(lease)?;
        let slot = &mut self.slots[index];
        if evidence.slot != lease.slot || evidence.epoch != lease.epoch || evidence.sequence != slot.handoffs || evidence.handoff != handoff {
            return Err(DmaError::StaleEvidence);
        }
        if grant.state != from {
            return Err(DmaError::WrongState { state: grant.state });
        }
        slot.handoffs = slot.handoffs.wrapping_add(1);
        slot.grant = Some(Grant { state: to, ..grant });
        Ok(())
    }

    /// Runs the maintenance a CPU-owned lease needs before the device may read or write it.
    pub fn prepare_for_device(&self, lease: &DmaLease, ops: &mut impl CacheOps) -> Result<CoherencyEvidence, DmaError> {
        self.prepare(lease, ops, Handoff::ToDevice)
    }

    /// CPU-owned → device-owned, spending the evidence.
    pub fn hand_to_device(&mut self, lease: &DmaLease, evidence: CoherencyEvidence) -> Result<(), DmaError> {
        self.hand(lease, evidence, Handoff::ToDevice, DmaState::CpuOwned, DmaState::DeviceOwned)
    }

    /// Runs the maintenance a device-owned lease needs before the CPU reads it. Call it only
    /// after the device's completion for this lease, or speculation can refill stale lines.
    pub fn prepare_for_cpu(&self, lease: &DmaLease, ops: &mut impl CacheOps) -> Result<CoherencyEvidence, DmaError> {
        self.prepare(lease, ops, Handoff::ToCpu)
    }

    /// Device-owned → CPU-owned, spending the evidence.
    pub fn reacquire(&mut self, lease: &DmaLease, evidence: CoherencyEvidence) -> Result<(), DmaError> {
        self.hand(lease, evidence, Handoff::ToCpu, DmaState::DeviceOwned, DmaState::CpuOwned)
    }

    /// Frees a CPU-owned lease and returns its range to give back to the allocator. A
    /// device-owned or quarantined lease is refused and handed back.
    pub fn release(&mut self, lease: DmaLease) -> Result<DmaRange, (DmaLease, DmaError)> {
        let (index, grant) = match self.find(&lease) {
            Ok(found) => found,
            Err(e) => return Err((lease, e)),
        };
        if grant.state != DmaState::CpuOwned {
            return Err((lease, DmaError::WrongState { state: grant.state }));
        }
        let slot = &mut self.slots[index];
        slot.grant = None;
        slot.epoch = slot.epoch.wrapping_add(1);
        Ok(grant.range)
    }

    /// The lease's owner, or `None` for a stale handle.
    pub fn state(&self, lease: &DmaLease) -> Option<DmaState> {
        self.find(lease).ok().map(|(_, grant)| grant.state)
    }

    /// The device's teardown was uncertain: every lease of generation `through` or older is
    /// quarantined whatever its owner, and evidence prepared before goes stale. Returns how
    /// many leases moved into quarantine.
    pub fn quarantine(&mut self, device: DeviceId, through: Generation) -> usize {
        let mut moved = 0;
        for slot in &mut self.slots {
            let doomed = |g: &&mut Grant| g.device == device && g.generation.0 <= through.0 && g.state != DmaState::Quarantined;
            if let Some(grant) = slot.grant.as_mut().filter(doomed) {
                grant.state = DmaState::Quarantined;
                slot.handoffs = slot.handoffs.wrapping_add(1);
                moved += 1;
            }
        }
        moved
    }

    pub fn quarantined_bytes(&self, device: DeviceId) -> u64 {
        self.grants().filter(|g| g.device == device && g.state == DmaState::Quarantined).map(|g| g.range.len).sum()
    }

    fn outstanding(&self, device: DeviceId, through: Generation) -> DmaOutstanding {
        let mut out = DmaOutstanding::default();
        for grant in self.grants().filter(|g| g.device == device && g.generation.0 <= through.0) {
            match grant.state {
                DmaState::CpuOwned => out.cpu_owned += 1,
                DmaState::DeviceOwned => out.device_owned += 1,
                DmaState::Quarantined => out.quarantined += 1,
            }
        }
        out
    }

    /// A reset of `reset`'s device completed: frees every lease of the generations before it,
    /// quarantined or not, and stales their handles. A reset whose scope does not stop the
    /// device's DMA frees nothing while any of those leases is device-owned or quarantined.
    pub fn clear_after_reset(&mut self, reset: &ResetToken, mut free: impl FnMut(DmaRange)) -> Result<DmaRetired, DmaOutstanding> {
        let (device, through) = (reset.device(), Generation(reset.generation().0 - 1));
        if !reset_stops_dma(reset.scope()) {
            let out = self.outstanding(device, through);
            if out.device_owned != 0 || out.quarantined != 0 {
                return Err(out);
            }
        }
        for slot in &mut self.slots {
            if let Some(grant) = slot.grant.filter(|g| g.device == device && g.generation.0 <= through.0) {
                free(grant.range);
                slot.grant = None;
                slot.epoch = slot.epoch.wrapping_add(1);
            }
        }
        Ok(DmaRetired::new(device, through))
    }

    /// Evidence for a clean stop: the device released every lease of generation `through` and
    /// older.
    pub fn retire(&self, device: DeviceId, through: Generation) -> Result<DmaRetired, DmaOutstanding> {
        let out = self.outstanding(device, through);
        if out.is_empty() { Ok(DmaRetired::new(device, through)) } else { Err(out) }
    }

    /// `arg0`: live leases in the high word, quarantined ones in the low word; `arg1`:
    /// quarantined bytes.
    pub fn flight(&self, device: DeviceId) -> DriverFlight {
        let out = self.outstanding(device, Generation(u64::MAX));
        DriverFlight {
            kind: FlightKind::Dma,
            device,
            arg0: u64::from(out.cpu_owned + out.device_owned) << 32 | u64::from(out.quarantined),
            arg1: self.quarantined_bytes(device),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Direct rings
// ---------------------------------------------------------------------------------------------

/// A ring of fixed-size entries at a device-visible address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RingGeometry {
    pub base: u64,
    pub entry_bytes: u32,
    pub entries: u32,
}

impl RingGeometry {
    pub const fn bytes(&self) -> u64 {
        self.entry_bytes as u64 * self.entries as u64
    }

    /// The ring slot a free-running cursor lands on.
    pub const fn slot(&self, cursor: u64) -> u32 {
        (cursor & (self.entries as u64).wrapping_sub(1)) as u32
    }

    /// The bus address of the entry a cursor names.
    pub const fn entry_bus(&self, cursor: u64) -> u64 {
        self.base.wrapping_add(self.slot(cursor) as u64 * self.entry_bytes as u64)
    }

    pub fn validate(&self) -> Result<DmaRange, RingError> {
        if !self.entries.is_power_of_two() {
            return Err(RingError::EntriesNotPowerOfTwo);
        }
        if self.entry_bytes == 0 || self.entry_bytes % 8 != 0 {
            return Err(RingError::BadEntrySize);
        }
        if self.base % 8 != 0 {
            return Err(RingError::Misaligned);
        }
        let range = DmaRange { bus: self.base, len: self.bytes() };
        range.end().ok_or(RingError::Overflow)?;
        Ok(range)
    }
}

/// A peer device's BAR as the other party addresses it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerBar {
    pub device: DeviceId,
    pub generation: Generation,
    pub bar: u8,
    pub bus_base: u64,
    pub len: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RingParty {
    /// The host runtime (Relax JIT) on unified memory or through a mapped BAR.
    Cpu,
    Device { device: DeviceId, generation: Generation, window: DmaWindow },
}

impl RingParty {
    const fn generation(&self) -> Generation {
        match self {
            Self::Cpu => Generation::ZERO,
            Self::Device { generation, .. } => *generation,
        }
    }

    fn same_as(&self, other: &RingParty) -> bool {
        match (self, other) {
            (Self::Cpu, Self::Cpu) => true,
            (Self::Device { device: a, .. }, Self::Device { device: b, .. }) => a == b,
            _ => false,
        }
    }
}

/// Where the ring lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RingMemory {
    /// Inside one party's BAR (GPU-visible pinned memory a NIC writes into).
    PeerBar(PeerBar),
    /// Coherent unified memory both parties reach without cache maintenance.
    Unified(DmaWindow),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RingSide {
    Producer = 0,
    Consumer = 1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RingError {
    EntriesNotPowerOfTwo,
    /// Entries are a non-zero multiple of 8 bytes.
    BadEntrySize,
    Misaligned,
    Overflow,
    OutsideBar,
    /// The BAR belongs to neither party, or to an older generation of its owner.
    ForeignBar,
    OutsideMemory,
    /// A device party's DMA window cannot reach the ring.
    Unreachable { device: DeviceId },
    Window { device: DeviceId, fault: WindowFault },
    MemoryWindow(WindowFault),
    NotCoherent,
    SameParty,
    Full { free: u32 },
    Underrun { available: u32 },
    StaleProducer { current: Generation, presented: Generation },
    StaleConsumer { current: Generation, presented: Generation },
    StaleEpoch { current: u32, presented: u32 },
    /// A published cursor moved backwards.
    Backwards,
    ConsumerAhead,
    /// The producer is more than a ring ahead of the consumer.
    Lapped,
}

/// A direct ring between two parties over BAR or unified memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerRingContract {
    pub producer: RingParty,
    pub consumer: RingParty,
    pub memory: RingMemory,
    pub ring: RingGeometry,
}

fn reaches(party: &RingParty, ring: DmaRange) -> Result<(), RingError> {
    match *party {
        RingParty::Device { device, window, .. } if !window.contains(ring.bus, ring.len) => Err(RingError::Unreachable { device }),
        _ => Ok(()),
    }
}

impl PeerRingContract {
    pub fn validate(self) -> Result<DirectRingLease, RingError> {
        let ring = self.ring.validate()?;
        if self.producer.same_as(&self.consumer) {
            return Err(RingError::SameParty);
        }
        for party in [self.producer, self.consumer] {
            if let RingParty::Device { device, window, .. } = party {
                window.validate().map_err(|fault| RingError::Window { device, fault })?;
            }
        }
        match self.memory {
            RingMemory::PeerBar(bar) => {
                let inside = bar.bus_base.checked_add(bar.len).zip(ring.end()).is_some_and(|(bar_end, end)| ring.bus >= bar.bus_base && end <= bar_end);
                if !inside {
                    return Err(RingError::OutsideBar);
                }
                let owns = |p: &RingParty| matches!(*p, RingParty::Device { device, generation, .. } if device == bar.device && generation == bar.generation);
                let other = match (owns(&self.producer), owns(&self.consumer)) {
                    (true, _) => self.consumer,
                    (_, true) => self.producer,
                    _ => return Err(RingError::ForeignBar),
                };
                reaches(&other, ring)?;
            }
            RingMemory::Unified(window) => {
                window.validate().map_err(RingError::MemoryWindow)?;
                if window.coherency != DmaCoherency::Coherent {
                    return Err(RingError::NotCoherent);
                }
                if !window.contains(ring.bus, ring.len) {
                    return Err(RingError::OutsideMemory);
                }
                for party in [self.producer, self.consumer] {
                    if matches!(party, RingParty::Device { window, .. } if window.coherency != DmaCoherency::Coherent) {
                        return Err(RingError::NotCoherent);
                    }
                    reaches(&party, ring)?;
                }
            }
        }
        let generations = [self.producer.generation(), self.consumer.generation()];
        Ok(DirectRingLease { contract: self, epoch: 0, produced: 0, consumed: 0, generations })
    }
}

/// Both cursors as one side published them, under the ring's epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RingFence {
    pub epoch: u32,
    pub produced: u64,
    pub consumed: u64,
}

/// Entries `first..first + count` (free-running cursors) under `epoch`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RingSpan {
    pub first: u64,
    pub count: u32,
    pub epoch: u32,
}

/// A validated direct ring and the owner's view of its cursors.
#[must_use]
#[derive(Debug)]
pub struct DirectRingLease {
    contract: PeerRingContract,
    epoch: u32,
    produced: u64,
    consumed: u64,
    generations: [Generation; 2],
}

impl DirectRingLease {
    pub const fn contract(&self) -> &PeerRingContract {
        &self.contract
    }

    pub const fn fence(&self) -> RingFence {
        RingFence { epoch: self.epoch, produced: self.produced, consumed: self.consumed }
    }

    pub const fn pending(&self) -> u32 {
        (self.produced - self.consumed) as u32
    }

    pub const fn free_entries(&self) -> u32 {
        self.contract.ring.entries - self.pending()
    }

    fn check(&self, side: RingSide, presented: Generation) -> Result<(), RingError> {
        let current = self.generations[side as usize];
        match side {
            _ if presented == current => Ok(()),
            RingSide::Producer => Err(RingError::StaleProducer { current, presented }),
            RingSide::Consumer => Err(RingError::StaleConsumer { current, presented }),
        }
    }

    /// Reserves `n` entries for the producer of generation `producer`.
    pub fn produce(&mut self, n: u32, producer: Generation) -> Result<RingSpan, RingError> {
        self.check(RingSide::Producer, producer)?;
        let free = self.free_entries();
        if n > free {
            return Err(RingError::Full { free });
        }
        let span = RingSpan { first: self.produced, count: n, epoch: self.epoch };
        self.produced += u64::from(n);
        Ok(span)
    }

    /// Takes `n` produced entries for the consumer of generation `consumer`.
    pub fn consume(&mut self, n: u32, consumer: Generation) -> Result<RingSpan, RingError> {
        self.check(RingSide::Consumer, consumer)?;
        let available = self.pending();
        if n > available {
            return Err(RingError::Underrun { available });
        }
        let span = RingSpan { first: self.consumed, count: n, epoch: self.epoch };
        self.consumed += u64::from(n);
        Ok(span)
    }

    /// Folds in cursors a device published, after checking they are possible. Returns how many
    /// entries were produced since the last look; a refused fence changes nothing.
    pub fn observe(&mut self, fence: RingFence) -> Result<u32, RingError> {
        if fence.epoch != self.epoch {
            return Err(RingError::StaleEpoch { current: self.epoch, presented: fence.epoch });
        }
        if fence.produced < self.produced || fence.consumed < self.consumed {
            return Err(RingError::Backwards);
        }
        if fence.consumed > fence.produced {
            return Err(RingError::ConsumerAhead);
        }
        if fence.produced - fence.consumed > u64::from(self.contract.ring.entries) {
            return Err(RingError::Lapped);
        }
        let fresh = fence.produced - self.produced;
        self.produced = fence.produced;
        self.consumed = fence.consumed;
        Ok(u32::try_from(fresh).unwrap_or(u32::MAX))
    }

    /// One party was reset and came back as `generation`: the ring starts a new epoch and the
    /// in-flight entries are dropped. Returns how many.
    pub fn rebind(&mut self, side: RingSide, generation: Generation) -> u32 {
        let dropped = self.pending();
        self.consumed = self.produced;
        self.epoch = self.epoch.wrapping_add(1);
        self.generations[side as usize] = generation;
        dropped
    }
}

#[repr(C, align(64))]
#[derive(Debug)]
struct CursorLine(AtomicU64);

/// The header of a zero-copy ring on unified memory: each cursor on its own cache line, so
/// the CPU and the GPU never write the same line.
#[repr(C)]
#[derive(Debug)]
pub struct RingCursors {
    produced: CursorLine,
    consumed: CursorLine,
}

const _: () = assert!(core::mem::size_of::<RingCursors>() == 128 && core::mem::align_of::<RingCursors>() == 64);

impl RingCursors {
    pub const fn new() -> Self {
        Self { produced: CursorLine(AtomicU64::new(0)), consumed: CursorLine(AtomicU64::new(0)) }
    }

    /// Publishes entries written before this call.
    pub fn publish_produced(&self, cursor: u64) {
        self.produced.0.store(cursor, Ordering::Release);
    }

    /// Publishes entries finished with before this call.
    pub fn publish_consumed(&self, cursor: u64) {
        self.consumed.0.store(cursor, Ordering::Release);
    }

    pub fn produced(&self) -> u64 {
        self.produced.0.load(Ordering::Acquire)
    }

    pub fn consumed(&self) -> u64 {
        self.consumed.0.load(Ordering::Acquire)
    }

    /// Both cursors, the consumer's read first so the consumer never reads ahead. Rereads the
    /// consumer a bounded number of times so the pair was true at one instant.
    pub fn fence(&self, epoch: u32) -> RingFence {
        let mut consumed = self.consumed();
        let mut produced = self.produced();
        for _ in 0..3 {
            let again = self.consumed();
            if again == consumed {
                break;
            }
            consumed = again;
            produced = self.produced();
        }
        RingFence { epoch, produced, consumed }
    }
}

// ---------------------------------------------------------------------------------------------
// Persistent GPU compute / inference queues
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComputeQueueKind {
    /// NVIDIA QMD ring (`nv_gb202`).
    NvQmdRing,
    /// Apple AGX persistent compute queue.
    AgxPersistentCompute,
    Other(u32),
}

/// How the engine tells a consumer that completions landed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionNotify {
    /// Completion entries are memory writes only: no interrupt, no CPU wakeup. The consumer
    /// observes the ring at its own cadence.
    MemoryOnly,
    /// An interrupt once `threshold` completions are pending.
    Interrupt { threshold: u32 },
    /// The engine rings a peer device's doorbell.
    PeerDoorbell { device: DeviceId, generation: Generation },
}

/// The register the host writes to kick the queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Doorbell {
    pub offset: u32,
    pub width: AccessWidth,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolGateAction {
    /// Park the lane (its KV slot stays resident) and post a completion for the host tool.
    ParkLaneAndSignal,
    /// Finish the lane and post its completion.
    CompleteLane,
}

/// Token ids the inference loop reserves: emitting one stops the lane at the gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolGate {
    pub first_token: u32,
    pub count: u32,
    pub action: ToolGateAction,
}

impl ToolGate {
    pub const fn end(&self) -> Option<u32> {
        self.first_token.checked_add(self.count)
    }

    pub const fn contains(&self, token: u32) -> bool {
        token >= self.first_token && token - self.first_token < self.count
    }

    fn overlaps(&self, other: &ToolGate) -> bool {
        let (a, b) = (u64::from(self.first_token), u64::from(other.first_token));
        a < b + u64::from(other.count) && b < a + u64::from(self.count)
    }
}

/// A GPU-resident compute or inference loop: its submit and completion rings, how
/// completions are announced, its doorbell, lanes, KV slots and tool gates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ComputeRingSpec<'a> {
    pub engine: DeviceId,
    pub generation: Generation,
    pub kind: ComputeQueueKind,
    pub window: DmaWindow,
    pub submit: RingGeometry,
    pub completion: RingGeometry,
    pub notify: CompletionNotify,
    pub doorbell: Doorbell,
    pub lanes: u16,
    pub kv_slots: u16,
    pub vocab: u32,
    pub tool_gates: &'a [ToolGate],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComputeRingError {
    Window(WindowFault),
    Submit(RingError),
    Completion(RingError),
    OutsideWindow,
    RingsOverlap,
    /// Every submission can complete at once, so the completion ring holds at least as many.
    CompletionSmallerThanSubmit,
    /// Zero-wakeup completions must be visible to the consumer without cache maintenance.
    MemoryOnlyNotCoherent,
    BadThreshold,
    SelfDoorbell,
    DoorbellUnaligned,
    NoLanes,
    /// Every lane holds a KV slot.
    TooFewKvSlots,
    EmptyGate { index: usize },
    GateBeyondVocab { index: usize },
    GatesOverlap { a: usize, b: usize },
}

impl ComputeRingSpec<'_> {
    pub fn validate(&self) -> Result<(), ComputeRingError> {
        self.window.validate().map_err(ComputeRingError::Window)?;
        let submit = self.submit.validate().map_err(ComputeRingError::Submit)?;
        let completion = self.completion.validate().map_err(ComputeRingError::Completion)?;
        if !self.window.contains(submit.bus, submit.len) || !self.window.contains(completion.bus, completion.len) {
            return Err(ComputeRingError::OutsideWindow);
        }
        if submit.overlaps(&completion) {
            return Err(ComputeRingError::RingsOverlap);
        }
        if self.completion.entries < self.submit.entries {
            return Err(ComputeRingError::CompletionSmallerThanSubmit);
        }
        match self.notify {
            CompletionNotify::MemoryOnly if self.window.coherency != DmaCoherency::Coherent => {
                return Err(ComputeRingError::MemoryOnlyNotCoherent);
            }
            CompletionNotify::Interrupt { threshold } if threshold == 0 || threshold > self.completion.entries => {
                return Err(ComputeRingError::BadThreshold);
            }
            CompletionNotify::PeerDoorbell { device, .. } if device == self.engine => return Err(ComputeRingError::SelfDoorbell),
            _ => {}
        }
        if u64::from(self.doorbell.offset) % self.doorbell.width.bytes() != 0 {
            return Err(ComputeRingError::DoorbellUnaligned);
        }
        if self.lanes == 0 {
            return Err(ComputeRingError::NoLanes);
        }
        if self.kv_slots < self.lanes {
            return Err(ComputeRingError::TooFewKvSlots);
        }
        for (index, gate) in self.tool_gates.iter().enumerate() {
            if gate.count == 0 {
                return Err(ComputeRingError::EmptyGate { index });
            }
            if gate.end().is_none_or(|end| end > self.vocab) {
                return Err(ComputeRingError::GateBeyondVocab { index });
            }
            if let Some(a) = self.tool_gates[..index].iter().position(|g| g.overlaps(gate)) {
                return Err(ComputeRingError::GatesOverlap { a, b: index });
            }
        }
        Ok(())
    }

    /// The gate a completed lane's last token hit, if any.
    pub fn gate_for(&self, token: u32) -> Option<&ToolGate> {
        self.tool_gates.iter().find(|g| g.contains(token))
    }
}

/// A KV slot held by one lane of a compute engine generation.
#[must_use]
#[derive(Debug, PartialEq, Eq)]
pub struct KvSlotLease {
    slot: u8,
    epoch: u32,
    lane: u16,
    generation: Generation,
}

impl KvSlotLease {
    pub const fn slot(&self) -> u8 {
        self.slot
    }

    pub const fn lane(&self) -> u16 {
        self.lane
    }

    pub const fn generation(&self) -> Generation {
        self.generation
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KvError {
    Full,
    /// The handle names a retired or reused slot.
    Stale,
    AlreadyParked,
    NotParked,
}

/// Up to 64 KV slots: one bit each for leased and parked. A parked slot keeps its memory
/// resident but is not scheduled.
pub struct KvSlotTable<const N: usize> {
    used: u64,
    parked: u64,
    generations: [Generation; N],
    epochs: [u32; N],
}

impl<const N: usize> KvSlotTable<N> {
    const MASK: u64 = if N >= 64 { u64::MAX } else { (1u64 << N) - 1 };

    pub const fn new() -> Self {
        assert!(N <= 64);
        Self { used: 0, parked: 0, generations: [Generation::ZERO; N], epochs: [0; N] }
    }

    pub fn lease(&mut self, lane: u16, generation: Generation) -> Result<KvSlotLease, KvError> {
        let free = !self.used & Self::MASK;
        if free == 0 {
            return Err(KvError::Full);
        }
        let slot = free.trailing_zeros() as usize;
        self.used |= 1u64 << slot;
        self.generations[slot] = generation;
        Ok(KvSlotLease { slot: slot as u8, epoch: self.epochs[slot], lane, generation })
    }

    fn live(&self, lease: &KvSlotLease) -> Result<u64, KvError> {
        let slot = usize::from(lease.slot);
        let bit = 1u64 << (lease.slot & 63);
        if slot >= N || self.used & bit == 0 || self.epochs[slot] != lease.epoch {
            return Err(KvError::Stale);
        }
        Ok(bit)
    }

    pub fn park(&mut self, lease: &KvSlotLease) -> Result<(), KvError> {
        let bit = self.live(lease)?;
        if self.parked & bit != 0 {
            return Err(KvError::AlreadyParked);
        }
        self.parked |= bit;
        Ok(())
    }

    pub fn resume(&mut self, lease: &KvSlotLease) -> Result<(), KvError> {
        let bit = self.live(lease)?;
        if self.parked & bit == 0 {
            return Err(KvError::NotParked);
        }
        self.parked &= !bit;
        Ok(())
    }

    fn free(&mut self, slot: usize) {
        let bit = 1u64 << slot;
        self.used &= !bit;
        self.parked &= !bit;
        self.epochs[slot] = self.epochs[slot].wrapping_add(1);
    }

    pub fn retire(&mut self, lease: KvSlotLease) -> Result<(), KvError> {
        self.live(&lease)?;
        self.free(usize::from(lease.slot));
        Ok(())
    }

    pub const fn parked(&self) -> u32 {
        self.parked.count_ones()
    }

    pub const fn running(&self) -> u32 {
        (self.used & !self.parked).count_ones()
    }

    /// The engine was reset to `generation`: retires every older lane, parked or not.
    pub fn retire_older_than(&mut self, generation: Generation) -> u32 {
        let mut retired = 0;
        for slot in 0..N {
            if self.used & 1u64 << slot != 0 && self.generations[slot].0 < generation.0 {
                self.free(slot);
                retired += 1;
            }
        }
        retired
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drv::lifecycle::{DriverLifecycle, FailReason, IrqRetired};
    use crate::drv::resources::DmaIsolation;
    use std::vec::Vec;

    const NIC: DeviceId = DeviceId(1);
    const GPU: DeviceId = DeviceId(2);
    const G1: Generation = Generation(1);

    fn window(coherency: DmaCoherency) -> DmaWindow {
        DmaWindow { bus_base: 0, len: 1 << 32, address_bits: 32, coherency, isolation: DmaIsolation::IsolatedStream }
    }

    fn range(bus: u64, len: u64) -> DmaRange {
        DmaRange { bus, len }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Op {
        Clean(DmaRange),
        Invalidate(DmaRange),
        CleanInvalidate(DmaRange),
        Barrier,
        WcFlush,
    }

    #[derive(Default)]
    struct Recorder(Vec<Op>);

    impl Recorder {
        fn take(&mut self) -> Vec<Op> {
            core::mem::take(&mut self.0)
        }
    }

    impl CacheOps for Recorder {
        fn clean(&mut self, range: DmaRange) { self.0.push(Op::Clean(range)) }
        fn invalidate(&mut self, range: DmaRange) { self.0.push(Op::Invalidate(range)) }
        fn clean_invalidate(&mut self, range: DmaRange) { self.0.push(Op::CleanInvalidate(range)) }
        fn barrier(&mut self) { self.0.push(Op::Barrier) }
        fn wc_flush(&mut self) { self.0.push(Op::WcFlush) }
    }

    #[test]
    fn handoffs_run_the_maintenance_their_memory_needs_once() {
        use CachePolicy::*;
        use DmaDirection::*;
        use Maintenance as M;
        let all = [HostToDevice, DeviceToHost, Bidirectional, PeerToPeer, UnifiedCoherent];
        let to_dev = |d, p| Maintenance::required(d, p, Handoff::ToDevice);
        let to_cpu = |d, p| Maintenance::required(d, p, Handoff::ToCpu);
        assert_eq!(all.map(|d| to_dev(d, NonCoherentWriteBack)), [M::Clean, M::CleanInvalidate, M::CleanInvalidate, M::BarrierOnly, M::BarrierOnly]);
        assert_eq!(all.map(|d| to_cpu(d, NonCoherentWriteBack)), [M::BarrierOnly, M::Invalidate, M::Invalidate, M::BarrierOnly, M::BarrierOnly]);
        assert_eq!(all.map(|d| to_dev(d, WriteCombining)), [M::WcFlush, M::WcFlush, M::WcFlush, M::BarrierOnly, M::BarrierOnly]);
        assert_eq!(all.map(|d| (to_dev(d, Coherent), to_cpu(d, Coherent), to_cpu(d, WriteCombining))), [(M::BarrierOnly, M::BarrierOnly, M::BarrierOnly); 5]);

        let mut ledger = DmaLedger::<4>::new();
        let mut ops = Recorder::default();
        let nc = window(DmaCoherency::NonCoherent);
        let tx = ledger.grant(NIC, G1, &nc, range(0x10_0000, 0x1000), HostToDevice, NonCoherentWriteBack, 64).unwrap();
        let first = ledger.prepare_for_device(&tx, &mut ops).unwrap();
        let second = ledger.prepare_for_device(&tx, &mut ops).unwrap();
        assert_eq!((first.maintenance(), first.handoff()), (M::Clean, Handoff::ToDevice));
        assert_eq!(ops.take(), [Op::Clean(tx.range()), Op::Barrier, Op::Clean(tx.range()), Op::Barrier]);
        ledger.hand_to_device(&tx, first).unwrap();
        assert_eq!(ledger.state(&tx), Some(DmaState::DeviceOwned));
        assert_eq!(ledger.hand_to_device(&tx, second), Err(DmaError::StaleEvidence), "one handoff spends the evidence");
        assert_eq!(ledger.prepare_for_device(&tx, &mut ops).err(), Some(DmaError::WrongState { state: DmaState::DeviceOwned }));
        let back = ledger.prepare_for_cpu(&tx, &mut ops).unwrap();
        assert_eq!((back.maintenance(), ops.take()), (M::BarrierOnly, std::vec![Op::Barrier]));
        ledger.reacquire(&tx, back).unwrap();

        // A receive buffer: cleaned and invalidated before the device writes, invalidated after.
        let rx = ledger.grant(NIC, G1, &nc, range(0x20_0000, 0x800), DeviceToHost, NonCoherentWriteBack, 64).unwrap();
        let wrong = ledger.prepare_for_device(&rx, &mut ops).unwrap();
        assert_eq!(ledger.hand_to_device(&tx, wrong), Err(DmaError::StaleEvidence), "evidence names its own lease");
        let ev = ledger.prepare_for_device(&rx, &mut ops).unwrap();
        ledger.hand_to_device(&rx, ev).unwrap();
        let ev = ledger.prepare_for_cpu(&rx, &mut ops).unwrap();
        assert_eq!(ledger.hand_to_device(&rx, ev), Err(DmaError::StaleEvidence), "a CPU-bound proof cannot hand to the device");
        let ev = ledger.prepare_for_cpu(&rx, &mut ops).unwrap();
        ledger.reacquire(&rx, ev).unwrap();
        let r = rx.range();
        assert_eq!(ops.take(), [Op::CleanInvalidate(r), Op::Barrier, Op::CleanInvalidate(r), Op::Barrier, Op::Invalidate(r), Op::Barrier, Op::Invalidate(r), Op::Barrier]);
        assert_eq!(ledger.release(tx).ok(), Some(range(0x10_0000, 0x1000)));
        assert_eq!(ledger.release(rx).ok(), Some(r));
        assert!(ledger.retire(NIC, G1).is_ok());
    }

    #[test]
    fn grants_refuse_unreachable_incoherent_and_partial_line_memory() {
        use CachePolicy::*;
        use DmaDirection::*;
        let mut ledger = DmaLedger::<2>::new();
        let nc = window(DmaCoherency::NonCoherent);
        let coherent = window(DmaCoherency::Coherent);
        let mut refuse = |w: &DmaWindow, r: DmaRange, d, p, granule| ledger.grant(NIC, G1, w, r, d, p, granule).err();
        assert_eq!(refuse(&nc, range(0xFFFF_F000, 0x2000), HostToDevice, NonCoherentWriteBack, 64), Some(DmaError::OutsideWindow { range: range(0xFFFF_F000, 0x2000) }));
        assert_eq!(refuse(&nc, range(0x1000, 0), HostToDevice, NonCoherentWriteBack, 64), Some(DmaError::OutsideWindow { range: range(0x1000, 0) }));
        assert_eq!(refuse(&nc, range(0x1000, 0x1000), HostToDevice, Coherent, 64), Some(DmaError::NotCoherent));
        assert_eq!(refuse(&nc, range(0x1000, 0x1000), UnifiedCoherent, Coherent, 64), Some(DmaError::NotCoherent));
        assert_eq!(refuse(&coherent, range(0x1000, 0x1000), UnifiedCoherent, WriteCombining, 64), Some(DmaError::PolicyMismatch));
        assert_eq!(refuse(&nc, range(0x1020, 0x1000), DeviceToHost, NonCoherentWriteBack, 64), Some(DmaError::Unaligned { granule: 64 }));
        assert_eq!(refuse(&nc, range(0x1000, 0x1010), DeviceToHost, NonCoherentWriteBack, 64), Some(DmaError::Unaligned { granule: 64 }), "a partial last line");
        assert_eq!(refuse(&nc, range(0x1000, 0x1000), DeviceToHost, NonCoherentWriteBack, 48), Some(DmaError::BadGranule));
        let unverified = DmaWindow { isolation: DmaIsolation::Unverified, ..nc };
        assert_eq!(refuse(&unverified, range(0x1000, 0x1000), HostToDevice, WriteCombining, 1), Some(DmaError::Window(WindowFault::UnverifiedTopology)));

        // Write-combined memory has no line discipline; peer memory takes no CPU maintenance.
        let wc = ledger.grant(NIC, G1, &nc, range(0x1004, 0x10), HostToDevice, WriteCombining, 64).unwrap();
        assert_eq!(ledger.grant(GPU, G1, &nc, range(0x1000, 0x1000), HostToDevice, WriteCombining, 1).err(), Some(DmaError::Overlap { device: NIC }), "one owner per byte");
        let peer = ledger.grant(NIC, G1, &nc, range(0x8000, 0x1000), PeerToPeer, NonCoherentWriteBack, 64).unwrap();
        assert_eq!(ledger.grant(NIC, G1, &nc, range(0x10_0000, 0x1000), HostToDevice, WriteCombining, 1).err(), Some(DmaError::Full));
        let mut ops = Recorder::default();
        let ev = ledger.prepare_for_device(&peer, &mut ops).unwrap();
        assert_eq!((ev.maintenance(), ops.take()), (Maintenance::BarrierOnly, std::vec![Op::Barrier]));
        ledger.hand_to_device(&peer, ev).unwrap();
        let ev = ledger.prepare_for_device(&wc, &mut ops).unwrap();
        assert_eq!((ev.maintenance(), ops.take()), (Maintenance::WcFlush, std::vec![Op::WcFlush, Op::Barrier]));
        ledger.hand_to_device(&wc, ev).unwrap();
        // Nothing frees memory under the device.
        let (peer, err) = ledger.release(peer).unwrap_err();
        assert_eq!((err, ledger.state(&peer)), (DmaError::WrongState { state: DmaState::DeviceOwned }, Some(DmaState::DeviceOwned)));
        assert_eq!(ledger.retire(NIC, G1), Err(DmaOutstanding { cpu_owned: 0, device_owned: 2, quarantined: 0 }));
        assert_eq!(ledger.flight(NIC).arg0, 2 << 32);
    }

    #[test]
    fn uncertain_teardown_quarantines_until_a_reset_clears_the_domain() {
        use CachePolicy::*;
        use DmaDirection::*;
        let life = DriverLifecycle::new(NIC, 3);
        let active = life.activate(life.probe_passed(life.begin_probe().unwrap()).unwrap()).unwrap();
        let generation = active.generation();
        let mut ledger = DmaLedger::<4>::new();
        let mut ops = Recorder::default();
        let nc = window(DmaCoherency::NonCoherent);
        let ring = ledger.grant(NIC, generation, &nc, range(0x4_0000, 0x4000), Bidirectional, NonCoherentWriteBack, 64).unwrap();
        let buf = ledger.grant(NIC, generation, &nc, range(0x8_0000, 0x1000), HostToDevice, NonCoherentWriteBack, 64).unwrap();
        let ev = ledger.prepare_for_device(&ring, &mut ops).unwrap();
        ledger.hand_to_device(&ring, ev).unwrap();
        let late = ledger.prepare_for_cpu(&ring, &mut ops).unwrap();

        // The device never confirms its stop.
        life.quiesce_timed_out(life.begin_quiesce(active).unwrap()).unwrap();
        assert_eq!(ledger.quarantine(NIC, generation), 2);
        assert_eq!(ledger.quarantine(NIC, generation), 0, "already quarantined");
        assert_eq!(ledger.reacquire(&ring, late), Err(DmaError::StaleEvidence), "proofs from before the quarantine are void");
        let (buf, err) = ledger.release(buf).unwrap_err();
        assert_eq!(err, DmaError::WrongState { state: DmaState::Quarantined });
        assert_eq!(ledger.retire(NIC, generation), Err(DmaOutstanding { cpu_owned: 0, device_owned: 0, quarantined: 2 }));
        let flight = ledger.flight(NIC);
        assert_eq!((flight.kind, flight.arg0, flight.arg1, ledger.quarantined_bytes(NIC)), (FlightKind::Dma, 2, 0x5000, 0x5000));
        assert_eq!(ledger.grant(GPU, G1, &nc, range(0x8_0000, 0x1000), HostToDevice, NonCoherentWriteBack, 64).err(), Some(DmaError::Overlap { device: NIC }), "quarantined memory is still owned");

        // A queue reset does not stop the device's DMA: nothing is freed.
        let narrow = life.begin_reset(generation, ResetScope::Queue).unwrap();
        assert_eq!(ledger.clear_after_reset(&narrow, |_| panic!("a queue reset frees nothing")), Err(DmaOutstanding { cpu_owned: 0, device_owned: 0, quarantined: 2 }));
        life.fail(narrow.generation(), FailReason::ResetFailed).unwrap();
        let reset = life.begin_reset(narrow.generation(), ResetScope::Function).unwrap();
        let mut freed = Vec::new();
        let dma = ledger.clear_after_reset(&reset, |r| freed.push(r)).unwrap();
        assert_eq!((dma.device(), dma.through()), (NIC, Generation(2)));
        assert_eq!(freed, [range(0x4_0000, 0x4000), range(0x8_0000, 0x1000)]);
        assert_eq!((ledger.state(&ring), ledger.state(&buf)), (None, None), "old handles are stale");
        assert_eq!(ledger.release(buf).map_err(|(_, e)| e), Err(DmaError::StaleLease));
        assert_eq!(ledger.quarantined_bytes(NIC), 0);
        let init = life.finish_reset(reset, dma, IrqRetired::new(NIC, Generation(2))).unwrap();
        assert_eq!(init.generation(), Generation(3));
        assert!(ledger.retire(NIC, Generation(2)).is_ok());
    }

    #[test]
    fn nic_writes_straight_into_a_gpu_bar_ring() {
        let gpu_bar = PeerBar { device: GPU, generation: Generation(5), bar: 1, bus_base: 0x40_0000_0000, len: 0x1000_0000 };
        let nic_window = DmaWindow { bus_base: 0, len: 1 << 40, address_bits: 40, coherency: DmaCoherency::NonCoherent, isolation: DmaIsolation::IsolatedRequester };
        let gpu_window = DmaWindow { len: 1 << 48, address_bits: 48, ..nic_window };
        let nic = RingParty::Device { device: NIC, generation: Generation(3), window: nic_window };
        let gpu = RingParty::Device { device: GPU, generation: Generation(5), window: gpu_window };
        let ring = RingGeometry { base: 0x40_0000_1000, entry_bytes: 64, entries: 256 };
        let contract = PeerRingContract { producer: nic, consumer: gpu, memory: RingMemory::PeerBar(gpu_bar), ring };
        let mut lease = contract.validate().unwrap();

        let refuse = |c: PeerRingContract| c.validate().err();
        assert_eq!(refuse(PeerRingContract { ring: RingGeometry { base: 0x40_0FFF_F000, ..ring }, ..contract }), Some(RingError::OutsideBar));
        let old_bar = PeerBar { generation: Generation(4), ..gpu_bar };
        assert_eq!(refuse(PeerRingContract { memory: RingMemory::PeerBar(old_bar), ..contract }), Some(RingError::ForeignBar), "a BAR of an older GPU generation");
        let dma32 = RingParty::Device { device: NIC, generation: Generation(3), window: DmaWindow { len: 1 << 32, address_bits: 32, ..nic_window } };
        assert_eq!(refuse(PeerRingContract { producer: dma32, ..contract }), Some(RingError::Unreachable { device: NIC }));
        assert_eq!(refuse(PeerRingContract { consumer: nic, ..contract }), Some(RingError::SameParty));
        assert_eq!(refuse(PeerRingContract { ring: RingGeometry { entries: 300, ..ring }, ..contract }), Some(RingError::EntriesNotPowerOfTwo));
        assert_eq!(refuse(PeerRingContract { ring: RingGeometry { entry_bytes: 12, ..ring }, ..contract }), Some(RingError::BadEntrySize));

        assert_eq!(lease.produce(200, Generation(3)), Ok(RingSpan { first: 0, count: 200, epoch: 0 }));
        assert_eq!(lease.produce(100, Generation(3)), Err(RingError::Full { free: 56 }));
        assert_eq!(lease.consume(150, Generation(5)).map(|s| s.first), Ok(0));
        assert_eq!((lease.free_entries(), lease.consume(60, Generation(5))), (206, Err(RingError::Underrun { available: 50 })));
        // The NIC produced ten more in hardware and the GPU's consumer moved on.
        assert_eq!(lease.observe(RingFence { epoch: 0, produced: 210, consumed: 180 }), Ok(10));
        assert_eq!(lease.observe(RingFence { epoch: 0, produced: 205, consumed: 180 }), Err(RingError::Backwards));
        assert_eq!(lease.observe(RingFence { epoch: 0, produced: 210, consumed: 211 }), Err(RingError::ConsumerAhead));
        assert_eq!(lease.observe(RingFence { epoch: 0, produced: 500, consumed: 200 }), Err(RingError::Lapped));
        assert_eq!(lease.fence(), RingFence { epoch: 0, produced: 210, consumed: 180 }, "refused fences change nothing");

        // The GPU resets: in-flight entries are dropped and the ring starts a new epoch.
        assert_eq!(lease.rebind(RingSide::Consumer, Generation(6)), 30);
        assert_eq!(lease.consume(1, Generation(5)), Err(RingError::StaleConsumer { current: Generation(6), presented: Generation(5) }));
        assert_eq!(lease.observe(RingFence { epoch: 0, produced: 220, consumed: 210 }), Err(RingError::StaleEpoch { current: 1, presented: 0 }));
        assert_eq!(lease.produce(4, Generation(2)), Err(RingError::StaleProducer { current: Generation(3), presented: Generation(2) }));
        assert_eq!(lease.produce(4, Generation(3)), Ok(RingSpan { first: 210, count: 4, epoch: 1 }));
        assert_eq!((ring.slot(210), ring.entry_bus(210)), (210, 0x40_0000_1000 + 210 * 64));
        assert_eq!((ring.slot(256 + 3), lease.contract().ring), (3, ring));
    }

    #[test]
    fn unified_memory_rings_share_cursor_lines_with_the_cpu() {
        let uma = DmaWindow { bus_base: 0x8_0000_0000, len: 0x2_0000_0000, address_bits: 42, coherency: DmaCoherency::Coherent, isolation: DmaIsolation::IsolatedAddressSpace };
        let gpu = RingParty::Device { device: GPU, generation: Generation(2), window: uma };
        let ring = RingGeometry { base: 0x8_0010_0000, entry_bytes: 32, entries: 64 };
        let contract = PeerRingContract { producer: RingParty::Cpu, consumer: gpu, memory: RingMemory::Unified(uma), ring };
        let mut lease = contract.validate().unwrap();
        let nc = DmaWindow { coherency: DmaCoherency::NonCoherent, ..uma };
        assert_eq!(PeerRingContract { memory: RingMemory::Unified(nc), ..contract }.validate().err(), Some(RingError::NotCoherent));
        let far = RingParty::Device { device: GPU, generation: Generation(2), window: DmaWindow { bus_base: 0, len: 1 << 32, address_bits: 32, ..uma } };
        assert_eq!(PeerRingContract { consumer: far, ..contract }.validate().err(), Some(RingError::Unreachable { device: GPU }));
        assert_eq!(PeerRingContract { consumer: RingParty::Cpu, ..contract }.validate().err(), Some(RingError::SameParty));
        let outside = RingGeometry { base: 0x10_0000, ..ring };
        assert_eq!(PeerRingContract { ring: outside, ..contract }.validate().err(), Some(RingError::OutsideMemory));

        // The JIT writes entries and publishes; the GPU loop reads the producer line and
        // publishes its own. No interrupt, no copy, no cache maintenance.
        let cursors = RingCursors::new();
        let span = lease.produce(4, Generation::ZERO).unwrap();
        cursors.publish_produced(span.first + u64::from(span.count));
        assert_eq!(cursors.produced(), 4);
        cursors.publish_consumed(3);
        assert_eq!(lease.observe(cursors.fence(lease.fence().epoch)), Ok(0));
        assert_eq!((lease.pending(), lease.free_entries(), cursors.consumed()), (1, 63, 3));
    }

    #[test]
    fn compute_rings_validate_memory_completions_and_tool_gates() {
        use ComputeRingError as E;
        const GATES: [ToolGate; 2] = [
            ToolGate { first_token: 151_000, count: 16, action: ToolGateAction::ParkLaneAndSignal },
            ToolGate { first_token: 151_016, count: 1, action: ToolGateAction::CompleteLane },
        ];
        let uma = DmaWindow { bus_base: 0, len: 1 << 36, address_bits: 36, coherency: DmaCoherency::Coherent, isolation: DmaIsolation::IsolatedAddressSpace };
        let spec = ComputeRingSpec {
            engine: GPU, generation: G1, kind: ComputeQueueKind::AgxPersistentCompute, window: uma,
            submit: RingGeometry { base: 0x10_0000, entry_bytes: 64, entries: 1024 },
            completion: RingGeometry { base: 0x20_0000, entry_bytes: 16, entries: 1024 },
            notify: CompletionNotify::MemoryOnly, doorbell: Doorbell { offset: 0x40, width: AccessWidth::Bits32 },
            lanes: 8, kv_slots: 32, vocab: 152_064, tool_gates: &GATES,
        };
        assert_eq!(spec.validate(), Ok(()));
        assert_eq!(spec.gate_for(151_005).map(|g| g.action), Some(ToolGateAction::ParkLaneAndSignal));
        assert_eq!(spec.gate_for(151_016).map(|g| g.action), Some(ToolGateAction::CompleteLane));
        assert_eq!((spec.gate_for(151_017), spec.gate_for(7)), (None, None));

        let err = |s: ComputeRingSpec<'_>| s.validate().err();
        let overlapping = [GATES[0], ToolGate { first_token: 151_015, count: 2, action: ToolGateAction::CompleteLane }];
        assert_eq!(err(ComputeRingSpec { tool_gates: &overlapping, ..spec }), Some(E::GatesOverlap { a: 0, b: 1 }));
        let beyond = [ToolGate { first_token: 152_060, count: 8, action: ToolGateAction::CompleteLane }];
        assert_eq!(err(ComputeRingSpec { tool_gates: &beyond, ..spec }), Some(E::GateBeyondVocab { index: 0 }));
        let empty = [GATES[1], ToolGate { first_token: 5, count: 0, action: ToolGateAction::CompleteLane }];
        assert_eq!(err(ComputeRingSpec { tool_gates: &empty, ..spec }), Some(E::EmptyGate { index: 1 }));
        let nc = DmaWindow { coherency: DmaCoherency::NonCoherent, ..uma };
        assert_eq!(err(ComputeRingSpec { window: nc, ..spec }), Some(E::MemoryOnlyNotCoherent), "zero-wakeup completions need coherent memory");
        assert_eq!(err(ComputeRingSpec { window: nc, notify: CompletionNotify::Interrupt { threshold: 32 }, ..spec }), None);
        assert_eq!(err(ComputeRingSpec { notify: CompletionNotify::Interrupt { threshold: 0 }, ..spec }), Some(E::BadThreshold));
        assert_eq!(err(ComputeRingSpec { notify: CompletionNotify::PeerDoorbell { device: GPU, generation: G1 }, ..spec }), Some(E::SelfDoorbell));
        assert_eq!(err(ComputeRingSpec { notify: CompletionNotify::PeerDoorbell { device: NIC, generation: Generation(3) }, ..spec }), None);
        assert_eq!(err(ComputeRingSpec { completion: RingGeometry { entries: 512, ..spec.completion }, ..spec }), Some(E::CompletionSmallerThanSubmit));
        assert_eq!(err(ComputeRingSpec { completion: RingGeometry { base: 0x10_8000, ..spec.completion }, ..spec }), Some(E::RingsOverlap));
        assert_eq!(err(ComputeRingSpec { submit: RingGeometry { base: (1 << 36) - 0x8000, ..spec.submit }, ..spec }), Some(E::OutsideWindow));
        assert_eq!(err(ComputeRingSpec { submit: RingGeometry { entries: 1000, ..spec.submit }, ..spec }), Some(E::Submit(RingError::EntriesNotPowerOfTwo)));
        assert_eq!(err(ComputeRingSpec { lanes: 0, ..spec }), Some(E::NoLanes));
        assert_eq!(err(ComputeRingSpec { kv_slots: 4, ..spec }), Some(E::TooFewKvSlots));
        assert_eq!(err(ComputeRingSpec { doorbell: Doorbell { offset: 0x42, width: AccessWidth::Bits32 }, ..spec }), Some(E::DoorbellUnaligned));
    }

    #[test]
    fn kv_slots_park_resume_and_retire_with_their_engine() {
        let mut slots = KvSlotTable::<4>::new();
        let a = slots.lease(0, G1).unwrap();
        let b = slots.lease(1, G1).unwrap();
        let c = slots.lease(2, Generation(2)).unwrap();
        let d = slots.lease(3, Generation(2)).unwrap();
        assert_eq!(slots.lease(4, Generation(2)).err(), Some(KvError::Full));
        slots.park(&a).unwrap();
        assert_eq!((slots.parked(), slots.running()), (1, 3));
        assert_eq!(slots.park(&a), Err(KvError::AlreadyParked));
        assert_eq!(slots.resume(&b), Err(KvError::NotParked));
        slots.resume(&a).unwrap();
        slots.park(&b).unwrap();
        slots.retire(a).unwrap();
        let e = slots.lease(9, Generation(2)).unwrap();
        assert_eq!((e.slot(), e.lane(), e.generation()), (0, 9, Generation(2)), "the freed slot is reused");
        let stale = KvSlotLease { slot: 0, epoch: 0, lane: 0, generation: G1 };
        assert_eq!(slots.park(&stale), Err(KvError::Stale), "an old handle cannot touch the new lane");

        // The engine resets to generation 2: every older lane retires, parked or not.
        assert_eq!(slots.retire_older_than(Generation(2)), 1);
        assert_eq!((slots.parked(), slots.running()), (0, 3));
        assert_eq!(slots.resume(&b), Err(KvError::Stale));
        assert_eq!((slots.retire(c), slots.retire(d), slots.retire(e)), (Ok(()), Ok(()), Ok(())));
        assert_eq!(slots.running(), 0);
        let mut wide = KvSlotTable::<64>::new();
        for lane in 0..64 {
            assert_eq!(wide.lease(lane, G1).map(|l| l.slot()), Ok(lane as u8));
        }
        assert_eq!(wide.lease(64, G1).err(), Some(KvError::Full));
    }
}
