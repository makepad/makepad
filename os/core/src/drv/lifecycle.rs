//! The lifecycle record the executive keeps for each device, and the proof tokens it hands out.
//!
//! ```text
//! Unbound ─▶ Probing ─▶ Initializing ─▶ Active ─▶ Quiescing ─▶ Detached ─▶ Probing (next generation)
//!               │             │  ▲          │          │  │                    ▲
//!               ▼             ▼  │          ▼          ▼  │                    │
//!            Unbound        Failed ◀──── Resetting ◀──────┘    Failed ─────────┘ (containment proved)
//! ```
//!
//! `Failed` and `Detached` are different states on purpose: a failed device may still own DMA
//! memory and interrupt routes, a detached one has proved it owns neither. Leaving for
//! `Detached` takes [`DmaRetired`] and [`IrqRetired`] evidence, which only the DMA ledger and the
//! IRQ registry construct, so a driver cannot claim a clean stop with a boolean.
//!
//! Each transition checks one bit in a constant table and swaps one atomic word that packs
//! the state with the generation. Probing a new attachment and starting a reset bump the
//! generation, which makes every token of the previous one stale: the hot path holds an
//! [`ActiveToken`] and [`DriverLifecycle::is_current`] is one load and one compare.
#![forbid(unsafe_code)]

use super::resources::{DeviceId, Generation};
use super::{DriverFlight, FlightKind};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DriverState {
    Unbound = 0,
    Probing = 1,
    Initializing = 2,
    Active = 3,
    Quiescing = 4,
    Resetting = 5,
    Detached = 6,
    Failed = 7,
}

const STATE_BITS: u32 = 8;
const STATE_MASK: u64 = (1 << STATE_BITS) - 1;

const TRANSITIONS: [u8; 8] = {
    use DriverState::*;
    let mut t = [0u8; 8];
    t[Unbound as usize] = Probing.bit();
    // A probe that finds nothing returns the untouched resources.
    t[Probing as usize] = Initializing.bit() | Unbound.bit() | Failed.bit();
    t[Initializing as usize] = Active.bit() | Quiescing.bit() | Failed.bit();
    t[Active as usize] = Quiescing.bit() | Resetting.bit() | Failed.bit();
    t[Quiescing as usize] = Detached.bit() | Resetting.bit() | Failed.bit();
    t[Resetting as usize] = Initializing.bit() | Failed.bit();
    t[Detached as usize] = Probing.bit();
    t[Failed as usize] = Resetting.bit() | Detached.bit();
    t
};

impl DriverState {
    pub const ALL: [Self; 8] = [
        Self::Unbound, Self::Probing, Self::Initializing, Self::Active,
        Self::Quiescing, Self::Resetting, Self::Detached, Self::Failed,
    ];

    const fn bit(self) -> u8 {
        1 << self as u8
    }

    /// Whether the table allows moving straight from this state to `next`.
    pub const fn may_become(self, next: Self) -> bool {
        TRANSITIONS[self as usize] & next.bit() != 0
    }

    /// Whether a device in this state may still own DMA memory or interrupt routes.
    pub const fn may_own_resources(self) -> bool {
        !matches!(self, Self::Unbound | Self::Detached)
    }

    const fn from_word(word: u64) -> Self {
        Self::ALL[(word & STATE_MASK) as usize & 7]
    }
}

const fn pack(state: DriverState, generation: Generation) -> u64 {
    generation.0 << STATE_BITS | state as u64
}

const fn unpack(word: u64) -> (DriverState, Generation) {
    (DriverState::from_word(word), Generation(word >> STATE_BITS))
}

/// How much hardware a reset touches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResetScope {
    Queue,
    Engine,
    AddressSpace,
    Function,
    FirmwareProcessor,
    PowerDomain,
    PhysicalDevice,
    Machine,
}

/// Why the device entered `Failed`, kept for the flight record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FailReason {
    None = 0,
    ProbeFailed = 1,
    InitFailed = 2,
    DeviceFault = 3,
    QuiesceTimedOut = 4,
    ResetFailed = 5,
    OwnershipUncertain = 6,
}

impl FailReason {
    const ALL: [Self; 7] = [
        Self::None, Self::ProbeFailed, Self::InitFailed, Self::DeviceFault,
        Self::QuiesceTimedOut, Self::ResetFailed, Self::OwnershipUncertain,
    ];
}

macro_rules! proof_token {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[must_use]
        #[derive(Debug, PartialEq, Eq)]
        pub struct $name {
            device: DeviceId,
            generation: Generation,
        }

        impl $name {
            pub const fn device(&self) -> DeviceId {
                self.device
            }

            pub const fn generation(&self) -> Generation {
                self.generation
            }
        }
    };
}

proof_token! {
    /// The device is probing under this generation; resources are claimed, nothing is live.
    ProbeToken
}
proof_token! {
    /// Identity checks passed; queues and mappings may be set up.
    InitToken
}
proof_token! {
    /// The device is active under this generation. The hot path keeps it and asks
    /// [`DriverLifecycle::is_current`] before publishing work.
    ActiveToken
}
proof_token! {
    /// New submissions are revoked; outstanding work is draining.
    QuiesceToken
}

/// A reset is under way; its generation is the one the device comes back with.
#[must_use]
#[derive(Debug, PartialEq, Eq)]
pub struct ResetToken {
    device: DeviceId,
    generation: Generation,
    scope: ResetScope,
}

impl ResetToken {
    pub const fn device(&self) -> DeviceId {
        self.device
    }

    pub const fn generation(&self) -> Generation {
        self.generation
    }

    pub const fn scope(&self) -> ResetScope {
        self.scope
    }
}

/// No DMA lease of `device` from generation `through` or older is live or quarantined.
/// Only the DMA ledger constructs it.
#[must_use]
#[derive(Debug, PartialEq, Eq)]
pub struct DmaRetired {
    device: DeviceId,
    through: Generation,
}

impl DmaRetired {
    pub(crate) const fn new(device: DeviceId, through: Generation) -> Self {
        Self { device, through }
    }

    pub const fn device(&self) -> DeviceId {
        self.device
    }

    pub const fn through(&self) -> Generation {
        self.through
    }
}

/// No interrupt route of `device` from generation `through` or older is registered, and none
/// of their handlers is still running. Only the IRQ registry constructs it.
#[must_use]
#[derive(Debug, PartialEq, Eq)]
pub struct IrqRetired {
    device: DeviceId,
    through: Generation,
}

impl IrqRetired {
    pub(crate) const fn new(device: DeviceId, through: Generation) -> Self {
        Self { device, through }
    }

    pub const fn device(&self) -> DeviceId {
        self.device
    }

    pub const fn through(&self) -> Generation {
        self.through
    }
}

/// Devices with a floor of their own in one [`GenerationFloors`]. Later ones share a floor.
const FLOOR_DEVICES: usize = 64;

struct Floor {
    /// The device number plus one; zero is unused. Written once.
    key: AtomicU64,
    floor: AtomicU64,
}

/// The oldest generation each device may still acquire resources under. Retiring a
/// generation raises the floor before it looks at what the device holds, so a worker of a
/// retired generation can take nothing after the evidence was issued.
///
/// Every access is `SeqCst`: an admission that reserved its slot and then reads the floor
/// either sees the raise or is seen by the scan that follows it.
pub(crate) struct GenerationFloors {
    devices: [Floor; FLOOR_DEVICES],
    /// The highest floor of every device beyond the table. It may refuse a live generation of
    /// such a device until a reset moves it past the floor; it never admits a retired one.
    shared: AtomicU64,
}

impl GenerationFloors {
    pub(crate) const fn new() -> Self {
        Self {
            devices: [const { Floor { key: AtomicU64::new(0), floor: AtomicU64::new(0) } }; FLOOR_DEVICES],
            shared: AtomicU64::new(0),
        }
    }

    /// Refuses `through` and every older generation of `device` from now on.
    pub(crate) fn retire(&self, device: DeviceId, through: Generation) {
        let key = u64::from(device.0) + 1;
        let floor = through.0.saturating_add(1);
        for entry in &self.devices {
            // Entries fill in order and never change hands, so a device has at most one.
            let owner = match entry.key.compare_exchange(0, key, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => key,
                Err(owner) => owner,
            };
            if owner == key {
                entry.floor.fetch_max(floor, Ordering::SeqCst);
                return;
            }
        }
        self.shared.fetch_max(floor, Ordering::SeqCst);
    }

    /// The oldest generation `device` may use.
    pub(crate) fn oldest(&self, device: DeviceId) -> Generation {
        let key = u64::from(device.0) + 1;
        for entry in &self.devices {
            match entry.key.load(Ordering::SeqCst) {
                0 => return Generation::ZERO,
                owner if owner == key => return Generation(entry.floor.load(Ordering::SeqCst)),
                _ => {}
            }
        }
        Generation(self.shared.load(Ordering::SeqCst))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Evidence {
    Dma,
    Irq,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LifecycleError {
    WrongDevice { expected: DeviceId, found: DeviceId },
    /// The token names another generation than the record's: its holder is stale.
    StaleGeneration { current: Generation, presented: Generation },
    InvalidTransition { from: DriverState, to: DriverState },
    /// Retirement evidence that does not cover the generations the transition releases.
    Uncovered { evidence: Evidence, needed: Generation, covered: Generation },
    /// Too many resets without reaching `Active`: escalate to the supervisor.
    ResetBudgetExhausted { resets: u32 },
    /// Another thread moved the record between the check and the swap. Nothing changed.
    Raced,
}

/// One device's lifecycle, owned by the executive and readable from any CPU.
pub struct DriverLifecycle {
    device: DeviceId,
    word: AtomicU64,
    resets: AtomicU32,
    max_resets: u32,
    fail_reason: AtomicU32,
    transitions: AtomicU32,
}

impl DriverLifecycle {
    /// A device that was discovered but never probed, allowed `max_resets` resets in a row
    /// before reaching `Active` again.
    pub const fn new(device: DeviceId, max_resets: u32) -> Self {
        Self {
            device,
            word: AtomicU64::new(pack(DriverState::Unbound, Generation::ZERO)),
            resets: AtomicU32::new(0),
            max_resets,
            fail_reason: AtomicU32::new(FailReason::None as u32),
            transitions: AtomicU32::new(0),
        }
    }

    pub const fn device(&self) -> DeviceId {
        self.device
    }

    pub fn state(&self) -> (DriverState, Generation) {
        unpack(self.word.load(Ordering::Acquire))
    }

    pub fn fail_reason(&self) -> FailReason {
        FailReason::ALL.get(self.fail_reason.load(Ordering::Relaxed) as usize).copied().unwrap_or(FailReason::None)
    }

    /// Whether `token` still names the live, active generation: one load and one compare.
    #[inline]
    pub fn is_current(&self, token: &ActiveToken) -> bool {
        token.device == self.device && self.word.load(Ordering::Acquire) == pack(DriverState::Active, token.generation)
    }

    fn check_device(&self, device: DeviceId) -> Result<(), LifecycleError> {
        if device == self.device {
            Ok(())
        } else {
            Err(LifecycleError::WrongDevice { expected: self.device, found: device })
        }
    }

    /// Moves `presented`'s generation from one of `from` to `to`, bumping the generation when
    /// asked. One table lookup and one compare-and-swap; never retries.
    fn advance(&self, presented: Option<Generation>, from: &[DriverState], to: DriverState, bump: bool) -> Result<Generation, LifecycleError> {
        let word = self.word.load(Ordering::Acquire);
        let (state, current) = unpack(word);
        if let Some(presented) = presented.filter(|&p| p != current) {
            return Err(LifecycleError::StaleGeneration { current, presented });
        }
        if !from.contains(&state) || !state.may_become(to) {
            return Err(LifecycleError::InvalidTransition { from: state, to });
        }
        let generation = if bump { current.next() } else { current };
        self.word
            .compare_exchange(word, pack(to, generation), Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| LifecycleError::Raced)?;
        self.transitions.fetch_add(1, Ordering::Relaxed);
        Ok(generation)
    }

    fn token_generation(&self, device: DeviceId, generation: Generation) -> Result<Option<Generation>, LifecycleError> {
        self.check_device(device)?;
        Ok(Some(generation))
    }

    fn covers(&self, evidence: Evidence, device: DeviceId, covered: Generation, needed: Generation) -> Result<(), LifecycleError> {
        self.check_device(device)?;
        if covered.0 < needed.0 {
            return Err(LifecycleError::Uncovered { evidence, needed, covered });
        }
        Ok(())
    }

    /// `Unbound` or `Detached` → `Probing` under a new generation.
    pub fn begin_probe(&self) -> Result<ProbeToken, LifecycleError> {
        let generation = self.advance(None, &[DriverState::Unbound, DriverState::Detached], DriverState::Probing, true)?;
        Ok(ProbeToken { device: self.device, generation })
    }

    /// The device is not there: `Probing` → `Unbound`, nothing was touched.
    pub fn probe_absent(&self, token: ProbeToken) -> Result<(), LifecycleError> {
        let presented = self.token_generation(token.device, token.generation)?;
        self.advance(presented, &[DriverState::Probing], DriverState::Unbound, false).map(drop)
    }

    pub fn probe_passed(&self, token: ProbeToken) -> Result<InitToken, LifecycleError> {
        let presented = self.token_generation(token.device, token.generation)?;
        let generation = self.advance(presented, &[DriverState::Probing], DriverState::Initializing, false)?;
        Ok(InitToken { device: self.device, generation })
    }

    /// `Initializing` → `Active`. Reaching `Active` refills the reset budget.
    pub fn activate(&self, token: InitToken) -> Result<ActiveToken, LifecycleError> {
        let presented = self.token_generation(token.device, token.generation)?;
        let generation = self.advance(presented, &[DriverState::Initializing], DriverState::Active, false)?;
        self.resets.store(0, Ordering::Relaxed);
        Ok(ActiveToken { device: self.device, generation })
    }

    /// `Active` → `Quiescing`. Consumes the active token: no new work can prove itself live.
    pub fn begin_quiesce(&self, token: ActiveToken) -> Result<QuiesceToken, LifecycleError> {
        let presented = self.token_generation(token.device, token.generation)?;
        let generation = self.advance(presented, &[DriverState::Active], DriverState::Quiescing, false)?;
        Ok(QuiesceToken { device: self.device, generation })
    }

    /// Initialization stopped before activation: `Initializing` → `Quiescing`.
    pub fn abort_init(&self, token: InitToken) -> Result<QuiesceToken, LifecycleError> {
        let presented = self.token_generation(token.device, token.generation)?;
        let generation = self.advance(presented, &[DriverState::Initializing], DriverState::Quiescing, false)?;
        Ok(QuiesceToken { device: self.device, generation })
    }

    /// The drain finished and both ledgers retired this generation: `Quiescing` → `Detached`.
    pub fn finish_quiesce(&self, token: QuiesceToken, dma: DmaRetired, irq: IrqRetired) -> Result<(), LifecycleError> {
        let presented = self.token_generation(token.device, token.generation)?;
        self.covers(Evidence::Dma, dma.device, dma.through, token.generation)?;
        self.covers(Evidence::Irq, irq.device, irq.through, token.generation)?;
        self.advance(presented, &[DriverState::Quiescing], DriverState::Detached, false).map(drop)
    }

    /// The drain did not finish in time: `Quiescing` → `Failed`. The DMA ledger must
    /// quarantine the generation's leases; they stay owned until a reset clears the domain.
    pub fn quiesce_timed_out(&self, token: QuiesceToken) -> Result<(), LifecycleError> {
        self.check_device(token.device)?;
        self.fail(token.generation, FailReason::QuiesceTimedOut)
    }

    /// Any live stage → `Failed`. Needs no proof, only the generation, so a stale reporter
    /// cannot fail a newer attachment.
    pub fn fail(&self, generation: Generation, reason: FailReason) -> Result<(), LifecycleError> {
        use DriverState::*;
        self.advance(Some(generation), &[Probing, Initializing, Active, Quiescing, Resetting], Failed, false)?;
        self.fail_reason.store(reason as u32, Ordering::Relaxed);
        Ok(())
    }

    /// `Active`, `Quiescing` or `Failed` → `Resetting` under a new generation, so every token
    /// of the old one goes stale. Bounded by the reset budget.
    pub fn begin_reset(&self, generation: Generation, scope: ResetScope) -> Result<ResetToken, LifecycleError> {
        use DriverState::*;
        let resets = self.resets.load(Ordering::Relaxed);
        if resets >= self.max_resets {
            return Err(LifecycleError::ResetBudgetExhausted { resets });
        }
        let generation = self.advance(Some(generation), &[Active, Quiescing, Failed], Resetting, true)?;
        self.resets.store(resets + 1, Ordering::Relaxed);
        Ok(ResetToken { device: self.device, generation, scope })
    }

    /// The reset completed and the old generations' DMA and interrupt routes are retired:
    /// `Resetting` → `Initializing` under the reset's generation.
    pub fn finish_reset(&self, token: ResetToken, dma: DmaRetired, irq: IrqRetired) -> Result<InitToken, LifecycleError> {
        let presented = self.token_generation(token.device, token.generation)?;
        let old = Generation(token.generation.0 - 1);
        self.covers(Evidence::Dma, dma.device, dma.through, old)?;
        self.covers(Evidence::Irq, irq.device, irq.through, old)?;
        let generation = self.advance(presented, &[DriverState::Resetting], DriverState::Initializing, false)?;
        Ok(InitToken { device: self.device, generation })
    }

    /// Containment was proved from outside (a platform reset, a power cut): `Failed` →
    /// `Detached`, with the same retirement evidence a clean stop needs.
    pub fn detach_failed(&self, generation: Generation, dma: DmaRetired, irq: IrqRetired) -> Result<(), LifecycleError> {
        self.covers(Evidence::Dma, dma.device, dma.through, generation)?;
        self.covers(Evidence::Irq, irq.device, irq.through, generation)?;
        self.advance(Some(generation), &[DriverState::Failed], DriverState::Detached, false).map(drop)
    }

    /// The record for a flight ring: `arg0` packs generation and state as stored, `arg1` holds
    /// the transition count, the resets in a row and the last failure reason.
    pub fn flight(&self) -> DriverFlight {
        let resets = u64::from(self.resets.load(Ordering::Relaxed));
        let transitions = u64::from(self.transitions.load(Ordering::Relaxed));
        let reason = u64::from(self.fail_reason.load(Ordering::Relaxed));
        DriverFlight {
            kind: FlightKind::Lifecycle,
            device: self.device,
            arg0: self.word.load(Ordering::Acquire),
            arg1: transitions << 32 | (resets & 0xFFFF) << 16 | reason & 0xFF,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NIC: DeviceId = DeviceId(4);

    fn retired(device: DeviceId, through: u64) -> (DmaRetired, IrqRetired) {
        (DmaRetired::new(device, Generation(through)), IrqRetired::new(device, Generation(through)))
    }

    #[test]
    fn a_clean_attachment_walks_to_detached_on_evidence() {
        let life = DriverLifecycle::new(NIC, 2);
        assert_eq!(life.state(), (DriverState::Unbound, Generation(0)));
        let probe = life.begin_probe().unwrap();
        assert_eq!((probe.device(), probe.generation()), (NIC, Generation(1)));
        let init = life.probe_passed(probe).unwrap();
        let active = life.activate(init).unwrap();
        assert!(life.is_current(&active));
        assert_eq!(life.state(), (DriverState::Active, Generation(1)));

        let quiesce = life.begin_quiesce(active).unwrap();
        // Evidence for an older generation or another device does not release this one.
        let (dma, irq) = retired(NIC, 0);
        let early = QuiesceToken { device: NIC, generation: Generation(1) };
        assert_eq!(life.finish_quiesce(early, dma, irq), Err(LifecycleError::Uncovered { evidence: Evidence::Dma, needed: Generation(1), covered: Generation(0) }));
        let (dma, _) = retired(NIC, 1);
        let (_, irq) = retired(DeviceId(9), 1);
        let again = QuiesceToken { device: NIC, generation: Generation(1) };
        assert_eq!(life.finish_quiesce(again, dma, irq), Err(LifecycleError::WrongDevice { expected: NIC, found: DeviceId(9) }));
        assert_eq!(life.state().0, DriverState::Quiescing, "refused transitions change nothing");
        let (dma, irq) = retired(NIC, 1);
        life.finish_quiesce(quiesce, dma, irq).unwrap();
        assert_eq!(life.state(), (DriverState::Detached, Generation(1)));
        assert!(!DriverState::Detached.may_own_resources() && DriverState::Failed.may_own_resources());

        // Reattaching starts a new generation; an absent device returns to Unbound.
        let probe = life.begin_probe().unwrap();
        assert_eq!(probe.generation(), Generation(2));
        life.probe_absent(probe).unwrap();
        assert_eq!(life.state(), (DriverState::Unbound, Generation(2)));
        let flight = life.flight();
        assert_eq!((flight.kind, flight.device, flight.arg0), (FlightKind::Lifecycle, NIC, pack(DriverState::Unbound, Generation(2))));
        assert_eq!(flight.arg1 >> 32, 7, "seven transitions so far");
    }

    #[test]
    fn stale_tokens_and_illegal_moves_are_refused() {
        // The table: Failed never reaches Active or Probing without a reset or a proved detach.
        for from in DriverState::ALL {
            for to in DriverState::ALL {
                let allowed = from.may_become(to);
                assert!(!(allowed && from == to), "{from:?} has no self-transition");
            }
        }
        assert!(!DriverState::Failed.may_become(DriverState::Active));
        assert!(!DriverState::Failed.may_become(DriverState::Probing));
        assert!(!DriverState::Unbound.may_become(DriverState::Active));
        assert!(!DriverState::Resetting.may_become(DriverState::Active), "a reset re-initializes first");

        let life = DriverLifecycle::new(NIC, 1);
        let active = life.activate(life.probe_passed(life.begin_probe().unwrap()).unwrap()).unwrap();
        assert_eq!(life.begin_probe().err(), Some(LifecycleError::InvalidTransition { from: DriverState::Active, to: DriverState::Probing }));
        let forged = ActiveToken { device: NIC, generation: Generation(7) };
        assert!(!life.is_current(&forged));
        assert_eq!(life.begin_quiesce(forged).err(), Some(LifecycleError::StaleGeneration { current: Generation(1), presented: Generation(7) }));
        assert_eq!(life.fail(Generation(0), FailReason::DeviceFault), Err(LifecycleError::StaleGeneration { current: Generation(1), presented: Generation(0) }));
        let other = ActiveToken { device: DeviceId(5), generation: Generation(1) };
        assert!(!life.is_current(&other));

        // A fault fails the attachment; the hot path's token goes stale at once.
        life.fail(Generation(1), FailReason::DeviceFault).unwrap();
        assert!(!life.is_current(&active));
        assert_eq!(life.fail_reason(), FailReason::DeviceFault);
        assert_eq!(life.begin_quiesce(active).err(), Some(LifecycleError::InvalidTransition { from: DriverState::Failed, to: DriverState::Quiescing }));
        // Failed leaves only with containment evidence covering its generation.
        let (dma, irq) = retired(NIC, 0);
        assert_eq!(life.detach_failed(Generation(1), dma, irq), Err(LifecycleError::Uncovered { evidence: Evidence::Dma, needed: Generation(1), covered: Generation(0) }));
        let (dma, irq) = retired(NIC, 1);
        life.detach_failed(Generation(1), dma, irq).unwrap();
        assert_eq!(life.state(), (DriverState::Detached, Generation(1)));
    }

    #[test]
    fn resets_start_new_generations_within_a_budget() {
        let life = DriverLifecycle::new(NIC, 2);
        let active = life.activate(life.probe_passed(life.begin_probe().unwrap()).unwrap()).unwrap();
        let quiesce = life.begin_quiesce(active).unwrap();
        life.quiesce_timed_out(quiesce).unwrap();
        assert_eq!((life.state().0, life.fail_reason()), (DriverState::Failed, FailReason::QuiesceTimedOut));

        let reset = life.begin_reset(Generation(1), ResetScope::Function).unwrap();
        assert_eq!((reset.generation(), reset.scope()), (Generation(2), ResetScope::Function));
        // Generation 1's quarantined DMA must be retired before the device re-initializes.
        let (dma, irq) = retired(NIC, 0);
        let early = ResetToken { device: NIC, generation: Generation(2), scope: ResetScope::Function };
        assert!(matches!(life.finish_reset(early, dma, irq), Err(LifecycleError::Uncovered { needed: Generation(1), .. })));
        let (dma, irq) = retired(NIC, 1);
        let init = life.finish_reset(reset, dma, irq).unwrap();
        assert_eq!(init.generation(), Generation(2));
        life.fail(Generation(2), FailReason::InitFailed).unwrap();

        // Two resets in a row without reaching Active spend the budget.
        let reset = life.begin_reset(Generation(2), ResetScope::PhysicalDevice).unwrap();
        life.fail(reset.generation(), FailReason::ResetFailed).unwrap();
        assert_eq!(life.begin_reset(Generation(3), ResetScope::PhysicalDevice).err(), Some(LifecycleError::ResetBudgetExhausted { resets: 2 }));
        assert_eq!(life.state(), (DriverState::Failed, Generation(3)), "the device stays failed for the supervisor");

        // Reaching Active refills it.
        let fresh = DriverLifecycle::new(NIC, 1);
        let active = fresh.activate(fresh.probe_passed(fresh.begin_probe().unwrap()).unwrap()).unwrap();
        let reset = fresh.begin_reset(active.generation(), ResetScope::Queue).unwrap();
        assert!(!fresh.is_current(&active), "a reset retires the old token");
        let (dma, irq) = retired(NIC, 1);
        let active = fresh.activate(fresh.finish_reset(reset, dma, irq).unwrap()).unwrap();
        assert!(fresh.is_current(&active) && fresh.begin_reset(active.generation(), ResetScope::Queue).is_ok());
    }
}
