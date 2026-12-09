//! Slot 0: multiport `virtio-console` (device ID 3, VirtIO 1.2 §5.3).
//!
//! Port 0 is the guest's `/dev/hvc0` (kernel console, emergency shell). Port 1
//! is `/dev/vport0p1`, named `"makepad.agent.v1"`: a raw binary stream with no
//! TTY line discipline, carrying the `MAVM` agent protocol. Queues: Q0/Q1 port 0
//! RX/TX, Q2/Q3 control RX (device to driver) / TX (driver to device), Q4/Q5
//! port 1 RX/TX. A single-port guest that only sets up Q0/Q1 still gets port 0.
//!
//! Each port buffers at most [`CONSOLE_PORT_BUFFER`] bytes each way. When a
//! port's TX buffer is full the guest's chains wait in its queue (nothing is
//! dropped) until the host drains it; only a single chain larger than the
//! whole buffer, which no Linux driver writes, is cut (counted in `truncated`).
//!
//! The control queues and port 1 move only when the driver accepted
//! `MULTIPORT`. A control message goes out whole or waits for a larger
//! buffer, and the host's latest open/close of each port is kept apart from
//! the bounded message queue, so a guest reader always gets its EOF: once the
//! port's handshake (`CONSOLE_PORT` or `PORT_NAME`) reached the driver, that
//! `PORT_OPEN` goes ahead of the queue into any buffer of 8 bytes or more,
//! and each service offers it to the driver's control buffers before it
//! reads the driver's own control messages (at most [`CTRL_TX_PER_POLL`] of
//! those per service). A driver message is acted on only once the replies
//! it calls for have room in the queue. A repeated `DEVICE_READY`, and a
//! `PORT_READY` before `DEVICE_READY` or for a port already ready, are
//! ignored. Port 1 delivers host bytes only while both ends have it open.
//!
//! A guest TX chain is taken only when its whole cost fits the service's
//! budget (otherwise it waits in its queue), and an RX chain gets at most
//! the bytes the budget left pays for.
use super::virtio_mmio::{
    chain_cost, config_bytes, status, ChainPoll, ChainReader, ChainWriter, QueueError, VirtioDevice, VirtioMmio,
    VirtioTransportState, Virtqueue, VIRTIO_ID_CONSOLE,
};
use crate::{GuestRam, SoftVmError, VmAuditRing};
use alloc::{collections::VecDeque, vec::Vec};

pub const VIRTIO_CONSOLE_F_MULTIPORT: u64 = 1 << 1;
pub const CONSOLE_PORTS: usize = 2;
pub const CONSOLE_QUEUES: usize = 6;
pub const CONSOLE_PORT_BUFFER: usize = 256 * 1024;
/// Control messages waiting for the driver. A driver message whose replies
/// would not fit is dropped (the handshake needs four, so only a restored
/// queue that is already full gets here).
pub const CONSOLE_CTRL_QUEUE_CAP: usize = 64;
/// Driver control messages (Q3) read per service.
pub const CTRL_TX_PER_POLL: usize = 32;
pub const AGENT_PORT_NAME: &str = "makepad.agent.v1";
pub const CTRL_HEADER: usize = 8;

/// Control events (VirtIO 1.2 §5.3.6.2).
pub mod ctrl {
    pub const DEVICE_READY: u16 = 0;
    pub const DEVICE_ADD: u16 = 1;
    pub const PORT_ADD: u16 = 1;
    pub const DEVICE_REMOVE: u16 = 2;
    pub const PORT_READY: u16 = 3;
    pub const CONSOLE_PORT: u16 = 4;
    pub const RESIZE: u16 = 5;
    pub const PORT_OPEN: u16 = 6;
    pub const PORT_NAME: u16 = 7;
}

/// One control message. `PORT_NAME` carries [`AGENT_PORT_NAME`] after the header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConsoleControl {
    pub id: u32,
    pub event: u16,
    pub value: u16,
}

impl ConsoleControl {
    /// Wire form: `[id u32, event u16, value u16]` LE, then the NUL-terminated name.
    fn encode(&self) -> ([u8; CTRL_HEADER + AGENT_PORT_NAME.len() + 1], usize) {
        let mut out = [0u8; CTRL_HEADER + AGENT_PORT_NAME.len() + 1];
        out[0..4].copy_from_slice(&self.id.to_le_bytes());
        out[4..6].copy_from_slice(&self.event.to_le_bytes());
        out[6..8].copy_from_slice(&self.value.to_le_bytes());
        if self.event == ctrl::PORT_NAME {
            out[CTRL_HEADER..CTRL_HEADER + AGENT_PORT_NAME.len()].copy_from_slice(AGENT_PORT_NAME.as_bytes());
            (out, out.len())
        } else {
            (out, CTRL_HEADER)
        }
    }
}

/// Where a control message for the driver comes from.
#[derive(Clone, Copy)]
enum CtrlSource {
    Queue,
    Open(usize),
}

#[derive(Clone, Debug, Default)]
struct ConsolePort {
    rx: VecDeque<u8>,
    tx: Vec<u8>,
    guest_open: bool,
    host_open: bool,
    guest_ready: bool,
    truncated: u64,
}

pub struct VirtioConsoleDevice {
    ports: [ConsolePort; CONSOLE_PORTS],
    ctrl_out: VecDeque<ConsoleControl>,
    /// The latest `PORT_OPEN` value owed to the driver per port, sent after
    /// `ctrl_out` drains (rapid toggles coalesce; never dropped).
    pending_port_open: [Option<bool>; CONSOLE_PORTS],
    device_ready: bool,
    /// The port's handshake message (`CONSOLE_PORT`, `PORT_NAME`) reached the driver.
    handshake_sent: [bool; CONSOLE_PORTS],
    /// Control messages dropped because the driver did not take them.
    pub ctrl_dropped: u64,
}

impl Default for VirtioConsoleDevice {
    fn default() -> Self {
        let port = ConsolePort { host_open: true, ..ConsolePort::default() };
        Self {
            ports: [port.clone(), port],
            ctrl_out: VecDeque::new(),
            pending_port_open: [None; CONSOLE_PORTS],
            device_ready: false,
            handshake_sent: [false; CONSOLE_PORTS],
            ctrl_dropped: 0,
        }
    }
}

impl VirtioConsoleDevice {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues host bytes for the guest on `port` (verbatim, any byte value).
    /// Returns how many fit in the port's RX buffer.
    pub(super) fn push_rx(&mut self, port: usize, data: &[u8]) -> usize {
        let Some(p) = self.ports.get_mut(port) else { return 0 };
        let take = data.len().min(CONSOLE_PORT_BUFFER.saturating_sub(p.rx.len()));
        if p.rx.try_reserve(take).is_err() {
            return 0;
        }
        p.rx.extend(&data[..take]);
        take
    }

    /// The bytes the guest wrote on `port` since the last call, verbatim.
    pub(super) fn drain_tx(&mut self, port: usize) -> Vec<u8> {
        self.ports.get_mut(port).map_or_else(Vec::new, |p| core::mem::take(&mut p.tx))
    }

    /// Host side hung up `port`: the guest reader sees EOF (`PORT_OPEN(port, 0)`).
    pub(super) fn close_port(&mut self, port: usize) {
        self.set_host_open(port, false);
    }

    pub(super) fn open_port(&mut self, port: usize) {
        self.set_host_open(port, true);
    }

    fn set_host_open(&mut self, port: usize, open: bool) {
        let Some(p) = self.ports.get_mut(port) else { return };
        p.host_open = open;
        if self.device_ready && p.guest_ready {
            self.pending_port_open[port] = Some(open);
        }
    }

    pub fn guest_open(&self, port: usize) -> bool {
        self.ports.get(port).is_some_and(|p| p.guest_open)
    }
    pub fn host_open(&self, port: usize) -> bool {
        self.ports.get(port).is_some_and(|p| p.host_open)
    }
    pub fn rx_len(&self, port: usize) -> usize {
        self.ports.get(port).map_or(0, |p| p.rx.len())
    }
    pub fn tx_len(&self, port: usize) -> usize {
        self.ports.get(port).map_or(0, |p| p.tx.len())
    }
    /// Bytes cut from guest chains larger than the whole port buffer.
    pub fn truncated(&self, port: usize) -> u64 {
        self.ports.get(port).map_or(0, |p| p.truncated)
    }
    /// Control messages owed to the driver, `PORT_OPEN` updates included.
    pub fn pending_control(&self) -> usize {
        self.ctrl_out.len() + self.pending_port_open.iter().flatten().count()
    }

    /// Nothing buffered either way on any port and no control message pending.
    pub fn is_quiescent(&self) -> bool {
        self.pending_control() == 0 && self.ports.iter().all(|p| p.rx.is_empty() && p.tx.is_empty())
    }

    /// The next control message for a driver buffer of `room` bytes and
    /// where it comes from: an established port's owed `PORT_OPEN` first
    /// (when it fits), then the queue, then the other owed `PORT_OPEN`s.
    fn next_control(&self, room: u64) -> Option<(ConsoleControl, CtrlSource)> {
        match self.established_open() {
            Some(port) if room >= CTRL_HEADER as u64 => self.open_message(port),
            _ => match self.ctrl_out.front() {
                Some(msg) => Some((*msg, CtrlSource::Queue)),
                None => (0..CONSOLE_PORTS).find_map(|p| self.open_message(p)),
            },
        }
    }

    /// A port whose handshake reached the driver and that is owed a `PORT_OPEN`.
    fn established_open(&self) -> Option<usize> {
        (0..CONSOLE_PORTS).find(|&p| self.handshake_sent[p] && self.pending_port_open[p].is_some())
    }

    fn open_message(&self, port: usize) -> Option<(ConsoleControl, CtrlSource)> {
        let open = self.pending_port_open[port]?;
        Some((ConsoleControl { id: port as u32, event: ctrl::PORT_OPEN, value: u16::from(open) }, CtrlSource::Open(port)))
    }

    fn consume_control(&mut self, msg: ConsoleControl, src: CtrlSource) {
        match src {
            CtrlSource::Queue => {
                self.ctrl_out.pop_front();
                if matches!((msg.event, msg.id), (ctrl::CONSOLE_PORT, 0) | (ctrl::PORT_NAME, 1)) {
                    self.handshake_sent[msg.id as usize] = true;
                }
            }
            CtrlSource::Open(port) => self.pending_port_open[port] = None,
        }
    }

    /// Room in the queue for `n` more messages, reserved; `Ok(false)` (and
    /// the messages counted as dropped) when the cap leaves none.
    fn reserve_control(&mut self, n: usize) -> Result<bool, QueueError> {
        if self.ctrl_out.len() + n > CONSOLE_CTRL_QUEUE_CAP {
            self.ctrl_dropped = self.ctrl_dropped.saturating_add(n as u64);
            return Ok(false);
        }
        self.ctrl_out.try_reserve(n).map_err(|_| QueueError::OutOfMemory)?;
        Ok(true)
    }

    /// A control message from the driver (Q3). State changes only once the
    /// replies it calls for are queued; a full queue ignores the message,
    /// a host out of memory is an error.
    fn on_control(&mut self, msg: ConsoleControl) -> Result<(), QueueError> {
        let port = msg.id as usize;
        let reply = |event, value| ConsoleControl { id: msg.id, event, value };
        match msg.event {
            ctrl::DEVICE_READY if msg.value == 1 && !self.device_ready => {
                if self.reserve_control(CONSOLE_PORTS)? {
                    self.device_ready = true;
                    for id in 0..CONSOLE_PORTS as u32 {
                        self.ctrl_out.push_back(ConsoleControl { id, event: ctrl::DEVICE_ADD, value: 0 });
                    }
                }
            }
            ctrl::PORT_READY if msg.value == 1 && port < CONSOLE_PORTS && self.device_ready && !self.ports[port].guest_ready => {
                if self.reserve_control(1)? {
                    self.ports[port].guest_ready = true;
                    // Port 0 must be the console so Linux binds it to hvc0;
                    // port 1 is a named, non-console port: a raw /dev/vport0p1.
                    let handshake = if port == 0 { reply(ctrl::CONSOLE_PORT, 1) } else { reply(ctrl::PORT_NAME, 1) };
                    self.ctrl_out.push_back(handshake);
                    self.pending_port_open[port] = Some(self.ports[port].host_open);
                }
            }
            ctrl::PORT_OPEN if port < CONSOLE_PORTS => self.ports[port].guest_open = msg.value != 0,
            _ => {}
        }
        Ok(())
    }

    /// At most [`CTRL_TX_PER_POLL`] driver control messages (8 bytes read
    /// each, so each chain costs `chain_cost(0)`); the used ring is made
    /// writable before a message changes anything.
    fn control_tx(&mut self, q: &mut Virtqueue, ram: &mut GuestRam, poll: &mut ChainPoll) -> Result<(), QueueError> {
        for _ in 0..CTRL_TX_PER_POLL {
            let Some(chain) = poll.next(q, ram)? else { return Ok(()) };
            let mut reader = ChainReader::new(&chain.readable);
            let mut raw = [0u8; CTRL_HEADER];
            let whole = reader.read(ram, &mut raw)? == CTRL_HEADER;
            q.prepare_used_write(ram)?;
            if whole {
                let id = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
                let event = u16::from_le_bytes([raw[4], raw[5]]);
                self.on_control(ConsoleControl { id, event, value: u16::from_le_bytes([raw[6], raw[7]]) })?;
            }
            poll.complete_prepared(q, ram, chain.head, 0, reader.bytes_read())?;
        }
        if q.has_available(ram)? {
            poll.defer();
        }
        Ok(())
    }

    /// Fills the driver's control buffers (with `established_only`, just
    /// with the `PORT_OPEN`s of ports whose handshake reached the driver):
    /// each buffer is taken first and gets the message chosen for its size,
    /// or goes back empty (the message waits). The buffer and the used ring
    /// are made writable before the message leaves the device, so storing it
    /// cannot fail. Each message is at most 25 bytes: `chain_cost(0)`.
    fn control_rx(&mut self, q: &mut Virtqueue, ram: &mut GuestRam, poll: &mut ChainPoll, established_only: bool) -> Result<(), QueueError> {
        loop {
            let owed = if established_only { self.established_open().is_some() } else { self.pending_control() > 0 };
            if !owed {
                break;
            }
            let Some(chain) = poll.next(q, ram)? else { break };
            let mut writer = ChainWriter::new(&chain.writable);
            let room = writer.remaining();
            let pick = if established_only {
                self.established_open().filter(|_| room >= CTRL_HEADER as u64).and_then(|p| self.open_message(p))
            } else {
                self.next_control(room)
            };
            let fits = pick.map(|(msg, src)| (msg, src, msg.encode())).filter(|(_, _, (_, len))| room >= *len as u64);
            let Some((msg, src, (bytes, len))) = fits else {
                poll.complete(q, ram, chain.head, 0, 0)?;
                continue;
            };
            writer.prepare_writes(ram, len as u64)?;
            q.prepare_used_write(ram)?;
            writer.write_prepared(ram, &bytes[..len])?;
            self.consume_control(msg, src);
            poll.complete_prepared(q, ram, chain.head, writer.written(), writer.bytes_written())?;
        }
        Ok(())
    }

    fn port_tx(&mut self, port: usize, q: &mut Virtqueue, ram: &mut GuestRam, poll: &mut ChainPoll) -> Result<(), QueueError> {
        let p = &mut self.ports[port];
        while p.tx.len() < CONSOLE_PORT_BUFFER {
            let Some(chain) = poll.next(q, ram)? else { break };
            let mut reader = ChainReader::new(&chain.readable);
            let room = CONSOLE_PORT_BUFFER - p.tx.len();
            let len = reader.remaining();
            let full = len > room as u64 && !p.tx.is_empty();
            let take = len.min(room as u64);
            if full || !poll.affords(take) {
                // The chain stays in the guest's queue: until the host drains
                // the buffer, or for a service with the budget for it.
                if !q.unpop() {
                    return Err(QueueError::BadChain);
                }
                if !full {
                    poll.defer();
                }
                break;
            }
            // Room for the bytes and the used entry before the bytes are taken.
            let take = take as usize;
            p.tx.try_reserve(take).map_err(|_| QueueError::OutOfMemory)?;
            q.prepare_used_write(ram)?;
            let start = p.tx.len();
            p.tx.resize(start + take, 0);
            let got = match reader.read(ram, &mut p.tx[start..]) {
                Ok(got) => got,
                Err(err) => {
                    p.tx.truncate(start);
                    return Err(err);
                }
            };
            p.tx.truncate(start + got);
            p.truncated = p.truncated.saturating_add(reader.remaining());
            poll.complete_prepared(q, ram, chain.head, 0, reader.bytes_read())?;
        }
        Ok(())
    }

    fn port_rx(&mut self, port: usize, q: &mut Virtqueue, ram: &mut GuestRam, poll: &mut ChainPoll) -> Result<(), QueueError> {
        let p = &mut self.ports[port];
        // Linux discards data for a closed non-console port, and the host may
        // have hung up: hold it until both ends have the port open.
        if port != 0 && !(p.guest_open && p.host_open) {
            return Ok(());
        }
        while !p.rx.is_empty() {
            let Some(chain) = poll.next(q, ram)? else { break };
            let mut writer = ChainWriter::new(&chain.writable);
            // The most bytes whose cost the budget left still covers, their
            // guest pages and the used entry made writable before any byte
            // leaves the host buffer: storing them cannot fail after that.
            let spare = poll.budget_left().saturating_sub(chain_cost(0));
            let afford = usize::try_from(spare.saturating_mul(64).saturating_add(63)).unwrap_or(usize::MAX);
            let n = p.rx.len().min(afford).min(usize::try_from(writer.remaining()).unwrap_or(usize::MAX));
            writer.prepare_writes(ram, n as u64)?;
            q.prepare_used_write(ram)?;
            let (front, back) = p.rx.as_slices();
            let split = front.len().min(n);
            writer.write_prepared(ram, &front[..split])?;
            writer.write_prepared(ram, &back[..n - split])?;
            p.rx.drain(..n);
            poll.complete_prepared(q, ram, chain.head, writer.written(), writer.bytes_written())?;
        }
        Ok(())
    }
}

impl VirtioDevice for VirtioConsoleDevice {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_CONSOLE
    }

    fn features(&self) -> u64 {
        VIRTIO_CONSOLE_F_MULTIPORT
    }

    fn queue_count(&self) -> usize {
        CONSOLE_QUEUES
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // cols, rows (u16 each), max_nr_ports, emerg_wr (u32 each).
        let mut config = [0u8; 12];
        config[0..2].copy_from_slice(&80u16.to_le_bytes());
        config[2..4].copy_from_slice(&24u16.to_le_bytes());
        config[4..8].copy_from_slice(&(CONSOLE_PORTS as u32).to_le_bytes());
        config_bytes(&config, offset, data);
    }

    fn process(
        &mut self,
        queues: &mut [Virtqueue],
        ram: &mut GuestRam,
        _audit: &mut VmAuditRing,
        _wall_ns: u64,
        features: u64,
        poll: &mut ChainPoll,
    ) -> Result<(), QueueError> {
        let [rx0, tx0, crx, ctx, rx1, tx1] = queues else { return Ok(()) };
        let multiport = features & VIRTIO_CONSOLE_F_MULTIPORT != 0;
        if multiport {
            // An established port's EOF first, whatever the driver queued on Q3.
            self.control_rx(crx, ram, poll, true)?;
            self.control_tx(ctx, ram, poll)?;
            self.control_rx(crx, ram, poll, false)?;
        }
        self.port_tx(0, tx0, ram, poll)?;
        if multiport {
            self.port_tx(1, tx1, ram, poll)?;
        }
        self.port_rx(0, rx0, ram, poll)?;
        if multiport {
            self.port_rx(1, rx1, ram, poll)?;
        }
        Ok(())
    }

    /// The driver is gone, and with it the session: its handshake state, the
    /// control messages owed to it and the host bytes it had not taken go;
    /// both ports are open again on the host side. Bytes the guest already
    /// wrote stay for the host to drain.
    fn reset(&mut self) {
        self.device_ready = false;
        self.handshake_sent = [false; CONSOLE_PORTS];
        self.ctrl_out.clear();
        self.pending_port_open = [None; CONSOLE_PORTS];
        for p in &mut self.ports {
            p.rx.clear();
            (p.host_open, p.guest_open, p.guest_ready) = (true, false, false);
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConsolePortState {
    pub rx: Vec<u8>,
    pub tx: Vec<u8>,
    pub guest_open: bool,
    pub host_open: bool,
    pub guest_ready: bool,
    pub truncated: u64,
}

/// Slot 0 in full: transport registers, queues and the device's buffers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VirtioConsoleSnapshot {
    pub transport: VirtioTransportState,
    pub ports: [ConsolePortState; CONSOLE_PORTS],
    pub device_ready: bool,
    pub handshake_sent: [bool; CONSOLE_PORTS],
    pub ctrl_out: Vec<ConsoleControl>,
    pub pending_port_open: [Option<bool>; CONSOLE_PORTS],
    pub ctrl_dropped: u64,
}

/// A message the device may owe the driver: `DEVICE_ADD`/`DEVICE_REMOVE`
/// of a port, `CONSOLE_PORT` for port 0, `PORT_NAME` for port 1, `PORT_OPEN`.
fn device_to_driver(m: &ConsoleControl) -> bool {
    let port_ok = (m.id as usize) < CONSOLE_PORTS;
    match m.event {
        ctrl::DEVICE_ADD | ctrl::DEVICE_REMOVE => port_ok && m.value == 0,
        ctrl::CONSOLE_PORT => m.id == 0 && m.value <= 1,
        ctrl::PORT_NAME => m.id == 1 && m.value == 1,
        ctrl::PORT_OPEN => port_ok && m.value <= 1,
        _ => false,
    }
}

impl VirtioMmio<VirtioConsoleDevice> {
    /// Host bytes for the guest on `port` (see [`VirtioConsoleDevice::push_rx`]); asks for a service.
    pub fn push_rx(&mut self, port: usize, data: &[u8]) -> usize {
        self.request_service();
        self.device_mut().push_rx(port, data)
    }
    /// What the guest wrote on `port`; asks for a service so waiting chains move.
    pub fn drain_tx(&mut self, port: usize) -> Vec<u8> {
        self.request_service();
        self.device_mut().drain_tx(port)
    }
    pub fn close_port(&mut self, port: usize) {
        self.request_service();
        self.device_mut().close_port(port);
    }
    pub fn open_port(&mut self, port: usize) {
        self.request_service();
        self.device_mut().open_port(port);
    }

    /// Safe to template: no bytes or control messages buffered, no notify
    /// pending, no reset or failure latched, and no chain waiting in a guest
    /// TX queue (Q1, Q3, Q5). Posted empty RX buffers are normal.
    pub fn is_quiescent(&self, ram: &GuestRam) -> bool {
        let idle = |q: usize| self.queues().get(q).is_none_or(|q| matches!(q.has_available(ram), Ok(false)));
        self.device().is_quiescent()
            && !self.has_pending_notify()
            && self.status() & (status::NEEDS_RESET | status::FAILED) == 0
            && [1, 3, 5].into_iter().all(idle)
    }

    /// Slot 0 in full; every buffer allocated fallibly.
    pub fn snapshot(&self) -> Result<VirtioConsoleSnapshot, SoftVmError> {
        let d = self.device();
        let port = |p: &ConsolePort| -> Result<ConsolePortState, SoftVmError> {
            let (mut rx, mut tx) = (Vec::new(), Vec::new());
            rx.try_reserve_exact(p.rx.len()).map_err(|_| SoftVmError::OutOfMemory)?;
            tx.try_reserve_exact(p.tx.len()).map_err(|_| SoftVmError::OutOfMemory)?;
            rx.extend(p.rx.iter().copied());
            tx.extend_from_slice(&p.tx);
            Ok(ConsolePortState { rx, tx, guest_open: p.guest_open, host_open: p.host_open, guest_ready: p.guest_ready, truncated: p.truncated })
        };
        let mut ctrl_out = Vec::new();
        ctrl_out.try_reserve_exact(d.ctrl_out.len()).map_err(|_| SoftVmError::OutOfMemory)?;
        ctrl_out.extend(d.ctrl_out.iter().copied());
        Ok(VirtioConsoleSnapshot {
            transport: self.snapshot_transport()?,
            ports: [port(&d.ports[0])?, port(&d.ports[1])?],
            device_ready: d.device_ready,
            handshake_sent: d.handshake_sent,
            ctrl_out,
            pending_port_open: d.pending_port_open,
            ctrl_dropped: d.ctrl_dropped,
        })
    }

    /// Restores slot 0 after checking everything first: the buffers against
    /// their caps; ready ports and sent handshakes only after `DEVICE_READY`
    /// and for a ready port, and a ready port's handshake either sent or
    /// queued, never both; an owed `PORT_OPEN` only to a ready port and
    /// equal to the host's side; pending control messages against what the
    /// device sends (only after `DEVICE_READY`); without `MULTIPORT` no
    /// control state and port 1 untouched by the guest; and the transport
    /// against the restored `ram`. Every buffer is allocated before
    /// anything is installed, so a failure leaves the slot as it was.
    pub fn restore(&mut self, snap: &VirtioConsoleSnapshot, ram: &GuestRam) -> Result<(), SoftVmError> {
        let buffers_ok = snap.ports.iter().all(|p| p.rx.len() <= CONSOLE_PORT_BUFFER && p.tx.len() <= CONSOLE_PORT_BUFFER);
        let ready_ok = snap.ports.iter().zip(snap.handshake_sent).all(|(p, sent)| (!p.guest_ready || snap.device_ready) && (!sent || p.guest_ready));
        let handshake = |port: usize| if port == 0 { (ctrl::CONSOLE_PORT, 0) } else { (ctrl::PORT_NAME, 1) };
        let queued = |port: usize| snap.ctrl_out.iter().filter(|m| (m.event, m.id) == handshake(port)).count();
        let handshake_ok = (0..CONSOLE_PORTS).all(|p| queued(p) == usize::from(snap.ports[p].guest_ready && !snap.handshake_sent[p]));
        let pending_ok = snap.pending_port_open.iter().zip(&snap.ports).all(|(o, p)| o.is_none_or(|v| snap.device_ready && p.guest_ready && v == p.host_open));
        let ctrl_ok = snap.ctrl_out.len() <= CONSOLE_CTRL_QUEUE_CAP
            && (snap.device_ready || snap.ctrl_out.is_empty())
            && snap.ctrl_out.iter().all(device_to_driver);
        let multiport_ok = snap.transport.driver_features & VIRTIO_CONSOLE_F_MULTIPORT != 0
            || (!snap.device_ready
                && snap.ctrl_out.is_empty()
                && snap.pending_port_open.iter().all(Option::is_none)
                && !snap.ports[1].guest_ready
                && !snap.ports[1].guest_open);
        if !buffers_ok || !ready_ok || !handshake_ok || !pending_ok || !ctrl_ok || !multiport_ok {
            return Err(SoftVmError::InvalidSnapshot("virtio-console state"));
        }
        self.check_transport(&snap.transport, ram)?;
        let port = |s: &ConsolePortState| -> Result<ConsolePort, SoftVmError> {
            let (mut rx, mut tx) = (VecDeque::new(), Vec::new());
            rx.try_reserve_exact(s.rx.len()).map_err(|_| SoftVmError::OutOfMemory)?;
            tx.try_reserve_exact(s.tx.len()).map_err(|_| SoftVmError::OutOfMemory)?;
            rx.extend(s.rx.iter().copied());
            tx.extend_from_slice(&s.tx);
            Ok(ConsolePort { rx, tx, guest_open: s.guest_open, host_open: s.host_open, guest_ready: s.guest_ready, truncated: s.truncated })
        };
        let ports = [port(&snap.ports[0])?, port(&snap.ports[1])?];
        let mut ctrl_out = VecDeque::new();
        ctrl_out.try_reserve_exact(snap.ctrl_out.len()).map_err(|_| SoftVmError::OutOfMemory)?;
        ctrl_out.extend(snap.ctrl_out.iter().copied());
        self.install_transport(&snap.transport);
        let d = self.device_mut();
        d.ports = ports;
        d.device_ready = snap.device_ready;
        d.handshake_sent = snap.handshake_sent;
        d.ctrl_out = ctrl_out;
        d.pending_port_open = snap.pending_port_open;
        d.ctrl_dropped = snap.ctrl_dropped;
        Ok(())
    }
}
