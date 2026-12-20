//! Power, clock and thermal governance: one policy for authority, dependencies and safety,
//! while each silicon's switching sequence stays inside its driver.
//!
//! [`PowerDomainGraph`] reference-counts power and clock domains. Acquiring a domain switches
//! its parents on first; releasing switches children off before their parents. The graph is a
//! pure model: it hands the caller a [`PowerPlan`] in hardware order, and the caller reports
//! each switch with [`PowerDomainGraph::confirm`]. A switch that fails or reads back wrong
//! leaves the domain `Uncertain`, never silently on or off, and nothing new is granted on it
//! until the recovery owner re-drives it ([`PowerDomainGraph::recover`]) or a readback settles
//! it.
//!
//! [`PerfVotes`] aggregates operating-point votes from active reservations, and a thermal cap
//! overrides them. An owner crash expires its votes while its power leases stay, so its
//! hardware can still be stopped safely.
//!
//! [`ThermalGovernor`] turns sensor readings into hysteresis bands. An absent, uninitialized,
//! faulted or stale sensor is never read as 0 °C: it never lowers the band and forces at least
//! `Throttle`, because boost needs valid measured feedback.
#![forbid(unsafe_code)]

use super::resources::{DeviceId, Generation, PowerDomainId};
use super::{DriverFlight, FlightKind};

/// One power or clock domain and the domains it needs on first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DomainSpec {
    pub id: PowerDomainId,
    pub parents: [Option<PowerDomainId>; 2],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DomainState {
    Off = 0,
    /// Planned on; waiting for the caller's confirmation.
    TurningOn = 1,
    On = 2,
    /// Planned off; waiting for the caller's confirmation.
    TurningOff = 3,
    /// A switch failed or read back wrong: the real state is unknown.
    Uncertain = 4,
}

/// What the hardware did when the caller switched a domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchOutcome {
    /// Readback says on.
    On,
    /// Readback says off.
    Off,
    /// The switch failed or could not be read back.
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerError {
    TooManyDomains { count: usize, capacity: usize },
    DuplicateDomain(PowerDomainId),
    DuplicateParent(PowerDomainId),
    UnknownParent { domain: PowerDomainId, parent: PowerDomainId },
    /// The domain is part of, or waits behind, a cycle of parents.
    Cycle(PowerDomainId),
    UnknownDomain(PowerDomainId),
    /// The domain's real state is unknown: nothing is granted on it until it is settled.
    Uncertain(PowerDomainId),
    /// A planned switch of the domain is not confirmed yet.
    InTransition(PowerDomainId),
    NotInTransition(PowerDomainId),
    NotUncertain(PowerDomainId),
    /// The lease names a domain nobody holds: it is not from this graph.
    NotHeld(PowerDomainId),
    RefcountOverflow(PowerDomainId),
    TooManyVotes { capacity: usize },
}

/// One owner's hold on a domain. Only [`PowerDomainGraph::acquire`] makes one and only
/// [`PowerDomainGraph::release`] ends it.
#[must_use]
#[derive(Debug, PartialEq, Eq)]
pub struct PowerLease {
    domain: PowerDomainId,
    owner: DeviceId,
    generation: Generation,
    epoch: u32,
}

impl PowerLease {
    pub const fn domain(&self) -> PowerDomainId {
        self.domain
    }

    pub const fn owner(&self) -> DeviceId {
        self.owner
    }

    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// The domain's power epoch when the lease was granted. A later
    /// [`PowerDomainGraph::power_epoch`] means the domain was switched on again since, and any
    /// device context in it was lost.
    pub const fn epoch(&self) -> u32 {
        self.epoch
    }
}

/// Domains to switch, in the order the hardware needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PowerPlan<const N: usize> {
    domains: [PowerDomainId; N],
    len: usize,
}

impl<const N: usize> PowerPlan<N> {
    const EMPTY: Self = Self { domains: [PowerDomainId(0); N], len: 0 };

    fn push(&mut self, domain: PowerDomainId) {
        self.domains[self.len] = domain;
        self.len += 1;
    }

    pub fn as_slice(&self) -> &[PowerDomainId] {
        &self.domains[..self.len]
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

#[derive(Clone, Copy)]
struct Domain {
    id: PowerDomainId,
    parents: [Option<u16>; 2],
    /// Direct leases plus held children (each child counts once while it is held).
    refs: u32,
    state: DomainState,
    /// Switch-ons planned so far, and readbacks that found an uncertain domain on.
    epoch: u32,
}

impl Domain {
    const EMPTY: Self = Self { id: PowerDomainId(0), parents: [None; 2], refs: 0, state: DomainState::Off, epoch: 0 };
}

/// Reference-counted power and clock domains with their parent dependencies.
pub struct PowerDomainGraph<const N: usize> {
    domains: [Domain; N],
    /// Domain indices, parents before children.
    order: [u16; N],
    len: usize,
}

impl<const N: usize> PowerDomainGraph<N> {
    /// Validates the domains (unique, known parents, acyclic) and orders them parents first.
    /// Every domain starts off and unheld.
    pub fn new(specs: &[DomainSpec]) -> Result<Self, PowerError> {
        if specs.len() > N || N > usize::from(u16::MAX) {
            return Err(PowerError::TooManyDomains { count: specs.len(), capacity: N.min(usize::from(u16::MAX)) });
        }
        let mut graph = Self { domains: [Domain::EMPTY; N], order: [0; N], len: specs.len() };
        for (i, spec) in specs.iter().enumerate() {
            if specs[..i].iter().any(|s| s.id == spec.id) {
                return Err(PowerError::DuplicateDomain(spec.id));
            }
        }
        for (i, spec) in specs.iter().enumerate() {
            let mut parents = [None; 2];
            for (slot, parent) in parents.iter_mut().zip(spec.parents) {
                let Some(parent) = parent else { continue };
                if parent == spec.id {
                    return Err(PowerError::Cycle(spec.id));
                }
                let index = specs.iter().position(|s| s.id == parent).ok_or(PowerError::UnknownParent { domain: spec.id, parent })?;
                *slot = Some(index as u16);
            }
            if parents[0].is_some() && parents[0] == parents[1] {
                return Err(PowerError::DuplicateParent(spec.id));
            }
            graph.domains[i] = Domain { id: spec.id, parents, ..Domain::EMPTY };
        }
        // Cold, once per board: ties break by slice index so every boot plans the same order.
        let mut placed = [false; N];
        for slot in 0..graph.len {
            let ready = |i: usize| !placed[i] && graph.domains[i].parents.iter().flatten().all(|&p| placed[usize::from(p)]);
            let Some(next) = (0..graph.len).find(|&i| ready(i)) else {
                let stuck = (0..graph.len).find(|&i| !placed[i]).unwrap_or(0);
                return Err(PowerError::Cycle(specs[stuck].id));
            };
            placed[next] = true;
            graph.order[slot] = next as u16;
        }
        Ok(graph)
    }

    fn index(&self, id: PowerDomainId) -> Result<usize, PowerError> {
        self.domains[..self.len].iter().position(|d| d.id == id).ok_or(PowerError::UnknownDomain(id))
    }

    /// Takes a hold on `domain` for `owner`. The plan names the domains that go from unused to
    /// used, parents first; the caller switches them in that order and confirms each.
    ///
    /// Refuses, changing nothing, when a domain it would touch is uncertain or has a switch
    /// still waiting for confirmation: no lease is handed out on a domain not known to be on
    /// or about to be switched on by this very plan.
    pub fn acquire(&mut self, domain: PowerDomainId, owner: DeviceId, generation: Generation) -> Result<(PowerLease, PowerPlan<N>), PowerError> {
        let target = self.index(domain)?;
        let mut pending = [0u32; N];
        pending[target] = 1;
        // Children before parents: a domain that goes from unused to used holds each parent once.
        for &i in self.order[..self.len].iter().rev() {
            let i = usize::from(i);
            if pending[i] == 0 {
                continue;
            }
            let d = &self.domains[i];
            match d.state {
                DomainState::Uncertain => return Err(PowerError::Uncertain(d.id)),
                DomainState::On if d.refs > 0 => {}
                DomainState::Off if d.refs == 0 => {}
                _ => return Err(PowerError::InTransition(d.id)),
            }
            if d.refs.checked_add(pending[i]).is_none() {
                return Err(PowerError::RefcountOverflow(d.id));
            }
            if d.refs == 0 {
                for p in d.parents.into_iter().flatten() {
                    pending[usize::from(p)] += 1;
                }
            }
        }
        let mut plan = PowerPlan::<N>::EMPTY;
        for &i in self.order[..self.len].iter() {
            let i = usize::from(i);
            if pending[i] == 0 {
                continue;
            }
            let d = &mut self.domains[i];
            if d.refs == 0 {
                d.state = DomainState::TurningOn;
                d.epoch = d.epoch.wrapping_add(1);
                plan.push(d.id);
            }
            d.refs += pending[i];
        }
        let epoch = self.domains[target].epoch;
        Ok((PowerLease { domain, owner, generation, epoch }, plan))
    }

    /// Ends a hold. The plan names the domains nobody needs any more, children before parents.
    /// The owner must have quiesced the hardware in the domain first.
    ///
    /// A domain whose switch-on was still unconfirmed is planned off as well; an uncertain one
    /// stays uncertain and out of the plan until the recovery owner settles it.
    pub fn release(&mut self, lease: PowerLease) -> Result<PowerPlan<N>, PowerError> {
        let target = self.index(lease.domain)?;
        if self.domains[target].refs == 0 {
            return Err(PowerError::NotHeld(lease.domain));
        }
        let mut pending = [0u32; N];
        pending[target] = 1;
        let mut plan = PowerPlan::<N>::EMPTY;
        for &i in self.order[..self.len].iter().rev() {
            let i = usize::from(i);
            if pending[i] == 0 {
                continue;
            }
            // A held domain holds each parent once, so a parent never drops below its children.
            let d = &mut self.domains[i];
            d.refs -= pending[i];
            if d.refs == 0 {
                match d.state {
                    DomainState::On | DomainState::TurningOn => {
                        d.state = DomainState::TurningOff;
                        plan.push(d.id);
                    }
                    DomainState::Uncertain | DomainState::Off | DomainState::TurningOff => {}
                }
                for p in d.parents.into_iter().flatten() {
                    pending[usize::from(p)] += 1;
                }
            }
        }
        Ok(plan)
    }

    /// Records what a planned switch did. Any outcome but the one the plan asked for leaves the
    /// domain `Uncertain`. On an uncertain domain, a readback that matches what its holders
    /// need settles it; a readback finding it on counts as a new power epoch, since nobody
    /// knows whether it lost power meanwhile.
    pub fn confirm(&mut self, domain: PowerDomainId, outcome: SwitchOutcome) -> Result<DomainState, PowerError> {
        let i = self.index(domain)?;
        let d = &mut self.domains[i];
        let next = match (d.state, outcome) {
            (DomainState::TurningOn, SwitchOutcome::On) => DomainState::On,
            (DomainState::TurningOff, SwitchOutcome::Off) => DomainState::Off,
            (DomainState::TurningOn | DomainState::TurningOff, _) => DomainState::Uncertain,
            (DomainState::Uncertain, SwitchOutcome::On) if d.refs > 0 => DomainState::On,
            (DomainState::Uncertain, SwitchOutcome::Off) if d.refs == 0 => DomainState::Off,
            (DomainState::Uncertain, _) => DomainState::Uncertain,
            (DomainState::On | DomainState::Off, _) => return Err(PowerError::NotInTransition(domain)),
        };
        if d.state == DomainState::Uncertain && next == DomainState::On {
            d.epoch = d.epoch.wrapping_add(1);
        }
        d.state = next;
        Ok(next)
    }

    /// The recovery owner re-drives an uncertain domain to what its holders need: on while it
    /// is held (its parents must be on), off when it is not. The plan names the domain alone;
    /// [`Self::confirm`] settles it.
    pub fn recover(&mut self, domain: PowerDomainId) -> Result<PowerPlan<N>, PowerError> {
        let i = self.index(domain)?;
        let d = self.domains[i];
        if d.state != DomainState::Uncertain {
            return Err(PowerError::NotUncertain(domain));
        }
        let state = if d.refs > 0 {
            for p in d.parents.into_iter().flatten() {
                let parent = &self.domains[usize::from(p)];
                match parent.state {
                    DomainState::On => {}
                    DomainState::Uncertain => return Err(PowerError::Uncertain(parent.id)),
                    _ => return Err(PowerError::InTransition(parent.id)),
                }
            }
            self.domains[i].epoch = d.epoch.wrapping_add(1);
            DomainState::TurningOn
        } else {
            DomainState::TurningOff
        };
        self.domains[i].state = state;
        let mut plan = PowerPlan::<N>::EMPTY;
        plan.push(domain);
        Ok(plan)
    }

    pub fn refcount(&self, domain: PowerDomainId) -> Option<u32> {
        self.index(domain).ok().map(|i| self.domains[i].refs)
    }

    pub fn state(&self, domain: PowerDomainId) -> Option<DomainState> {
        self.index(domain).ok().map(|i| self.domains[i].state)
    }

    pub fn power_epoch(&self, domain: PowerDomainId) -> Option<u32> {
        self.index(domain).ok().map(|i| self.domains[i].epoch)
    }

    /// The domain's record for a flight ring: `arg0` is the domain id with the state in bits
    /// 32..40, `arg1` the refcount with the power epoch in the high word.
    pub fn flight(&self, domain: PowerDomainId, device: DeviceId) -> Option<DriverFlight> {
        let d = &self.domains[self.index(domain).ok()?];
        Some(DriverFlight {
            kind: FlightKind::Power,
            device,
            arg0: u64::from(d.id.0) | (d.state as u64) << 32,
            arg1: u64::from(d.refs) | u64::from(d.epoch) << 32,
        })
    }
}

/// A domain's operating point; higher is faster.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OperatingPoint(pub u16);

/// One reservation's demand on a domain, valid until `until_ns`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PerfVote {
    pub owner: DeviceId,
    pub generation: Generation,
    pub domain: PowerDomainId,
    /// The slowest point the reservation can meet its deadlines at.
    pub minimum: Option<OperatingPoint>,
    pub preferred: OperatingPoint,
    pub until_ns: u64,
}

/// The operating point a domain's live votes ask for, after the thermal cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffectiveVote {
    pub floor: Option<OperatingPoint>,
    /// `OperatingPoint(0)`, the domain's lowest, when no vote is live.
    pub target: OperatingPoint,
    /// The thermal cap lowered the target or the floor.
    pub capped: bool,
}

/// The live performance votes, at most one per owner and domain.
pub struct PerfVotes<const N: usize> {
    votes: [Option<PerfVote>; N],
}

impl<const N: usize> PerfVotes<N> {
    pub const fn new() -> Self {
        Self { votes: [None; N] }
    }

    /// Records `vote`, replacing the same owner's vote on the same domain. A full table is an
    /// error the caller handles, by [`Self::prune`] or by refusing the reservation.
    pub fn vote(&mut self, vote: PerfVote) -> Result<(), PowerError> {
        let slot = self
            .votes
            .iter()
            .position(|v| v.is_some_and(|v| v.owner == vote.owner && v.domain == vote.domain))
            .or_else(|| self.votes.iter().position(Option::is_none))
            .ok_or(PowerError::TooManyVotes { capacity: N })?;
        self.votes[slot] = Some(vote);
        Ok(())
    }

    pub fn withdraw(&mut self, owner: DeviceId, domain: PowerDomainId) -> bool {
        let slot = self.votes.iter_mut().find(|v| v.is_some_and(|v| v.owner == owner && v.domain == domain));
        slot.map(|v| *v = None).is_some()
    }

    /// The owner crashed: its votes from `generation` and older expire. Its power leases are
    /// not touched, so its hardware can still be stopped safely.
    pub fn expire_owner(&mut self, owner: DeviceId, generation: Generation) -> u32 {
        self.remove(|v| v.owner == owner && v.generation.0 <= generation.0)
    }

    /// Drops votes that expired by `now_ns`.
    pub fn prune(&mut self, now_ns: u64) -> u32 {
        self.remove(|v| v.until_ns <= now_ns)
    }

    fn remove(&mut self, doomed: impl Fn(&PerfVote) -> bool) -> u32 {
        let mut removed = 0;
        for slot in &mut self.votes {
            if slot.as_ref().is_some_and(&doomed) {
                *slot = None;
                removed += 1;
            }
        }
        removed
    }

    /// The floor is the highest live minimum, the target the highest live preference (never
    /// below the floor). A thermal cap overrides both.
    pub fn effective(&self, domain: PowerDomainId, now_ns: u64, cap: Option<OperatingPoint>) -> EffectiveVote {
        let mut floor = None;
        let mut preferred = OperatingPoint(0);
        for v in self.votes.iter().flatten().filter(|v| v.domain == domain && now_ns < v.until_ns) {
            floor = floor.max(v.minimum);
            preferred = preferred.max(v.preferred);
        }
        let mut target = floor.map_or(preferred, |f| preferred.max(f));
        let mut capped = false;
        if let Some(cap) = cap {
            if target > cap {
                target = cap;
                capped = true;
            }
            if floor.is_some_and(|f| f > cap) {
                floor = Some(cap);
                capped = true;
            }
        }
        EffectiveVote { floor, target, capped }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SensorValidity {
    Valid,
    /// The sensor itself reports its value as old.
    Stale,
    Absent,
    /// Present but not yet converted or calibrated.
    Uninitialized,
    Faulted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SensorSource {
    Die,
    Cpu(u8),
    Gpu,
    Pmic,
    Board(u8),
    Firmware,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThermalReading {
    pub millicelsius: i32,
    pub valid: SensorValidity,
    pub source: SensorSource,
    pub sampled_at_ns: u64,
}

impl ThermalReading {
    /// The measured temperature, only when the sensor says it is valid: an absent or
    /// uninitialized sensor is no temperature at all, least of all 0 °C.
    pub const fn temperature(&self) -> Option<i32> {
        match self.valid {
            SensorValidity::Valid => Some(self.millicelsius),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum ThermalBand {
    Nominal = 0,
    Warm = 1,
    Throttle = 2,
    Emergency = 3,
}

impl ThermalBand {
    const fn lower(self) -> Self {
        match self {
            Self::Nominal | Self::Warm => Self::Nominal,
            Self::Throttle => Self::Warm,
            Self::Emergency => Self::Throttle,
        }
    }
}

/// Thresholds a band is entered at (rising), with the hysteresis it is left below (falling),
/// and the operating-point cap each band imposes. Thresholds come from qualified device data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThermalPolicy {
    pub warm_mc: i32,
    pub throttle_mc: i32,
    pub emergency_mc: i32,
    pub hysteresis_mc: i32,
    /// A valid reading older than this is not fresh feedback.
    pub max_age_ns: u64,
    pub warm_cap: Option<OperatingPoint>,
    pub throttle_cap: OperatingPoint,
    pub emergency_cap: OperatingPoint,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThermalPolicyError {
    ThresholdOrder,
    /// Negative, or so wide that leaving one band would skip the next.
    Hysteresis,
    ZeroMaxAge,
    /// A hotter band must never allow a faster point than a cooler one.
    CapOrder,
}

impl ThermalPolicy {
    pub fn validate(&self) -> Result<(), ThermalPolicyError> {
        if !(self.warm_mc < self.throttle_mc && self.throttle_mc < self.emergency_mc) {
            return Err(ThermalPolicyError::ThresholdOrder);
        }
        let gap = (i64::from(self.throttle_mc) - i64::from(self.warm_mc)).min(i64::from(self.emergency_mc) - i64::from(self.throttle_mc));
        if self.hysteresis_mc < 0 || i64::from(self.hysteresis_mc) >= gap {
            return Err(ThermalPolicyError::Hysteresis);
        }
        if self.max_age_ns == 0 {
            return Err(ThermalPolicyError::ZeroMaxAge);
        }
        if self.emergency_cap > self.throttle_cap || self.warm_cap.is_some_and(|w| w < self.throttle_cap) {
            return Err(ThermalPolicyError::CapOrder);
        }
        Ok(())
    }

    const fn threshold(&self, band: ThermalBand) -> i32 {
        match band {
            ThermalBand::Nominal => i32::MIN,
            ThermalBand::Warm => self.warm_mc,
            ThermalBand::Throttle => self.throttle_mc,
            ThermalBand::Emergency => self.emergency_mc,
        }
    }

    const fn cap(&self, band: ThermalBand) -> Option<OperatingPoint> {
        match band {
            ThermalBand::Nominal => None,
            ThermalBand::Warm => self.warm_cap,
            ThermalBand::Throttle => Some(self.throttle_cap),
            ThermalBand::Emergency => Some(self.emergency_cap),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ThermalCause {
    Measured = 0,
    /// Absent, uninitialized or faulted.
    SensorInvalid = 1,
    /// Marked stale by the sensor, or older than the policy's maximum age.
    SensorStale = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThermalDecision {
    pub band: ThermalBand,
    /// Overrides every performance vote while set.
    pub cap: Option<OperatingPoint>,
    /// Even protected work cannot stay safe: withdraw its guarantees and quiesce.
    pub withdraw_guarantees: bool,
    pub cause: ThermalCause,
}

/// One sensor's band, with hysteresis. Starts at `Throttle`: until a valid reading arrives,
/// nothing is measured and nothing boosts.
pub struct ThermalGovernor {
    policy: ThermalPolicy,
    band: ThermalBand,
    cause: ThermalCause,
    last_valid_mc: Option<i32>,
    unusable: u32,
}

impl ThermalGovernor {
    pub fn new(policy: ThermalPolicy) -> Result<Self, ThermalPolicyError> {
        policy.validate()?;
        Ok(Self { policy, band: ThermalBand::Throttle, cause: ThermalCause::SensorInvalid, last_valid_mc: None, unusable: 0 })
    }

    pub fn band(&self) -> ThermalBand {
        self.band
    }

    /// The last valid, fresh temperature, if one ever arrived.
    pub fn last_temperature(&self) -> Option<i32> {
        self.last_valid_mc
    }

    /// Rising enters a band at its threshold, as many bands at once as the reading crosses.
    /// Falling leaves the band only below its threshold less the hysteresis, one band per
    /// reading. A reading that is not valid and fresh never lowers the band and forces at
    /// least `Throttle`.
    pub fn update(&mut self, reading: ThermalReading, now_ns: u64) -> ThermalDecision {
        let cause = match reading.valid {
            SensorValidity::Valid if now_ns.saturating_sub(reading.sampled_at_ns) > self.policy.max_age_ns => ThermalCause::SensorStale,
            SensorValidity::Valid => ThermalCause::Measured,
            SensorValidity::Stale => ThermalCause::SensorStale,
            SensorValidity::Absent | SensorValidity::Uninitialized | SensorValidity::Faulted => ThermalCause::SensorInvalid,
        };
        self.band = match (cause, reading.temperature()) {
            (ThermalCause::Measured, Some(mc)) => {
                self.last_valid_mc = Some(mc);
                self.measured_band(mc)
            }
            _ => {
                self.unusable = self.unusable.saturating_add(1);
                self.band.max(ThermalBand::Throttle)
            }
        };
        self.cause = cause;
        ThermalDecision {
            band: self.band,
            cap: self.policy.cap(self.band),
            withdraw_guarantees: self.band == ThermalBand::Emergency,
            cause,
        }
    }

    fn measured_band(&self, mc: i32) -> ThermalBand {
        let rising = [ThermalBand::Emergency, ThermalBand::Throttle, ThermalBand::Warm]
            .into_iter()
            .find(|&band| mc >= self.policy.threshold(band))
            .unwrap_or(ThermalBand::Nominal);
        if rising >= self.band {
            rising
        } else if i64::from(mc) < i64::from(self.policy.threshold(self.band)) - i64::from(self.policy.hysteresis_mc) {
            self.band.lower()
        } else {
            self.band
        }
    }

    /// The governor's record for a flight ring: `arg0` holds the band (bits 0..8), the last
    /// cause (8..16) and the count of unusable readings (high word); `arg1` has bit 32 set when
    /// a valid reading exists, with its millicelsius in the low word.
    pub fn flight(&self, device: DeviceId) -> DriverFlight {
        DriverFlight {
            kind: FlightKind::Thermal,
            device,
            arg0: self.band as u64 | (self.cause as u64) << 8 | u64::from(self.unusable) << 32,
            arg1: self.last_valid_mc.map_or(0, |mc| 1 << 32 | u64::from(mc as u32)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AON: PowerDomainId = PowerDomainId(1);
    const FABRIC: PowerDomainId = PowerDomainId(2);
    const GPU: PowerDomainId = PowerDomainId(3);
    const ISP: PowerDomainId = PowerDomainId(4);
    const CLK: PowerDomainId = PowerDomainId(5);
    const DRIVER: DeviceId = DeviceId(30);
    const CAMERA: DeviceId = DeviceId(31);

    fn spec(id: PowerDomainId, a: Option<PowerDomainId>, b: Option<PowerDomainId>) -> DomainSpec {
        DomainSpec { id, parents: [a, b] }
    }

    fn soc() -> PowerDomainGraph<8> {
        // Children listed before parents: the graph orders them itself.
        PowerDomainGraph::new(&[
            spec(GPU, Some(FABRIC), None),
            spec(ISP, Some(FABRIC), Some(CLK)),
            spec(FABRIC, Some(AON), None),
            spec(CLK, Some(AON), None),
            spec(AON, None, None),
        ])
        .unwrap()
    }

    fn confirm_all<const N: usize>(graph: &mut PowerDomainGraph<N>, plan: &PowerPlan<N>, outcome: SwitchOutcome) {
        let settled = if outcome == SwitchOutcome::On { DomainState::On } else { DomainState::Off };
        for &domain in plan.as_slice() {
            assert_eq!(graph.confirm(domain, outcome), Ok(settled), "{domain:?}");
        }
    }

    #[test]
    fn parents_switch_on_first_and_off_last_with_shared_refcounts() {
        let mut soc = soc();
        let (gpu, plan) = soc.acquire(GPU, DRIVER, Generation(1)).unwrap();
        assert_eq!(plan.as_slice(), &[AON, FABRIC, GPU]);
        assert_eq!((gpu.domain(), gpu.owner(), gpu.generation(), gpu.epoch()), (GPU, DRIVER, Generation(1), 1));
        assert_eq!(soc.state(FABRIC), Some(DomainState::TurningOn));
        // Nothing new is granted across a switch still in flight, and the refusal changes nothing.
        assert_eq!(soc.acquire(ISP, CAMERA, Generation(1)).err(), Some(PowerError::InTransition(FABRIC)));
        assert_eq!((soc.refcount(ISP), soc.state(ISP), soc.refcount(FABRIC)), (Some(0), Some(DomainState::Off), Some(1)));
        confirm_all(&mut soc, &plan, SwitchOutcome::On);

        let (isp, plan) = soc.acquire(ISP, CAMERA, Generation(1)).unwrap();
        assert_eq!(plan.as_slice(), &[CLK, ISP], "the shared fabric and always-on parents are already on");
        confirm_all(&mut soc, &plan, SwitchOutcome::On);
        assert_eq!([AON, FABRIC, CLK, GPU, ISP].map(|d| soc.refcount(d).unwrap()), [2, 2, 1, 1, 1]);

        let plan = soc.release(gpu).unwrap();
        assert_eq!(plan.as_slice(), &[GPU], "the fabric stays on for the camera");
        confirm_all(&mut soc, &plan, SwitchOutcome::Off);
        assert_eq!((soc.refcount(FABRIC), soc.state(FABRIC)), (Some(1), Some(DomainState::On)));
        let plan = soc.release(isp).unwrap();
        assert_eq!(plan.as_slice(), &[ISP, CLK, FABRIC, AON], "children before parents");
        confirm_all(&mut soc, &plan, SwitchOutcome::Off);
        assert!([AON, FABRIC, CLK, GPU, ISP].iter().all(|&d| soc.refcount(d) == Some(0) && soc.state(d) == Some(DomainState::Off)));
        assert_eq!((soc.refcount(PowerDomainId(77)), soc.state(PowerDomainId(77))), (None, None));
        let flight = soc.flight(AON, DRIVER).unwrap();
        assert_eq!((flight.kind, flight.device, flight.arg0, flight.arg1), (FlightKind::Power, DRIVER, 1 | (DomainState::Off as u64) << 32, 1 << 32));
    }

    #[test]
    fn a_failed_switch_stays_uncertain_until_settled() {
        let mut graph = PowerDomainGraph::<4>::new(&[spec(AON, None, None), spec(GPU, Some(AON), None)]).unwrap();
        // Released before the switch-on was confirmed: both are planned off again, child first.
        let (early, plan) = graph.acquire(GPU, DRIVER, Generation(1)).unwrap();
        assert_eq!(plan.as_slice(), &[AON, GPU]);
        let plan = graph.release(early).unwrap();
        assert_eq!(plan.as_slice(), &[GPU, AON]);
        confirm_all(&mut graph, &plan, SwitchOutcome::Off);

        let (first, _) = graph.acquire(GPU, DRIVER, Generation(1)).unwrap();
        assert_eq!(graph.confirm(AON, SwitchOutcome::On), Ok(DomainState::On));
        assert_eq!(graph.confirm(GPU, SwitchOutcome::Failed), Ok(DomainState::Uncertain), "never silently on or off");
        assert_eq!(graph.acquire(GPU, CAMERA, Generation(1)).err(), Some(PowerError::Uncertain(GPU)));
        assert_eq!(graph.confirm(AON, SwitchOutcome::On), Err(PowerError::NotInTransition(AON)));
        assert_eq!(graph.recover(AON).err(), Some(PowerError::NotUncertain(AON)));

        // The recovery owner re-drives it on for its holder, as a new power epoch.
        let plan = graph.recover(GPU).unwrap();
        assert_eq!(plan.as_slice(), &[GPU]);
        assert_eq!(graph.acquire(GPU, CAMERA, Generation(1)).err(), Some(PowerError::InTransition(GPU)));
        assert_eq!(graph.confirm(GPU, SwitchOutcome::On), Ok(DomainState::On));
        let (second, plan) = graph.acquire(GPU, CAMERA, Generation(1)).unwrap();
        assert!(plan.is_empty());
        assert_eq!((first.epoch(), second.epoch(), graph.power_epoch(GPU)), (2, 3, Some(3)), "the first holder can see its context was lost");

        // A switch-off that reads back on is uncertain too; a matching readback settles it.
        assert!(graph.release(second).unwrap().is_empty());
        let plan = graph.release(first).unwrap();
        assert_eq!(plan.as_slice(), &[GPU, AON]);
        assert_eq!(graph.confirm(GPU, SwitchOutcome::On), Ok(DomainState::Uncertain));
        assert_eq!(graph.confirm(AON, SwitchOutcome::Off), Ok(DomainState::Off));
        assert_eq!(graph.acquire(GPU, DRIVER, Generation(2)).err(), Some(PowerError::Uncertain(GPU)));
        assert_eq!(graph.confirm(GPU, SwitchOutcome::On), Ok(DomainState::Uncertain), "on, yet nobody holds it");
        assert_eq!(graph.confirm(GPU, SwitchOutcome::Off), Ok(DomainState::Off));
        assert!(graph.acquire(GPU, DRIVER, Generation(2)).is_ok());
    }

    #[test]
    fn bad_topologies_and_foreign_leases_are_refused() {
        let (a, b) = (PowerDomainId(10), PowerDomainId(11));
        let new = |specs: &[DomainSpec]| PowerDomainGraph::<4>::new(specs).err();
        assert_eq!(new(&[spec(a, None, None), spec(a, None, None)]), Some(PowerError::DuplicateDomain(a)));
        assert_eq!(new(&[spec(a, Some(b), None)]), Some(PowerError::UnknownParent { domain: a, parent: b }));
        assert_eq!(new(&[spec(a, None, Some(a))]), Some(PowerError::Cycle(a)));
        assert_eq!(new(&[spec(a, Some(b), None), spec(b, Some(a), None)]), Some(PowerError::Cycle(a)));
        assert_eq!(new(&[spec(a, None, None), spec(b, Some(a), Some(a))]), Some(PowerError::DuplicateParent(b)));
        assert_eq!(PowerDomainGraph::<1>::new(&[spec(a, None, None), spec(b, None, None)]).err(), Some(PowerError::TooManyDomains { count: 2, capacity: 1 }));
        assert!(PowerDomainGraph::<0>::new(&[]).is_ok());

        let mut graph = PowerDomainGraph::<4>::new(&[spec(a, None, None)]).unwrap();
        assert_eq!(graph.acquire(b, DRIVER, Generation(1)).err(), Some(PowerError::UnknownDomain(b)));
        let foreign = PowerLease { domain: a, owner: DRIVER, generation: Generation(1), epoch: 0 };
        assert_eq!(graph.release(foreign), Err(PowerError::NotHeld(a)));
        assert_eq!(graph.recover(b).err(), Some(PowerError::UnknownDomain(b)));
    }

    #[test]
    fn votes_aggregate_expire_and_yield_to_the_thermal_cap() {
        let cpu = PowerDomainId(6);
        let op = OperatingPoint;
        let vote = |owner, minimum: Option<u16>, preferred, until_ns| PerfVote {
            owner, generation: Generation(1), domain: GPU, minimum: minimum.map(OperatingPoint), preferred: OperatingPoint(preferred), until_ns,
        };
        let mut votes = PerfVotes::<4>::new();
        votes.vote(vote(DRIVER, Some(2), 5, 1_000)).unwrap();
        votes.vote(vote(CAMERA, Some(4), 3, 500)).unwrap();
        assert_eq!(votes.effective(GPU, 100, None), EffectiveVote { floor: Some(op(4)), target: op(5), capped: false });
        assert_eq!(votes.effective(GPU, 500, None), EffectiveVote { floor: Some(op(2)), target: op(5), capped: false }, "expired votes count for nothing");
        assert_eq!(votes.effective(GPU, 100, Some(op(3))), EffectiveVote { floor: Some(op(3)), target: op(3), capped: true }, "the thermal cap overrides floors too");
        assert!(!votes.effective(GPU, 100, Some(op(6))).capped);
        assert_eq!(votes.effective(cpu, 100, None), EffectiveVote { floor: None, target: op(0), capped: false });

        // A new vote from the same owner on the same domain replaces its old one.
        votes.vote(vote(DRIVER, None, 1, 1_000)).unwrap();
        votes.vote(PerfVote { domain: cpu, ..vote(DRIVER, None, 7, 1_000) }).unwrap();
        assert_eq!(votes.effective(GPU, 100, None), EffectiveVote { floor: Some(op(4)), target: op(4), capped: false });
        assert_eq!(votes.effective(cpu, 100, None).target, op(7));

        // A crashed owner's demand expires; the power it holds stays until its hardware is stopped.
        let mut graph = PowerDomainGraph::<4>::new(&[spec(GPU, None, None)]).unwrap();
        let (lease, _) = graph.acquire(GPU, DRIVER, Generation(1)).unwrap();
        assert_eq!(votes.expire_owner(DRIVER, Generation(1)), 2);
        assert_eq!((votes.effective(cpu, 100, None).target, votes.effective(GPU, 100, None).target), (op(0), op(4)));
        assert_eq!(graph.refcount(GPU), Some(1));
        assert!(graph.release(lease).is_ok());
        votes.vote(PerfVote { generation: Generation(2), ..vote(DRIVER, None, 6, 1_000) }).unwrap();
        assert_eq!(votes.expire_owner(DRIVER, Generation(1)), 0, "a newer attachment's votes outlive the old one's crash");

        let mut full = PerfVotes::<2>::new();
        full.vote(vote(DRIVER, None, 1, 10)).unwrap();
        full.vote(vote(CAMERA, None, 1, 20)).unwrap();
        assert_eq!(full.vote(vote(DeviceId(32), None, 1, 30)), Err(PowerError::TooManyVotes { capacity: 2 }));
        assert_eq!(full.prune(15), 1);
        assert!(full.vote(vote(DeviceId(32), None, 1, 30)).is_ok());
        assert!(full.withdraw(CAMERA, GPU) && !full.withdraw(CAMERA, GPU));
    }

    fn policy() -> ThermalPolicy {
        ThermalPolicy {
            warm_mc: 70_000, throttle_mc: 85_000, emergency_mc: 100_000, hysteresis_mc: 3_000, max_age_ns: 1_000_000,
            warm_cap: Some(OperatingPoint(8)), throttle_cap: OperatingPoint(4), emergency_cap: OperatingPoint(1),
        }
    }

    fn die(millicelsius: i32, valid: SensorValidity, sampled_at_ns: u64) -> ThermalReading {
        ThermalReading { millicelsius, valid, source: SensorSource::Die, sampled_at_ns }
    }

    #[test]
    fn bands_rise_at_their_threshold_and_fall_past_the_hysteresis() {
        let mut gov = ThermalGovernor::new(policy()).unwrap();
        assert_eq!((gov.band(), gov.last_temperature()), (ThermalBand::Throttle, None), "nothing measured yet: no boost");
        let mut at = 0;
        let mut read = |gov: &mut ThermalGovernor, mc| {
            at += 1_000;
            gov.update(die(mc, SensorValidity::Valid, at), at)
        };
        assert_eq!(read(&mut gov, 50_000), ThermalDecision { band: ThermalBand::Warm, cap: Some(OperatingPoint(8)), withdraw_guarantees: false, cause: ThermalCause::Measured }, "one band per reading on the way down");
        assert_eq!(read(&mut gov, 50_000).band, ThermalBand::Nominal);
        assert_eq!(read(&mut gov, 50_000).cap, None);
        assert_eq!(read(&mut gov, 70_000).band, ThermalBand::Warm, "rising enters at the threshold");
        for mc in [69_999, 70_000, 67_001, 70_500, 67_000] {
            assert_eq!(read(&mut gov, mc).band, ThermalBand::Warm, "{mc} m°C stays inside the hysteresis");
        }
        assert_eq!(read(&mut gov, 66_999).band, ThermalBand::Nominal);
        let spike = read(&mut gov, 101_000);
        assert_eq!((spike.band, spike.cap, spike.withdraw_guarantees), (ThermalBand::Emergency, Some(OperatingPoint(1)), true), "a spike jumps straight to Emergency");
        assert_eq!(read(&mut gov, 98_000).band, ThermalBand::Emergency);
        let cooling = read(&mut gov, 90_000);
        assert_eq!((cooling.band, cooling.cap, cooling.withdraw_guarantees), (ThermalBand::Throttle, Some(OperatingPoint(4)), false));
        assert_eq!(read(&mut gov, 40_000).band, ThermalBand::Warm);
        assert_eq!(read(&mut gov, 40_000).band, ThermalBand::Nominal);
        assert_eq!(gov.last_temperature(), Some(40_000));
    }

    #[test]
    fn unusable_sensors_never_read_as_zero_and_never_allow_boost() {
        let mut gov = ThermalGovernor::new(policy()).unwrap();
        for _ in 0..2 {
            gov.update(die(45_000, SensorValidity::Valid, 0), 0);
        }
        assert_eq!(gov.band(), ThermalBand::Nominal);
        for valid in [SensorValidity::Absent, SensorValidity::Uninitialized, SensorValidity::Faulted] {
            let reading = die(0, valid, 0);
            assert_eq!(reading.temperature(), None, "{valid:?} is no temperature, least of all 0 °C");
            let decision = gov.update(reading, 0);
            assert_eq!((decision.band, decision.cap, decision.cause), (ThermalBand::Throttle, Some(OperatingPoint(4)), ThermalCause::SensorInvalid));
        }
        assert_eq!(gov.last_temperature(), Some(45_000));
        // A real 0 °C is a measurement: it cools the band one step at a time.
        assert_eq!(die(0, SensorValidity::Valid, 0).temperature(), Some(0));
        assert_eq!(gov.update(die(0, SensorValidity::Valid, 0), 0).band, ThermalBand::Warm);
        // A valid reading too old to trust, or one the sensor marks stale, is not fresh feedback.
        let old = gov.update(die(20_000, SensorValidity::Valid, 1_000_000), 2_000_001);
        assert_eq!((old.band, old.cause), (ThermalBand::Throttle, ThermalCause::SensorStale));
        assert_eq!(gov.update(die(20_000, SensorValidity::Stale, 3_000_000), 3_000_000).cause, ThermalCause::SensorStale);
        // Missing feedback never cools a hot machine either.
        assert_eq!(gov.update(die(120_000, SensorValidity::Valid, 4_000_000), 4_000_000).band, ThermalBand::Emergency);
        let blind = gov.update(die(0, SensorValidity::Absent, 0), 5_000_000);
        assert_eq!((blind.band, blind.withdraw_guarantees), (ThermalBand::Emergency, true));
        let flight = gov.flight(DeviceId(40));
        assert_eq!((flight.kind, flight.device), (FlightKind::Thermal, DeviceId(40)));
        assert_eq!(flight.arg0, ThermalBand::Emergency as u64 | (ThermalCause::SensorInvalid as u64) << 8 | 6 << 32);
        assert_eq!(flight.arg1, 1 << 32 | 120_000);

        let bad = |change: fn(&mut ThermalPolicy)| {
            let mut p = policy();
            change(&mut p);
            p.validate()
        };
        assert_eq!(policy().validate(), Ok(()));
        assert_eq!(bad(|p| p.throttle_mc = p.warm_mc), Err(ThermalPolicyError::ThresholdOrder));
        assert_eq!(bad(|p| p.hysteresis_mc = 15_000), Err(ThermalPolicyError::Hysteresis));
        assert_eq!(bad(|p| p.hysteresis_mc = -1), Err(ThermalPolicyError::Hysteresis));
        assert_eq!(bad(|p| p.max_age_ns = 0), Err(ThermalPolicyError::ZeroMaxAge));
        assert_eq!(bad(|p| p.warm_cap = Some(OperatingPoint(3))), Err(ThermalPolicyError::CapOrder));
        assert!(ThermalGovernor::new(ThermalPolicy { emergency_cap: OperatingPoint(5), ..policy() }).is_err());
    }
}
