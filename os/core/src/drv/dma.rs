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
//! Leases and evidence name the ledger that made them; another one refuses them. Ownership is
//! by physical memory, so two bus aliases of one page cannot have two owners. Retiring,
//! clearing or quarantining a generation first closes it to new grants.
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
//!
//! [`LeasePool`] lends the slots of one pinned region per packet or frame: its single ledger
//! lease proves the region's lifetime, and one queue owner tracks who holds each slot.
#![forbid(unsafe_code)]

use super::lifecycle::{DmaRetired, GenerationFloors, IrqRetired, ResetScope, ResetToken};
use super::resources::{AccessWidth, DeviceId, DmaCoherency, DmaWindow, Generation, WindowFault};
use super::{DriverFlight, FlightKind};
use core::marker::PhantomData;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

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

/// The platform's cache maintenance, statically dispatched. Each range is physical memory
/// (`bus` is its physical address), which it maps to its CPU alias; `barrier` orders everything before it against the device.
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
    ledger: u64,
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
    ledger: u64,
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
    /// Another live or quarantined lease already owns part of the memory or, for the same
    /// device, part of the bus range.
    Overlap { device: DeviceId },
    /// The generation was retired, cleared or quarantined.
    StaleGeneration { oldest: Generation, presented: Generation },
    Full,
    /// The handle names a freed or reused slot, or another ledger's.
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
    /// The physical address behind `range.bus`.
    phys: u64,
    direction: DmaDirection,
    policy: CachePolicy,
    state: DmaState,
}

impl Grant {
    const fn memory(&self) -> DmaRange {
        DmaRange { bus: self.phys, len: self.range.len }
    }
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
    /// Unique per ledger, taken at the first grant (0: none yet).
    id: AtomicU64,
    floors: GenerationFloors,
    slots: [Slot; N],
}

static NEXT_LEDGER: AtomicU64 = AtomicU64::new(1);

impl<const N: usize> DmaLedger<N> {
    pub const fn new() -> Self {
        assert!(N <= 1 << 16);
        Self { id: AtomicU64::new(0), floors: GenerationFloors::new(), slots: [FREE; N] }
    }

    fn grants(&self) -> impl Iterator<Item = &Grant> + '_ {
        self.slots.iter().filter_map(|s| s.grant.as_ref())
    }

    fn find(&self, lease: &DmaLease) -> Result<(usize, Grant), DmaError> {
        let index = usize::from(lease.slot);
        match self.slots.get(index) {
            Some(&Slot { grant: Some(grant), epoch, .. }) if epoch == lease.epoch && self.id.load(Ordering::Relaxed) == lease.ledger => Ok((index, grant)),
            _ => Err(DmaError::StaleLease),
        }
    }

    /// [`Self::grant_at`] for a bus that addresses memory by its physical address.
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
        self.grant_at(device, generation, window, range, range.bus, direction, policy, granule)
    }

    /// Grants `range`, which the device's bus maps to physical memory at `phys`, to `device`
    /// once the window reaches it and the policy fits the interconnect. The lease starts
    /// CPU-owned. A generation this ledger retired, cleared or quarantined gets nothing.
    pub fn grant_at(
        &mut self,
        device: DeviceId,
        generation: Generation,
        window: &DmaWindow,
        range: DmaRange,
        phys: u64,
        direction: DmaDirection,
        policy: CachePolicy,
        granule: u64,
    ) -> Result<DmaLease, DmaError> {
        let oldest = self.floors.oldest(device);
        if generation.0 < oldest.0 {
            return Err(DmaError::StaleGeneration { oldest, presented: generation });
        }
        window.validate().map_err(DmaError::Window)?;
        if !window.contains(range.bus, range.len) {
            return Err(DmaError::OutsideWindow { range });
        }
        let memory = DmaRange { bus: phys, len: range.len };
        if memory.end().is_none() {
            return Err(DmaError::OutsideWindow { range: memory });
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
        if policy == CachePolicy::NonCoherentWriteBack && (range.bus | phys | range.len) & (granule - 1) != 0 {
            return Err(DmaError::Unaligned { granule });
        }
        if let Some(owner) = self.grants().find(|g| g.memory().overlaps(&memory) || (g.device == device && g.range.overlaps(&range))) {
            return Err(DmaError::Overlap { device: owner.device });
        }
        let index = self.slots.iter().position(|s| s.grant.is_none()).ok_or(DmaError::Full)?;
        let ledger = match *self.id.get_mut() {
            0 => {
                let id = NEXT_LEDGER.fetch_add(1, Ordering::Relaxed);
                *self.id.get_mut() = id;
                id
            }
            id => id,
        };
        let slot = &mut self.slots[index];
        slot.grant = Some(Grant { device, generation, range, phys, direction, policy, state: DmaState::CpuOwned });
        Ok(DmaLease { ledger, slot: index as u16, epoch: slot.epoch, device, generation, bus: range.bus, len: range.len })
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
        run(maintenance, grant.memory(), ops);
        Ok(CoherencyEvidence { ledger: lease.ledger, slot: lease.slot, epoch: lease.epoch, sequence: self.slots[index].handoffs, maintenance, handoff })
    }

    fn hand(&mut self, lease: &DmaLease, evidence: CoherencyEvidence, handoff: Handoff, from: DmaState, to: DmaState) -> Result<(), DmaError> {
        let (index, grant) = self.find(lease)?;
        let slot = &mut self.slots[index];
        if evidence.ledger != lease.ledger || evidence.slot != lease.slot || evidence.epoch != lease.epoch || evidence.sequence != slot.handoffs || evidence.handoff != handoff {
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
        self.floors.retire(device, through);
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
        self.floors.retire(device, through);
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
    /// older. Those generations get no new grant from here on, evidence or not.
    pub fn retire(&self, device: DeviceId, through: Generation) -> Result<DmaRetired, DmaOutstanding> {
        self.floors.retire(device, through);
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
    /// The cursors moved while they were read: look again later.
    Retry,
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

    /// One party was reset and came back as `generation`: the ring starts a new epoch with both
    /// cursors at zero and the in-flight entries are dropped. Returns how many. The new epoch
    /// needs its own [`RingCursors::for_epoch`] header.
    pub fn rebind(&mut self, side: RingSide, generation: Generation) -> u32 {
        let dropped = self.pending();
        self.produced = 0;
        self.consumed = 0;
        self.epoch = self.epoch.wrapping_add(1);
        self.generations[side as usize] = generation;
        dropped
    }
}

#[repr(C, align(64))]
#[derive(Debug)]
struct CursorLine {
    cursor: AtomicU64,
    epoch: AtomicU32,
}

impl CursorLine {
    const fn new(epoch: u32) -> Self {
        Self { cursor: AtomicU64::new(0), epoch: AtomicU32::new(epoch) }
    }
}

/// The header of a zero-copy ring on unified memory: each cursor on its own cache line, so
/// the CPU and the GPU never write the same line. The producer's line carries the epoch.
///
/// Each epoch of a ring has a header of its own, in memory no earlier epoch used: a party
/// left over from before a rebind keeps writing the old header, which nobody reads.
#[repr(C)]
#[derive(Debug)]
pub struct RingCursors {
    produced: CursorLine,
    consumed: CursorLine,
}

const _: () = assert!(core::mem::size_of::<RingCursors>() == 128 && core::mem::align_of::<RingCursors>() == 64);

impl RingCursors {
    /// The header of a ring's first epoch.
    pub const fn new() -> Self {
        Self::for_epoch(0)
    }

    /// The header of `epoch`, both cursors at zero. The publisher writes it into fresh memory
    /// before either party learns its address.
    pub const fn for_epoch(epoch: u32) -> Self {
        Self { produced: CursorLine::new(epoch), consumed: CursorLine::new(epoch) }
    }

    /// Publishes entries written before this call.
    pub fn publish_produced(&self, cursor: u64) {
        self.produced.cursor.store(cursor, Ordering::Release);
    }

    /// Publishes entries finished with before this call.
    pub fn publish_consumed(&self, cursor: u64) {
        self.consumed.cursor.store(cursor, Ordering::Release);
    }

    pub fn produced(&self) -> u64 {
        self.produced.cursor.load(Ordering::Acquire)
    }

    pub fn consumed(&self) -> u64 {
        self.consumed.cursor.load(Ordering::Acquire)
    }

    /// Both cursors as they stood at one instant, under the epoch the header itself carries.
    /// [`RingError::Retry`] when the consumer kept moving through a bounded number of reads.
    pub fn fence(&self) -> Result<RingFence, RingError> {
        self.fence_with(|| {})
    }

    /// `between` runs between the two reads of the consumer's cursor.
    fn fence_with(&self, mut between: impl FnMut()) -> Result<RingFence, RingError> {
        let mut consumed = self.consumed();
        for _ in 0..4 {
            let produced = self.produced();
            between();
            let again = self.consumed();
            if again == consumed {
                return Ok(RingFence { epoch: self.produced.epoch.load(Ordering::Acquire), produced, consumed });
            }
            consumed = again;
        }
        Err(RingError::Retry)
    }
}

// ---------------------------------------------------------------------------------------------
// Lent slots
// ---------------------------------------------------------------------------------------------

/// The cache writeback granule `CTR_EL0.CWG` reports, in bytes: the most memory one eviction
/// may write back, so slots that different owners write never share one. An absent or reserved
/// value means the architecture's 2 KiB maximum. The smallest line (`DminLine`) is not enough.
pub const fn writeback_granule(ctr_el0: u64) -> u64 {
    match ctr_el0 >> 24 & 0xF {
        words @ 1..=9 => 4 << words,
        _ => 2048,
    }
}

/// An address space borrowing slots, under one lifetime of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Borrower {
    pub domain: u32,
    pub generation: u32,
}

/// Names one loan of one slot. Plain data: only the pool's table says whether it still holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotToken {
    slot: u16,
    pool_incarnation: u32,
    /// Never reused in the pool's lifetime.
    loan_serial: u64,
}

impl SlotToken {
    /// A token that crossed an interface as plain numbers. Any value is safe to present.
    pub const fn from_parts(slot: u16, pool_incarnation: u32, loan_serial: u64) -> Self {
        Self { slot, pool_incarnation, loan_serial }
    }

    pub const fn slot(&self) -> u16 {
        self.slot
    }

    pub const fn pool_incarnation(&self) -> u32 {
        self.pool_incarnation
    }

    pub const fn loan_serial(&self) -> u64 {
        self.loan_serial
    }
}

/// Descriptors posted for a transmit slot. The driver keeps it beside them and presents it
/// with their completions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxPost {
    token: SlotToken,
    /// The pool's incarnation when they were posted, which may be later than the loan's.
    ring_incarnation: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotState {
    Free,
    /// Posted to the device, which writes it.
    RxDevice,
    /// Received; the queue owner has it.
    Driver,
    /// One borrower reads or writes it.
    Lent(Borrower),
    /// Read-only, one pin per reader; free when the last pin goes.
    Frozen { readers: u32 },
    /// Being filled for transmission, by a borrower or (`None`) the kernel itself.
    TxOwned(Option<Borrower>),
    /// `inflight` descriptors still point at it. Free only once acknowledged and none do: a
    /// retransmission may be queued while the first copy is still in the ring.
    TxDevice { inflight: u32, acked: bool },
    /// Given up, but its borrower may still reach it: the borrower was never joined, or a
    /// hard-RT session keeps the mapping until it reloads its address space.
    Held(Borrower),
    /// The device's stop is unproved; reported for every slot of the pool.
    Quarantined,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseError {
    /// No region behind the pool, or already one.
    NotOpen,
    AlreadyOpen,
    /// The ledger does not know the lease as this device's, handed over and reachable both ways.
    BadLease,
    /// Slot base and stride are non-zero multiples of the cache writeback granule, and the
    /// region is exactly the lease.
    BadGeometry,
    /// Admission is closed for a reset or a quarantine.
    Closed,
    /// The owner has not stopped, or the evidence is not about this device and generation.
    WrongEvidence,
    NoFreeSlot,
    /// The token's loan is over.
    StaleToken,
    WrongState { state: SlotState },
    /// The borrower was not admitted, was reclaimed, or does not hold the slot.
    NotBorrower,
    AlreadyBorrower,
    BorrowersFull,
    PinsFull,
    AlreadyPinned,
    /// More completions than descriptors in flight, or of an earlier ring.
    BadCompletion,
    InUse,
}

/// What a borrower puts in the return ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReturnOp {
    /// Done with a lent slot.
    GiveBack,
    /// Done reading a frozen slot.
    Unpin,
    /// A transmit slot whose bytes the peer has, or that is not to be sent again.
    TxDone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotReturn {
    pub from: Borrower,
    pub token: SlotToken,
    pub op: ReturnOp,
}

/// What the supervisor knows about a borrower whose slots it wants back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BorrowerStop {
    /// Every thread of the domain ended, and every callback of it on other threads.
    Joined,
    /// Some CPU may still run its code: only this borrower's slots stay held.
    Unjoined,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reclaimed {
    /// Returns applied from the ring before the sweep, any borrower's.
    pub drained: u32,
    /// Slots and pins the sweep took back.
    pub freed: u32,
    /// Slots and pins still charged to the borrower.
    pub held: u32,
}

const GATE_OPEN: u32 = 0;
const GATE_CLOSED: u32 = 1;
const GATE_STOPPED: u32 = 2;

/// The one part of a pool other threads may write: whether it admits new work.
pub struct AdmissionGate(AtomicU32);

impl AdmissionGate {
    pub const fn new() -> Self {
        Self(AtomicU32::new(GATE_CLOSED))
    }

    /// Stops new loans and posts. The queue owner answers with [`LeasePool::acknowledge_stop`].
    pub fn close(&self) {
        let _ = self.0.compare_exchange(GATE_OPEN, GATE_CLOSED, Ordering::SeqCst, Ordering::SeqCst);
    }

    pub fn is_open(&self) -> bool {
        self.0.load(Ordering::SeqCst) == GATE_OPEN
    }

    /// The queue owner saw the close and writes no more descriptors or doorbells.
    pub fn is_stopped(&self) -> bool {
        self.0.load(Ordering::SeqCst) == GATE_STOPPED
    }
}

impl Default for AdmissionGate {
    fn default() -> Self {
        Self::new()
    }
}

/// A pool whose slots borrowers may hold.
pub enum Lendable {}

/// The kernel's own reserve for maintenance and recovery. It has no lending methods, so no
/// borrower, hung or not, can hold or quarantine any of it.
pub enum KernelReserve {}

#[derive(Clone, Copy)]
struct Region {
    device: DeviceId,
    generation: Generation,
    base: u64,
    stride: u64,
    count: u16,
    policy: CachePolicy,
}

#[derive(Clone, Copy)]
struct Record {
    pool_incarnation: u32,
    loan_serial: u64,
    /// `Quarantined` and the reader count are never stored; [`LeasePool::state`] reports them.
    state: SlotState,
    /// Whose memory a `TxDevice` slot is.
    sender: Option<Borrower>,
    /// The next free slot, or `NO_SLOT`.
    next_free: u16,
}

const NO_SLOT: u16 = u16::MAX;
const UNUSED: Record = Record { pool_incarnation: 0, loan_serial: 0, state: SlotState::Free, sender: None, next_free: NO_SLOT };

#[derive(Clone, Copy, PartialEq, Eq)]
enum Standing {
    Live,
    Unjoined,
    /// Joined, but its hard-RT session still runs on the old address space.
    Leaving,
}

#[derive(Clone, Copy)]
struct Admitted {
    borrower: Borrower,
    standing: Standing,
    /// The hard-RT session that maps this borrower's slots. Shootdowns skip its core.
    rt_session: Option<u32>,
}

#[derive(Clone, Copy)]
struct Pin {
    slot: u16,
    borrower: Borrower,
    /// Returned, and kept because the reader may still reach the slot.
    done: bool,
}

/// The slots of one pinned region, lent for a packet or a frame at a time.
///
/// The region stays allocated and granted for the pool's whole life: its one [`DmaLease`]
/// proves that lifetime and is never handed over per slot. Cache maintenance is per slot
/// ([`Self::sync_slot`]). `N` slots, `P` reader pins and `B` borrowers fit the table.
///
/// The queue owner thread holds the pool (`&mut`), so it is the table's only writer. Everyone
/// else sends it messages: borrowers a [`SlotReturn`], the supervisor a reclaim request once it
/// closed the domain's admission and joined it. An owner that died is fenced and joined before
/// another thread takes the pool over.
///
/// A device reset goes in this order: [`AdmissionGate::close`], [`Self::acknowledge_stop`] on the
/// owner, the interrupt routes retired, the device's DMA proved stopped and cleared in the
/// ledger, then [`Self::reopen`] with that evidence and a lease of the new generation.
pub struct LeasePool<'g, K, const N: usize, const P: usize, const B: usize> {
    gate: &'g AdmissionGate,
    region: Option<(DmaLease, Region)>,
    incarnation: u32,
    next_serial: u64,
    free: u16,
    /// The device's stop is unproved.
    quarantined: bool,
    records: [Record; N],
    pins: [Option<Pin>; P],
    borrowers: [Option<Admitted>; B],
    kind: PhantomData<K>,
}

impl<'g, K, const N: usize, const P: usize, const B: usize> LeasePool<'g, K, N, P, B> {
    pub const fn new(gate: &'g AdmissionGate) -> Self {
        assert!(N < NO_SLOT as usize);
        Self {
            gate, region: None, incarnation: 0, next_serial: 1, free: NO_SLOT, quarantined: false,
            records: [UNUSED; N], pins: [None; P], borrowers: [None; B], kind: PhantomData,
        }
    }

    /// Whether `lease` is a live, device-owned lease of `ledger` that the device may both read
    /// and write, cut into `count` slots of `stride` bytes.
    fn region<const L: usize>(ledger: &DmaLedger<L>, lease: &DmaLease, stride: u64, count: u16, granule: u64) -> Result<Region, LeaseError> {
        let Ok((_, grant)) = ledger.find(lease) else { return Err(LeaseError::BadLease) };
        if grant.state != DmaState::DeviceOwned || !matches!(grant.direction, DmaDirection::Bidirectional | DmaDirection::UnifiedCoherent) {
            return Err(LeaseError::BadLease);
        }
        let sized = usize::from(count) <= N && count != 0 && stride.checked_mul(u64::from(count)) == Some(grant.range.len);
        if !sized || stride == 0 || !granule.is_power_of_two() || (grant.phys | stride) & (granule - 1) != 0 {
            return Err(LeaseError::BadGeometry);
        }
        Ok(Region { device: grant.device, generation: grant.generation, base: grant.phys, stride, count, policy: grant.policy })
    }

    /// Cuts `lease` into `count` slots of `stride` bytes and opens admission. `granule` is the
    /// cache writeback granule ([`writeback_granule`]). The lease was handed to the device
    /// once, for the pool's life.
    pub fn open<const L: usize>(&mut self, ledger: &DmaLedger<L>, lease: DmaLease, stride: u64, count: u16, granule: u64) -> Result<(), (DmaLease, LeaseError)> {
        if self.region.is_some() {
            return Err((lease, LeaseError::AlreadyOpen));
        }
        let region = match Self::region(ledger, &lease, stride, count, granule) {
            Ok(region) => region,
            Err(e) => return Err((lease, e)),
        };
        self.region = Some((lease, region));
        self.incarnation = self.incarnation.wrapping_add(1);
        self.free = NO_SLOT;
        for slot in (0..count).rev() {
            self.records[usize::from(slot)] = Record { next_free: self.free, ..UNUSED };
            self.free = slot;
        }
        self.gate.0.store(GATE_OPEN, Ordering::SeqCst);
        Ok(())
    }

    pub const fn incarnation(&self) -> u32 {
        self.incarnation
    }

    fn admitting(&self) -> Result<Region, LeaseError> {
        let Some((_, region)) = &self.region else { return Err(LeaseError::NotOpen) };
        if self.quarantined || !self.gate.is_open() {
            return Err(LeaseError::Closed);
        }
        Ok(*region)
    }

    /// The slot's state; `None` outside the pool.
    pub fn state(&self, slot: u16) -> Option<SlotState> {
        let (_, region) = self.region.as_ref()?;
        if slot >= region.count {
            return None;
        }
        Some(match self.records[usize::from(slot)].state {
            _ if self.quarantined => SlotState::Quarantined,
            SlotState::Frozen { .. } => SlotState::Frozen { readers: self.pins.iter().flatten().filter(|p| p.slot == slot && !p.done).count() as u32 },
            state => state,
        })
    }

    /// What the device is given for the slot.
    pub fn slot_range(&self, slot: u16) -> Option<DmaRange> {
        let (lease, region) = self.region.as_ref()?;
        (slot < region.count).then(|| DmaRange { bus: lease.bus + u64::from(slot) * region.stride, len: region.stride })
    }

    /// Runs the maintenance `direction` memory needs across `handoff` on this slot alone.
    pub fn sync_slot(&self, slot: u16, direction: DmaDirection, handoff: Handoff, ops: &mut impl CacheOps) -> Result<Maintenance, LeaseError> {
        let Some((_, region)) = &self.region else { return Err(LeaseError::NotOpen) };
        if slot >= region.count {
            return Err(LeaseError::BadGeometry);
        }
        let maintenance = Maintenance::required(direction, region.policy, handoff);
        run(maintenance, DmaRange { bus: region.base + u64::from(slot) * region.stride, len: region.stride }, ops);
        Ok(maintenance)
    }

    fn find(&self, token: SlotToken) -> Result<(usize, Record), LeaseError> {
        let index = usize::from(token.slot);
        match self.records.get(index) {
            Some(&r) if r.loan_serial == token.loan_serial && r.pool_incarnation == token.pool_incarnation && !matches!(r.state, SlotState::Free | SlotState::Held(_)) => Ok((index, r)),
            _ => Err(LeaseError::StaleToken),
        }
    }

    fn wrong_state<T>(&self, index: usize) -> Result<T, LeaseError> {
        Err(self.state(index as u16).map_or(LeaseError::NotOpen, |state| LeaseError::WrongState { state }))
    }

    /// Moves the slot into a new loan; every earlier token of it goes stale.
    fn begin_loan(&mut self, index: usize, state: SlotState) -> SlotToken {
        let loan_serial = self.next_serial;
        self.next_serial += 1;
        self.records[index] = Record { pool_incarnation: self.incarnation, loan_serial, state, sender: None, next_free: NO_SLOT };
        SlotToken { slot: index as u16, pool_incarnation: self.incarnation, loan_serial }
    }

    fn take_free(&mut self, state: SlotState) -> Result<SlotToken, LeaseError> {
        self.admitting()?;
        let index = usize::from(self.free);
        let Some(record) = self.records.get(index) else { return Err(LeaseError::NoFreeSlot) };
        self.free = record.next_free;
        Ok(self.begin_loan(index, state))
    }

    fn put_free(&mut self, index: usize) {
        self.records[index] = Record { next_free: self.free, ..UNUSED };
        self.free = index as u16;
    }

    fn standing(&self, borrower: Borrower) -> Option<&Admitted> {
        self.borrowers.iter().flatten().find(|a| a.borrower == borrower)
    }

    /// Whether code of `borrower` may still reach memory it gave up.
    fn may_reach(&self, borrower: Borrower) -> bool {
        self.standing(borrower).is_some_and(|a| a.standing == Standing::Unjoined || a.rt_session.is_some())
    }

    /// The slot is done with: free, or held while `last` may still reach it.
    fn release(&mut self, index: usize, last: Option<Borrower>) -> bool {
        match last {
            Some(borrower) if self.may_reach(borrower) => {
                self.records[index].state = SlotState::Held(borrower);
                false
            }
            _ => {
                self.put_free(index);
                true
            }
        }
    }

    /// `Free` → `RxDevice`: a slot for the device to fill. Post its [`Self::slot_range`].
    pub fn arm_rx(&mut self, ops: &mut impl CacheOps) -> Result<SlotToken, LeaseError> {
        let token = self.take_free(SlotState::RxDevice)?;
        self.sync_slot(token.slot, DmaDirection::DeviceToHost, Handoff::ToDevice, ops)?;
        Ok(token)
    }

    /// `RxDevice` → `Driver`, after the device's completion for this slot.
    pub fn rx_complete(&mut self, token: SlotToken, ops: &mut impl CacheOps) -> Result<(), LeaseError> {
        let (index, record) = self.find(token)?;
        if record.state != SlotState::RxDevice || self.quarantined {
            return self.wrong_state(index);
        }
        self.sync_slot(token.slot, DmaDirection::DeviceToHost, Handoff::ToCpu, ops)?;
        self.records[index].state = SlotState::Driver;
        Ok(())
    }

    /// `Driver` → `Free`.
    pub fn recycle(&mut self, token: SlotToken) -> Result<(), LeaseError> {
        let (index, record) = self.find(token)?;
        if record.state != SlotState::Driver {
            return self.wrong_state(index);
        }
        self.put_free(index);
        Ok(())
    }

    /// `Free` → `TxOwned` for bytes the kernel sends itself.
    pub fn claim_tx_kernel(&mut self) -> Result<SlotToken, LeaseError> {
        self.take_free(SlotState::TxOwned(None))
    }

    /// `TxOwned` → `TxDevice` with `descriptors` posted; once more on a `TxDevice` slot is a
    /// retransmission. Post them, then ring the doorbell.
    pub fn submit_tx(&mut self, token: SlotToken, descriptors: u32, ops: &mut impl CacheOps) -> Result<TxPost, LeaseError> {
        self.admitting()?;
        let (index, record) = self.find(token)?;
        let (sender, inflight) = match record.state {
            SlotState::TxOwned(sender) => (sender, 0),
            SlotState::TxDevice { inflight, acked: false } => (record.sender, inflight),
            _ => return self.wrong_state(index),
        };
        let Some(inflight) = inflight.checked_add(descriptors).filter(|_| descriptors != 0) else { return Err(LeaseError::BadCompletion) };
        self.sync_slot(token.slot, DmaDirection::HostToDevice, Handoff::ToDevice, ops)?;
        self.records[index].sender = sender;
        self.records[index].state = SlotState::TxDevice { inflight, acked: false };
        Ok(TxPost { token, ring_incarnation: self.incarnation })
    }

    fn settle_tx(&mut self, index: usize, inflight: u32, acked: bool) -> bool {
        self.records[index].state = SlotState::TxDevice { inflight, acked };
        if !acked || inflight != 0 || self.quarantined {
            return false;
        }
        let sender = self.records[index].sender;
        self.release(index, sender)
    }

    /// The device is done with `descriptors` of `post`. Whether that freed the slot.
    pub fn complete_tx(&mut self, post: TxPost, descriptors: u32) -> Result<bool, LeaseError> {
        let (index, record) = self.find(post.token)?;
        let SlotState::TxDevice { inflight, acked } = record.state else { return self.wrong_state(index) };
        if self.quarantined || post.ring_incarnation != self.incarnation {
            return Err(LeaseError::BadCompletion);
        }
        let inflight = inflight.checked_sub(descriptors).ok_or(LeaseError::BadCompletion)?;
        Ok(self.settle_tx(index, inflight, acked))
    }

    /// The bytes need no further transmission: acknowledged, never sent, or given up. Whether
    /// that freed the slot.
    pub fn finish_tx(&mut self, token: SlotToken) -> Result<bool, LeaseError> {
        let (index, record) = self.find(token)?;
        match record.state {
            SlotState::TxOwned(sender) => Ok(self.release(index, sender)),
            SlotState::TxDevice { inflight, .. } => Ok(self.settle_tx(index, inflight, true)),
            _ => self.wrong_state(index),
        }
    }

    /// The queue owner saw [`AdmissionGate::close`]: from here on it writes no descriptor and
    /// rings no doorbell. `false` while the gate is open.
    pub fn acknowledge_stop(&mut self) -> bool {
        self.gate.0.compare_exchange(GATE_CLOSED, GATE_STOPPED, Ordering::SeqCst, Ordering::SeqCst).is_ok() || self.gate.is_stopped()
    }

    /// The device's stop is unproved: nothing is lent or posted, and no slot the device was
    /// given is freed, until [`Self::reopen`] proves it.
    pub fn quarantine_device(&mut self) {
        self.gate.close();
        self.quarantined = true;
    }

    /// The device came back from a reset: starts a new incarnation on `lease`, the same memory
    /// granted to the new generation. Slots the device held return; loans to CPU borrowers and
    /// unacknowledged transmissions carry over. Until the owner stopped and both proofs cover
    /// the old generation, nothing changes and the lease is handed back.
    pub fn reopen<const L: usize>(&mut self, irq: &IrqRetired, dma: &DmaRetired, ledger: &DmaLedger<L>, lease: DmaLease, granule: u64) -> Result<(), (DmaLease, LeaseError)> {
        let Some((_, old)) = &self.region else { return Err((lease, LeaseError::NotOpen)) };
        let old = *old;
        let proved = irq.device() == old.device && dma.device() == old.device
            && irq.through().0 >= old.generation.0 && dma.through().0 >= old.generation.0;
        if !self.gate.is_stopped() || !proved {
            return Err((lease, LeaseError::WrongEvidence));
        }
        let region = match Self::region(ledger, &lease, old.stride, old.count, granule) {
            Ok(region) => region,
            Err(e) => return Err((lease, e)),
        };
        if region.device != old.device || region.base != old.base || region.generation.0 <= dma.through().0 {
            return Err((lease, LeaseError::BadLease));
        }
        self.region = Some((lease, region));
        self.quarantined = false;
        self.incarnation = self.incarnation.wrapping_add(1);
        for index in 0..usize::from(region.count) {
            match self.records[index].state {
                SlotState::RxDevice => self.put_free(index),
                SlotState::TxDevice { acked, .. } => {
                    self.settle_tx(index, 0, acked);
                }
                _ => {}
            }
        }
        self.gate.0.store(GATE_OPEN, Ordering::SeqCst);
        Ok(())
    }

    /// Ends a stopped pool whose slots are all free, and gives its lease back.
    pub fn close(&mut self) -> Result<DmaLease, LeaseError> {
        let Some((_, region)) = &self.region else { return Err(LeaseError::NotOpen) };
        let idle = self.records[..usize::from(region.count)].iter().all(|r| r.state == SlotState::Free);
        if self.quarantined || !self.gate.is_stopped() || !idle {
            return Err(LeaseError::InUse);
        }
        self.free = NO_SLOT;
        self.gate.0.store(GATE_CLOSED, Ordering::SeqCst);
        self.region.take().map(|(lease, _)| lease).ok_or(LeaseError::NotOpen)
    }
}

impl<const N: usize, const P: usize, const B: usize> LeasePool<'_, Lendable, N, P, B> {
    /// Lets `borrower` hold slots, on the supervisor's word that this lifetime of the domain
    /// started. `rt_session`: the hard-RT session its slots are mapped into, if any. Loans to
    /// anyone else are refused, so a request left over from a reclaimed domain gets nothing.
    pub fn admit(&mut self, borrower: Borrower, rt_session: Option<u32>) -> Result<(), LeaseError> {
        if self.borrowers.iter().flatten().any(|a| a.borrower.domain == borrower.domain) {
            return Err(LeaseError::AlreadyBorrower);
        }
        let entry = self.borrowers.iter_mut().find(|e| e.is_none()).ok_or(LeaseError::BorrowersFull)?;
        *entry = Some(Admitted { borrower, standing: Standing::Live, rt_session });
        Ok(())
    }

    fn may_borrow(&self, borrower: Borrower) -> Result<(), LeaseError> {
        match self.standing(borrower) {
            Some(Admitted { standing: Standing::Live, .. }) => Ok(()),
            _ => Err(LeaseError::NotBorrower),
        }
    }

    /// `Driver` → `Lent`, under a new token for the borrower.
    pub fn lend(&mut self, token: SlotToken, borrower: Borrower) -> Result<SlotToken, LeaseError> {
        self.admitting()?;
        self.may_borrow(borrower)?;
        let (index, record) = self.find(token)?;
        if record.state != SlotState::Driver {
            return self.wrong_state(index);
        }
        Ok(self.begin_loan(index, SlotState::Lent(borrower)))
    }

    /// `Driver` → `Frozen`, or more readers of a frozen slot. All of `readers` get a pin, or
    /// none does.
    pub fn freeze(&mut self, token: SlotToken, readers: &[Borrower]) -> Result<(), LeaseError> {
        self.admitting()?;
        let (index, record) = self.find(token)?;
        if readers.is_empty() || !matches!(record.state, SlotState::Driver | SlotState::Frozen { .. }) {
            return self.wrong_state(index);
        }
        for (i, &reader) in readers.iter().enumerate() {
            self.may_borrow(reader)?;
            if readers[..i].contains(&reader) || self.pins.iter().flatten().any(|p| p.slot == token.slot && p.borrower == reader) {
                return Err(LeaseError::AlreadyPinned);
            }
        }
        if self.pins.iter().filter(|p| p.is_none()).count() < readers.len() {
            return Err(LeaseError::PinsFull);
        }
        for (pin, &borrower) in self.pins.iter_mut().filter(|p| p.is_none()).zip(readers) {
            *pin = Some(Pin { slot: token.slot, borrower, done: false });
        }
        self.records[index].state = SlotState::Frozen { readers: 0 };
        Ok(())
    }

    /// `Free` → `TxOwned(borrower)`.
    pub fn claim_tx(&mut self, borrower: Borrower) -> Result<SlotToken, LeaseError> {
        self.may_borrow(borrower)?;
        self.take_free(SlotState::TxOwned(Some(borrower)))
    }

    /// Drops `pins[at]`, freeing its slot with the last one. Whether the pin is gone.
    fn drop_pin(&mut self, at: usize) -> bool {
        let Some(pin) = self.pins[at] else { return false };
        if self.may_reach(pin.borrower) {
            self.pins[at] = Some(Pin { done: true, ..pin });
            return false;
        }
        self.pins[at] = None;
        if !self.pins.iter().flatten().any(|p| p.slot == pin.slot) {
            self.put_free(usize::from(pin.slot));
        }
        true
    }

    /// Applies one entry of the return ring. A lent slot comes back as the queue owner's: the
    /// token to lend it on, freeze it or recycle it. `None`: nothing for the owner to do.
    pub fn apply_return(&mut self, entry: SlotReturn) -> Result<Option<SlotToken>, LeaseError> {
        let (index, record) = self.find(entry.token)?;
        match (entry.op, record.state) {
            (ReturnOp::GiveBack, SlotState::Lent(holder)) if holder == entry.from => {
                if self.may_reach(holder) {
                    self.release(index, Some(holder));
                    return Ok(None);
                }
                Ok(Some(self.begin_loan(index, SlotState::Driver)))
            }
            (ReturnOp::Unpin, SlotState::Frozen { .. }) => {
                let held = |p: &Option<Pin>| p.is_some_and(|p| p.slot == entry.token.slot && p.borrower == entry.from && !p.done);
                let at = self.pins.iter().position(held).ok_or(LeaseError::NotBorrower)?;
                self.drop_pin(at);
                Ok(None)
            }
            (ReturnOp::TxDone, SlotState::TxOwned(Some(sender))) if sender == entry.from => self.finish_tx(entry.token).map(|_| None),
            (ReturnOp::TxDone, SlotState::TxDevice { .. }) if record.sender == Some(entry.from) => self.finish_tx(entry.token).map(|_| None),
            (ReturnOp::GiveBack, SlotState::Lent(_)) | (ReturnOp::TxDone, SlotState::TxOwned(_) | SlotState::TxDevice { .. }) => Err(LeaseError::NotBorrower),
            _ => self.wrong_state(index),
        }
    }

    /// Takes back everything `borrower` holds, on the supervisor's request: it closed the
    /// domain's admission and says how far the domain stopped. `next_return` pops the return
    /// ring, which is drained first, so a slot the borrower already gave back is not taken
    /// from whoever has it now. Slots given back in that drain are recycled.
    ///
    /// A slot the device still reads stays until its descriptors complete. An unjoined
    /// borrower's slots, and only those, stay held until it is reclaimed again as joined;
    /// slots a hard-RT session maps stay until [`Self::rt_session_exited`].
    pub fn reclaim(&mut self, borrower: Borrower, stop: BorrowerStop, mut next_return: impl FnMut() -> Option<SlotReturn>) -> Result<Reclaimed, LeaseError> {
        let mut out = Reclaimed::default();
        while let Some(entry) = next_return() {
            // A stale entry names a loan that is over; it moves nothing.
            if let Ok(back) = self.apply_return(entry) {
                out.drained += 1;
                if let Some(token) = back {
                    self.recycle(token)?;
                }
            }
        }
        let entry = self.borrowers.iter_mut().flatten().find(|a| a.borrower == borrower).ok_or(LeaseError::NotBorrower)?;
        entry.standing = match stop {
            BorrowerStop::Unjoined => Standing::Unjoined,
            BorrowerStop::Joined => Standing::Leaving,
        };
        self.sweep(borrower, &mut out);
        Ok(out)
    }

    /// `session` ended and its core reloaded its address space: what it kept mapped is free,
    /// unless its borrower is still unjoined.
    pub fn rt_session_exited(&mut self, session: u32) -> Reclaimed {
        let mut out = Reclaimed::default();
        for at in 0..B {
            let Some(entry) = &mut self.borrowers[at] else { continue };
            if entry.rt_session != Some(session) {
                continue;
            }
            entry.rt_session = None;
            let Admitted { borrower, standing, .. } = *entry;
            if standing == Standing::Live {
                self.sweep_given_up(borrower, &mut out);
            } else {
                self.sweep(borrower, &mut out);
            }
        }
        out
    }

    /// Slots and pins `borrower` gave up that nothing keeps any more.
    fn sweep_given_up(&mut self, borrower: Borrower, out: &mut Reclaimed) {
        for at in 0..P {
            if self.pins[at].is_some_and(|p| p.borrower == borrower && p.done) {
                if self.drop_pin(at) { out.freed += 1 } else { out.held += 1 }
            }
        }
        for index in 0..N {
            if self.records[index].state == SlotState::Held(borrower) {
                if self.release(index, Some(borrower)) { out.freed += 1 } else { out.held += 1 }
            }
        }
    }

    /// Takes every slot and pin of a borrower that no longer runs, and forgets the borrower
    /// once nothing is charged to it.
    fn sweep(&mut self, borrower: Borrower, out: &mut Reclaimed) {
        for pin in self.pins.iter_mut().flatten().filter(|p| p.borrower == borrower) {
            pin.done = true;
        }
        for index in 0..N {
            match self.records[index].state {
                SlotState::Lent(holder) | SlotState::TxOwned(Some(holder)) if holder == borrower => self.records[index].state = SlotState::Held(borrower),
                // Nobody is left to retransmit it; the descriptors still count.
                SlotState::TxDevice { inflight, .. } if self.records[index].sender == Some(borrower) => {
                    self.records[index].state = SlotState::TxDevice { inflight, acked: true };
                    if inflight == 0 && !self.quarantined {
                        self.records[index].state = SlotState::Held(borrower);
                    }
                }
                _ => {}
            }
        }
        self.sweep_given_up(borrower, out);
        out.held += self.records.iter().filter(|r| matches!(r.state, SlotState::TxDevice { .. }) && r.sender == Some(borrower)).count() as u32;
        if !self.may_reach(borrower) {
            // Descriptors in flight need no entry: a joined sender's slot frees with the last.
            for entry in &mut self.borrowers {
                if entry.is_some_and(|a| a.borrower == borrower && a.standing == Standing::Leaving) {
                    *entry = None;
                }
            }
        }
    }

    /// Slots and pins charged to `borrower`: its quota, and what an unjoined one withholds.
    pub fn charged(&self, borrower: Borrower) -> u32 {
        let slots = self.records.iter().filter(|r| match r.state {
            SlotState::Lent(b) | SlotState::TxOwned(Some(b)) | SlotState::Held(b) => b == borrower,
            SlotState::TxDevice { .. } => r.sender == Some(borrower),
            _ => false,
        });
        (slots.count() + self.pins.iter().flatten().filter(|p| p.borrower == borrower).count()) as u32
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
        assert_eq!(lease.produce(4, Generation(3)), Ok(RingSpan { first: 0, count: 4, epoch: 1 }), "a new epoch starts at zero");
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
        assert_eq!(cursors.fence().and_then(|fence| lease.observe(fence)), Ok(0));
        assert_eq!((lease.pending(), lease.free_entries(), cursors.consumed()), (1, 63, 3));
    }

    #[test]
    fn a_retired_generation_gets_no_new_grant() {
        use CachePolicy::Coherent;
        use DmaDirection::Bidirectional;
        let w = window(DmaCoherency::Coherent);
        let mut ledger = DmaLedger::<4>::new();
        let life = DriverLifecycle::new(NIC, 3);
        let active = life.activate(life.probe_passed(life.begin_probe().unwrap()).unwrap()).unwrap();
        let old = active.generation();
        let grant = |ledger: &mut DmaLedger<4>, generation, bus| ledger.grant(NIC, generation, &w, range(bus, 0x1000), Bidirectional, Coherent, 64).map(|l| l.range().bus);
        grant(&mut ledger, old, 0x1000).unwrap();
        // The worker that comes back late, after each way a generation ends.
        assert_eq!(ledger.quarantine(NIC, old), 1);
        let stale = |oldest, presented| Err(DmaError::StaleGeneration { oldest, presented });
        assert_eq!(grant(&mut ledger, old, 0x2000), stale(old.next(), old));
        let reset = life.begin_reset(old, ResetScope::Function).unwrap();
        let new = reset.generation();
        let evidence = ledger.clear_after_reset(&reset, |_| {}).unwrap();
        assert_eq!(grant(&mut ledger, old, 0x2000), stale(new, old), "the evidence stays true");
        assert_eq!(evidence.through(), old);
        assert_eq!(grant(&mut ledger, new, 0x2000), Ok(0x2000));
        assert!(ledger.retire(NIC, new).is_err(), "a lease is out");
        assert_eq!(grant(&mut ledger, new, 0x3000), stale(new.next(), new), "a refused retirement closes the generation too");
        let gpu = ledger.grant(GPU, G1, &w, range(0x9000, 0x1000), Bidirectional, Coherent, 64);
        assert!(gpu.is_ok(), "floors are per device");
    }

    #[test]
    fn leases_and_evidence_belong_to_their_own_ledger() {
        use CachePolicy::Coherent;
        use DmaDirection::Bidirectional;
        let w = window(DmaCoherency::Coherent);
        let (mut a, mut b) = (DmaLedger::<2>::new(), DmaLedger::<2>::new());
        let mut ops = Recorder::default();
        // Same slot, epoch and range in both.
        let in_a = a.grant(NIC, G1, &w, range(0x1000, 0x1000), Bidirectional, Coherent, 64).unwrap();
        let in_b = b.grant(NIC, G1, &w, range(0x1000, 0x1000), Bidirectional, Coherent, 64).unwrap();
        assert_eq!((b.state(&in_a), b.prepare_for_device(&in_a, &mut ops).err()), (None, Some(DmaError::StaleLease)));
        let from_a = a.prepare_for_device(&in_a, &mut ops).unwrap();
        assert_eq!(b.hand_to_device(&in_b, from_a), Err(DmaError::StaleEvidence));
        let (in_a, err) = b.release(in_a).unwrap_err();
        assert_eq!((err, b.state(&in_b)), (DmaError::StaleLease, Some(DmaState::CpuOwned)));
        assert_eq!(a.release(in_a).ok(), Some(range(0x1000, 0x1000)));
    }

    #[test]
    fn two_bus_aliases_of_one_page_have_one_owner() {
        use CachePolicy::NonCoherentWriteBack;
        use DmaDirection::Bidirectional;
        let w = window(DmaCoherency::NonCoherent);
        let mut ledger = DmaLedger::<4>::new();
        let mut grant = |device, bus, phys| ledger.grant_at(device, G1, &w, range(bus, 0x1000), phys, Bidirectional, NonCoherentWriteBack, 64);
        let nic = grant(NIC, 0x10_0000, 0x8000_0000).unwrap();
        assert_eq!(grant(GPU, 0x50_0000, 0x8000_0800).err(), Some(DmaError::Overlap { device: NIC }), "same memory, other bus address");
        assert_eq!(grant(NIC, 0x10_0000, 0x9000_0000).err(), Some(DmaError::Overlap { device: NIC }), "one device's bus address names one page");
        assert!(grant(GPU, 0x10_0000, 0x9000_0000).is_ok(), "another device's address space may reuse it");
        assert_eq!(grant(GPU, 0x60_0000, 0xA000_0010).err(), Some(DmaError::Unaligned { granule: 64 }));
        assert!(matches!(grant(GPU, 0x60_0000, u64::MAX - 63), Err(DmaError::OutsideWindow { .. })));
        // Maintenance runs on the memory, whatever the bus calls it.
        let mut ops = Recorder::default();
        let _evidence = ledger.prepare_for_device(&nic, &mut ops).unwrap();
        assert_eq!(ops.take(), [Op::CleanInvalidate(range(0x8000_0000, 0x1000)), Op::Barrier]);
    }

    #[test]
    fn ring_headers_carry_their_own_epoch_and_never_a_torn_pair() {
        use core::cell::Cell;
        let uma = DmaWindow { bus_base: 0, len: 1 << 32, address_bits: 32, coherency: DmaCoherency::Coherent, isolation: DmaIsolation::IsolatedAddressSpace };
        let gpu = RingParty::Device { device: GPU, generation: G1, window: uma };
        let ring = RingGeometry { base: 0x1000, entry_bytes: 64, entries: 64 };
        let mut lease = PeerRingContract { producer: gpu, consumer: RingParty::Cpu, memory: RingMemory::Unified(uma), ring }.validate().unwrap();
        let old = RingCursors::new();
        old.publish_produced(40);
        assert_eq!(lease.observe(old.fence().unwrap()), Ok(40));

        // The producer is reset: its new header starts at zero, and the old one never counts.
        assert_eq!(lease.rebind(RingSide::Producer, Generation(2)), 40);
        assert_eq!(lease.fence(), RingFence { epoch: 1, produced: 0, consumed: 0 });
        old.publish_produced(60);
        assert_eq!(lease.observe(old.fence().unwrap()), Err(RingError::StaleEpoch { current: 1, presented: 0 }));
        let new = RingCursors::for_epoch(lease.fence().epoch);
        new.publish_produced(3);
        assert_eq!(lease.observe(new.fence().unwrap()), Ok(3), "a new producer counts from zero");

        // A consumer that moves during every read gives no pair; one that settles gives a true one.
        let moved = Cell::new(0);
        let step = |until: u64| if moved.get() < until { moved.set(moved.get() + 1); new.publish_consumed(moved.get()); };
        assert_eq!(new.fence_with(|| step(u64::MAX)), Err(RingError::Retry));
        let settled = new.fence_with(|| step(moved.get().min(5) + u64::from(moved.get() < 5))).unwrap();
        assert_eq!((settled.epoch, settled.consumed), (1, moved.get()));
    }

    const APP: Borrower = Borrower { domain: 1, generation: 1 };
    const NET: Borrower = Borrower { domain: 2, generation: 7 };
    const SLOT: u64 = 0x800;
    type Pool<'g> = LeasePool<'g, Lendable, 8, 4, 3>;

    /// A NIC with a non-coherent region of eight slots at bus 0x10_0000, physical 0x8010_0000.
    struct Nic {
        life: DriverLifecycle,
        ledger: DmaLedger<2>,
        irqs: crate::drv::irq::IrqRegistry<1>,
        ops: Recorder,
    }

    impl Nic {
        fn new() -> (Self, DmaLease) {
            let life = DriverLifecycle::new(NIC, 8);
            let active = life.activate(life.probe_passed(life.begin_probe().unwrap()).unwrap()).unwrap();
            let mut nic = Self { life, ledger: DmaLedger::new(), irqs: crate::drv::irq::IrqRegistry::new(), ops: Recorder::default() };
            let lease = nic.lease(active.generation());
            (nic, lease)
        }

        /// The region's lifetime lease, handed to the device once.
        fn lease(&mut self, generation: Generation) -> DmaLease {
            let lease = self.ledger.grant_at(NIC, generation, &window(DmaCoherency::NonCoherent), range(0x10_0000, 8 * SLOT), 0x8010_0000,
                DmaDirection::Bidirectional, CachePolicy::NonCoherentWriteBack, SLOT).unwrap();
            let evidence = self.ledger.prepare_for_device(&lease, &mut self.ops).unwrap();
            self.ledger.hand_to_device(&lease, evidence).unwrap();
            self.ops.take();
            lease
        }

        /// A function reset, up to the proofs and the new generation's lease.
        fn reset(&mut self) -> (IrqRetired, DmaRetired, DmaLease) {
            let (_, generation) = self.life.state();
            let token = self.life.begin_reset(generation, ResetScope::Function).unwrap();
            let irq = self.irqs.retire_device(NIC, generation).unwrap();
            let dma = self.ledger.clear_after_reset(&token, |_| {}).unwrap();
            let lease = self.lease(token.generation());
            (irq, dma, lease)
        }

        fn open<'g>(&mut self, lease: DmaLease, gate: &'g AdmissionGate) -> Pool<'g> {
            let mut pool = Pool::new(gate);
            pool.open(&self.ledger, lease, SLOT, 8, SLOT).unwrap();
            pool.admit(APP, None).unwrap();
            pool.admit(NET, None).unwrap();
            pool
        }

        fn received(&mut self, pool: &mut Pool<'_>) -> SlotToken {
            let token = pool.arm_rx(&mut self.ops).unwrap();
            pool.rx_complete(token, &mut self.ops).unwrap();
            token
        }
    }

    fn back(from: Borrower, token: SlotToken, op: ReturnOp) -> SlotReturn {
        SlotReturn { from, token, op }
    }

    #[test]
    fn lease_pools_check_their_region_and_sync_one_slot() {
        // CWG 0b1001 is 512 words; zero and reserved values mean the 2 KiB maximum.
        assert_eq!([0x0400_0000u64, 0x0900_0000, 0, 0x0F00_0000].map(writeback_granule), [64, 2048, 2048, 2048]);
        let (mut nic, lease) = Nic::new();
        let gate = AdmissionGate::new();
        let mut pool = Pool::new(&gate);
        assert_eq!(pool.arm_rx(&mut nic.ops), Err(LeaseError::NotOpen));
        let (lease, e) = pool.open(&nic.ledger, lease, SLOT, 7, SLOT).unwrap_err();
        assert_eq!(e, LeaseError::BadGeometry, "the slots are the region");
        let (lease, e) = pool.open(&nic.ledger, lease, SLOT / 2, 16, SLOT / 2).unwrap_err();
        assert_eq!(e, LeaseError::BadGeometry, "more slots than the table");
        let (lease, e) = pool.open(&nic.ledger, lease, SLOT, 8, 2 * SLOT).unwrap_err();
        assert_eq!(e, LeaseError::BadGeometry, "two slots would share a writeback granule");
        let (lease, e) = pool.open(&DmaLedger::<2>::new(), lease, SLOT, 8, SLOT).unwrap_err();
        assert_eq!(e, LeaseError::BadLease, "another ledger's lease");
        pool.open(&nic.ledger, lease, SLOT, 8, SLOT).unwrap();

        // Each handoff maintains one slot of physical memory; the device gets the bus address.
        let first = pool.arm_rx(&mut nic.ops).unwrap();
        let second = pool.arm_rx(&mut nic.ops).unwrap();
        assert_eq!(pool.slot_range(second.slot()), Some(range(0x10_0800, SLOT)));
        nic.ops.take();
        pool.rx_complete(second, &mut nic.ops).unwrap();
        assert_eq!(nic.ops.take(), [Op::Invalidate(range(0x8010_0800, SLOT)), Op::Barrier]);
        assert_eq!((pool.state(first.slot()), pool.state(8)), (Some(SlotState::RxDevice), None));
        assert_eq!(pool.sync_slot(8, DmaDirection::DeviceToHost, Handoff::ToCpu, &mut nic.ops), Err(LeaseError::BadGeometry));
    }

    #[test]
    fn a_received_slot_is_lent_to_one_borrower_at_a_time() {
        let (mut nic, lease) = Nic::new();
        let gate = AdmissionGate::new();
        let mut pool = nic.open(lease, &gate);
        let rx = nic.received(&mut pool);
        assert_eq!(pool.lend(rx, Borrower { generation: 2, ..APP }), Err(LeaseError::NotBorrower));
        let loan = pool.lend(rx, APP).unwrap();
        assert_eq!(pool.recycle(rx), Err(LeaseError::StaleToken), "the owner's token ended with the loan");
        assert_eq!(pool.apply_return(back(NET, loan, ReturnOp::GiveBack)), Err(LeaseError::NotBorrower));
        assert_eq!((pool.state(loan.slot()), pool.charged(APP)), (Some(SlotState::Lent(APP)), 1));
        let mine = pool.apply_return(back(APP, loan, ReturnOp::GiveBack)).unwrap().unwrap();
        assert_eq!(pool.apply_return(back(APP, loan, ReturnOp::GiveBack)), Err(LeaseError::StaleToken), "a loan is returned once");
        assert!(mine.loan_serial() > loan.loan_serial());
        pool.recycle(mine).unwrap();
        assert_eq!(pool.state(loan.slot()), Some(SlotState::Free));
        for _ in 0..8 { let _ = pool.arm_rx(&mut nic.ops).unwrap(); }
        assert_eq!(pool.arm_rx(&mut nic.ops), Err(LeaseError::NoFreeSlot));
    }

    #[test]
    fn a_transmit_slot_is_free_only_acknowledged_and_out_of_the_ring() {
        let (mut nic, lease) = Nic::new();
        let gate = AdmissionGate::new();
        let mut pool = nic.open(lease, &gate);
        let tx = pool.claim_tx(APP).unwrap();
        let slot = tx.slot();
        nic.ops.take();
        let first = pool.submit_tx(tx, 1, &mut nic.ops).unwrap();
        assert_eq!(nic.ops.take(), [Op::Clean(range(0x8010_0000, SLOT)), Op::Barrier]);
        // Retransmitted while the first copy is still in the ring, then acknowledged.
        let again = pool.submit_tx(tx, 2, &mut nic.ops).unwrap();
        assert_eq!(pool.apply_return(back(NET, tx, ReturnOp::TxDone)), Err(LeaseError::NotBorrower));
        assert_eq!(pool.apply_return(back(APP, tx, ReturnOp::TxDone)), Ok(None));
        assert_eq!(pool.state(slot), Some(SlotState::TxDevice { inflight: 3, acked: true }));
        assert_eq!(pool.submit_tx(tx, 1, &mut nic.ops).err(), Some(LeaseError::WrongState { state: SlotState::TxDevice { inflight: 3, acked: true } }));
        assert_eq!(pool.complete_tx(first, 1), Ok(false), "a retransmission still points at it");
        assert_eq!(pool.complete_tx(again, 3), Err(LeaseError::BadCompletion));
        assert_eq!(pool.complete_tx(again, 2), Ok(true));
        assert_eq!((pool.state(slot), pool.complete_tx(again, 1)), (Some(SlotState::Free), Err(LeaseError::StaleToken)));

        // The other order: every descriptor done, but the peer may still ask for the bytes.
        let tx = pool.claim_tx(APP).unwrap();
        let post = pool.submit_tx(tx, 1, &mut nic.ops).unwrap();
        assert_eq!(pool.complete_tx(post, 1), Ok(false));
        assert_eq!(pool.state(slot), Some(SlotState::TxDevice { inflight: 0, acked: false }));
        assert_eq!(pool.finish_tx(tx), Ok(true));
    }

    #[test]
    fn reclaiming_one_reader_leaves_the_others_reading() {
        let (mut nic, lease) = Nic::new();
        let gate = AdmissionGate::new();
        let mut pool = nic.open(lease, &gate);
        let frame = nic.received(&mut pool);
        assert_eq!(pool.freeze(frame, &[APP, APP]), Err(LeaseError::AlreadyPinned));
        assert_eq!(pool.state(frame.slot()), Some(SlotState::Driver), "a refused freeze pins nobody");
        pool.freeze(frame, &[APP, NET]).unwrap();
        let other = nic.received(&mut pool);
        pool.freeze(other, &[APP]).unwrap();
        // The same domain's next lifetime is not the one reclaimed.
        assert_eq!(pool.reclaim(Borrower { generation: 2, ..APP }, BorrowerStop::Joined, || None), Err(LeaseError::NotBorrower));
        assert_eq!(pool.reclaim(APP, BorrowerStop::Joined, || None), Ok(Reclaimed { drained: 0, freed: 2, held: 0 }));
        assert_eq!(pool.state(frame.slot()), Some(SlotState::Frozen { readers: 1 }), "the other reader's pin stands");
        assert_eq!(pool.state(other.slot()), Some(SlotState::Free));
        assert_eq!(pool.apply_return(back(APP, frame, ReturnOp::Unpin)), Err(LeaseError::NotBorrower), "a dead reader's late return");
        assert_eq!(pool.apply_return(back(NET, frame, ReturnOp::Unpin)), Ok(None));
        assert_eq!(pool.state(frame.slot()), Some(SlotState::Free));
        // A request of the reclaimed lifetime gets nothing; the next lifetime is admitted.
        assert_eq!(pool.claim_tx(APP), Err(LeaseError::NotBorrower));
        assert_eq!(pool.admit(Borrower { generation: 2, ..APP }, None), Ok(()));
    }

    #[test]
    fn reclaim_drains_the_return_ring_before_it_sweeps() {
        let (mut nic, lease) = Nic::new();
        let gate = AdmissionGate::new();
        let mut pool = nic.open(lease, &gate);
        let returned = nic.received(&mut pool);
        let returned = pool.lend(returned, APP).unwrap();
        let kept = nic.received(&mut pool);
        let kept = pool.lend(kept, APP).unwrap();
        let theirs = nic.received(&mut pool);
        let theirs = pool.lend(theirs, NET).unwrap();
        // Returned just before the domain died, twice, along with another domain's return.
        let mut ring = [back(APP, returned, ReturnOp::GiveBack), back(APP, returned, ReturnOp::GiveBack), back(NET, theirs, ReturnOp::GiveBack)].into_iter();
        assert_eq!(pool.reclaim(APP, BorrowerStop::Joined, || ring.next()), Ok(Reclaimed { drained: 2, freed: 1, held: 0 }));
        assert!([returned, kept, theirs].iter().all(|t| pool.state(t.slot()) == Some(SlotState::Free)));
        // Every slot is on the free list exactly once.
        let mut seen: Vec<u16> = (0..8).map(|_| pool.arm_rx(&mut nic.ops).unwrap().slot()).collect();
        seen.sort_unstable();
        assert_eq!(seen, [0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(pool.arm_rx(&mut nic.ops), Err(LeaseError::NoFreeSlot));
    }

    #[test]
    fn a_stuck_borrower_withholds_its_own_slots_only() {
        let (mut nic, lease) = Nic::new();
        let gate = AdmissionGate::new();
        let mut pool = nic.open(lease, &gate);
        let (a, b) = (nic.received(&mut pool), nic.received(&mut pool));
        let stuck = pool.lend(a, APP).unwrap();
        pool.freeze(b, &[APP, NET]).unwrap();
        let tx = pool.claim_tx(APP).unwrap();
        let post = pool.submit_tx(tx, 1, &mut nic.ops).unwrap();
        assert_eq!(pool.reclaim(APP, BorrowerStop::Unjoined, || None), Ok(Reclaimed { drained: 0, freed: 0, held: 3 }));
        assert_eq!((pool.state(stuck.slot()), pool.charged(APP)), (Some(SlotState::Held(APP)), 3));
        assert_eq!(pool.complete_tx(post, 1), Ok(false), "it may still write the bytes");
        assert_eq!(pool.apply_return(back(NET, b, ReturnOp::Unpin)), Ok(None));
        assert_eq!(pool.state(b.slot()), Some(SlotState::Frozen { readers: 0 }), "it may still read the frame");
        assert_eq!(pool.admit(Borrower { generation: 2, ..APP }, None), Err(LeaseError::AlreadyBorrower));
        // Everyone else carries on.
        let rx = nic.received(&mut pool);
        let loan = pool.lend(rx, NET).unwrap();
        assert!(pool.apply_return(back(NET, loan, ReturnOp::GiveBack)).unwrap().is_some());
        // Joined at last.
        assert_eq!(pool.reclaim(APP, BorrowerStop::Joined, || None), Ok(Reclaimed { drained: 0, freed: 3, held: 0 }));
        assert_eq!((pool.charged(APP), pool.state(b.slot())), (0, Some(SlotState::Free)));
    }

    #[test]
    fn hard_rt_mappings_hold_their_slots_until_the_session_exits() {
        const RT: Borrower = Borrower { domain: 3, generation: 1 };
        let (mut nic, lease) = Nic::new();
        let gate = AdmissionGate::new();
        let mut pool = nic.open(lease, &gate);
        pool.admit(RT, Some(5)).unwrap();
        let (a, b, c) = (nic.received(&mut pool), nic.received(&mut pool), nic.received(&mut pool));
        let returned = pool.lend(a, RT).unwrap();
        let kept = pool.lend(b, RT).unwrap();
        pool.freeze(c, &[RT, NET]).unwrap();
        assert_eq!(pool.apply_return(back(RT, returned, ReturnOp::GiveBack)), Ok(None), "still mapped on the session's core");
        assert_eq!(pool.state(returned.slot()), Some(SlotState::Held(RT)));
        assert_eq!(pool.reclaim(RT, BorrowerStop::Joined, || None), Ok(Reclaimed { drained: 0, freed: 0, held: 3 }));
        assert_eq!(pool.rt_session_exited(4), Reclaimed::default(), "another session");
        assert_eq!(pool.rt_session_exited(5), Reclaimed { drained: 0, freed: 3, held: 0 });
        assert_eq!((pool.state(kept.slot()), pool.state(c.slot())), (Some(SlotState::Free), Some(SlotState::Frozen { readers: 1 })));
        assert_eq!(pool.admit(RT, None), Ok(()), "nothing is charged to it any more");
    }

    #[test]
    fn a_reset_closes_admission_before_it_moves_a_slot() {
        let (mut nic, lease) = Nic::new();
        let gate = AdmissionGate::new();
        let mut pool = nic.open(lease, &gate);
        let posted = pool.arm_rx(&mut nic.ops).unwrap();
        let rx = nic.received(&mut pool);
        let loan = pool.lend(rx, APP).unwrap();
        let tx = pool.claim_tx(APP).unwrap();
        let post = pool.submit_tx(tx, 1, &mut nic.ops).unwrap();
        let acked = pool.claim_tx(NET).unwrap();
        let _ = pool.submit_tx(acked, 1, &mut nic.ops).unwrap();
        assert!(!pool.acknowledge_stop(), "nobody asked");

        // The device never confirmed its stop: the whole pool is quarantined.
        pool.quarantine_device();
        assert!((0..8).all(|slot| pool.state(slot) == Some(SlotState::Quarantined)));
        assert_eq!((pool.arm_rx(&mut nic.ops), pool.claim_tx(APP)), (Err(LeaseError::Closed), Err(LeaseError::Closed)));
        assert_eq!(pool.complete_tx(post, 1), Err(LeaseError::BadCompletion), "nothing it reports counts");
        assert_eq!(pool.apply_return(back(NET, acked, ReturnOp::TxDone)), Ok(None), "an acknowledgement is kept");

        // The proofs are not enough while the owner may still ring a doorbell.
        let (irq, dma, lease) = nic.reset();
        let (lease, e) = pool.reopen(&irq, &dma, &nic.ledger, lease, SLOT).unwrap_err();
        assert_eq!(e, LeaseError::WrongEvidence);
        assert!(pool.acknowledge_stop() && gate.is_stopped());
        let short = DmaRetired::new(NIC, Generation::ZERO);
        let (lease, e) = pool.reopen(&irq, &short, &nic.ledger, lease, SLOT).unwrap_err();
        assert_eq!((e, pool.state(0)), (LeaseError::WrongEvidence, Some(SlotState::Quarantined)));
        pool.reopen(&irq, &dma, &nic.ledger, lease, SLOT).unwrap();

        assert_eq!((pool.incarnation(), gate.is_open()), (2, true));
        assert_eq!((pool.state(posted.slot()), pool.state(acked.slot())), (Some(SlotState::Free), Some(SlotState::Free)));
        assert_eq!(pool.rx_complete(posted, &mut nic.ops), Err(LeaseError::StaleToken), "a completion of the old ring");
        // CPU loans outlive the reset, and unacknowledged bytes can be sent again.
        assert!(pool.apply_return(back(APP, loan, ReturnOp::GiveBack)).unwrap().is_some());
        let again = pool.submit_tx(tx, 1, &mut nic.ops).unwrap();
        assert_eq!(pool.complete_tx(post, 1), Err(LeaseError::BadCompletion), "posted to the old ring");
        assert_eq!((pool.finish_tx(tx), pool.complete_tx(again, 1)), (Ok(false), Ok(true)));
    }

    #[test]
    fn the_kernel_reserve_outlives_a_hung_borrower() {
        // `KernelReserve` has no `admit`, `lend`, `freeze` or `claim_tx` to call.
        let (mut app_nic, app_lease) = Nic::new();
        let (mut nic, lease) = Nic::new();
        let (app_gate, gate) = (AdmissionGate::new(), AdmissionGate::new());
        let mut lent = app_nic.open(app_lease, &app_gate);
        let mut reserve = LeasePool::<KernelReserve, 8, 1, 1>::new(&gate);
        reserve.open(&nic.ledger, lease, SLOT, 8, SLOT).unwrap();
        for _ in 0..8 { let _ = lent.claim_tx(APP).unwrap(); }
        assert_eq!(lent.reclaim(APP, BorrowerStop::Unjoined, || None).map(|r| r.held), Ok(8));
        assert_eq!(lent.arm_rx(&mut app_nic.ops), Err(LeaseError::NoFreeSlot));

        let rx = reserve.arm_rx(&mut nic.ops).unwrap();
        reserve.rx_complete(rx, &mut nic.ops).unwrap();
        reserve.recycle(rx).unwrap();
        let tx = reserve.claim_tx_kernel().unwrap();
        let post = reserve.submit_tx(tx, 1, &mut nic.ops).unwrap();
        assert_eq!((reserve.finish_tx(tx), reserve.complete_tx(post, 1)), (Ok(false), Ok(true)));
        assert_eq!(reserve.close().err(), Some(LeaseError::InUse), "the owner has not stopped");
        gate.close();
        assert!(reserve.acknowledge_stop());
        let lease = reserve.close().unwrap();
        assert_eq!(nic.ledger.state(&lease), Some(DmaState::DeviceOwned));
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
