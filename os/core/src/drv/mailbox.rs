//! Firmware mailbox service: endpoint scheduling that bulk traffic cannot starve.
//!
//! A firmware endpoint is a protocol with service obligations, not a function call. The one
//! authoritative reader of a physical RX stream owns a [`MailboxScheduler`] and asks
//! [`MailboxScheduler::next_turn`] which endpoint to service next:
//!
//! 1. a reply the host owes a mandatory-reply endpoint (Apple PMP EP 0x20, RTKit management,
//!    NV GSP/PMU acknowledgements: firmware that resets or wedges when a reply is late);
//! 2. an endpoint past half its service gap, so every endpoint, bulk included, gets a turn in
//!    bounded time, and a mandatory endpoint is pumped even when nothing visible arrived;
//! 3. the messages a mandatory-reply endpoint received;
//! 4. control endpoints, round robin;
//! 5. bulk endpoints, round robin.
//!
//! Reply capacity is reserved per endpoint out of a fixed pool at registration, and part of the
//! TX ring is reserved for mandatory replies, so a full bulk queue never takes the slot a
//! mandatory reply needs. [`MailboxScheduler::check`] turns a late reply or a missed service gap
//! into a [`MailboxFailure`] carrying a `DriverError` and a flight record, and
//! [`MailboxScheduler::next_obligation`] is the absolute time the owner must wake next.
//! All storage is fixed; every call is bounded by the endpoint count and the reply pool size.
#![forbid(unsafe_code)]

use super::deadline::{DriverError, OperationKind, RegisterId};
use super::resources::{DeviceId, Generation};
use super::{DriverFlight, FlightKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EndpointId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndpointClass {
    /// Firmware that resets or wedges when the host's reply is late.
    MandatoryReply,
    /// Management traffic: buffer release, crash reports, power requests.
    Control,
    /// Work traffic that may queue.
    Bulk,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EndpointSpec {
    pub id: EndpointId,
    pub class: EndpointClass,
    pub owner: DeviceId,
    pub generation: Generation,
    /// Replies the host may owe at once, reserved from the pool at registration.
    pub reply_capacity: u16,
    /// How long the host may take to send a reply it owes.
    pub reply_timeout_ns: u64,
    /// The longest the endpoint may wait for a turn. A mandatory-reply endpoint is also
    /// failed when it goes this long without one.
    pub max_service_gap_ns: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndpointState {
    Active,
    /// A reply or a service gap was missed. The endpoint gets no turns and takes no new
    /// requests until the supervisor detaches it.
    TimedOut,
    Detached,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnReason {
    /// A reply the host owes.
    Reply,
    /// Received messages wait.
    Rx,
    /// Past half its service gap: service it now, with or without visible work.
    Overdue,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServiceTurn {
    pub endpoint: EndpointId,
    pub class: EndpointClass,
    pub reason: TurnReason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MailboxError {
    /// Every endpoint slot holds a live or unreconciled registration.
    Full,
    /// A zero timeout or service gap, or a mandatory-reply endpoint that can owe no reply.
    InvalidSpec,
    /// A mandatory-reply endpoint on a scheduler with no TX slots reserved for it.
    NoTxReserve,
    /// The reply pool cannot reserve this endpoint's capacity.
    ReplyPoolExhausted,
    /// The endpoint id is registered and not detached.
    Duplicate,
    /// The handle, ticket or spec names an older registration.
    Stale,
    /// The detached registration still holds replies a late exchange may touch.
    Unreconciled { uncertain: u16 },
    /// The endpoint already owes as many replies as it reserved.
    ReplyCapacity,
    /// Every TX slot this class may use is taken.
    TxFull,
    Detached,
    TimedOut,
    /// Reconciliation is for detached endpoints only.
    NotDetached,
    /// More replies returned than were left uncertain.
    ReconcileMismatch { uncertain: u16 },
}

/// One registration. Copies are fine: the scheduler checks every use against the slot's
/// current registration and refuses an older one as [`MailboxError::Stale`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EndpointHandle {
    slot: u16,
    epoch: u32,
    id: EndpointId,
    generation: Generation,
}

impl EndpointHandle {
    pub const fn id(&self) -> EndpointId {
        self.id
    }

    pub const fn generation(&self) -> Generation {
        self.generation
    }
}

/// A reply the host owes, holding one reserved pool entry until [`MailboxScheduler::reply_sent`].
#[must_use]
#[derive(Debug, PartialEq, Eq)]
pub struct ReplyTicket {
    slot: u16,
    epoch: u32,
    entry: u16,
    seq: u64,
    endpoint: EndpointId,
}

impl ReplyTicket {
    pub const fn endpoint(&self) -> EndpointId {
        self.endpoint
    }

    /// The scheduler-wide sequence number, the `expected` value of its timeout.
    pub const fn sequence(&self) -> u64 {
        self.seq
    }
}

/// One TX ring slot, held until [`MailboxScheduler::tx_done`].
#[must_use]
#[derive(Debug, PartialEq, Eq)]
pub struct TxSlot {
    mandatory: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FailureKind {
    ReplyTimeout = 1,
    ServiceGap = 2,
    /// Detached while it still owed replies.
    Detached = 3,
}

/// A missed obligation: which endpoint, since when, and how much was outstanding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MailboxFailure {
    pub endpoint: EndpointId,
    pub owner: DeviceId,
    pub generation: Generation,
    pub kind: FailureKind,
    /// When the missed obligation began: the reply's request, or the last turn.
    pub since_ns: u64,
    pub pending_replies: u16,
    /// The overdue or oldest uncertain reply's sequence; 0 for a service gap.
    pub ticket: u64,
}

impl MailboxFailure {
    /// The structured timeout: the endpoint is the register, the reply's sequence the value
    /// waited for, and nothing was read back.
    pub const fn driver_error(&self, now_ns: u64) -> DriverError {
        DriverError::Timeout {
            device: self.owner,
            generation: self.generation,
            kind: OperationKind::Mailbox,
            reg: RegisterId(self.endpoint.0),
            expected: self.ticket,
            actual: None,
            elapsed_ns: now_ns.saturating_sub(self.since_ns),
            frozen_clock: false,
        }
    }

    /// `arg0` packs the endpoint (bits 32..64), the failure kind (24..32) and the pending
    /// replies (0..16); `arg1` is `since_ns`.
    pub const fn flight(&self) -> DriverFlight {
        DriverFlight {
            kind: FlightKind::Mailbox,
            device: self.owner,
            arg0: (self.endpoint.0 as u64) << 32 | (self.kind as u64) << 24 | self.pending_replies as u64,
            arg1: self.since_ns,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DetachReport {
    /// Replies owed at detach. Their pool entries stay reserved until `reconcile`.
    pub uncertain_replies: u16,
    /// Present when replies were still owed.
    pub failure: Option<MailboxFailure>,
}

#[derive(Clone, Copy)]
struct Endpoint {
    spec: EndpointSpec,
    state: EndpointState,
    pending_rx: u32,
    open: u16,
    uncertain: u16,
    /// Start of the current wait: the last turn, or when work arrived at an idle endpoint.
    /// A mandatory endpoint's wait runs from its last turn alone.
    wait_since_ns: u64,
    /// A reply that went out after its deadline, `(sequence, requested_ns)`, for `check`.
    late: Option<(u64, u64)>,
}

impl Endpoint {
    fn has_work(&self) -> bool {
        self.pending_rx > 0 || self.open > 0
    }

    fn mandatory(&self) -> bool {
        self.spec.class == EndpointClass::MandatoryReply
    }

    /// Whether the endpoint is owed turns: a mandatory one always, others while they have work.
    fn needs_turns(&self) -> bool {
        self.state == EndpointState::Active && (self.mandatory() || self.has_work())
    }

    /// Half the gap after the wait began, so an owner that takes its turns never misses one.
    fn due_ns(&self) -> u64 {
        self.wait_since_ns.saturating_add(self.spec.max_service_gap_ns / 2)
    }

    fn gap_deadline_ns(&self) -> u64 {
        self.wait_since_ns.saturating_add(self.spec.max_service_gap_ns)
    }

    /// Pool entries this registration holds.
    fn holds(&self) -> u16 {
        match self.state {
            EndpointState::Detached => self.uncertain,
            EndpointState::Active | EndpointState::TimedOut => self.spec.reply_capacity,
        }
    }

    fn usable(&self) -> Result<(), MailboxError> {
        match self.state {
            EndpointState::Active => Ok(()),
            EndpointState::TimedOut => Err(MailboxError::TimedOut),
            EndpointState::Detached => Err(MailboxError::Detached),
        }
    }

    /// New work at an idle non-mandatory endpoint starts its wait now.
    fn work_arrives(&mut self, now_ns: u64) {
        if !self.mandatory() && !self.has_work() {
            self.wait_since_ns = now_ns;
        }
    }

    fn failure(&self, kind: FailureKind, since_ns: u64, ticket: u64, pending_replies: u16) -> MailboxFailure {
        MailboxFailure { endpoint: self.spec.id, owner: self.spec.owner, generation: self.spec.generation, kind, since_ns, pending_replies, ticket }
    }
}

#[derive(Clone, Copy)]
struct Slot {
    /// Bumped on every registration into the slot, so older handles go stale.
    epoch: u32,
    endpoint: Option<Endpoint>,
}

impl Slot {
    const EMPTY: Self = Self { epoch: 0, endpoint: None };
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryState {
    Free,
    Open,
    /// Owed when its endpoint detached: the firmware may still act on the exchange.
    Uncertain,
}

#[derive(Clone, Copy)]
struct Entry {
    state: EntryState,
    slot: u16,
    epoch: u32,
    seq: u64,
    opened_ns: u64,
}

impl Entry {
    const FREE: Self = Self { state: EntryState::Free, slot: 0, epoch: 0, seq: 0, opened_ns: 0 };
}

/// Round-robin tiers: mandatory RX, control, bulk.
const TIER_CLASSES: [EndpointClass; 3] = [EndpointClass::MandatoryReply, EndpointClass::Control, EndpointClass::Bulk];

/// Up to `N` endpoints sharing one RX stream and one TX ring, with `R` reply entries.
pub struct MailboxScheduler<const N: usize, const R: usize = 32> {
    slots: [Slot; N],
    entries: [Entry; R],
    tx_capacity: u16,
    tx_reserved: u16,
    tx_used: u16,
    /// TX slots held by control and bulk endpoints, at most `tx_capacity - tx_reserved`.
    tx_used_shared: u16,
    next_seq: u64,
    /// The slot each round-robin tier served last.
    cursors: [usize; 3],
}

impl<const N: usize, const R: usize> MailboxScheduler<N, R> {
    /// A TX ring of `tx_capacity` slots, `tx_reserved_mandatory` of which only mandatory
    /// replies may use.
    pub const fn new(tx_capacity: u16, tx_reserved_mandatory: u16) -> Self {
        assert!(tx_reserved_mandatory <= tx_capacity, "the mandatory reserve cannot exceed the TX ring");
        assert!(N <= u16::MAX as usize && R <= u16::MAX as usize);
        Self {
            slots: [Slot::EMPTY; N],
            entries: [Entry::FREE; R],
            tx_capacity,
            tx_reserved: tx_reserved_mandatory,
            tx_used: 0,
            tx_used_shared: 0,
            next_seq: 1,
            cursors: [usize::MAX; 3],
        }
    }

    fn index(&self, ep: &EndpointHandle) -> Result<usize, MailboxError> {
        let i = usize::from(ep.slot);
        match self.slots.get(i) {
            Some(Slot { epoch, endpoint: Some(e) }) if *epoch == ep.epoch && e.spec.id == ep.id && e.spec.generation == ep.generation => Ok(i),
            _ => Err(MailboxError::Stale),
        }
    }

    fn endpoint(&self, ep: &EndpointHandle) -> Result<&Endpoint, MailboxError> {
        let i = self.index(ep)?;
        self.slots[i].endpoint.as_ref().ok_or(MailboxError::Stale)
    }

    fn endpoint_mut(&mut self, ep: &EndpointHandle) -> Result<&mut Endpoint, MailboxError> {
        let i = self.index(ep)?;
        self.slots[i].endpoint.as_mut().ok_or(MailboxError::Stale)
    }

    fn live(&self, slot: u16, epoch: u32) -> Option<&Endpoint> {
        let s = self.slots.get(usize::from(slot))?;
        if s.epoch == epoch { s.endpoint.as_ref() } else { None }
    }

    /// Registers an endpoint, reserving its reply capacity. Re-registering an id needs the old
    /// registration detached, reconciled and older; its handles then go stale.
    pub fn register(&mut self, spec: EndpointSpec, now_ns: u64) -> Result<EndpointHandle, MailboxError> {
        if spec.reply_timeout_ns == 0 || spec.max_service_gap_ns == 0 || (spec.class == EndpointClass::MandatoryReply && spec.reply_capacity == 0) {
            return Err(MailboxError::InvalidSpec);
        }
        if spec.class == EndpointClass::MandatoryReply && self.tx_reserved == 0 {
            return Err(MailboxError::NoTxReserve);
        }
        let same_id = self.slots.iter().position(|s| matches!(s.endpoint, Some(e) if e.spec.id == spec.id));
        let i = match same_id {
            Some(i) => {
                let Some(old) = self.slots[i].endpoint else { return Err(MailboxError::Stale) };
                if old.state != EndpointState::Detached {
                    return Err(MailboxError::Duplicate);
                }
                if spec.generation.0 <= old.spec.generation.0 {
                    return Err(MailboxError::Stale);
                }
                if old.uncertain > 0 {
                    return Err(MailboxError::Unreconciled { uncertain: old.uncertain });
                }
                i
            }
            None => self.slots.iter().position(|s| s.endpoint.is_none())
                .or_else(|| self.slots.iter().position(|s| matches!(s.endpoint, Some(e) if e.state == EndpointState::Detached && e.uncertain == 0)))
                .ok_or(MailboxError::Full)?,
        };
        let held: u32 = self.slots.iter().enumerate().filter(|&(j, _)| j != i).filter_map(|(_, s)| s.endpoint).map(|e| u32::from(e.holds())).sum();
        if held + u32::from(spec.reply_capacity) > R as u32 {
            return Err(MailboxError::ReplyPoolExhausted);
        }
        let slot = &mut self.slots[i];
        slot.epoch = slot.epoch.wrapping_add(1);
        slot.endpoint = Some(Endpoint { spec, state: EndpointState::Active, pending_rx: 0, open: 0, uncertain: 0, wait_since_ns: now_ns, late: None });
        Ok(EndpointHandle { slot: i as u16, epoch: slot.epoch, id: spec.id, generation: spec.generation })
    }

    /// `count` more messages wait on the endpoint. A timed-out endpoint still records them
    /// for its recovery owner.
    pub fn rx_ready(&mut self, ep: &EndpointHandle, count: u32, now_ns: u64) -> Result<(), MailboxError> {
        let e = self.endpoint_mut(ep)?;
        if e.state == EndpointState::Detached {
            return Err(MailboxError::Detached);
        }
        e.work_arrives(now_ns);
        e.pending_rx = e.pending_rx.saturating_add(count);
        Ok(())
    }

    /// The host now owes the endpoint a reply: reserves one of its pool entries and starts
    /// the reply deadline.
    pub fn request_reply(&mut self, ep: &EndpointHandle, now_ns: u64) -> Result<ReplyTicket, MailboxError> {
        let e = self.endpoint(ep)?;
        e.usable()?;
        if e.open >= e.spec.reply_capacity {
            return Err(MailboxError::ReplyCapacity);
        }
        let entry = self.entries.iter().position(|x| x.state == EntryState::Free).ok_or(MailboxError::ReplyPoolExhausted)?;
        let seq = self.next_seq;
        self.next_seq += 1;
        self.entries[entry] = Entry { state: EntryState::Open, slot: ep.slot, epoch: ep.epoch, seq, opened_ns: now_ns };
        let e = self.endpoint_mut(ep)?;
        e.work_arrives(now_ns);
        e.open += 1;
        Ok(ReplyTicket { slot: ep.slot, epoch: ep.epoch, entry: entry as u16, seq, endpoint: ep.id })
    }

    /// The owed reply went out; its entry frees. A reply sent after its deadline still frees
    /// the entry, and `check` reports it, because the firmware may already have given up.
    pub fn reply_sent(&mut self, ticket: ReplyTicket, now_ns: u64) -> Result<(), MailboxError> {
        let k = usize::from(ticket.entry);
        let entry = self.entries.get(k).copied().ok_or(MailboxError::Stale)?;
        if entry.state == EntryState::Free || entry.seq != ticket.seq || entry.slot != ticket.slot || entry.epoch != ticket.epoch {
            return Err(MailboxError::Stale);
        }
        if entry.state == EntryState::Uncertain {
            return Err(MailboxError::Detached);
        }
        let Some(e) = self.slots.get_mut(usize::from(entry.slot)).filter(|s| s.epoch == entry.epoch).and_then(|s| s.endpoint.as_mut()) else {
            return Err(MailboxError::Stale);
        };
        if e.state == EndpointState::Active && now_ns >= entry.opened_ns.saturating_add(e.spec.reply_timeout_ns) && e.late.is_none() {
            e.late = Some((entry.seq, entry.opened_ns));
        }
        e.open -= 1;
        self.entries[k] = Entry::FREE;
        Ok(())
    }

    /// One TX slot. Control and bulk share `tx_capacity - tx_reserved_mandatory`; mandatory
    /// replies may use any slot, so with fewer than the reserve in flight they always get one.
    pub fn reserve_tx(&mut self, ep: &EndpointHandle) -> Result<TxSlot, MailboxError> {
        let e = self.endpoint(ep)?;
        e.usable()?;
        let mandatory = e.mandatory();
        if self.tx_used >= self.tx_capacity || (!mandatory && self.tx_used_shared >= self.tx_capacity - self.tx_reserved) {
            return Err(MailboxError::TxFull);
        }
        self.tx_used += 1;
        if !mandatory {
            self.tx_used_shared += 1;
        }
        Ok(TxSlot { mandatory })
    }

    pub fn tx_done(&mut self, slot: TxSlot) {
        self.tx_used = self.tx_used.saturating_sub(1);
        if !slot.mandatory {
            self.tx_used_shared = self.tx_used_shared.saturating_sub(1);
        }
    }

    fn owed_mandatory_reply(&self) -> Option<usize> {
        let mut best: Option<(u64, u64, usize)> = None;
        for entry in &self.entries {
            if entry.state != EntryState::Open {
                continue;
            }
            let Some(e) = self.live(entry.slot, entry.epoch) else { continue };
            if e.state == EndpointState::Active && e.mandatory() && best.is_none_or(|(opened, seq, _)| (entry.opened_ns, entry.seq) < (opened, seq)) {
                best = Some((entry.opened_ns, entry.seq, usize::from(entry.slot)));
            }
        }
        best.map(|(_, _, slot)| slot)
    }

    fn most_overdue(&self, now_ns: u64) -> Option<usize> {
        let mut best: Option<(u64, usize)> = None;
        for (i, slot) in self.slots.iter().enumerate() {
            let Some(e) = &slot.endpoint else { continue };
            let due = e.due_ns();
            if e.needs_turns() && now_ns >= due && best.is_none_or(|(d, _)| due < d) {
                best = Some((due, i));
            }
        }
        best.map(|(_, i)| i)
    }

    fn round_robin(&mut self, tier: usize) -> Option<usize> {
        let class = TIER_CLASSES[tier];
        let start = self.cursors[tier];
        for k in 1..=N {
            let i = start.wrapping_add(k) % N;
            let Some(e) = &self.slots[i].endpoint else { continue };
            // A mandatory endpoint's owed replies were served first; here only its RX counts.
            let ready = if e.mandatory() { e.pending_rx > 0 } else { e.has_work() };
            if e.state == EndpointState::Active && e.spec.class == class && ready {
                self.cursors[tier] = i;
                return Some(i);
            }
        }
        None
    }

    fn turn(&self, slot: usize, reason: TurnReason) -> Option<ServiceTurn> {
        self.slots[slot].endpoint.map(|e| ServiceTurn { endpoint: e.spec.id, class: e.spec.class, reason })
    }

    /// The endpoint to service next, by the priority in the module docs. Call
    /// [`Self::serviced`] after every turn, even one that handled nothing.
    pub fn next_turn(&mut self, now_ns: u64) -> Option<ServiceTurn> {
        if let Some(slot) = self.owed_mandatory_reply() {
            return self.turn(slot, TurnReason::Reply);
        }
        if let Some(slot) = self.most_overdue(now_ns) {
            return self.turn(slot, TurnReason::Overdue);
        }
        for tier in 0..TIER_CLASSES.len() {
            if let Some(slot) = self.round_robin(tier) {
                let rx = self.slots[slot].endpoint.is_some_and(|e| e.pending_rx > 0);
                return self.turn(slot, if rx { TurnReason::Rx } else { TurnReason::Reply });
            }
        }
        None
    }

    /// The owner serviced the endpoint at `now_ns` and handled `handled` received messages.
    pub fn serviced(&mut self, ep: &EndpointHandle, handled: u32, now_ns: u64) -> Result<(), MailboxError> {
        let e = self.endpoint_mut(ep)?;
        if e.state == EndpointState::Detached {
            return Err(MailboxError::Detached);
        }
        e.pending_rx = e.pending_rx.saturating_sub(handled);
        e.wait_since_ns = now_ns;
        Ok(())
    }

    /// The first missed obligation, if any, which also times its endpoint out so it is
    /// reported once: a reply sent late, then an owed reply past its deadline (earliest
    /// first), then a mandatory endpoint unserviced for its whole gap. Call until `None`.
    pub fn check(&mut self, now_ns: u64) -> Option<MailboxFailure> {
        for slot in &mut self.slots {
            let Some(e) = &mut slot.endpoint else { continue };
            if e.state != EndpointState::Active {
                continue;
            }
            if let Some((ticket, opened_ns)) = e.late.take() {
                e.state = EndpointState::TimedOut;
                return Some(e.failure(FailureKind::ReplyTimeout, opened_ns, ticket, e.open));
            }
        }
        let mut overdue: Option<(u64, usize)> = None;
        for (k, entry) in self.entries.iter().enumerate() {
            if entry.state != EntryState::Open {
                continue;
            }
            let Some(e) = self.live(entry.slot, entry.epoch) else { continue };
            let deadline = entry.opened_ns.saturating_add(e.spec.reply_timeout_ns);
            if e.state == EndpointState::Active && now_ns >= deadline && overdue.is_none_or(|(d, _)| deadline < d) {
                overdue = Some((deadline, k));
            }
        }
        if let Some((_, k)) = overdue {
            let entry = self.entries[k];
            let e = self.slots[usize::from(entry.slot)].endpoint.as_mut()?;
            e.state = EndpointState::TimedOut;
            return Some(e.failure(FailureKind::ReplyTimeout, entry.opened_ns, entry.seq, e.open));
        }
        let mut gap: Option<(u64, usize)> = None;
        for (i, slot) in self.slots.iter().enumerate() {
            let Some(e) = &slot.endpoint else { continue };
            let deadline = e.gap_deadline_ns();
            if e.state == EndpointState::Active && e.mandatory() && now_ns >= deadline && gap.is_none_or(|(d, _)| deadline < d) {
                gap = Some((deadline, i));
            }
        }
        let (_, i) = gap?;
        let e = self.slots[i].endpoint.as_mut()?;
        e.state = EndpointState::TimedOut;
        Some(e.failure(FailureKind::ServiceGap, e.wait_since_ns, 0, e.open))
    }

    /// Stops servicing the endpoint. Replies it still owes become uncertain: the firmware
    /// may still act on those exchanges, so their entries stay reserved until `reconcile`.
    pub fn detach(&mut self, ep: &EndpointHandle) -> Result<DetachReport, MailboxError> {
        let i = self.index(ep)?;
        if self.slots[i].endpoint.is_some_and(|e| e.state == EndpointState::Detached) {
            return Err(MailboxError::Detached);
        }
        let mut oldest: Option<(u64, u64)> = None;
        for entry in &mut self.entries {
            if entry.state == EntryState::Open && entry.slot == ep.slot && entry.epoch == ep.epoch {
                entry.state = EntryState::Uncertain;
                if oldest.is_none_or(|o| (entry.opened_ns, entry.seq) < o) {
                    oldest = Some((entry.opened_ns, entry.seq));
                }
            }
        }
        let e = self.slots[i].endpoint.as_mut().ok_or(MailboxError::Stale)?;
        e.uncertain = e.open;
        e.open = 0;
        e.pending_rx = 0;
        e.late = None;
        e.state = EndpointState::Detached;
        let failure = oldest.map(|(since_ns, ticket)| e.failure(FailureKind::Detached, since_ns, ticket, e.uncertain));
        Ok(DetachReport { uncertain_replies: e.uncertain, failure })
    }

    /// `returned` uncertain replies are settled (the firmware was reset or resynchronised);
    /// returns how many stay uncertain.
    pub fn reconcile(&mut self, ep: &EndpointHandle, returned: u16) -> Result<u16, MailboxError> {
        let e = self.endpoint(ep)?;
        if e.state != EndpointState::Detached {
            return Err(MailboxError::NotDetached);
        }
        if returned > e.uncertain {
            return Err(MailboxError::ReconcileMismatch { uncertain: e.uncertain });
        }
        let mut left = returned;
        for entry in &mut self.entries {
            if left == 0 {
                break;
            }
            if entry.state == EntryState::Uncertain && entry.slot == ep.slot && entry.epoch == ep.epoch {
                *entry = Entry::FREE;
                left -= 1;
            }
        }
        let e = self.endpoint_mut(ep)?;
        e.uncertain -= returned;
        Ok(e.uncertain)
    }

    /// The absolute time the owner must act by: the earliest owed-reply deadline or the
    /// earliest time an endpoint owed turns becomes due. `None` when nothing is owed, so an
    /// idle mailbox programs no timer at all.
    pub fn next_obligation(&self) -> Option<u64> {
        let replies = self.entries.iter().filter(|x| x.state == EntryState::Open).filter_map(|x| {
            let e = self.live(x.slot, x.epoch)?;
            (e.state == EndpointState::Active).then(|| x.opened_ns.saturating_add(e.spec.reply_timeout_ns))
        });
        let turns = self.slots.iter().filter_map(|s| s.endpoint.as_ref()).filter(|e| e.needs_turns()).map(Endpoint::due_ns);
        replies.chain(turns).min()
    }

    /// `None` for a stale handle.
    pub fn state(&self, ep: &EndpointHandle) -> Option<EndpointState> {
        self.endpoint(ep).ok().map(|e| e.state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    const US: u64 = 1_000;
    const MS: u64 = 1_000_000;
    const PMP: DeviceId = DeviceId(7);

    fn spec(id: u32, class: EndpointClass, reply_capacity: u16, max_service_gap_ns: u64) -> EndpointSpec {
        EndpointSpec { id: EndpointId(id), class, owner: PMP, generation: Generation(1), reply_capacity, reply_timeout_ns: 10 * MS, max_service_gap_ns }
    }

    #[test]
    fn a_bulk_flood_never_delays_a_mandatory_reply() {
        let mut mb = MailboxScheduler::<4>::new(8, 2);
        let ep20 = mb.register(spec(0x20, EndpointClass::MandatoryReply, 2, 20 * MS), 0).unwrap();
        let bulk = [mb.register(spec(0x40, EndpointClass::Bulk, 1, 2 * MS), 0).unwrap(), mb.register(spec(0x41, EndpointClass::Bulk, 1, 2 * MS), 0).unwrap()];
        for b in &bulk {
            mb.rx_ready(b, 1_000_000, 0).unwrap();
        }
        // Bulk takes every TX slot it may; the two reserved for mandatory replies stay free.
        let mut held = Vec::new();
        while let Ok(slot) = mb.reserve_tx(&bulk[0]) {
            held.push(slot);
        }
        assert_eq!(held.len(), 6);
        assert_eq!(mb.reserve_tx(&bulk[1]), Err(MailboxError::TxFull));

        let (mut now, mut raised, mut replied, mut bulk_turns) = (0, 0, 0, [0u32; 2]);
        for turn_no in 0..5_000u32 {
            if turn_no % 97 == 0 {
                mb.rx_ready(&ep20, 1, now).unwrap();
                raised += 1;
                // The firmware's message is read on the very next turn, whatever bulk has queued.
                assert_eq!(mb.next_turn(now), Some(ServiceTurn { endpoint: EndpointId(0x20), class: EndpointClass::MandatoryReply, reason: TurnReason::Rx }));
                mb.serviced(&ep20, 1, now).unwrap();
                let ticket = mb.request_reply(&ep20, now).unwrap();
                // The reply it demands is the turn after, and a TX slot is there for it.
                assert_eq!(mb.next_turn(now).map(|t| (t.endpoint, t.reason)), Some((EndpointId(0x20), TurnReason::Reply)));
                let tx = mb.reserve_tx(&ep20).unwrap();
                mb.reply_sent(ticket, now).unwrap();
                mb.tx_done(tx);
                mb.serviced(&ep20, 0, now).unwrap();
                replied += 1;
            }
            let turn = mb.next_turn(now).unwrap();
            let i = bulk.iter().position(|b| b.id() == turn.endpoint).unwrap();
            assert_eq!((turn.class, turn.reason), (EndpointClass::Bulk, TurnReason::Rx));
            bulk_turns[i] += 1;
            mb.serviced(&bulk[i], 1, now).unwrap();
            assert_eq!(mb.check(now), None);
            now += US;
        }
        assert_eq!((raised, replied), (52, 52));
        assert_eq!(bulk_turns, [2_500, 2_500], "bulk endpoints share their turns round robin");

        // Both reserved slots at once, and no more.
        let (a, b) = (mb.reserve_tx(&ep20).unwrap(), mb.reserve_tx(&ep20).unwrap());
        assert_eq!(mb.reserve_tx(&ep20), Err(MailboxError::TxFull));
        mb.tx_done(a);
        mb.tx_done(b);
        for slot in held {
            mb.tx_done(slot);
        }
        assert_eq!((mb.tx_used, mb.tx_used_shared), (0, 0));
    }

    #[test]
    fn aging_bounds_starvation_and_pumps_mandatory_endpoints() {
        // Control always has work and outranks bulk; bulk still gets a turn at half its gap.
        let mut mb = MailboxScheduler::<4>::new(4, 1);
        let ctl = mb.register(spec(1, EndpointClass::Control, 1, 100 * MS), 0).unwrap();
        let bulk = mb.register(spec(2, EndpointClass::Bulk, 1, MS), 0).unwrap();
        mb.rx_ready(&ctl, u32::MAX, 0).unwrap();
        mb.rx_ready(&bulk, 1, 0).unwrap();
        let mut now = 0;
        let mut first_bulk = None;
        for _ in 0..1_000 {
            let turn = mb.next_turn(now).unwrap();
            if turn.endpoint == EndpointId(2) {
                first_bulk = Some((now, turn.reason));
                break;
            }
            assert_eq!(turn.endpoint, EndpointId(1));
            mb.serviced(&ctl, 1, now).unwrap();
            now += 10 * US;
        }
        assert_eq!(first_bulk, Some((500 * US, TurnReason::Overdue)));
        mb.serviced(&bulk, 1, now).unwrap();
        // Idle time is not starvation: new work starts a new wait.
        mb.rx_ready(&bulk, 1, 2 * MS).unwrap();
        assert_eq!(mb.next_turn(2 * MS).map(|t| t.endpoint), Some(EndpointId(1)));

        // A mandatory endpoint is pumped at half its gap with nothing visible, and failed at
        // the whole gap when nobody took the turn.
        let mut mb = MailboxScheduler::<2>::new(2, 1);
        let pmp = mb.register(spec(0x20, EndpointClass::MandatoryReply, 1, 2 * MS), 0).unwrap();
        assert_eq!(mb.next_turn(999 * US), None);
        assert_eq!(mb.next_obligation(), Some(MS));
        assert_eq!(mb.next_turn(MS).map(|t| t.reason), Some(TurnReason::Overdue));
        mb.serviced(&pmp, 0, MS).unwrap();
        assert_eq!(mb.check(2 * MS + 999 * US), None);
        let failure = mb.check(3 * MS).unwrap();
        assert_eq!((failure.kind, failure.since_ns, failure.ticket), (FailureKind::ServiceGap, MS, 0));
        assert_eq!(mb.state(&pmp), Some(EndpointState::TimedOut));
        assert_eq!(mb.check(3 * MS), None, "reported once");
    }

    #[test]
    fn reply_capacity_is_bounded_and_refused_explicitly() {
        let mut mb = MailboxScheduler::<4, 4>::new(4, 1);
        let ep = mb.register(spec(0x20, EndpointClass::MandatoryReply, 2, MS), 0).unwrap();
        let a = mb.request_reply(&ep, 0).unwrap();
        let b = mb.request_reply(&ep, 0).unwrap();
        assert!(b.sequence() > a.sequence() && a.endpoint() == EndpointId(0x20));
        assert_eq!(mb.request_reply(&ep, 0), Err(MailboxError::ReplyCapacity));
        mb.reply_sent(a, 0).unwrap();
        let c = mb.request_reply(&ep, 0).unwrap();

        // The pool is reserved at registration: two of four entries belong to 0x20.
        assert_eq!(mb.register(spec(0x30, EndpointClass::Bulk, 3, MS), 0), Err(MailboxError::ReplyPoolExhausted));
        assert!(mb.register(spec(0x30, EndpointClass::Bulk, 2, MS), 0).is_ok());
        assert_eq!(mb.register(spec(0x31, EndpointClass::Bulk, 1, MS), 0), Err(MailboxError::ReplyPoolExhausted));
        assert!(mb.register(spec(0x31, EndpointClass::Bulk, 0, MS), 0).is_ok());
        assert_eq!(mb.register(spec(0x32, EndpointClass::MandatoryReply, 0, MS), 0), Err(MailboxError::InvalidSpec));
        assert_eq!(mb.register(EndpointSpec { reply_timeout_ns: 0, ..spec(0x33, EndpointClass::Bulk, 0, MS) }, 0), Err(MailboxError::InvalidSpec));
        assert!(mb.register(spec(0x34, EndpointClass::Bulk, 0, MS), 0).is_ok());
        assert_eq!(mb.register(spec(0x35, EndpointClass::Bulk, 0, MS), 0), Err(MailboxError::Full));
        let mut no_reserve = MailboxScheduler::<1>::new(4, 0);
        assert_eq!(no_reserve.register(spec(0x20, EndpointClass::MandatoryReply, 1, MS), 0), Err(MailboxError::NoTxReserve));
        mb.reply_sent(b, 0).unwrap();
        mb.reply_sent(c, 0).unwrap();
    }

    #[test]
    fn a_late_reply_times_out_with_the_firmware_story() {
        let mut mb = MailboxScheduler::<2>::new(2, 1);
        let ep = mb.register(EndpointSpec { reply_timeout_ns: 50 * US, ..spec(0x20, EndpointClass::MandatoryReply, 2, 100 * MS) }, 0).unwrap();
        let ticket = mb.request_reply(&ep, MS).unwrap();
        let seq = ticket.sequence();
        assert_eq!(mb.next_obligation(), Some(MS + 50 * US));
        assert_eq!(mb.check(MS + 49 * US), None);
        let failure = mb.check(MS + 50 * US).unwrap();
        assert_eq!(failure, MailboxFailure {
            endpoint: EndpointId(0x20), owner: PMP, generation: Generation(1), kind: FailureKind::ReplyTimeout,
            since_ns: MS, pending_replies: 1, ticket: seq,
        });
        assert_eq!(failure.driver_error(MS + 80 * US), DriverError::Timeout {
            device: PMP, generation: Generation(1), kind: OperationKind::Mailbox, reg: RegisterId(0x20),
            expected: seq, actual: None, elapsed_ns: 80 * US, frozen_clock: false,
        });
        let flight = failure.flight();
        assert_eq!((flight.kind, flight.device, flight.arg0, flight.arg1), (FlightKind::Mailbox, PMP, 0x20 << 32 | 1 << 24 | 1, MS));
        assert_eq!(crate::flight_format::split_event_tag(flight.event(9, 2 * MS).tag), (9, FlightKind::Mailbox as u16, 7));

        // Timed out: no turns, no new requests, no timer, reported once.
        assert_eq!(mb.state(&ep), Some(EndpointState::TimedOut));
        assert_eq!(mb.request_reply(&ep, 2 * MS), Err(MailboxError::TimedOut));
        assert_eq!(mb.reserve_tx(&ep), Err(MailboxError::TimedOut));
        mb.rx_ready(&ep, 1, 2 * MS).unwrap();
        assert_eq!((mb.next_turn(2 * MS), mb.next_obligation(), mb.check(2 * MS)), (None, None, None));
        mb.reply_sent(ticket, 2 * MS).unwrap();

        // A reply sent late is reported even when no check ran before it went out.
        let mut mb = MailboxScheduler::<1>::new(1, 1);
        let ep = mb.register(EndpointSpec { reply_timeout_ns: 50 * US, ..spec(0x20, EndpointClass::MandatoryReply, 1, 100 * MS) }, 0).unwrap();
        let ticket = mb.request_reply(&ep, 0).unwrap();
        let seq = ticket.sequence();
        mb.reply_sent(ticket, 60 * US).unwrap();
        let failure = mb.check(60 * US).unwrap();
        assert_eq!((failure.kind, failure.since_ns, failure.ticket, failure.pending_replies), (FailureKind::ReplyTimeout, 0, seq, 0));
        assert_eq!(mb.state(&ep), Some(EndpointState::TimedOut));
    }

    #[test]
    fn detach_holds_uncertain_replies_until_reconciled() {
        let mut mb = MailboxScheduler::<2, 4>::new(4, 1);
        let ep = mb.register(spec(0x20, EndpointClass::MandatoryReply, 3, MS), 0).unwrap();
        let first = mb.request_reply(&ep, 10 * US).unwrap();
        let second = mb.request_reply(&ep, 20 * US).unwrap();
        let first_seq = first.sequence();
        let report = mb.detach(&ep).unwrap();
        assert_eq!(report, DetachReport {
            uncertain_replies: 2,
            failure: Some(MailboxFailure {
                endpoint: EndpointId(0x20), owner: PMP, generation: Generation(1), kind: FailureKind::Detached,
                since_ns: 10 * US, pending_replies: 2, ticket: first_seq,
            }),
        });
        assert_eq!(mb.state(&ep), Some(EndpointState::Detached));
        assert_eq!(mb.reply_sent(first, 30 * US), Err(MailboxError::Detached), "a detached endpoint sends nothing");
        assert_eq!(mb.reply_sent(second, 30 * US), Err(MailboxError::Detached));
        assert_eq!(mb.request_reply(&ep, 30 * US), Err(MailboxError::Detached));
        assert_eq!(mb.rx_ready(&ep, 1, 30 * US), Err(MailboxError::Detached));
        assert_eq!(mb.detach(&ep), Err(MailboxError::Detached));

        // The uncertain replies keep their pool entries, and the id cannot come back yet.
        assert_eq!(mb.register(spec(0x30, EndpointClass::Bulk, 3, MS), 0), Err(MailboxError::ReplyPoolExhausted));
        let next = EndpointSpec { generation: Generation(2), ..spec(0x20, EndpointClass::MandatoryReply, 3, MS) };
        assert_eq!(mb.register(next, 0), Err(MailboxError::Unreconciled { uncertain: 2 }));
        assert_eq!(mb.reconcile(&ep, 3), Err(MailboxError::ReconcileMismatch { uncertain: 2 }));
        assert_eq!(mb.reconcile(&ep, 1), Ok(1));
        assert_eq!(mb.reconcile(&ep, 1), Ok(0));

        // The next generation takes the slot; every older handle is stale.
        let fresh = mb.register(next, 40 * US).unwrap();
        assert_eq!((mb.state(&ep), mb.state(&fresh)), (None, Some(EndpointState::Active)));
        assert_eq!(mb.rx_ready(&ep, 1, 40 * US), Err(MailboxError::Stale));
        assert_eq!(mb.request_reply(&ep, 40 * US), Err(MailboxError::Stale));
        assert_eq!(mb.register(spec(0x20, EndpointClass::MandatoryReply, 1, MS), 0), Err(MailboxError::Duplicate));
        assert_eq!(mb.detach(&fresh), Ok(DetachReport { uncertain_replies: 0, failure: None }));
        assert_eq!(mb.register(next, 0), Err(MailboxError::Stale), "a generation registers once");
        assert_eq!(mb.reconcile(&fresh, 0), Ok(0));
    }

    #[test]
    fn next_obligation_is_the_earliest_deadline() {
        let mut mb = MailboxScheduler::<4>::new(4, 1);
        assert_eq!(mb.next_obligation(), None);
        let pmp = mb.register(spec(0x20, EndpointClass::MandatoryReply, 1, 10 * MS), 0).unwrap();
        let ctl = mb.register(EndpointSpec { reply_timeout_ns: 2 * MS, ..spec(1, EndpointClass::Control, 1, 100 * MS) }, 0).unwrap();
        let bulk = mb.register(spec(2, EndpointClass::Bulk, 0, 4 * MS), 0).unwrap();
        assert_eq!(mb.next_obligation(), Some(5 * MS), "only the mandatory pump; idle endpoints owe nothing");
        let ticket = mb.request_reply(&ctl, MS).unwrap();
        assert_eq!(mb.next_obligation(), Some(3 * MS), "the owed reply's deadline");
        mb.rx_ready(&bulk, 1, MS / 2).unwrap();
        assert_eq!(mb.next_obligation(), Some(2 * MS + MS / 2), "bulk work is due at half its gap");
        mb.serviced(&bulk, 1, 2 * MS).unwrap();
        assert_eq!(mb.next_obligation(), Some(3 * MS));
        mb.reply_sent(ticket, 2 * MS).unwrap();
        assert_eq!(mb.next_obligation(), Some(5 * MS));
        mb.serviced(&pmp, 0, 4 * MS).unwrap();
        assert_eq!(mb.next_obligation(), Some(9 * MS));
        assert_eq!(mb.reconcile(&pmp, 0), Err(MailboxError::NotDetached));
    }
}
