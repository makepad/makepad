//! What a device is granted before its driver runs, and the checks that run before any probe.
//!
//! Discovery (ACPI, PCI, DTB, ADT, VirtIO) normalises each device into a [`DeviceDesc`]: its
//! register windows, interrupt sources, device-visible DMA window, power domains and how it
//! makes progress. [`validate_topology`] rejects overflowing or overlapping exclusive grants,
//! doubly claimed exclusive interrupts, unknown DMA reach, undeclared progress and cyclic
//! mandatory dependencies, and returns the order in which the devices may probe (providers
//! first). It runs once per discovery pass, cold, with no allocation.
//!
//! Every device declares how it makes progress ([`ProgressContract`]): by interrupt, by a
//! declared poll with a native reason, a measured CPU cost and a maximum service interval, or
//! synchronously. [`idle_census`] lists what still wakes an idle machine.
#![forbid(unsafe_code)]

pub use super::deadline::{DeviceId, Generation};

impl Generation {
    pub const ZERO: Self = Self(0);

    /// The generation after this one: a reset or a re-probe.
    pub const fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PowerDomainId(pub u32);

/// The width one register access uses. `Bits64` is a single 64-bit access, never two halves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessWidth {
    Bits8,
    Bits16,
    Bits32,
    Bits64,
}

impl AccessWidth {
    pub const fn bytes(self) -> u64 {
        match self {
            Self::Bits8 => 1,
            Self::Bits16 => 2,
            Self::Bits32 => 4,
            Self::Bits64 => 8,
        }
    }
}

/// Whether a physical range or line may be granted to more than one device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sharing {
    Exclusive,
    Shared,
}

/// One register window in physical address space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MmioRegion {
    pub base: u64,
    pub len: u64,
    pub width: AccessWidth,
    pub sharing: Sharing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionFault {
    Empty,
    Overflow,
    /// `base` or `len` is not a multiple of the access width.
    Unaligned,
}

impl MmioRegion {
    /// One past the last byte, or `None` when the window wraps the address space.
    pub const fn end(&self) -> Option<u64> {
        self.base.checked_add(self.len)
    }

    pub fn validate(&self) -> Result<(), RegionFault> {
        if self.len == 0 {
            return Err(RegionFault::Empty);
        }
        if self.end().is_none() {
            return Err(RegionFault::Overflow);
        }
        let width = self.width.bytes();
        if self.base % width != 0 || self.len % width != 0 {
            return Err(RegionFault::Unaligned);
        }
        Ok(())
    }

    /// Whether the two windows share a byte. Both must already be valid.
    pub fn overlaps(&self, other: &MmioRegion) -> bool {
        self.base < other.base.saturating_add(other.len) && other.base < self.base.saturating_add(self.len)
    }
}

/// How a source signals. The controller implementation owns the acknowledgement it implies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    Edge,
    Level,
    /// MSI or MSI-X: a message write, acknowledged at the local controller.
    Message,
    /// Apple AIC style: reading the event masks the source until it is re-enabled.
    AutoMaskedEvent,
}

/// One interrupt source as its controller names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IrqSpec {
    /// The controller instance (GIC, AIC, IOAPIC, MSI domain).
    pub controller: u16,
    /// The controller's native source number.
    pub source: u32,
    pub trigger: Trigger,
    pub sharing: Sharing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmaCoherency {
    /// The interconnect snoops CPU caches: no maintenance, only publication ordering.
    Coherent,
    /// CPU caches must be cleaned before the device reads and invalidated before the CPU does.
    NonCoherent,
}

/// What contains the device's DMA. Independent of CPU and GPU virtual addressing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmaIsolation {
    /// Identity mapped; trusted only because the workload or machine is.
    IdentityTrusted,
    /// Translated, but the translation is shared with other devices.
    TranslatedShared,
    IsolatedRequester,
    IsolatedStream,
    IsolatedAddressSpace,
    /// The DMA topology is unknown. Such a device gets no DMA grant.
    Unverified,
}

/// The device-visible addresses a device may be given, and how its memory traffic behaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmaWindow {
    pub bus_base: u64,
    pub len: u64,
    /// The device's address width: 32 for a DMA32 device.
    pub address_bits: u8,
    pub coherency: DmaCoherency,
    pub isolation: DmaIsolation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowFault {
    Empty,
    Overflow,
    BadAddressBits,
    /// The window reaches past what the device can address.
    BeyondAddressBits,
    UnverifiedTopology,
}

impl DmaWindow {
    pub fn validate(&self) -> Result<(), WindowFault> {
        if self.len == 0 {
            return Err(WindowFault::Empty);
        }
        if !(1..=64).contains(&self.address_bits) {
            return Err(WindowFault::BadAddressBits);
        }
        let end = self.bus_base.checked_add(self.len).ok_or(WindowFault::Overflow)?;
        if self.address_bits < 64 && end > 1u64 << self.address_bits {
            return Err(WindowFault::BeyondAddressBits);
        }
        if self.isolation == DmaIsolation::Unverified {
            return Err(WindowFault::UnverifiedTopology);
        }
        Ok(())
    }

    /// Whether `[bus, bus + len)` lies inside the window. An empty range never does.
    pub fn contains(&self, bus: u64, len: u64) -> bool {
        let (Some(end), Some(window_end)) = (bus.checked_add(len), self.bus_base.checked_add(self.len)) else {
            return false;
        };
        len != 0 && bus >= self.bus_base && end <= window_end
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DependencyKind {
    /// The dependent cannot probe before the provider is active. Cycles are rejected.
    Mandatory,
    /// The dependent works without the provider. Ignored for ordering and cycles.
    Optional,
}

/// `dependent` needs `provider` (a clock controller, an IOMMU, a firmware endpoint, a bus).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DependencyEdge {
    pub dependent: DeviceId,
    pub provider: DeviceId,
    pub kind: DependencyKind,
}

/// Why a device is serviced by polling instead of an interrupt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollReason {
    /// The device raises nothing this platform can route.
    NoInterruptLine,
    /// A route exists but is not qualified on this board yet.
    UnqualifiedRoute,
    /// The hardware itself needs periodic service (a FIFO with no threshold interrupt).
    HardwareMandated,
    /// Bounded active polling under a measured CPU reservation beats interrupt latency.
    LatencyReservation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdlePolling {
    StopsWhenIdle,
    ContinuesWhenIdle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpuCost {
    /// Nobody measured it. A contract that says so is rejected, not trusted.
    Unmeasured,
    /// Measured share of one CPU, in parts per million.
    Measured { ppm: u32 },
}

/// A declared poll: why, how often, what it costs, and the longest gap between services.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PollingContract {
    pub reason: PollReason,
    pub interval_ns: u64,
    pub max_service_ns: u64,
    pub cost: CpuCost,
    pub idle: IdlePolling,
}

/// How a device's work completes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgressContract {
    /// Completions wake the owner through `irqs[irq]`, serviced within `max_service_ns`.
    Interrupt { irq: u8, max_service_ns: u64 },
    /// An interrupt wakes the owner; under measured load it may poll instead.
    Adaptive { irq: u8, max_service_ns: u64, poll: PollingContract },
    /// No usable interrupt: the device is serviced by a declared poll.
    Polling(PollingContract),
    /// Nothing completes asynchronously: every operation ends inside its deadline-bearing call.
    Synchronous,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgressFault {
    /// The contract names an interrupt the device was not granted.
    MissingInterrupt { irq: u8 },
    ZeroServiceDeadline,
    ZeroInterval,
    /// A service deadline shorter than the poll interval cannot be met.
    ServiceBelowInterval,
    UnmeasuredPolling,
    /// "No interrupt line", yet the device was granted one.
    PollingDespiteInterrupt,
    /// Latency polling buys speed under load; it never runs on an idle machine.
    LatencyPollingWhileIdle,
    /// Adaptive polling is a latency optimisation and must say so.
    AdaptiveWithoutReservation,
}

impl PollingContract {
    fn validate(&self, has_irq: bool) -> Result<(), ProgressFault> {
        if self.interval_ns == 0 {
            return Err(ProgressFault::ZeroInterval);
        }
        if self.max_service_ns < self.interval_ns {
            return Err(ProgressFault::ServiceBelowInterval);
        }
        if self.cost == CpuCost::Unmeasured {
            return Err(ProgressFault::UnmeasuredPolling);
        }
        if self.reason == PollReason::NoInterruptLine && has_irq {
            return Err(ProgressFault::PollingDespiteInterrupt);
        }
        if self.reason == PollReason::LatencyReservation && self.idle == IdlePolling::ContinuesWhenIdle {
            return Err(ProgressFault::LatencyPollingWhileIdle);
        }
        Ok(())
    }

    /// Wakeups per second this poll costs an idle machine.
    pub const fn idle_wakeups_per_s(&self) -> u64 {
        match self.idle {
            IdlePolling::StopsWhenIdle => 0,
            IdlePolling::ContinuesWhenIdle if self.interval_ns == 0 => u64::MAX,
            IdlePolling::ContinuesWhenIdle => 1_000_000_000u64.div_ceil(self.interval_ns),
        }
    }
}

impl ProgressContract {
    /// Checks the contract against the interrupts the device was granted.
    pub fn validate(&self, irqs: &[IrqSpec]) -> Result<(), ProgressFault> {
        let check_irq = |irq: u8, max_service_ns: u64| {
            if usize::from(irq) >= irqs.len() {
                Err(ProgressFault::MissingInterrupt { irq })
            } else if max_service_ns == 0 {
                Err(ProgressFault::ZeroServiceDeadline)
            } else {
                Ok(())
            }
        };
        match *self {
            Self::Interrupt { irq, max_service_ns } => check_irq(irq, max_service_ns),
            Self::Adaptive { irq, max_service_ns, poll } => {
                check_irq(irq, max_service_ns)?;
                if poll.reason != PollReason::LatencyReservation {
                    return Err(ProgressFault::AdaptiveWithoutReservation);
                }
                poll.validate(true)
            }
            Self::Polling(poll) => poll.validate(!irqs.is_empty()),
            Self::Synchronous => Ok(()),
        }
    }

    /// The poll still running when the machine is idle, if any.
    pub const fn idle_poll(&self) -> Option<&PollingContract> {
        match self {
            Self::Polling(poll) | Self::Adaptive { poll, .. } if matches!(poll.idle, IdlePolling::ContinuesWhenIdle) => Some(poll),
            _ => None,
        }
    }
}

/// One discovered device and everything it is granted.
#[derive(Clone, Copy, Debug)]
pub struct DeviceDesc<'a> {
    pub id: DeviceId,
    /// The bus or controller it sits behind: an implicit mandatory dependency.
    pub parent: Option<DeviceId>,
    pub mmio: &'a [MmioRegion],
    pub irqs: &'a [IrqSpec],
    pub dma: Option<DmaWindow>,
    pub power: &'a [PowerDomainId],
    pub progress: ProgressContract,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopologyError {
    TooManyDevices { count: usize, capacity: usize },
    DuplicateDevice(DeviceId),
    Mmio { device: DeviceId, index: usize, fault: RegionFault },
    /// Two windows overlap and at least one of them is exclusive (`a` may equal `b`).
    MmioOverlap { a: DeviceId, b: DeviceId },
    /// One source is claimed twice and one claim is exclusive, or a shared line is not level.
    IrqConflict { a: DeviceId, b: DeviceId, controller: u16, source: u32 },
    Dma { device: DeviceId, fault: WindowFault },
    Progress { device: DeviceId, fault: ProgressFault },
    UnknownDependency { dependent: DeviceId, provider: DeviceId },
    SelfDependency(DeviceId),
    /// The device is part of, or waits behind, a cycle of mandatory dependencies.
    Cycle { device: DeviceId },
}

/// Indices into the validated device slice, providers before their dependents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProbeOrder<const N: usize> {
    order: [u16; N],
    len: usize,
}

impl<const N: usize> ProbeOrder<N> {
    pub fn as_slice(&self) -> &[u16] {
        &self.order[..self.len]
    }
}

fn index_of(devices: &[DeviceDesc<'_>], id: DeviceId) -> Option<usize> {
    devices.iter().position(|d| d.id == id)
}

/// The mandatory `(dependent, provider)` index pairs: declared edges and bus parents.
fn mandatory_edges<'a>(
    devices: &'a [DeviceDesc<'a>],
    edges: &'a [DependencyEdge],
) -> impl Iterator<Item = Result<(usize, usize), TopologyError>> + 'a {
    let declared = edges.iter().filter(|e| e.kind == DependencyKind::Mandatory).map(|e| (e.dependent, e.provider));
    let parents = devices.iter().filter_map(|d| d.parent.map(|p| (d.id, p)));
    declared.chain(parents).map(move |(dependent, provider)| {
        if dependent == provider {
            return Err(TopologyError::SelfDependency(dependent));
        }
        match (index_of(devices, dependent), index_of(devices, provider)) {
            (Some(d), Some(p)) => Ok((d, p)),
            _ => Err(TopologyError::UnknownDependency { dependent, provider }),
        }
    })
}

fn validate_grants(devices: &[DeviceDesc<'_>]) -> Result<(), TopologyError> {
    for (i, dev) in devices.iter().enumerate() {
        if devices[..i].iter().any(|d| d.id == dev.id) {
            return Err(TopologyError::DuplicateDevice(dev.id));
        }
        for (index, region) in dev.mmio.iter().enumerate() {
            region.validate().map_err(|fault| TopologyError::Mmio { device: dev.id, index, fault })?;
        }
        if let Some(window) = dev.dma {
            window.validate().map_err(|fault| TopologyError::Dma { device: dev.id, fault })?;
        }
        dev.progress.validate(dev.irqs).map_err(|fault| TopologyError::Progress { device: dev.id, fault })?;
    }
    // Every pair of grants, across devices and within one: cold, once per discovery pass.
    for (i, a) in devices.iter().enumerate() {
        for b in &devices[i..] {
            let same = core::ptr::eq(a, b);
            for (ra_index, ra) in a.mmio.iter().enumerate() {
                let others = if same { &b.mmio[ra_index + 1..] } else { b.mmio };
                if others.iter().any(|rb| ra.overlaps(rb) && (ra.sharing == Sharing::Exclusive || rb.sharing == Sharing::Exclusive)) {
                    return Err(TopologyError::MmioOverlap { a: a.id, b: b.id });
                }
            }
            for (ia_index, ia) in a.irqs.iter().enumerate() {
                let others = if same { &b.irqs[ia_index + 1..] } else { b.irqs };
                let clash = |ib: &IrqSpec| {
                    ia.controller == ib.controller
                        && ia.source == ib.source
                        && (ia.sharing == Sharing::Exclusive
                            || ib.sharing == Sharing::Exclusive
                            || ia.trigger != Trigger::Level
                            || ib.trigger != Trigger::Level)
                };
                if others.iter().any(clash) {
                    return Err(TopologyError::IrqConflict { a: a.id, b: b.id, controller: ia.controller, source: ia.source });
                }
            }
        }
    }
    Ok(())
}

/// Validates every grant and dependency, and orders the devices providers-first.
///
/// Ties break by slice index, so the same discovery gives the same order on every boot.
pub fn validate_topology<const N: usize>(
    devices: &[DeviceDesc<'_>],
    edges: &[DependencyEdge],
) -> Result<ProbeOrder<N>, TopologyError> {
    if devices.len() > N || N > usize::from(u16::MAX) {
        return Err(TopologyError::TooManyDevices { count: devices.len(), capacity: N.min(usize::from(u16::MAX)) });
    }
    validate_grants(devices)?;
    let mut waiting = [0u32; N];
    for edge in mandatory_edges(devices, edges) {
        let (dependent, _) = edge?;
        waiting[dependent] += 1;
    }
    let mut placed = [false; N];
    let mut order = ProbeOrder { order: [0; N], len: 0 };
    while order.len < devices.len() {
        let Some(next) = (0..devices.len()).find(|&i| !placed[i] && waiting[i] == 0) else {
            let stuck = (0..devices.len()).find(|&i| !placed[i]).unwrap_or(0);
            return Err(TopologyError::Cycle { device: devices[stuck].id });
        };
        placed[next] = true;
        order.order[order.len] = next as u16;
        order.len += 1;
        for (dependent, provider) in mandatory_edges(devices, edges).flatten() {
            if provider == next {
                waiting[dependent] -= 1;
            }
        }
    }
    Ok(order)
}

/// What still wakes the machine when nothing is happening.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdleCensus {
    pub interrupt_driven: usize,
    pub synchronous: usize,
    /// Devices whose declared poll keeps running while idle.
    pub idle_pollers: usize,
    pub idle_wakeups_per_s: u64,
    /// Total measured idle polling cost, parts per million of one CPU.
    pub idle_cpu_ppm: u64,
}

/// Counts idle wake sources over validated devices. Each counted poller has a reason, a
/// measured cost and a service interval, so nothing in the census is unexplained.
pub fn idle_census(devices: &[DeviceDesc<'_>]) -> IdleCensus {
    let mut census = IdleCensus::default();
    for dev in devices {
        match dev.progress {
            ProgressContract::Interrupt { .. } | ProgressContract::Adaptive { .. } => census.interrupt_driven += 1,
            ProgressContract::Synchronous => census.synchronous += 1,
            ProgressContract::Polling(_) => {}
        }
        if let Some(poll) = dev.progress.idle_poll() {
            census.idle_pollers += 1;
            census.idle_wakeups_per_s += poll.idle_wakeups_per_s();
            if let CpuCost::Measured { ppm } = poll.cost {
                census.idle_cpu_ppm += u64::from(ppm);
            }
        }
    }
    census
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    fn region(base: u64, len: u64, sharing: Sharing) -> MmioRegion {
        MmioRegion { base, len, width: AccessWidth::Bits32, sharing }
    }

    fn irq(source: u32, trigger: Trigger, sharing: Sharing) -> IrqSpec {
        IrqSpec { controller: 0, source, trigger, sharing }
    }

    fn dev<'a>(id: u32, mmio: &'a [MmioRegion], irqs: &'a [IrqSpec]) -> DeviceDesc<'a> {
        let progress = if irqs.is_empty() { ProgressContract::Synchronous } else { ProgressContract::Interrupt { irq: 0, max_service_ns: MS } };
        DeviceDesc { id: DeviceId(id), parent: None, mmio, irqs, dma: None, power: &[], progress }
    }

    fn poll(reason: PollReason, idle: IdlePolling) -> PollingContract {
        PollingContract { reason, interval_ns: 4 * MS, max_service_ns: 8 * MS, cost: CpuCost::Measured { ppm: 120 }, idle }
    }

    #[test]
    fn grants_reject_overflow_overlap_and_double_claims() {
        let a = [region(0x1000, 0x1000, Sharing::Exclusive)];
        let b = [region(0x1800, 0x100, Sharing::Shared)];
        let c = [region(0x2000, 0x1000, Sharing::Exclusive)];
        assert_eq!(validate_topology::<4>(&[dev(1, &a, &[]), dev(2, &c, &[])], &[]).map(|o| o.len), Ok(2), "adjacent windows do not overlap");
        assert_eq!(validate_topology::<4>(&[dev(1, &a, &[]), dev(2, &b, &[])], &[]), Err(TopologyError::MmioOverlap { a: DeviceId(1), b: DeviceId(2) }), "shared overlapping exclusive");
        let shared = [region(0x1800, 0x100, Sharing::Shared)];
        assert!(validate_topology::<4>(&[dev(1, &b, &[]), dev(2, &shared, &[])], &[]).is_ok(), "two shared grants may overlap");
        let twice = [region(0x1000, 0x100, Sharing::Exclusive), region(0x10f0, 0x100, Sharing::Exclusive)];
        assert_eq!(validate_topology::<4>(&[dev(7, &twice, &[])], &[]), Err(TopologyError::MmioOverlap { a: DeviceId(7), b: DeviceId(7) }), "within one device too");
        let wraps = [region(u64::MAX - 3, 8, Sharing::Exclusive)];
        assert_eq!(validate_topology::<4>(&[dev(1, &wraps, &[])], &[]), Err(TopologyError::Mmio { device: DeviceId(1), index: 0, fault: RegionFault::Overflow }));
        let odd = [MmioRegion { base: 0x1004, len: 0x10, width: AccessWidth::Bits64, sharing: Sharing::Exclusive }];
        assert_eq!(odd[0].validate(), Err(RegionFault::Unaligned), "a 64-bit window starts on 8 bytes");
        assert_eq!(validate_topology::<4>(&[dev(1, &a, &[]), dev(1, &c, &[])], &[]), Err(TopologyError::DuplicateDevice(DeviceId(1))));
        assert_eq!(validate_topology::<1>(&[dev(1, &a, &[]), dev(2, &c, &[])], &[]), Err(TopologyError::TooManyDevices { count: 2, capacity: 1 }));

        let edge = [irq(33, Trigger::Edge, Sharing::Exclusive)];
        let level = [irq(33, Trigger::Level, Sharing::Shared)];
        let msi = [irq(34, Trigger::Message, Sharing::Exclusive)];
        assert!(validate_topology::<4>(&[dev(1, &a, &level), dev(2, &c, &level)], &[]).is_ok(), "a shared level line");
        assert_eq!(validate_topology::<4>(&[dev(1, &a, &edge), dev(2, &c, &level)], &[]),
            Err(TopologyError::IrqConflict { a: DeviceId(1), b: DeviceId(2), controller: 0, source: 33 }));
        assert!(validate_topology::<4>(&[dev(1, &a, &edge), dev(2, &c, &msi)], &[]).is_ok());
        let shared_edge = [irq(40, Trigger::Edge, Sharing::Shared)];
        assert!(validate_topology::<4>(&[dev(1, &a, &shared_edge), dev(2, &c, &shared_edge)], &[]).is_err(), "edges cannot share a line");
    }

    #[test]
    fn dma_windows_must_be_reachable_and_known() {
        let dma32 = DmaWindow { bus_base: 0, len: 1 << 32, address_bits: 32, coherency: DmaCoherency::NonCoherent, isolation: DmaIsolation::IsolatedStream };
        assert_eq!(dma32.validate(), Ok(()));
        assert!(dma32.contains(0xFFFF_F000, 0x1000) && !dma32.contains(0xFFFF_F000, 0x1001) && !dma32.contains(0x1000, 0));
        assert_eq!(DmaWindow { len: (1 << 32) + 1, ..dma32 }.validate(), Err(WindowFault::BeyondAddressBits));
        assert_eq!(DmaWindow { isolation: DmaIsolation::Unverified, ..dma32 }.validate(), Err(WindowFault::UnverifiedTopology));
        assert_eq!(DmaWindow { address_bits: 0, ..dma32 }.validate(), Err(WindowFault::BadAddressBits));
        assert_eq!(DmaWindow { bus_base: u64::MAX, len: 2, address_bits: 64, ..dma32 }.validate(), Err(WindowFault::Overflow));
        let mut nic = dev(5, &[], &[]);
        nic.dma = Some(DmaWindow { isolation: DmaIsolation::Unverified, ..dma32 });
        assert_eq!(validate_topology::<2>(&[nic], &[]), Err(TopologyError::Dma { device: DeviceId(5), fault: WindowFault::UnverifiedTopology }));
    }

    #[test]
    fn mandatory_dependencies_order_probes_and_reject_cycles() {
        // 0: IOMMU, 1: PCIe root (parent of 2), 2: NIC (needs the IOMMU), 3: GPU (optional on NIC).
        let mut devices = [dev(10, &[], &[]), dev(11, &[], &[]), dev(12, &[], &[]), dev(13, &[], &[])];
        devices[2].parent = Some(DeviceId(11));
        let edges = [
            DependencyEdge { dependent: DeviceId(12), provider: DeviceId(10), kind: DependencyKind::Mandatory },
            DependencyEdge { dependent: DeviceId(11), provider: DeviceId(13), kind: DependencyKind::Mandatory },
            DependencyEdge { dependent: DeviceId(13), provider: DeviceId(12), kind: DependencyKind::Optional },
        ];
        let order = validate_topology::<8>(&devices, &edges).unwrap();
        assert_eq!(order.as_slice(), &[0, 3, 1, 2], "providers first; the optional back edge is no cycle");

        let cyclic = [edges[0], edges[1], DependencyEdge { kind: DependencyKind::Mandatory, ..edges[2] }];
        assert_eq!(validate_topology::<8>(&devices, &cyclic), Err(TopologyError::Cycle { device: DeviceId(11) }));
        let unknown = [DependencyEdge { dependent: DeviceId(12), provider: DeviceId(99), kind: DependencyKind::Mandatory }];
        assert_eq!(validate_topology::<8>(&devices, &unknown), Err(TopologyError::UnknownDependency { dependent: DeviceId(12), provider: DeviceId(99) }));
        let selfish = [DependencyEdge { dependent: DeviceId(12), provider: DeviceId(12), kind: DependencyKind::Optional }];
        assert!(validate_topology::<8>(&devices, &selfish).is_ok(), "optional edges never order or cycle");
        devices[1].parent = Some(DeviceId(11));
        assert_eq!(validate_topology::<8>(&devices, &[]), Err(TopologyError::SelfDependency(DeviceId(11))));
    }

    #[test]
    fn every_poll_is_explained_measured_and_bounded() {
        let line = [irq(9, Trigger::Level, Sharing::Exclusive)];
        let ok = |p: ProgressContract, irqs: &[IrqSpec]| p.validate(irqs);
        assert_eq!(ok(ProgressContract::Interrupt { irq: 1, max_service_ns: MS }, &line), Err(ProgressFault::MissingInterrupt { irq: 1 }));
        assert_eq!(ok(ProgressContract::Interrupt { irq: 0, max_service_ns: 0 }, &line), Err(ProgressFault::ZeroServiceDeadline));
        assert_eq!(ok(ProgressContract::Polling(poll(PollReason::NoInterruptLine, IdlePolling::ContinuesWhenIdle)), &[]), Ok(()));
        assert_eq!(ok(ProgressContract::Polling(poll(PollReason::NoInterruptLine, IdlePolling::StopsWhenIdle)), &line), Err(ProgressFault::PollingDespiteInterrupt));
        assert_eq!(ok(ProgressContract::Polling(poll(PollReason::UnqualifiedRoute, IdlePolling::ContinuesWhenIdle)), &line), Ok(()), "a granted but unqualified route may poll");
        let unmeasured = PollingContract { cost: CpuCost::Unmeasured, ..poll(PollReason::HardwareMandated, IdlePolling::ContinuesWhenIdle) };
        assert_eq!(ok(ProgressContract::Polling(unmeasured), &[]), Err(ProgressFault::UnmeasuredPolling));
        let fast = PollingContract { max_service_ns: MS, ..poll(PollReason::HardwareMandated, IdlePolling::ContinuesWhenIdle) };
        assert_eq!(ok(ProgressContract::Polling(fast), &[]), Err(ProgressFault::ServiceBelowInterval));
        let zero = PollingContract { interval_ns: 0, ..poll(PollReason::HardwareMandated, IdlePolling::StopsWhenIdle) };
        assert_eq!(ok(ProgressContract::Polling(zero), &[]), Err(ProgressFault::ZeroInterval));
        let spin = poll(PollReason::LatencyReservation, IdlePolling::ContinuesWhenIdle);
        assert_eq!(ok(ProgressContract::Polling(spin), &[]), Err(ProgressFault::LatencyPollingWhileIdle));
        let adaptive = |p| ProgressContract::Adaptive { irq: 0, max_service_ns: MS, poll: p };
        assert_eq!(ok(adaptive(poll(PollReason::LatencyReservation, IdlePolling::StopsWhenIdle)), &line), Ok(()));
        assert_eq!(ok(adaptive(poll(PollReason::HardwareMandated, IdlePolling::StopsWhenIdle)), &line), Err(ProgressFault::AdaptiveWithoutReservation));

        // The idle census counts only declared pollers that keep running, with their cost.
        let other_line = [irq(10, Trigger::Level, Sharing::Exclusive)];
        let mut devices = [dev(1, &[], &line), dev(2, &[], &[]), dev(3, &[], &[]), dev(4, &[], &other_line)];
        devices[2].progress = ProgressContract::Polling(poll(PollReason::HardwareMandated, IdlePolling::ContinuesWhenIdle));
        devices[3].progress = adaptive(poll(PollReason::LatencyReservation, IdlePolling::StopsWhenIdle));
        assert_eq!(validate_topology::<4>(&devices, &[]).map(|o| o.len), Ok(4));
        assert_eq!(idle_census(&devices), IdleCensus { interrupt_driven: 2, synchronous: 1, idle_pollers: 1, idle_wakeups_per_s: 250, idle_cpu_ppm: 120 });
    }
}
