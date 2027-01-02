//! Control transactions over a transport: one request at a time, matched replies, timeouts and
//! the queue of events that arrive in between (USB4 6.4.3 to 6.8, CMG 4).

use alloc::collections::VecDeque;

use crate::regs::{adapter, capability, router, Field};
use crate::wire::{event, Access, Body, Frame, Notification, Packet, PlugAck, Route, Space};
use crate::wire::{MAX_DATA_DW, WireError};

/// Wait for one reply. The specification asks for at least 10 ms; a router answers within 2 ms.
const REPLY_US: u64 = 10_000;
/// Sends of one request before the target counts as unreachable.
const ATTEMPTS: usize = 3;
/// Wait for a router to finish something it reports in a ready bit (CMG 3.2 recommends 500 ms).
pub const READY_US: u64 = 500_000;
const POLL_US: u64 = 1_000;
/// Events held for [`Control::next_event`]. An event past it is dropped unacknowledged, so its
/// router sends it again.
const EVENT_LIMIT: usize = 256;

/// The host interface failed; nothing was learned about any router.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransportError;

/// Ring 0 of a host interface, or a simulated fabric.
pub trait ControlTransport {
    /// Queues one packet for the host router.
    fn send(&mut self, frame: &Frame) -> Result<(), TransportError>;
    /// The next packet from the host router, or `None` once `deadline_us` has passed. A packet that
    /// is already waiting is returned even when the deadline is over.
    fn receive(&mut self, deadline_us: u64) -> Result<Option<Frame>, TransportError>;
    /// Monotonic time in microseconds.
    fn now_us(&self) -> u64;
    fn sleep_us(&mut self, us: u64);
}

/// One configuration space. `adapter` is 0 for router space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub route: Route,
    pub space: Space,
    pub adapter: u8,
}

impl Target {
    pub fn router(route: Route) -> Target {
        Target { route, space: Space::Router, adapter: 0 }
    }

    pub fn adapter(route: Route, adapter: u8) -> Target {
        Target { route, space: Space::Adapter, adapter }
    }

    pub fn path(route: Route, adapter: u8) -> Target {
        Target { route, space: Space::Path, adapter }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlError {
    Transport(TransportError),
    /// No valid reply to any attempt.
    Timeout,
    /// A router refused the request with an error notification ([`event`]).
    Rejected { reporter: Route, code: u8, info: u8 },
    /// The router answered, but a ready bit did not change in time.
    NotReady,
    /// The router does not implement the operation, or could not carry it out.
    OperationFailed { opcode: u16, status: Option<u8> },
    /// The capability list of an adapter loops.
    BadCapabilityList,
    Request(WireError),
}

impl From<TransportError> for ControlError {
    fn from(error: TransportError) -> Self {
        ControlError::Transport(error)
    }
}

/// Something a router reported by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouterEvent {
    HotPlug { route: Route, adapter: u8, unplug: bool },
    Notice { route: Route, code: u8, info: u8 },
}

/// Packets that were received and not used.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ControlStats {
    pub malformed: u32,
    /// Well-formed replies that match no open request, and packets this side has no use for.
    pub unmatched: u32,
    pub dropped_events: u32,
}

pub struct Control<T> {
    link: T,
    sequence: u8,
    events: VecDeque<RouterEvent>,
    stats: ControlStats,
}

impl<T: ControlTransport> Control<T> {
    pub fn new(link: T) -> Self {
        Control { link, sequence: 0, events: VecDeque::new(), stats: ControlStats::default() }
    }

    pub fn transport(&mut self) -> &mut T {
        &mut self.link
    }

    pub fn stats(&self) -> ControlStats {
        self.stats
    }

    pub fn read(&mut self, target: Target, address: u16, out: &mut [u32]) -> Result<(), ControlError> {
        let count = out.len();
        self.transact(target, address, count, None, out)
    }

    pub fn read_word(&mut self, target: Target, address: u16) -> Result<u32, ControlError> {
        let mut word = [0];
        self.read(target, address, &mut word)?;
        Ok(word[0])
    }

    pub fn write(&mut self, target: Target, address: u16, data: &[u32]) -> Result<(), ControlError> {
        self.transact(target, address, data.len(), Some(data), &mut [])
    }

    /// Reads one doubleword, sets the given fields and writes it back. All fields share the
    /// doubleword of the first; `base` is the capability they are counted from.
    pub fn update(
        &mut self,
        target: Target,
        base: u16,
        fields: &[(Field, u32)],
    ) -> Result<(), ControlError> {
        let address = base + fields[0].0.word;
        let mut word = self.read_word(target, address)?;
        for &(field, value) in fields {
            debug_assert_eq!(field.word, fields[0].0.word);
            field.set(&mut word, value);
        }
        self.write(target, address, &[word])
    }

    /// Polls `field` until it reads `value`.
    pub fn wait_for(
        &mut self,
        target: Target,
        base: u16,
        field: Field,
        value: u32,
        timeout_us: u64,
    ) -> Result<(), ControlError> {
        let deadline = self.link.now_us().saturating_add(timeout_us);
        loop {
            if field.get(self.read_word(target, base + field.word)?) == value {
                return Ok(());
            }
            if self.link.now_us() >= deadline {
                return Err(ControlError::NotReady);
            }
            self.link.sleep_us(POLL_US);
        }
    }

    /// The address of a capability in an adapter's list.
    pub fn find_capability(&mut self, target: Target, id: u8) -> Result<Option<u16>, ControlError> {
        let first = self.read_word(target, adapter::NEXT_CAPABILITY.word)?;
        let mut address = adapter::NEXT_CAPABILITY.get(first) as u16;
        let mut seen = [0u32; 8];
        while address != 0 {
            let (slot, bit) = (address as usize / 32, 1 << (address % 32));
            if seen[slot] & bit != 0 {
                return Err(ControlError::BadCapabilityList);
            }
            seen[slot] |= bit;
            let header = self.read_word(target, address)?;
            let found = capability::ID.get(header) as u8;
            if found == id {
                return Ok(Some(address));
            }
            // An extended vendor capability (no length in its header) links on in another way, and
            // the standard ones all come before it.
            if found == capability::VENDOR && header >> 24 == 0 {
                return Ok(None);
            }
            address = capability::NEXT.get(header) as u16;
        }
        Ok(None)
    }

    /// Runs a router operation that takes only metadata and returns the metadata it completed with.
    pub fn operate(&mut self, route: Route, opcode: u16, metadata: u32) -> Result<u32, ControlError> {
        let target = Target::router(route);
        self.wait_for(target, 0, router::OPERATION_VALID, 0, READY_US)?;
        // The data words an operation does not use must be 0.
        let mut arguments = [0; 17];
        arguments[16] = metadata;
        self.write(target, router::OPERATION_DATA, &arguments)?;
        let start = router::OPERATION_OPCODE.put(opcode as u32) | router::OPERATION_VALID.mask();
        self.write(target, router::OPERATION_OPCODE.word, &[start])?;
        self.wait_for(target, 0, router::OPERATION_VALID, 0, READY_US)?;
        let mut result = [0; 2];
        self.read(target, router::OPERATION_METADATA, &mut result)?;
        let status = router::OPERATION_STATUS.get(result[1]) as u8;
        if router::OPERATION_UNSUPPORTED.get(result[1]) != 0 {
            return Err(ControlError::OperationFailed { opcode, status: None });
        }
        if status != 0 {
            return Err(ControlError::OperationFailed { opcode, status: Some(status) });
        }
        Ok(result[0])
    }

    /// The oldest unhandled event, waiting for one until `deadline_us`.
    pub fn next_event(&mut self, deadline_us: u64) -> Result<Option<RouterEvent>, ControlError> {
        loop {
            if let Some(event) = self.events.pop_front() {
                return Ok(Some(event));
            }
            let Some(frame) = self.link.receive(deadline_us)? else { return Ok(None) };
            self.accept(&frame, None, &mut [])?;
        }
    }

    /// Tells a router its hot-plug event arrived, so that it stops repeating it.
    pub fn acknowledge_plug(&mut self, route: Route, adapter: u8, unplug: bool) -> Result<(), ControlError> {
        self.send(route, Body::Notification(Notification {
            code: event::HP_ACK,
            info: adapter,
            sequence: false,
            ack: if unplug { PlugAck::Unplug } else { PlugAck::Plug },
        }))
    }

    fn send(&mut self, route: Route, body: Body) -> Result<(), ControlError> {
        let frame = Frame::encode(&Packet { route, to_manager: false, body })
            .map_err(ControlError::Request)?;
        Ok(self.link.send(&frame)?)
    }

    fn transact(
        &mut self,
        target: Target,
        address: u16,
        count: usize,
        data: Option<&[u32]>,
        out: &mut [u32],
    ) -> Result<(), ControlError> {
        if count == 0
            || count > MAX_DATA_DW
            || address as usize + count > 0x2000
            || (target.space == Space::Router) != (target.adapter == 0)
        {
            return Err(ControlError::Request(WireError::Range));
        }
        let access = Access {
            space: target.space,
            adapter: target.adapter,
            address,
            count: count as u8,
            sequence: self.sequence,
        };
        // Attempts share a sequence number: a late reply to the first one answers the same request.
        self.sequence = (self.sequence + 1) & 3;
        let body = match data {
            Some(data) => Body::WriteRequest(access, data),
            None => Body::ReadRequest(access),
        };
        let request = Request { target, access, write: data.is_some() };
        for _ in 0..ATTEMPTS {
            self.send(target.route, body)?;
            let deadline = self.link.now_us().saturating_add(REPLY_US);
            while self.link.now_us() < deadline {
                let Some(frame) = self.link.receive(deadline)? else { break };
                if self.accept(&frame, Some(&request), out)? {
                    return Ok(());
                }
            }
        }
        Err(ControlError::Timeout)
    }

    /// Sorts one received packet. `true` when it completes `request`, an error when it refuses it.
    fn accept(
        &mut self,
        frame: &Frame,
        request: Option<&Request>,
        out: &mut [u32],
    ) -> Result<bool, ControlError> {
        let packet = match frame.decode() {
            Ok(packet) if packet.to_manager => packet,
            _ => {
                self.stats.malformed = self.stats.malformed.saturating_add(1);
                return Ok(false);
            }
        };
        let route = packet.route;
        match packet.body {
            Body::ReadResponse(access, data)
                if request.is_some_and(|r| !r.write && r.answered_by(route, access)) =>
            {
                out.copy_from_slice(data);
                return Ok(true);
            }
            Body::WriteResponse(access)
                if request.is_some_and(|r| r.write && r.answered_by(route, access)) =>
            {
                return Ok(true);
            }
            Body::HotPlug { adapter, unplug } => {
                self.queue(RouterEvent::HotPlug { route, adapter, unplug });
            }
            Body::Notification(Notification { code, info, .. }) => {
                if request.is_some_and(|r| r.refused_by(route, code, info)) {
                    return Err(ControlError::Rejected { reporter: route, code, info });
                }
                let wants_ack = matches!(
                    code,
                    event::ERR_LINK
                        | event::ERR_HEC
                        | event::ERR_FC
                        | event::ERR_PLUG
                        | event::DP_BW
                        | event::PCIE_WAKE
                        | event::DP_CON_CHANGE
                        | event::DPTX_DISCOVERY
                );
                if wants_ack || matches!(code, event::ERR_CONN | event::ERR_LOCK) {
                    let queued = self.queue(RouterEvent::Notice { route, code, info });
                    if wants_ack && queued {
                        self.send(route, Body::NotificationAck)?;
                    }
                }
            }
            _ => self.stats.unmatched = self.stats.unmatched.saturating_add(1),
        }
        Ok(false)
    }

    /// Holds an event once, however often its router repeats it. `false` when there is no room.
    fn queue(&mut self, event: RouterEvent) -> bool {
        if self.events.contains(&event) {
            return true;
        }
        if self.events.len() >= EVENT_LIMIT {
            self.stats.dropped_events = self.stats.dropped_events.saturating_add(1);
            return false;
        }
        self.events.push_back(event);
        true
    }
}

struct Request {
    target: Target,
    access: Access,
    write: bool,
}

impl Request {
    fn answered_by(&self, route: Route, mut access: Access) -> bool {
        // A read of router space reports the adapter the request came in by.
        if self.access.space == Space::Router && !self.write {
            access.adapter = 0;
        }
        route == self.target.route && access == self.access
    }

    /// Whether an error notification is about this request, and not a stray or forged one.
    fn refused_by(&self, reporter: Route, code: u8, info: u8) -> bool {
        let target = self.target.route;
        let stopped_on_the_way = reporter != target
            && target.is_within(reporter)
            && info == target.adapter_at(reporter.depth());
        let named_adapter = reporter == target && info == self.target.adapter;
        match code {
            event::ERR_CONN | event::ERR_LOCK => stopped_on_the_way,
            event::ERR_ADP => stopped_on_the_way || named_adapter,
            event::ERR_ADDR | event::ERR_LEN => named_adapter,
            // An uninitialised router has no route of its own to report.
            event::ERR_ENUM | event::ERR_NUA => reporter == target || reporter == Route::HOST,
            _ => false,
        }
    }
}
