//! Both functions on one controller: carries out what the control pipe decides and moves data
//! between the controller's rings and the queues.
use crate::cdc_acm::{ControlLines, LineCoding, SerialQueues, SERIAL_READY};
use crate::cdc_ecm::{self, EthernetQueues, PacketFilter};
use crate::dwc3::{buffer_bytes, events_pending, pipe_of, ring_buffers, Dwc3, EndpointEvent, Ep0End, Error, Event, Filled, GadgetDma, DCTL, DSTS};
use crate::ep0::{Change, Ep0, Reply, Stage};
use crate::port_watch::{PortReport, PortStatus};
use crate::usb_desc::{Descriptors, Identity, Pipe, Speed, ACM_CONTROL, ECM_CONTROL, ECM_DATA};
use makepad_os_core::drv::{Clock, Mmio};

/// Too large for a kernel stack: `new` is const, so that they can be a static.
pub struct Queues {
    pub ethernet: EthernetQueues,
    pub serial: SerialQueues,
}
impl Queues {
    pub const fn new() -> Self {
        Self { ethernet: EthernetQueues::new(), serial: SerialQueues::new() }
    }
}
impl Default for Queues {
    fn default() -> Self {
        Self::new()
    }
}

// Notifications that wait for room.
const CONNECTED: u8 = 1;
const SPEED: u8 = 2;
const SERIAL: u8 = 4;
const LINK: u8 = CONNECTED | SPEED;

pub struct UsbGadget<'q, M: Mmio, D: GadgetDma, C: Clock> {
    dev: Dwc3<M, D, C>,
    ep0: Ep0,
    queues: &'q mut Queues,
    speed: Speed,
    suspended: bool,
    notify: u8,
    /// Done in the controller for a request whose status stage is still to come.
    change: Change,
    transfer_errors: u32,
}
impl<'q, M: Mmio, D: GadgetDma, C: Clock> UsbGadget<'q, M, D, C> {
    /// Resets the controller. The host sees nothing before `connect`.
    pub fn new(regs: M, dma: D, clock: C, identity: Identity, queues: &'q mut Queues) -> Result<Self, Error> {
        let dev = Dwc3::new(regs, dma, clock)?;
        Ok(Self {
            dev, ep0: Ep0::new(identity), queues, speed: Speed::High, suspended: false, notify: 0, change: Change::None,
            transfer_errors: 0,
        })
    }
    pub fn connect(&mut self) -> Result<(), Error> {
        self.forget();
        self.dev.run()
    }
    /// Leaves the bus. While it answers `HaltTimeout` the controller may still use its DMA memory.
    pub fn disconnect(&mut self) -> Result<(), Error> {
        self.forget();
        self.dev.stop()
    }
    /// The DMA memory, after a `disconnect` that worked. The port comes back while the controller
    /// may still use it. Dropping the port halts the controller, or gives the memory up for good.
    pub fn into_dma(self) -> Result<D, Self> {
        self.dev.into_dma().map_err(|dev| Self { dev, ..self })
    }
    pub fn controller(&self) -> &Dwc3<M, D, C> {
        &self.dev
    }
    /// The host uses the Ethernet interface.
    pub fn link_up(&self) -> bool {
        self.ep0.state().ethernet_active() && !self.suspended
    }
    pub fn link_mbps(&self) -> u32 {
        if self.link_up() { self.speed.bits_per_second() / 1_000_000 } else { 0 }
    }
    pub fn configured(&self) -> bool {
        self.ep0.state().configured()
    }
    pub fn packet_filter(&self) -> PacketFilter {
        self.ep0.state().filter()
    }
    pub fn line_coding(&self) -> LineCoding {
        self.ep0.state().coding()
    }
    pub fn control_lines(&self) -> ControlLines {
        self.ep0.state().lines()
    }
    /// Transfers of data the controller could not do, each with its data lost.
    pub fn transfer_errors(&self) -> u32 {
        self.transfer_errors
    }
    pub fn status(&self) -> PortStatus {
        PortStatus { configured: self.configured(), link_up: self.link_up(), link_mbps: self.link_mbps(), transfer_errors: self.transfer_errors }
    }
    /// The status and two registers, by reads alone.
    pub fn report(&self) -> PortReport {
        let regs = self.dev.registers();
        PortReport { status: self.status(), dsts: regs.r32(DSTS), dctl: regs.r32(DCTL) }
    }

    /// Queues a frame for the host. False when the link is down or the queue full.
    pub fn send_frame(&mut self, frame: &[u8]) -> bool {
        self.link_up() && self.queues.ethernet.tx.push(frame)
    }
    /// Hands the oldest frame from the host to `take`, which answers whether it took it.
    pub fn receive_frame(&mut self, take: impl FnOnce(&[u8]) -> bool) -> bool {
        let taken = self.queues.ethernet.rx.front().is_some_and(take);
        if taken {
            self.queues.ethernet.rx.pop()
        }
        taken
    }
    /// Moves frames between the queues and a network stack's: `pop` writes its next outbound
    /// frame and answers the length, `push` takes an inbound one or answers false. Outbound
    /// frames are discarded while the link is down, so that no stale ones wait for it.
    pub fn exchange(&mut self, mut pop: impl FnMut(&mut [u8]) -> Option<usize>, mut push: impl FnMut(&[u8]) -> bool) {
        while self.receive_frame(&mut push) {}
        let up = self.link_up();
        let tx = &mut self.queues.ethernet.tx;
        for _ in 0..cdc_ecm::QUEUE_FRAMES {
            if !tx.pull(&mut pop) {
                break;
            }
            if !up {
                tx.clear()
            }
        }
    }
    /// Queues bytes for the host's serial port and answers how many fit. They wait for a host.
    pub fn write_serial(&mut self, bytes: &[u8]) -> usize {
        self.queues.serial.tx.push(bytes)
    }
    pub fn read_serial(&mut self, out: &mut [u8]) -> usize {
        self.queues.serial.rx.pop(out)
    }

    /// Whether an event, a frame or serial input waits for [`Self::poll`] or to be taken. While not, the
    /// interrupt tells of all that comes. Events of a port that is off the bus or out of control wait for a
    /// `connect` and do not count.
    pub fn has_work(&self) -> bool {
        let is_heard = self.dev.running() && self.dev.healthy();
        is_heard && events_pending(self.dev.registers()) || self.queues.ethernet.rx.front().is_some() || !self.queues.serial.rx.is_empty()
    }
    /// Handles the controller's events and moves data both ways. Call it on the interrupt, after
    /// queueing data, and after taking some out. All work is done even when a part fails; the
    /// first error is the answer. When an endpoint cannot be brought under control all work stops
    /// and the port leaves the bus; a `connect` starts over. `Error::Transfer` is the answer only
    /// when nothing worse happened: the port goes on after it.
    pub fn poll(&mut self) -> Result<(), Error> {
        if !self.dev.running() {
            return Ok(());
        }
        if !self.dev.healthy() {
            return Err(Error::HaltTimeout);
        }
        let mut result = self.events();
        if self.dev.healthy() && self.change == Change::None && self.configured() {
            result = Error::worse(result, self.move_data());
        }
        if !self.dev.healthy() {
            result = Error::worse(result, self.disconnect());
        }
        result
    }
    fn events(&mut self) -> Result<(), Error> {
        let events = self.dev.pending()?;
        let mut result = Ok(());
        for _ in 0..events {
            let event = self.dev.next_event();
            result = Error::worse(result, self.event(event));
            if !self.dev.healthy() {
                // The halt takes all events back.
                return result;
            }
        }
        self.dev.acknowledge(events);
        result
    }
    fn event(&mut self, event: Event) -> Result<(), Error> {
        match event {
            Event::Disconnect => self.leave_bus_state(),
            Event::Reset => {
                self.leave_bus_state()?;
                self.next_setup()
            }
            Event::ConnectDone => {
                self.speed = self.dev.connected()?;
                Ok(())
            }
            Event::LinkStatus(state) => {
                self.suspended = state == Event::LINK_SUSPENDED;
                Ok(())
            }
            Event::Resume => {
                self.suspended = false;
                Ok(())
            }
            Event::Endpoint { endpoint: endpoint @ 0..=1, kind: EndpointEvent::TransferComplete, status } => {
                self.stage_done(endpoint, status)
            }
            Event::Endpoint { endpoint, kind: kind @ (EndpointEvent::TransferComplete | EndpointEvent::TransferInProgress), status } => {
                self.ring_event(endpoint, kind, status)
            }
            Event::Endpoint { endpoint, kind: EndpointEvent::TransferNotReady, status } => {
                match (status & 3, self.ep0.stage(), endpoint) {
                    // Another token for the stage that is already armed.
                    (Event::NOT_READY_STATUS, Stage::StatusIn, 1) | (Event::NOT_READY_STATUS, Stage::StatusOut, 0)
                        if self.dev.ep0_armed(endpoint) => Ok(()),
                    (Event::NOT_READY_STATUS, Stage::StatusIn, 1) => self.dev.start_status(true, self.ep0.three_stages()),
                    (Event::NOT_READY_STATUS, Stage::StatusOut, 0) => self.dev.start_status(false, true),
                    // The host moves data this transfer has not: it went on to another one.
                    (Event::NOT_READY_DATA, Stage::StatusIn | Stage::StatusOut, 0 | 1)
                    | (Event::NOT_READY_DATA, Stage::DataIn, 0)
                    | (Event::NOT_READY_DATA, Stage::DataOut, 1) => self.refuse(),
                    _ => Ok(()),
                }
            }
            Event::Endpoint { .. } | Event::Other => Ok(()),
        }
    }
    /// The host is gone or starts again at address 0: everything ends but the wait for a setup
    /// packet.
    fn leave_bus_state(&mut self) -> Result<(), Error> {
        self.forget();
        self.dev.set_address(0);
        let ended = self.dev.end_all();
        self.must(ended)
    }
    /// Takes the port down when a step failed without which the controller may still use a buffer,
    /// or never hears the host again.
    fn must(&mut self, step: Result<(), Error>) -> Result<(), Error> {
        if step.is_err() {
            self.dev.give_up()
        }
        step
    }
    fn next_setup(&mut self) -> Result<(), Error> {
        let started = self.dev.start_setup();
        self.must(started)
    }
    /// What a host set up is gone. Serial output waits for the next one.
    fn forget(&mut self) {
        self.ep0.reset();
        (self.suspended, self.notify, self.change) = (false, 0, Change::None);
        self.queues.serial.rx.clear();
        self.clear_ethernet();
    }
    fn clear_ethernet(&mut self) {
        self.queues.ethernet.rx.clear();
        self.queues.ethernet.tx.clear();
    }
    /// An event of a data ring. Its buffers tell of the data; this is for what went wrong.
    fn ring_event(&mut self, endpoint: u8, kind: EndpointEvent, status: u8) -> Result<(), Error> {
        let Some(pipe) = pipe_of(endpoint) else { return Ok(()) };
        if kind == EndpointEvent::TransferComplete {
            self.dev.transfer_over(pipe)
        }
        if status & Event::BUS_ERROR == 0 {
            return Ok(());
        }
        self.transfer_errors = self.transfer_errors.wrapping_add(1);
        let restarted = self.dev.restart(pipe);
        self.must(restarted)?;
        if pipe == Pipe::EcmOut {
            self.queues.ethernet.rx.forget_unfinished()
        }
        Err(Error::Transfer { endpoint, status })
    }

    fn refuse(&mut self) -> Result<(), Error> {
        self.give_request_up(Dwc3::stall_ep0)
    }
    /// Undoes the request under way; `restart` brings the control pipe to the next one.
    fn give_request_up(&mut self, restart: impl FnOnce(&mut Dwc3<M, D, C>) -> Result<(), Error>) -> Result<(), Error> {
        let undone = self.abandon();
        if !self.dev.healthy() {
            return undone;
        }
        let restarted = restart(&mut self.dev);
        undone.and(self.must(restarted))
    }
    fn stage_done(&mut self, endpoint: u8, status: u8) -> Result<(), Error> {
        let Some(done) = self.dev.finish_ep0(endpoint, status) else { return Ok(()) };
        match done.end {
            Ep0End::Complete => {}
            Ep0End::SetupPending => return self.give_request_up(|dev| dev.end_ep0().and_then(|()| dev.start_setup())),
            Ep0End::Failed => return self.refuse(),
        }
        let mut buffer = [0; Descriptors::MAX];
        let (change, reply) = match self.ep0.stage() {
            Stage::Setup if done.moved == 8 => self.ep0.setup(self.dev.setup_packet(), self.speed, &mut buffer),
            Stage::Setup => (Change::None, Reply::Stall),
            Stage::DataIn => {
                self.ep0.data_in_sent();
                return Ok(());
            }
            Stage::DataOut => {
                self.dev.read_ep0(&mut buffer[..done.moved]);
                (Change::None, self.ep0.data_out(&buffer[..done.moved]))
            }
            Stage::StatusIn | Stage::StatusOut => {
                self.commit();
                return self.next_setup();
            }
        };
        if let Err(e) = self.apply(change) {
            let _ = self.refuse();
            return Err(e);
        }
        self.change = change;
        match reply {
            Reply::DataIn { len, zlp } => self.dev.start_data_in(&buffer[..len], zlp),
            Reply::DataOut => self.dev.start_data_out(),
            // The status stage starts when the host asks for it.
            Reply::StatusIn => Ok(()),
            Reply::Stall => self.refuse(),
        }
    }
    /// The host saw the request succeed.
    fn commit(&mut self) {
        self.ep0.commit();
        let change = core::mem::replace(&mut self.change, Change::None);
        if matches!(change, Change::Configuration | Change::Interface(ECM_DATA)) {
            self.clear_ethernet()
        }
        self.announce(change)
    }
    /// The request ends without its status stage: the controller goes back to the state before it.
    fn abandon(&mut self) -> Result<(), Error> {
        self.ep0.abandon();
        let change = core::mem::replace(&mut self.change, Change::None);
        let undone = self.apply(change);
        self.announce(change);
        undone
    }
    /// The notifications in the rings that `change` emptied are due again, for what is up now.
    fn announce(&mut self, change: Change) {
        let (link, serial) = match change {
            Change::Configuration => (true, true),
            Change::Interface(ECM_CONTROL | ECM_DATA) | Change::Halt(Pipe::EcmNotify) => (true, false),
            Change::Interface(ACM_CONTROL) | Change::Halt(Pipe::AcmNotify) => (false, true),
            _ => return,
        };
        let state = self.ep0.state();
        for (due, up, bits) in [(link, state.ethernet_active(), LINK), (serial, state.configured(), SERIAL)] {
            if due {
                self.notify = if up { self.notify | bits } else { self.notify & !bits }
            }
        }
    }
    /// Makes the controller follow `Ep0::next` in what `change` names. When that fails the device
    /// is not configured and has no pipe left; one that cannot be closed takes the port down.
    fn apply(&mut self, change: Change) -> Result<(), Error> {
        let result = self.try_apply(change);
        if result.is_err() {
            if self.dev.close_all().is_err() {
                self.dev.give_up()
            }
            self.ep0.deconfigure();
            (self.change, self.notify) = (Change::None, 0);
            self.clear_ethernet();
        }
        result
    }
    fn try_apply(&mut self, change: Change) -> Result<(), Error> {
        match change {
            Change::None => return Ok(()),
            Change::Address => self.dev.set_address(self.ep0.next().address()),
            Change::Configuration => {
                for pipe in Pipe::ALL {
                    if pipe.is_in() && self.ep0.state().has(pipe) {
                        self.transfer_errors = self.transfer_errors.wrapping_add(self.dev.reap_in(pipe));
                    }
                }
                self.dev.close_all()?;
                if self.ep0.next().configured() {
                    self.dev.begin_configuration()?;
                    self.open_where(|_| true)?;
                }
            }
            Change::Interface(number) => {
                for pipe in Pipe::ALL {
                    if pipe.interface() == number {
                        if pipe.is_in() && self.ep0.state().has(pipe) {
                            self.transfer_errors = self.transfer_errors.wrapping_add(self.dev.reap_in(pipe));
                        }
                        self.dev.close(pipe)?
                    }
                }
                if number == ECM_DATA {
                    // What waits there tells of the link as it was; count any failed retired TRBs first.
                    if self.ep0.state().has(Pipe::EcmNotify) {
                        self.transfer_errors = self.transfer_errors.wrapping_add(self.dev.reap_in(Pipe::EcmNotify));
                    }
                    self.dev.restart(Pipe::EcmNotify)?
                }
                self.open_where(|pipe| pipe.interface() == number)?;
            }
            Change::Halt(pipe) => self.dev.set_halt(pipe, self.ep0.next().halted(pipe))?,
        }
        // The ring of frames from the host starts over, so the rest of one never comes.
        if matches!(change, Change::Configuration | Change::Interface(ECM_DATA) | Change::Halt(Pipe::EcmOut)) {
            self.queues.ethernet.rx.forget_unfinished()
        }
        Ok(())
    }
    /// Opens the endpoints of the next state that `wanted` picks.
    fn open_where(&mut self, wanted: impl Fn(Pipe) -> bool) -> Result<(), Error> {
        for pipe in Pipe::ALL {
            if wanted(pipe) && self.ep0.next().has(pipe) {
                self.dev.open(pipe, self.speed)?;
                // Only when a request that cleared the halt is undone.
                if self.ep0.next().halted(pipe) {
                    self.dev.set_halt(pipe, true)?
                }
            }
        }
        Ok(())
    }

    fn move_data(&mut self) -> Result<(), Error> {
        let packet = usize::from(self.speed.bulk_packet());
        let Queues { ethernet, serial } = &mut *self.queues;
        let (dev, state) = (&mut self.dev, self.ep0.state());
        let open = |pipe| state.has(pipe) && !state.halted(pipe);

        for pipe in Pipe::ALL {
            if pipe.is_in() && open(pipe) {
                self.transfer_errors = self.transfer_errors.wrapping_add(dev.reap_in(pipe))
            }
        }
        // Once around each ring: a buffer that fills meanwhile has an event of its own.
        if open(Pipe::EcmOut) {
            for _ in 0..ring_buffers(Pipe::EcmOut) {
                if ethernet.rx.is_full() {
                    break;
                }
                match dev.out_ready(Pipe::EcmOut) {
                    None => break,
                    Some(Filled::Bytes(n)) => {
                        // A full buffer has no short packet: the frame goes on in the next one.
                        let last = n < buffer_bytes(Pipe::EcmOut);
                        ethernet.rx.receive(n, last, |space| dev.read_out(Pipe::EcmOut, 0, space));
                    }
                    Some(Filled::Damaged { short }) => {
                        self.transfer_errors = self.transfer_errors.wrapping_add(1);
                        ethernet.rx.lose_piece(short)
                    }
                }
                dev.release_out(Pipe::EcmOut);
            }
        }
        if open(Pipe::EcmIn) {
            while let Some(frame) = ethernet.tx.front() {
                if !dev.queue_in(Pipe::EcmIn, frame, frame.len() % packet == 0) {
                    break;
                }
                ethernet.tx.pop();
            }
        }
        if open(Pipe::AcmOut) {
            for _ in 0..ring_buffers(Pipe::AcmOut) {
                match dev.out_ready(Pipe::AcmOut) {
                    None => break,
                    // The host waits while the queue has no room for a whole packet.
                    Some(Filled::Bytes(n)) => {
                        if !serial.rx.append(n, |at, space| dev.read_out(Pipe::AcmOut, at, space)) {
                            break;
                        }
                    }
                    Some(Filled::Damaged { .. }) => self.transfer_errors = self.transfer_errors.wrapping_add(1),
                }
                dev.release_out(Pipe::AcmOut);
            }
        }
        if open(Pipe::AcmIn) {
            loop {
                let bytes = serial.tx.front(buffer_bytes(Pipe::AcmIn));
                // An empty packet after the last full one: the host hands its read over then.
                let n = bytes.len();
                if n == 0 || !dev.queue_in(Pipe::AcmIn, bytes, n % packet == 0 && n == serial.tx.len()) {
                    break;
                }
                serial.tx.consume(n);
            }
        }
        let speed = cdc_ecm::speed_change(self.speed.bits_per_second());
        for (bit, pipe, bytes) in [
            (CONNECTED, Pipe::EcmNotify, &cdc_ecm::CONNECTED[..]),
            (SPEED, Pipe::EcmNotify, &speed),
            (SERIAL, Pipe::AcmNotify, &SERIAL_READY),
        ] {
            if self.notify & bit != 0 && open(pipe) && dev.queue_in(pipe, bytes, false) {
                self.notify &= !bit
            }
        }
        let mut result = Ok(());
        for pipe in Pipe::ALL {
            if open(pipe) {
                result = result.and(dev.kick(pipe))
            }
            if !dev.healthy() {
                break;
            }
        }
        result
    }
}
