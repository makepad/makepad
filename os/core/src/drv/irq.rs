//! Interrupt routes: registration by device generation, raw acknowledgement, storm governance.
//!
//! An interrupt says "look at the producer"; the producer's completion state stays the truth.
//! The top half calls [`IrqRegistry::claim`] with the controller's full raw acknowledgement (a
//! GICv2 IAR with its CPU bits, an AIC event word) and gets an [`IrqAckToken`] back, delivered
//! or dropped. The raw value leaves the registry only as the [`Eoi`] that
//! [`IrqRegistry::complete`] or [`IrqRegistry::finish_dropped`] returns, so nothing
//! re-derives an acknowledgement from a decoded line number, and the per-route count of
//! outstanding acknowledgements shows a leaked one.
//!
//! A route belongs to a `(DeviceId, Generation)`. Unregistering leaves a tombstone: an
//! interrupt that arrives after it is dropped and counted as late, never handed to whoever
//! registers the route next, and the route cannot be registered again while any handler of
//! the old owner is still running.
//!
//! Retiring a device first raises the oldest generation it may register, then looks at its
//! routes. A registration re-reads that floor once its slot is reserved, and a reserved slot
//! counts as in flight, so no route of a retired generation goes live after the evidence.
//!
//! Rate alone cannot tell a busy NIC from a wedged level line, so the bottom half reports
//! whether each wakeup found work ([`Progress`]). Per window: too many arrivals with useful
//! progress throttles (coalesces) and never masks; too many arrivals or empty wakeups with no
//! progress is a bad window, and `mask_after` bad windows in a row mask the source as a fault
//! until the recovery owner calls [`IrqRegistry::rearm`]. A calm window lifts a throttle.
//!
//! Every slot is atomics only: the top half takes no lock and loops on nothing, and the cold
//! registration paths race safely with it.
#![forbid(unsafe_code)]

use super::lifecycle::{GenerationFloors, IrqRetired};
use super::resources::{DeviceId, Generation, Trigger};
use super::{DriverFlight, FlightKind};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

// A slot word is `generation << 8 | flags`. Free is all zero; LIVE and TOMBSTONE keep the
// storm bits; REGISTERING marks a registration in progress over a free or tombstoned word.
const STORM_MASK: u64 = 0b11;
const LIVE: u64 = 1 << 2;
const TOMBSTONE: u64 = 1 << 3;
const REGISTERING: u64 = 1 << 4;
const FLAGS: u64 = 0xFF;
const GEN_SHIFT: u32 = 8;
const MAX_GENERATION: u64 = u64::MAX >> GEN_SHIFT;
/// No window started yet, or not masked.
const NONE: u64 = u64::MAX;

const fn generation_of(word: u64) -> Generation {
    Generation(word >> GEN_SHIFT)
}

/// A route's slot index. The kernel maps `(controller, source)` to it once, at registration,
/// so the top half indexes and never searches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RouteId(pub u16);

/// How often a source may fire and how much of it may be empty before it is governed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StormPolicy {
    pub window_ns: u64,
    /// Arrivals per window above which the source is busy (useful) or storming (not).
    pub max_arrivals: u32,
    /// Empty wakeups per window above which a source with no useful progress is storming.
    pub max_empty: u32,
    /// Bad windows in a row that mask the source as a fault.
    pub mask_after: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum StormState {
    Normal = 0,
    /// Coalesced: the source is re-enabled no sooner than the policy's spacing allows.
    Throttled = 1,
    /// Masked as a fault; only the recovery owner's [`IrqRegistry::rearm`] lifts it.
    MaskedFault = 2,
}

impl StormState {
    const fn from_word(word: u64) -> Self {
        match word & STORM_MASK {
            0 => Self::Normal,
            1 => Self::Throttled,
            _ => Self::MaskedFault,
        }
    }
}

const fn trigger_code(trigger: Trigger) -> u32 {
    match trigger {
        Trigger::Edge => 0,
        Trigger::Level => 1,
        Trigger::Message => 2,
        Trigger::AutoMaskedEvent => 3,
    }
}

const fn trigger_from(code: u32) -> Trigger {
    match code {
        0 => Trigger::Edge,
        1 => Trigger::Level,
        2 => Trigger::Message,
        _ => Trigger::AutoMaskedEvent,
    }
}

/// One registered route of one device generation. A handle of an older generation is stale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IrqHandle {
    route: RouteId,
    owner: DeviceId,
    generation: Generation,
}

impl IrqHandle {
    pub const fn route(&self) -> RouteId {
        self.route
    }

    pub const fn owner(&self) -> DeviceId {
        self.owner
    }

    pub const fn generation(&self) -> Generation {
        self.generation
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenKind {
    /// Handed to the owner; counted in flight until completed.
    Delivered,
    /// Dropped on a registered or tombstoned route; counted in flight until finished.
    Dropped,
    /// Spurious: no route to charge.
    Uncounted,
}

/// One acknowledged interrupt. The controller needs its exact raw value back as the EOI,
/// which only [`IrqRegistry::complete`] or [`IrqRegistry::finish_dropped`] releases.
#[must_use = "an acknowledged interrupt must be completed or finished so its controller gets the EOI"]
#[derive(Debug, PartialEq, Eq)]
pub struct IrqAckToken {
    route: RouteId,
    raw: u32,
    generation: Generation,
    kind: TokenKind,
}

impl IrqAckToken {
    pub const fn route(&self) -> RouteId {
        self.route
    }

    /// The route's generation when the interrupt was claimed; zero for a spurious one.
    pub const fn generation(&self) -> Generation {
        self.generation
    }
}

/// The controller's end-of-interrupt value: the raw acknowledgement, unchanged.
#[must_use = "the controller is waiting for this end-of-interrupt write"]
#[derive(Debug, PartialEq, Eq)]
pub struct Eoi {
    raw: u32,
}

impl Eoi {
    pub const fn raw(&self) -> u32 {
        self.raw
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropReason {
    /// The route was unregistered: an interrupt of a retired generation, counted per route.
    Late,
    /// No route was ever registered here, or the route is out of range: counted globally.
    Spurious,
    /// The source is masked as a fault.
    Masked,
}

#[derive(Debug, PartialEq, Eq)]
pub enum IrqClaim {
    Deliver { token: IrqAckToken, owner: DeviceId, generation: Generation },
    /// Not for any live owner; the token still carries the EOI the controller needs.
    Dropped { token: IrqAckToken, reason: DropReason },
}

/// What the bottom half's wakeup found at the producer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// It retired this many completions.
    Useful(u32),
    /// Nothing to do: the interrupt brought no work.
    Empty,
}

/// What to do with the source after its EOI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IrqAction {
    Unmask,
    /// Coalesce: re-enable the source no earlier than `until_ns`.
    Throttle { until_ns: u64 },
    /// Leave the source masked: it is a fault, or its route is retired.
    KeepMasked,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Completion {
    pub eoi: Eoi,
    pub action: IrqAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IrqError {
    OutOfRange { route: RouteId },
    /// Registered, being registered, or tombstoned with a handler of its old owner in flight.
    Busy { route: RouteId },
    /// A zero window or a zero `mask_after`.
    BadPolicy,
    /// The generation does not fit the slot word's 56 bits.
    GenerationTooLarge,
    NotRegistered { route: RouteId },
    WrongOwner { route: RouteId, owner: DeviceId },
    StaleGeneration { route: RouteId, current: Generation, presented: Generation },
    /// Handlers of the retired owner still hold acknowledgements, or the route is being
    /// registered right now (counted as one).
    HandlersInFlight { route: RouteId, outstanding: u32 },
    NotMasked { route: RouteId },
}

/// One route's state as diagnostics and the flight recorder see it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IrqDiagnostics {
    pub route: RouteId,
    pub owner: DeviceId,
    pub generation: Generation,
    pub trigger: Trigger,
    pub state: StormState,
    /// Unregistered: the storm state is the one it had when retired.
    pub retired: bool,
    pub arrivals: u64,
    pub useful: u64,
    pub empty: u64,
    pub late: u64,
    pub outstanding: u32,
    pub masked_since_ns: Option<u64>,
}

impl IrqDiagnostics {
    /// The flight record. `arg0`: the generation's low 40 bits `<< 24`, outstanding
    /// acknowledgements (saturated to 16 bits) `<< 8`, bit 2 retired, bits 0-1 the storm state.
    /// `arg1`: four 16-bit saturated counters, arrivals, useful `<< 16`, empty `<< 32`, late
    /// `<< 48`.
    pub fn flight(&self) -> DriverFlight {
        let sat16 = |v: u64| v.min(0xFFFF);
        let arg0 = (self.generation.0 & ((1 << 40) - 1)) << 24
            | sat16(u64::from(self.outstanding)) << 8
            | u64::from(self.retired) << 2
            | self.state as u64;
        let arg1 = sat16(self.arrivals) | sat16(self.useful) << 16 | sat16(self.empty) << 32 | sat16(self.late) << 48;
        DriverFlight { kind: FlightKind::Irq, device: self.owner, arg0, arg1 }
    }
}

#[repr(C, align(64))]
struct Slot {
    // Touched by every top half.
    word: AtomicU64,
    in_flight: AtomicU32,
    owner: AtomicU32,
    arrivals: AtomicU64,
    window_start_ns: AtomicU64,
    window_arrivals: AtomicU32,
    window_empty: AtomicU32,
    window_useful: AtomicU32,
    bad_windows: AtomicU32,
    // Bottom half, registration and diagnostics.
    useful: AtomicU64,
    empty: AtomicU64,
    late: AtomicU64,
    masked_since_ns: AtomicU64,
    window_ns: AtomicU64,
    max_arrivals: AtomicU32,
    max_empty: AtomicU32,
    mask_after: AtomicU32,
    trigger: AtomicU32,
}

impl Slot {
    const fn new() -> Self {
        Self {
            word: AtomicU64::new(0),
            in_flight: AtomicU32::new(0),
            owner: AtomicU32::new(0),
            arrivals: AtomicU64::new(0),
            window_start_ns: AtomicU64::new(NONE),
            window_arrivals: AtomicU32::new(0),
            window_empty: AtomicU32::new(0),
            window_useful: AtomicU32::new(0),
            bad_windows: AtomicU32::new(0),
            useful: AtomicU64::new(0),
            empty: AtomicU64::new(0),
            late: AtomicU64::new(0),
            masked_since_ns: AtomicU64::new(NONE),
            window_ns: AtomicU64::new(0),
            max_arrivals: AtomicU32::new(0),
            max_empty: AtomicU32::new(0),
            mask_after: AtomicU32::new(0),
            trigger: AtomicU32::new(0),
        }
    }

    fn reset_window(&self) {
        self.window_start_ns.store(NONE, Ordering::Relaxed);
        self.window_arrivals.store(0, Ordering::Relaxed);
        self.window_empty.store(0, Ordering::Relaxed);
        self.window_useful.store(0, Ordering::Relaxed);
        self.bad_windows.store(0, Ordering::Relaxed);
        self.masked_since_ns.store(NONE, Ordering::Relaxed);
    }

    /// The minimum spacing between deliveries that keeps the source at its allowed rate.
    fn spacing_ns(&self) -> u64 {
        (self.window_ns.load(Ordering::Relaxed) / u64::from(self.max_arrivals.load(Ordering::Relaxed).max(1))).max(1)
    }

    /// Retires a live word of `generation`, keeping its storm bits. Retries only when a
    /// concurrent storm transition moved the word: lock-free, and cold.
    fn bury(&self, mut word: u64, generation: Generation) -> bool {
        loop {
            if word & LIVE == 0 || generation_of(word) != generation {
                return false;
            }
            let buried = (word & !LIVE) | TOMBSTONE;
            match self.word.compare_exchange(word, buried, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return true,
                Err(current) => word = current,
            }
        }
    }
}

/// The routes of one controller domain, `N` slots indexed by [`RouteId`].
pub struct IrqRegistry<const N: usize> {
    slots: [Slot; N],
    floors: GenerationFloors,
    spurious: AtomicU64,
}

impl<const N: usize> IrqRegistry<N> {
    pub const fn new() -> Self {
        assert!(N <= u16::MAX as usize + 1, "a RouteId indexes at most 65536 slots");
        Self { slots: [const { Slot::new() }; N], floors: GenerationFloors::new(), spurious: AtomicU64::new(0) }
    }

    fn slot(&self, route: RouteId) -> Result<&Slot, IrqError> {
        self.slots.get(usize::from(route.0)).ok_or(IrqError::OutOfRange { route })
    }

    /// Registers `route` for `owner`'s `generation`. A tombstoned route is reused only after
    /// every handler of its previous owner finished, and by the same owner only under a newer
    /// generation, so a late interrupt never reaches an owner that cannot tell it apart.
    pub fn register(&self, route: RouteId, owner: DeviceId, generation: Generation, trigger: Trigger, policy: StormPolicy) -> Result<IrqHandle, IrqError> {
        self.register_with(route, owner, generation, trigger, policy, || {})
    }

    /// [`Self::register`], running `publish` while the slot is reserved: what the caller keeps
    /// per route (its handler) changes only once the route is won, and before any claim can
    /// deliver under the new generation.
    pub fn register_with(&self, route: RouteId, owner: DeviceId, generation: Generation, trigger: Trigger, policy: StormPolicy, publish: impl FnOnce()) -> Result<IrqHandle, IrqError> {
        let slot = self.slot(route)?;
        if policy.window_ns == 0 || policy.mask_after == 0 {
            return Err(IrqError::BadPolicy);
        }
        if generation.0 > MAX_GENERATION {
            return Err(IrqError::GenerationTooLarge);
        }
        let word = slot.word.load(Ordering::SeqCst);
        if word & (LIVE | REGISTERING) != 0 {
            return Err(IrqError::Busy { route });
        }
        let current = generation_of(word);
        if word & TOMBSTONE != 0 && slot.owner.load(Ordering::Relaxed) == owner.0 && generation.0 <= current.0 {
            return Err(IrqError::StaleGeneration { route, current, presented: generation });
        }
        slot.word
            .compare_exchange(word, word | REGISTERING, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| IrqError::Busy { route })?;
        // Read after the reservation: a claim either saw the old word (and is counted here) or
        // sees the reservation and drops.
        if slot.in_flight.load(Ordering::SeqCst) != 0 {
            slot.word.store(word, Ordering::SeqCst);
            return Err(IrqError::Busy { route });
        }
        // Read after the reservation: a retirement either raised the floor before this, or
        // finds the reserved slot in its scan.
        let oldest = self.floors.oldest(owner);
        if generation.0 < oldest.0 {
            slot.word.store(word, Ordering::SeqCst);
            return Err(IrqError::StaleGeneration { route, current: oldest, presented: generation });
        }
        slot.owner.store(owner.0, Ordering::Relaxed);
        slot.trigger.store(trigger_code(trigger), Ordering::Relaxed);
        slot.window_ns.store(policy.window_ns, Ordering::Relaxed);
        slot.max_arrivals.store(policy.max_arrivals, Ordering::Relaxed);
        slot.max_empty.store(policy.max_empty, Ordering::Relaxed);
        slot.mask_after.store(policy.mask_after, Ordering::Relaxed);
        for counter in [&slot.arrivals, &slot.useful, &slot.empty, &slot.late] {
            counter.store(0, Ordering::Relaxed);
        }
        slot.reset_window();
        publish();
        slot.word.store(generation.0 << GEN_SHIFT | LIVE, Ordering::SeqCst);
        Ok(IrqHandle { route, owner, generation })
    }

    fn spurious_claim(&self, route: RouteId, raw: u32) -> IrqClaim {
        self.spurious.fetch_add(1, Ordering::Relaxed);
        let token = IrqAckToken { route, raw, generation: Generation::ZERO, kind: TokenKind::Uncounted };
        IrqClaim::Dropped { token, reason: DropReason::Spurious }
    }

    /// The top half: one bounded look at the route, no lock, no loop. `raw` is the
    /// controller's full acknowledgement value, kept for the EOI.
    pub fn claim(&self, route: RouteId, raw: u32, now_ns: u64) -> IrqClaim {
        let Some(slot) = self.slots.get(usize::from(route.0)) else {
            return self.spurious_claim(route, raw);
        };
        if slot.word.load(Ordering::Acquire) & FLAGS == 0 {
            return self.spurious_claim(route, raw);
        }
        // Count ourselves in flight before reading the word for real, so an unregister either
        // sees us or we see its tombstone.
        slot.in_flight.fetch_add(1, Ordering::SeqCst);
        let word = slot.word.load(Ordering::SeqCst);
        let generation = generation_of(word);
        let token = |kind| IrqAckToken { route, raw, generation, kind };
        if word & LIVE != 0 {
            slot.arrivals.fetch_add(1, Ordering::Relaxed);
            slot.window_arrivals.fetch_add(1, Ordering::Relaxed);
            let _ = slot.window_start_ns.compare_exchange(NONE, now_ns, Ordering::Relaxed, Ordering::Relaxed);
            if StormState::from_word(word) == StormState::MaskedFault {
                return IrqClaim::Dropped { token: token(TokenKind::Dropped), reason: DropReason::Masked };
            }
            let owner = DeviceId(slot.owner.load(Ordering::Relaxed));
            return IrqClaim::Deliver { token: token(TokenKind::Delivered), owner, generation };
        }
        if word & TOMBSTONE != 0 {
            slot.late.fetch_add(1, Ordering::Relaxed);
            return IrqClaim::Dropped { token: token(TokenKind::Dropped), reason: DropReason::Late };
        }
        slot.in_flight.fetch_sub(1, Ordering::SeqCst);
        self.spurious_claim(route, raw)
    }

    /// The bottom half finished with a delivered interrupt: charges its progress, governs the
    /// source, and returns the EOI and what to do with the source. A dropped token gets its
    /// EOI and `KeepMasked`.
    pub fn complete(&self, token: IrqAckToken, progress: Progress, now_ns: u64) -> Completion {
        if token.kind != TokenKind::Delivered {
            return Completion { eoi: self.finish_dropped(token), action: IrqAction::KeepMasked };
        }
        let slot = &self.slots[usize::from(token.route.0)];
        match progress {
            Progress::Useful(count) => {
                slot.useful.fetch_add(u64::from(count), Ordering::Relaxed);
                slot.window_useful.fetch_add(count, Ordering::Relaxed);
            }
            Progress::Empty => {
                slot.empty.fetch_add(1, Ordering::Relaxed);
                slot.window_empty.fetch_add(1, Ordering::Relaxed);
            }
        }
        let action = Self::govern(slot, token.generation, now_ns);
        slot.in_flight.fetch_sub(1, Ordering::SeqCst);
        Completion { eoi: Eoi { raw: token.raw }, action }
    }

    /// The EOI of a dropped (late, spurious or masked) interrupt.
    pub fn finish_dropped(&self, token: IrqAckToken) -> Eoi {
        if token.kind != TokenKind::Uncounted {
            self.slots[usize::from(token.route.0)].in_flight.fetch_sub(1, Ordering::SeqCst);
        }
        Eoi { raw: token.raw }
    }

    /// Closes the window when it has run its length (one completer wins the swap), then maps
    /// the route's storm state to the action for this completion.
    fn govern(slot: &Slot, generation: Generation, now_ns: u64) -> IrqAction {
        let start = slot.window_start_ns.load(Ordering::Relaxed);
        if start == NONE {
            let _ = slot.window_start_ns.compare_exchange(NONE, now_ns, Ordering::Relaxed, Ordering::Relaxed);
        } else if now_ns.saturating_sub(start) >= slot.window_ns.load(Ordering::Relaxed)
            && slot.window_start_ns.compare_exchange(start, now_ns, Ordering::AcqRel, Ordering::Relaxed).is_ok()
        {
            Self::close_window(slot, generation, now_ns);
        }
        let word = slot.word.load(Ordering::Acquire);
        if word & LIVE == 0 || generation_of(word) != generation {
            return IrqAction::KeepMasked;
        }
        match StormState::from_word(word) {
            StormState::Normal => IrqAction::Unmask,
            StormState::Throttled => IrqAction::Throttle { until_ns: now_ns.saturating_add(slot.spacing_ns()) },
            StormState::MaskedFault => IrqAction::KeepMasked,
        }
    }

    fn close_window(slot: &Slot, generation: Generation, now_ns: u64) {
        let arrivals = slot.window_arrivals.swap(0, Ordering::Relaxed);
        let empty = slot.window_empty.swap(0, Ordering::Relaxed);
        let useful = slot.window_useful.swap(0, Ordering::Relaxed);
        let max_arrivals = slot.max_arrivals.load(Ordering::Relaxed);
        let max_empty = slot.max_empty.load(Ordering::Relaxed);
        let word = slot.word.load(Ordering::Acquire);
        if word & LIVE == 0 || generation_of(word) != generation {
            return;
        }
        let over = arrivals > max_arrivals;
        let bad = (over || empty > max_empty) && useful == 0;
        let storm = StormState::from_word(word);
        let next = match storm {
            StormState::MaskedFault => return,
            _ if bad => {
                let bad_windows = slot.bad_windows.fetch_add(1, Ordering::Relaxed) + 1;
                if bad_windows >= slot.mask_after.load(Ordering::Relaxed) {
                    slot.masked_since_ns.store(now_ns, Ordering::Relaxed);
                    StormState::MaskedFault
                } else {
                    StormState::Throttled
                }
            }
            _ => {
                slot.bad_windows.store(0, Ordering::Relaxed);
                let calm = arrivals <= max_arrivals / 2 && empty <= max_empty;
                if over || (storm == StormState::Throttled && !calm) {
                    StormState::Throttled
                } else {
                    StormState::Normal
                }
            }
        };
        if next != storm {
            let _ = slot.word.compare_exchange(word, (word & !STORM_MASK) | next as u64, Ordering::AcqRel, Ordering::Relaxed);
        }
    }

    fn check_handle(slot: &Slot, word: u64, handle: &IrqHandle) -> Result<(), IrqError> {
        let route = handle.route;
        if word & (LIVE | TOMBSTONE) == 0 {
            return Err(IrqError::NotRegistered { route });
        }
        let current = generation_of(word);
        if current != handle.generation {
            return Err(IrqError::StaleGeneration { route, current, presented: handle.generation });
        }
        let owner = DeviceId(slot.owner.load(Ordering::Relaxed));
        if owner != handle.owner {
            return Err(IrqError::WrongOwner { route, owner });
        }
        Ok(())
    }

    /// Retires the route: tombstones it first, so new interrupts drop as late, then reports
    /// `HandlersInFlight` while the old owner still holds acknowledgements. Call again until
    /// it returns `Ok`; a retired route answers idempotently.
    pub fn unregister(&self, handle: IrqHandle) -> Result<(), IrqError> {
        let slot = self.slot(handle.route)?;
        let word = slot.word.load(Ordering::SeqCst);
        Self::check_handle(slot, word, &handle)?;
        slot.bury(word, handle.generation);
        match slot.in_flight.load(Ordering::SeqCst) {
            0 => Ok(()),
            outstanding => Err(IrqError::HandlersInFlight { route: handle.route, outstanding }),
        }
    }

    /// Retires every route of `device` from generation `through` or older and proves none of
    /// their handlers still runs. Registrations of those generations are refused from here on,
    /// evidence or not. A slot being registered counts as in flight, whoever is taking it. A
    /// device with no routes gets the evidence directly.
    pub fn retire_device(&self, device: DeviceId, through: Generation) -> Result<IrqRetired, IrqError> {
        self.retire_device_with(device, through, |_| {})
    }

    /// [`Self::retire_device`], running `clear` for each retired route once none of its
    /// handlers runs. The route stays reserved meanwhile, so `clear` never touches what a new
    /// owner published. It may run again for a route retired earlier.
    pub fn retire_device_with(&self, device: DeviceId, through: Generation, mut clear: impl FnMut(RouteId)) -> Result<IrqRetired, IrqError> {
        self.floors.retire(device, through);
        let mut busy = None;
        for (index, slot) in self.slots.iter().enumerate() {
            let route = RouteId(index as u16);
            let word = slot.word.load(Ordering::SeqCst);
            if word & REGISTERING != 0 {
                busy = busy.or(Some((route, slot.in_flight.load(Ordering::SeqCst).max(1))));
                continue;
            }
            if word & (LIVE | TOMBSTONE) == 0 || generation_of(word).0 > through.0 || slot.owner.load(Ordering::Relaxed) != device.0 {
                continue;
            }
            slot.bury(word, generation_of(word));
            let outstanding = slot.in_flight.load(Ordering::SeqCst);
            if outstanding != 0 {
                busy = busy.or(Some((route, outstanding)));
                continue;
            }
            let word = slot.word.load(Ordering::SeqCst);
            let reserved = word & (TOMBSTONE | REGISTERING) == TOMBSTONE
                && slot.word.compare_exchange(word, word | REGISTERING, Ordering::SeqCst, Ordering::SeqCst).is_ok();
            if reserved {
                clear(route);
                slot.word.store(word, Ordering::SeqCst);
            } else {
                // Someone is taking the route over; look again once that settled.
                busy = busy.or(Some((route, 1)));
            }
        }
        match busy {
            Some((route, outstanding)) => Err(IrqError::HandlersInFlight { route, outstanding }),
            None => Ok(IrqRetired::new(device, through)),
        }
    }

    /// The recovery owner re-enables a source masked as a fault, with a fresh window.
    pub fn rearm(&self, handle: &IrqHandle) -> Result<(), IrqError> {
        let slot = self.slot(handle.route)?;
        let word = slot.word.load(Ordering::SeqCst);
        Self::check_handle(slot, word, handle)?;
        if word & LIVE == 0 {
            return Err(IrqError::NotRegistered { route: handle.route });
        }
        if StormState::from_word(word) != StormState::MaskedFault {
            return Err(IrqError::NotMasked { route: handle.route });
        }
        slot.reset_window();
        slot.word
            .compare_exchange(word, word & !STORM_MASK, Ordering::SeqCst, Ordering::SeqCst)
            .map(drop)
            .map_err(|_| IrqError::Busy { route: handle.route })
    }

    /// Acknowledgements claimed on `route` and not yet completed or finished.
    pub fn outstanding(&self, route: RouteId) -> u32 {
        self.slot(route).map_or(0, |slot| slot.in_flight.load(Ordering::Acquire))
    }

    /// Interrupts that arrived on no registered route.
    pub fn spurious(&self) -> u64 {
        self.spurious.load(Ordering::Relaxed)
    }

    /// The route's state, live or retired; `None` for a route never registered.
    pub fn diagnostics(&self, route: RouteId) -> Option<IrqDiagnostics> {
        let slot = self.slot(route).ok()?;
        let word = slot.word.load(Ordering::Acquire);
        if word & (LIVE | TOMBSTONE) == 0 || word & REGISTERING != 0 {
            return None;
        }
        let masked = slot.masked_since_ns.load(Ordering::Relaxed);
        Some(IrqDiagnostics {
            route,
            owner: DeviceId(slot.owner.load(Ordering::Relaxed)),
            generation: generation_of(word),
            trigger: trigger_from(slot.trigger.load(Ordering::Relaxed)),
            state: StormState::from_word(word),
            retired: word & TOMBSTONE != 0,
            arrivals: slot.arrivals.load(Ordering::Relaxed),
            useful: slot.useful.load(Ordering::Relaxed),
            empty: slot.empty.load(Ordering::Relaxed),
            late: slot.late.load(Ordering::Relaxed),
            outstanding: slot.in_flight.load(Ordering::Relaxed),
            masked_since_ns: (masked != NONE).then_some(masked),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;
    const NIC: DeviceId = DeviceId(4);
    const GPU: DeviceId = DeviceId(5);
    const POLICY: StormPolicy = StormPolicy { window_ns: MS, max_arrivals: 100, max_empty: 10, mask_after: 3 };

    fn deliver(claim: IrqClaim) -> IrqAckToken {
        match claim {
            IrqClaim::Deliver { token, .. } => token,
            IrqClaim::Dropped { reason, .. } => panic!("dropped as {reason:?}"),
        }
    }

    fn dropped(claim: IrqClaim) -> (IrqAckToken, DropReason) {
        match claim {
            IrqClaim::Dropped { token, reason } => (token, reason),
            IrqClaim::Deliver { owner, .. } => panic!("delivered to {owner:?}"),
        }
    }

    /// `count` interrupts `step_ns` apart from `from_ns`, each serviced with `progress`;
    /// returns the last action (`KeepMasked` for a dropped one).
    fn burst(reg: &IrqRegistry<4>, route: RouteId, from_ns: u64, count: u64, step_ns: u64, progress: Progress) -> IrqAction {
        let mut last = IrqAction::Unmask;
        for i in 0..count {
            let now = from_ns + i * step_ns;
            last = match reg.claim(route, 0x21, now) {
                IrqClaim::Deliver { token, .. } => reg.complete(token, progress, now).action,
                IrqClaim::Dropped { token, .. } => {
                    let _ = reg.finish_dropped(token);
                    IrqAction::KeepMasked
                }
            };
        }
        last
    }

    #[test]
    fn acknowledgements_return_the_exact_raw_value_as_eoi() {
        let reg = IrqRegistry::<4>::new();
        let route = RouteId(1);
        let handle = reg.register(route, NIC, Generation(1), Trigger::Level, POLICY).unwrap();
        assert_eq!((handle.route(), handle.owner(), handle.generation()), (route, NIC, Generation(1)));
        // A GICv2 IAR for SGI 5 sent by CPU 3: the CPU bits must come back in the EOI.
        let iar = 3 << 10 | 5;
        let IrqClaim::Deliver { token, owner, generation } = reg.claim(route, iar, 10) else { panic!("not delivered") };
        assert_eq!((owner, generation, token.route(), token.generation()), (NIC, Generation(1), route, Generation(1)));
        // A nested claim on another CPU: both are outstanding until completed.
        let nested = deliver(reg.claim(route, 0x2A, 11));
        assert_eq!(reg.outstanding(route), 2);
        let done = reg.complete(token, Progress::Useful(1), 20);
        assert_eq!((done.eoi.raw(), done.action), (iar, IrqAction::Unmask));
        assert_eq!(reg.outstanding(route), 1, "a leaked acknowledgement stays visible");
        assert_eq!(reg.unregister(handle), Err(IrqError::HandlersInFlight { route, outstanding: 1 }));
        // The route is already retired, so the nested completion keeps the source masked.
        assert_eq!(reg.complete(nested, Progress::Useful(1), 21), Completion { eoi: Eoi { raw: 0x2A }, action: IrqAction::KeepMasked });
        assert_eq!((reg.outstanding(route), reg.unregister(handle)), (0, Ok(())));

        // Registration errors.
        assert_eq!(reg.register(RouteId(4), NIC, Generation(1), Trigger::Edge, POLICY).err(), Some(IrqError::OutOfRange { route: RouteId(4) }));
        assert_eq!(reg.register(RouteId(0), NIC, Generation(1), Trigger::Edge, StormPolicy { window_ns: 0, ..POLICY }).err(), Some(IrqError::BadPolicy));
        assert_eq!(reg.register(RouteId(0), NIC, Generation(1 << 56), Trigger::Edge, POLICY).err(), Some(IrqError::GenerationTooLarge));
        let msi = reg.register(RouteId(0), GPU, Generation(1), Trigger::Message, POLICY).unwrap();
        assert_eq!(reg.register(RouteId(0), NIC, Generation(9), Trigger::Edge, POLICY).err(), Some(IrqError::Busy { route: RouteId(0) }));
        assert_eq!(reg.diagnostics(RouteId(0)).map(|d| (d.owner, d.trigger, d.retired)), Some((GPU, Trigger::Message, false)));
        assert_eq!(reg.unregister(IrqHandle { owner: NIC, ..msi }), Err(IrqError::WrongOwner { route: RouteId(0), owner: GPU }));
    }

    #[test]
    fn late_interrupts_never_reach_the_next_owner() {
        let reg = IrqRegistry::<4>::new();
        let route = RouteId(2);
        let old = reg.register(route, NIC, Generation(1), Trigger::Level, POLICY).unwrap();
        let running = deliver(reg.claim(route, 0x42, 100));
        assert_eq!(reg.unregister(old), Err(IrqError::HandlersInFlight { route, outstanding: 1 }));

        // After the tombstone, the device's interrupts are dropped and counted as late.
        let (late, reason) = dropped(reg.claim(route, 0x42, 200));
        assert_eq!((reason, late.generation()), (DropReason::Late, Generation(1)));
        let diag = reg.diagnostics(route).unwrap();
        assert_eq!((diag.retired, diag.late, diag.outstanding, diag.generation), (true, 1, 2, Generation(1)));

        // The route cannot be taken while either the handler or the late EOI is in flight.
        assert_eq!(reg.register(route, NIC, Generation(2), Trigger::Level, POLICY).err(), Some(IrqError::Busy { route }));
        assert_eq!(reg.complete(running, Progress::Useful(1), 300).action, IrqAction::KeepMasked);
        assert_eq!(reg.register(route, GPU, Generation(1), Trigger::Level, POLICY).err(), Some(IrqError::Busy { route }));
        assert_eq!(reg.finish_dropped(late).raw(), 0x42, "a late interrupt still gets its EOI");
        assert_eq!(reg.unregister(old), Ok(()), "retiring a retired route is idempotent");

        // The same owner comes back only under a newer generation.
        assert_eq!(reg.register(route, NIC, Generation(1), Trigger::Level, POLICY).err(),
            Some(IrqError::StaleGeneration { route, current: Generation(1), presented: Generation(1) }));
        let new = reg.register(route, NIC, Generation(2), Trigger::Level, POLICY).unwrap();
        let IrqClaim::Deliver { token, generation, .. } = reg.claim(route, 0x42, 400) else { panic!("not delivered") };
        assert_eq!(generation, Generation(2));
        assert_eq!(reg.unregister(old), Err(IrqError::StaleGeneration { route, current: Generation(2), presented: Generation(1) }));
        assert_eq!(reg.diagnostics(route).map(|d| (d.late, d.arrivals, d.retired)), Some((0, 1, false)), "counters belong to a registration");
        let _ = reg.complete(token, Progress::Useful(1), 401);
        assert_eq!(reg.unregister(new), Ok(()));
    }

    #[test]
    fn spurious_interrupts_are_counted_and_still_acknowledged() {
        let reg = IrqRegistry::<4>::new();
        let (token, reason) = dropped(reg.claim(RouteId(9), 1023, 0));
        assert_eq!((reason, token.generation()), (DropReason::Spurious, Generation::ZERO));
        assert_eq!(reg.finish_dropped(token).raw(), 1023);
        let (token, reason) = dropped(reg.claim(RouteId(0), 0x77, 0));
        assert_eq!(reason, DropReason::Spurious, "a route nobody registered");
        // Completing a dropped token is safe: its EOI, and the source stays masked.
        assert_eq!(reg.complete(token, Progress::Empty, 0), Completion { eoi: Eoi { raw: 0x77 }, action: IrqAction::KeepMasked });
        assert_eq!((reg.spurious(), reg.outstanding(RouteId(0)), reg.outstanding(RouteId(9))), (2, 0, 0));
        assert_eq!(reg.diagnostics(RouteId(0)), None);
        assert_eq!(reg.unregister(IrqHandle { route: RouteId(0), owner: NIC, generation: Generation(1) }), Err(IrqError::NotRegistered { route: RouteId(0) }));
    }

    #[test]
    fn a_busy_source_throttles_and_never_masks() {
        let reg = IrqRegistry::<4>::new();
        let route = RouteId(3);
        reg.register(route, NIC, Generation(1), Trigger::Message, POLICY).unwrap();
        // 150 interrupts per millisecond, every one retiring work: over the rate, but useful.
        for window in 0..5 {
            let last = burst(&reg, route, window * MS, 150, 6_000, Progress::Useful(4));
            if window > 0 {
                assert_eq!(last, IrqAction::Throttle { until_ns: window * MS + 149 * 6_000 + MS / 100 }, "spaced to the allowed rate");
            }
        }
        let diag = reg.diagnostics(route).unwrap();
        assert_eq!((diag.state, diag.masked_since_ns, diag.useful, diag.empty), (StormState::Throttled, None, 750 * 4, 0));
        // A calm window (20 arrivals, under half the rate) lifts the throttle.
        burst(&reg, route, 5 * MS, 20, 50_000, Progress::Useful(1));
        assert_eq!(reg.diagnostics(route).unwrap().state, StormState::Throttled, "the busy window closed at 5 ms");
        assert_eq!(burst(&reg, route, 6 * MS, 1, 1, Progress::Useful(1)), IrqAction::Unmask);
        assert_eq!(reg.diagnostics(route).unwrap().state, StormState::Normal);
    }

    #[test]
    fn a_wedged_level_line_masks_until_rearmed() {
        let reg = IrqRegistry::<4>::new();
        let route = RouteId(1);
        let handle = reg.register(route, GPU, Generation(3), Trigger::Level, POLICY).unwrap();
        // 50 wakeups per millisecond that never find work: under the rate, but all empty.
        for window in 0..3 {
            burst(&reg, route, window * MS, 50, 20_000, Progress::Empty);
            let expected = if window == 0 { StormState::Normal } else { StormState::Throttled };
            assert_eq!(reg.diagnostics(route).unwrap().state, expected, "bad window {window} is suspected, not yet masked");
        }
        // The third bad window closes at 3 ms and masks the source.
        assert_eq!(burst(&reg, route, 3 * MS, 50, 20_000, Progress::Empty), IrqAction::KeepMasked);
        let diag = reg.diagnostics(route).unwrap();
        assert_eq!((diag.state, diag.masked_since_ns), (StormState::MaskedFault, Some(3 * MS)));
        let (token, reason) = dropped(reg.claim(route, 0x21, 10 * MS));
        assert_eq!(reason, DropReason::Masked, "quiet time does not unmask a fault");
        let _ = reg.finish_dropped(token);
        assert_eq!(reg.diagnostics(route).unwrap().state, StormState::MaskedFault);

        // Only the recovery owner, with the current handle, rearms it.
        let stale = IrqHandle { generation: Generation(2), ..handle };
        assert_eq!(reg.rearm(&stale), Err(IrqError::StaleGeneration { route, current: Generation(3), presented: Generation(2) }));
        assert_eq!(reg.rearm(&handle), Ok(()));
        let diag = reg.diagnostics(route).unwrap();
        assert_eq!((diag.state, diag.masked_since_ns), (StormState::Normal, None));
        assert_eq!(burst(&reg, route, 11 * MS, 1, 1, Progress::Useful(1)), IrqAction::Unmask);
        assert_eq!(reg.rearm(&handle), Err(IrqError::NotMasked { route }));

        // Diagnostics pack into one flight record.
        let flight = reg.diagnostics(route).unwrap().flight();
        assert_eq!((flight.kind, flight.device), (FlightKind::Irq, GPU));
        assert_eq!((flight.arg0 >> 24, flight.arg0 & 0b111), (3, StormState::Normal as u64));
        // 202 arrivals; 151 empty wakeups were serviced (the 50 dropped while masked were not).
        assert_eq!((flight.arg1 & 0xFFFF, flight.arg1 >> 16 & 0xFFFF, flight.arg1 >> 32 & 0xFFFF), (202, 1, 151));
    }

    #[test]
    fn retiring_a_device_proves_its_routes_are_quiet() {
        let reg = IrqRegistry::<4>::new();
        reg.register(RouteId(0), NIC, Generation(1), Trigger::Message, POLICY).unwrap();
        reg.register(RouteId(1), NIC, Generation(1), Trigger::Message, POLICY).unwrap();
        reg.register(RouteId(2), GPU, Generation(1), Trigger::Level, POLICY).unwrap();
        reg.register(RouteId(3), NIC, Generation(3), Trigger::Message, POLICY).unwrap();
        let running = deliver(reg.claim(RouteId(1), 0x31, 5));

        assert_eq!(reg.retire_device(NIC, Generation(2)).err(), Some(IrqError::HandlersInFlight { route: RouteId(1), outstanding: 1 }));
        // Both of generation 1's routes are already retired.
        let (late, reason) = dropped(reg.claim(RouteId(0), 0x30, 6));
        assert_eq!(reason, DropReason::Late);
        assert_eq!(reg.retire_device(NIC, Generation(2)).err(), Some(IrqError::HandlersInFlight { route: RouteId(0), outstanding: 1 }));
        let _ = reg.finish_dropped(late);
        let _ = reg.complete(running, Progress::Useful(1), 7);

        let evidence = reg.retire_device(NIC, Generation(2)).unwrap();
        assert_eq!((evidence.device(), evidence.through()), (NIC, Generation(2)));
        // The newer generation and the other device are untouched.
        assert_eq!(dropped_or_owner(reg.claim(RouteId(3), 0x33, 8), &reg), Some((NIC, Generation(3))));
        assert_eq!(dropped_or_owner(reg.claim(RouteId(2), 0x32, 8), &reg), Some((GPU, Generation(1))));
        let none = reg.retire_device(DeviceId(77), Generation(9)).unwrap();
        assert_eq!(none.device(), DeviceId(77), "a device with no routes is retired at once");
    }

    #[test]
    fn a_retired_generation_never_registers_again() {
        let reg = IrqRegistry::<4>::new();
        // No route yet: the evidence still closes admission.
        let _evidence = reg.retire_device(NIC, Generation(5)).unwrap();
        for route in [RouteId(0), RouteId(1)] {
            assert_eq!(reg.register(route, NIC, Generation(5), Trigger::Level, POLICY).err(),
                Some(IrqError::StaleGeneration { route, current: Generation(6), presented: Generation(5) }));
            assert_eq!(reg.diagnostics(route), None, "the refused reservation is gone");
        }
        reg.register(RouteId(0), NIC, Generation(6), Trigger::Level, POLICY).unwrap();
        reg.register(RouteId(1), GPU, Generation(1), Trigger::Level, POLICY).unwrap();
        // The floor never moves back.
        let _older = reg.retire_device(NIC, Generation(2)).unwrap();
        assert!(reg.register(RouteId(2), NIC, Generation(4), Trigger::Level, POLICY).is_err());
    }

    #[test]
    fn a_registration_in_progress_blocks_the_retirement_evidence() {
        let reg = IrqRegistry::<2>::new();
        let route = RouteId(1);
        // The registration passed its floor check before the retirement raised the floor.
        reg.register_with(route, NIC, Generation(1), Trigger::Level, POLICY, || {
            assert_eq!(reg.retire_device(NIC, Generation(1)).err(), Some(IrqError::HandlersInFlight { route, outstanding: 1 }));
        }).unwrap();
        // Asked again, the retirement finds the live route and buries it.
        let _evidence = reg.retire_device(NIC, Generation(1)).unwrap();
        assert_eq!(dropped(reg.claim(route, 7, 0)).1, DropReason::Late);
    }

    #[test]
    fn racing_registrations_leave_no_live_route_behind_the_evidence() {
        use std::sync::Barrier;
        for round in 0..200 {
            let reg = IrqRegistry::<2>::new();
            let start = Barrier::new(2);
            std::thread::scope(|s| {
                s.spawn(|| {
                    start.wait();
                    for route in [RouteId(0), RouteId(1)] {
                        let _ = reg.register(route, NIC, Generation(1), Trigger::Level, POLICY);
                    }
                });
                start.wait();
                while reg.retire_device(NIC, Generation(1)).is_err() {
                    std::thread::yield_now();
                }
                // The evidence is out: nothing of generation 1 is live now or later.
                for route in [RouteId(0), RouteId(1)] {
                    assert!(reg.diagnostics(route).is_none_or(|d| d.retired), "round {round}");
                }
            });
            assert!([RouteId(0), RouteId(1)].iter().all(|&r| reg.diagnostics(r).is_none_or(|d| d.retired)), "round {round}");
        }
    }

    #[test]
    fn per_route_state_changes_hands_only_with_the_route() {
        use core::cell::Cell;
        let reg = IrqRegistry::<2>::new();
        let route = RouteId(0);
        let handler = Cell::new(0);
        reg.register_with(route, NIC, Generation(1), Trigger::Level, POLICY, || handler.set(1)).unwrap();
        assert_eq!(reg.register_with(route, GPU, Generation(1), Trigger::Level, POLICY, || handler.set(2)).err(), Some(IrqError::Busy { route }));
        assert_eq!(handler.get(), 1, "a refused owner publishes nothing");
        let running = deliver(reg.claim(route, 3, 0));
        assert!(reg.retire_device_with(NIC, Generation(1), |_| handler.set(0)).is_err());
        assert_eq!(handler.get(), 1, "its handler is still running");
        let _ = reg.complete(running, Progress::Useful(1), 1);
        let _evidence = reg.retire_device_with(NIC, Generation(1), |r| {
            assert_eq!(reg.register(r, GPU, Generation(1), Trigger::Level, POLICY).err(), Some(IrqError::Busy { route }), "reserved while it is cleared");
            handler.set(0);
        }).unwrap();
        assert_eq!(handler.get(), 0);
        reg.register_with(route, GPU, Generation(1), Trigger::Level, POLICY, || handler.set(2)).unwrap();
        let _again = reg.retire_device_with(NIC, Generation(1), |_| handler.set(0)).unwrap();
        assert_eq!(handler.get(), 2, "the new owner's route is not the old device's");
    }

    #[test]
    fn devices_beyond_the_floor_table_stay_refused() {
        let reg = IrqRegistry::<1>::new();
        for device in 100..200 {
            let _ = reg.retire_device(DeviceId(device), Generation(3)).unwrap();
        }
        for device in [100, 163, 164, 199] {
            assert!(reg.register(RouteId(0), DeviceId(device), Generation(3), Trigger::Edge, POLICY).is_err(), "device {device}");
        }
        assert!(reg.register(RouteId(0), DeviceId(199), Generation(4), Trigger::Edge, POLICY).is_ok());
    }

    /// Completes a delivered claim and returns its owner; finishes a dropped one.
    fn dropped_or_owner(claim: IrqClaim, reg: &IrqRegistry<4>) -> Option<(DeviceId, Generation)> {
        match claim {
            IrqClaim::Deliver { token, owner, generation } => {
                let _ = reg.complete(token, Progress::Useful(1), 9);
                Some((owner, generation))
            }
            IrqClaim::Dropped { token, .. } => {
                let _ = reg.finish_dropped(token);
                None
            }
        }
    }
}
