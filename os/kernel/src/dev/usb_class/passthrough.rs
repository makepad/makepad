//! A device lent whole to the board's device port: no class driver has it, and another thread
//! drives it through a [`PassDevice`].
//!
//! Requests on endpoint 0 and endpoint changes are jobs the caller waits for. Data packets are
//! not: each endpoint has a mailbox of one packet. [`PassDevice::poll_in`] and
//! [`PassDevice::poll_out`] leave their wish there and never wait; the controller thread moves
//! the packet and wakes the caller's thread. A device that has nothing to say therefore holds
//! up nothing but its own endpoint.
//!
//! An isochronous endpoint runs from the setting that has it until that is left, and its packets
//! wait for nobody: each has a ring of [`ISO_PACKETS`] of them, made when it opens, that one
//! thread fills and the other empties without a lock, a wait or an allocation.

use super::registry::{self, bump, Req};
use super::*;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, Ordering::*};
use makepad_os_core::safe_hw::IsochStatus;
use makepad_os_core::usb::TransferType;

/// Limit of a forwarded control request. Hosts give up after five seconds.
pub(super) const REQUEST_MS: u32 = 2000;
/// Packets of an isochronous endpoint that fit between the two threads, and as many again in the
/// host controller's own ring.
pub const ISO_PACKETS: usize = 32;

/// What became of one isochronous interval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IsoStatus {
    Ok,
    /// Nothing was on the bus in it.
    Missed,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IsoPacket {
    pub len: usize,
    pub status: IsoStatus,
    /// Packets that finished after this one and wait behind it.
    pub behind: u32,
}

struct IsoRing {
    address: u8,
    /// The most bytes of one packet.
    room: usize,
    bytes: Box<[UnsafeCell<u8>]>,
    packets: [UnsafeCell<(usize, IsoStatus)>; ISO_PACKETS],
    /// Packets ever put in, and ever taken out.
    put: AtomicU32,
    taken: AtomicU32,
    /// The controller thread let go of the endpoint.
    closed: AtomicBool,
}

// SAFETY: a slot is the one `IsoWriter`'s until `put` passes it and the one `IsoReader`'s until
// `taken` does. Each counter is stored with Release and read with Acquire by the other side.
unsafe impl Sync for IsoRing {}

impl IsoRing {
    fn open(address: u8, room: usize) -> (IsoWriter, IsoReader) {
        let ring = Arc::new(Self {
            address,
            room,
            bytes: (0..room * ISO_PACKETS).map(|_| UnsafeCell::new(0)).collect(),
            packets: [const { UnsafeCell::new((0, IsoStatus::Ok)) }; ISO_PACKETS],
            put: AtomicU32::new(0),
            taken: AtomicU32::new(0),
            closed: AtomicBool::new(false),
        });
        (IsoWriter(ring.clone()), IsoReader(ring))
    }
    /// The bytes of packet number `n` and what is known of it.
    fn slot(&self, n: u32) -> (*mut u8, *mut (usize, IsoStatus)) {
        let i = n as usize % ISO_PACKETS;
        (UnsafeCell::raw_get(self.bytes[i * self.room..][..self.room].as_ptr()), self.packets[i].get())
    }
}

/// The end of a ring that fills it.
struct IsoWriter(Arc<IsoRing>);
impl IsoWriter {
    /// Room for the next packet; `None` while the ring is full.
    fn room(&mut self) -> Option<&mut [u8]> {
        let put = self.0.put.load(Relaxed);
        if put.wrapping_sub(self.0.taken.load(Acquire)) as usize >= ISO_PACKETS {
            return None;
        }
        // SAFETY: the slot is the writer's, of which there is one, borrowed for the slice's life.
        Some(unsafe { core::slice::from_raw_parts_mut(self.0.slot(put).0, self.0.room) })
    }
    /// Hands over the packet written to the last `room`. Does nothing when there was none.
    fn put(&mut self, len: usize, status: IsoStatus) {
        let Some(room) = self.room().map(|room| room.len()) else { return };
        let put = self.0.put.load(Relaxed);
        // SAFETY: there was room, so the slot is still the writer's.
        unsafe { *self.0.slot(put).1 = (len.min(room), status) };
        self.0.put.store(put.wrapping_add(1), Release);
    }
}

/// The end of a ring that empties it.
struct IsoReader(Arc<IsoRing>);
impl IsoReader {
    fn waiting(&self) -> u32 {
        self.0.put.load(Acquire).wrapping_sub(self.0.taken.load(Relaxed))
    }
    /// The oldest packet; `None` while the ring is empty.
    fn front(&mut self) -> Option<(&[u8], IsoStatus)> {
        if self.waiting() == 0 {
            return None;
        }
        let (bytes, packet) = self.0.slot(self.0.taken.load(Relaxed));
        // SAFETY: the slot is the reader's, of which there is one, until `take`, which needs
        // this borrow to have ended. The writer kept the length within the slot.
        unsafe {
            let (len, status) = *packet;
            Some((core::slice::from_raw_parts(bytes, len), status))
        }
    }
    /// Gives the slot of `front` back.
    fn take(&mut self) {
        if self.waiting() != 0 {
            self.0.taken.store(self.0.taken.load(Relaxed).wrapping_add(1), Release);
        }
    }
}

/// One thread's ends of the rings: what it does with an IN and with an OUT endpoint.
enum IsoEnd<I, O> {
    In(I),
    Out(O),
}

/// An open isochronous endpoint, on the controller thread.
pub(super) struct IsoStream {
    id: IsochStreamId,
    interface: u8,
    end: IsoEnd<IsoWriter, IsoReader>,
}

impl IsoStream {
    /// Moves what is ready. True when something moved.
    fn serve(&mut self, cap: &mut dyn UsbDeviceCap) -> bool {
        let mut moved = false;
        match &mut self.end {
            IsoEnd::In(ring) => while let Some(room) = ring.room() {
                let Ok(meta) = cap.isoch_poll_in(self.id, room) else { break };
                let status = match meta.status {
                    IsochStatus::Ok | IsochStatus::ShortPacket => IsoStatus::Ok,
                    IsochStatus::MissedService | IsochStatus::Underrun | IsochStatus::Overrun => IsoStatus::Missed,
                    IsochStatus::BusError(_) => IsoStatus::Error,
                };
                ring.put(meta.len.into(), status);
                moved = true;
            },
            IsoEnd::Out(ring) => while let Some((data, _)) = ring.front() {
                // The host controller's ring is full. Any other refusal loses the packet.
                if cap.isoch_submit_out(self.id, data, None) == Err(UsbError::Overflow) {
                    break;
                }
                ring.take();
                moved = true;
            },
        }
        moved
    }
}

impl Drop for IsoStream {
    fn drop(&mut self) {
        let ring = match &self.end {
            IsoEnd::In(IsoWriter(ring)) | IsoEnd::Out(IsoReader(ring)) => ring,
        };
        ring.closed.store(true, Release);
    }
}

/// Closes the streams of the interfaces `of` names. One the controller cannot close went with
/// the device.
pub(super) fn close_iso(cap: &mut dyn UsbDeviceCap, streams: &mut Vec<IsoStream>, of: impl Fn(u8) -> bool) {
    streams.retain(|s| {
        let close = of(s.interface);
        if close {
            let _ = cap.close_isoch_stream(s.id);
        }
        !close
    });
}

enum Turn {
    Idle,
    /// The controller thread's to move.
    Wanted,
    Done(Result<usize, UsbError>),
}
struct Mailbox {
    address: u8,
    turn: Turn,
    data: Vec<u8>,
}

/// What the two threads share about a lent device.
pub struct Link {
    boxes: registry::RegistryMutex<Vec<Mailbox>>,
    /// The port thread's ends of streams just opened, until it fetches them.
    opened: registry::RegistryMutex<Vec<IsoEnd<IsoReader, IsoWriter>>>,
    gone: AtomicBool,
    /// The wake word of the thread that has the device.
    wake: &'static AtomicU32,
}

impl Link {
    pub fn new(wake: &'static AtomicU32) -> Self {
        Self { boxes: registry::RegistryMutex::new(Vec::new()), opened: registry::RegistryMutex::new(Vec::new()), gone: AtomicBool::new(false), wake }
    }
    pub(super) fn unplugged<P: Platform>(&self) {
        self.gone.store(true, Release);
        bump::<P>(self.wake);
    }
    /// Forgets the packets of the endpoints `of` names: their pipes start over.
    pub(super) fn clear<P: Platform>(&self, of: impl Fn(u8) -> bool) {
        self.boxes.lock::<P>().retain(|b| !of(b.address));
    }
    /// Opens the isochronous endpoints, feedback included, of the settings of `config` that
    /// `wanted` picks by interface and setting. All of them, or none and why.
    pub(super) fn open_iso<P: Platform>(&self, cap: &mut dyn UsbDeviceCap, streams: &mut Vec<IsoStream>, config: &[u8], wanted: impl Fn(u8, u8) -> bool) -> Result<(), UsbError> {
        let mut eps = Vec::new();
        let mut inside = None;
        walk_config(config, |item| match item {
            ConfigItem::Interface(i) => inside = wanted(i.number, i.alt).then_some(i.number),
            ConfigItem::Endpoint(ep) if ep.transfer_type() == TransferType::Isochronous => eps.extend(inside.map(|i| (i, ep))),
            _ => {}
        });
        let (mut new, mut ends) = (Vec::new(), Vec::new());
        for (interface, ep) in eps {
            let (max_packet, max_burst) = (ep.max_packet & 0x7ff, (ep.max_packet >> 11 & 3) as u8);
            let dir_in = ep.address & 0x80 != 0;
            let cfg = IsochStreamConfig { max_packet, max_burst, mult: 0, bytes_per_interval: 0, interval: ep.interval, ring_packets: ISO_PACKETS as u8, dir_in };
            let id = match cap.open_isoch_stream(ep.address, cfg) {
                Ok(id) => id,
                Err(e) => {
                    close_iso(cap, &mut new, |_| true);
                    return Err(e);
                }
            };
            let (writer, reader) = IsoRing::open(ep.address, usize::from(max_packet) * (1 + usize::from(max_burst)));
            let (here, there) = if dir_in { (IsoEnd::In(writer), IsoEnd::In(reader)) } else { (IsoEnd::Out(reader), IsoEnd::Out(writer)) };
            new.push(IsoStream { id, interface, end: here });
            ends.push(there);
        }
        streams.append(&mut new);
        self.opened.lock::<P>().append(&mut ends);
        Ok(())
    }
    /// The controller thread's turn: moves the packets asked for, and those of `iso`.
    pub(super) fn serve<P: Platform>(&self, cap: &mut dyn UsbDeviceCap, iso: &mut [IsoStream]) -> Traffic {
        let mut traffic = Traffic::Quiet;
        for b in self.boxes.lock::<P>().iter_mut().filter(|b| matches!(b.turn, Turn::Wanted)) {
            let moved = if b.address & 0x80 != 0 { cap.poll_interrupt_in(b.address, &mut b.data) } else { cap.poll_out(b.address, &b.data) };
            match moved.transpose() {
                None => traffic = traffic.max(Traffic::Waiting),
                Some(result) => {
                    b.turn = Turn::Done(result);
                    traffic = Traffic::Moving;
                }
            }
        }
        let mut moved = traffic == Traffic::Moving;
        for stream in iso.iter_mut() {
            moved |= stream.serve(cap);
            // The bus takes a packet every interval, whoever is ready.
            traffic = Traffic::Moving;
        }
        if moved {
            bump::<P>(self.wake);
        }
        traffic
    }
    fn poll<P: Platform>(&self, address: u8, packet: impl FnOnce() -> Vec<u8>, take: impl FnOnce(&[u8])) -> (bool, Result<Option<usize>, UsbError>) {
        if self.gone.load(Acquire) {
            return (false, Err(UsbError::Disconnected));
        }
        let mut boxes = self.boxes.lock::<P>();
        let at = boxes.iter().position(|b| b.address == address).unwrap_or_else(|| {
            boxes.push(Mailbox { address, turn: Turn::Idle, data: Vec::new() });
            boxes.len() - 1
        });
        let b = &mut boxes[at];
        match b.turn {
            Turn::Idle => {
                b.data = packet();
                b.turn = Turn::Wanted;
                (true, Ok(None))
            }
            Turn::Wanted => (false, Ok(None)),
            Turn::Done(result) => {
                b.turn = Turn::Idle;
                if let Some(data) = result.ok().and_then(|n| b.data.get(..n)) {
                    take(data);
                }
                (false, result.map(Some))
            }
        }
    }
}

/// How soon the controller thread should look at a lent device again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Traffic {
    Quiet,
    /// A packet is asked for.
    Waiting,
    /// One just moved: the next is likely close behind.
    Moving,
}
impl Traffic {
    pub(super) fn poll_ns(self) -> u64 {
        match self {
            Traffic::Quiet => POLL_NS,
            Traffic::Waiting => 250_000,
            Traffic::Moving => 50_000,
        }
    }
}

/// A claimed device, on the thread that forwards it. Dropping it gives the device back to the
/// class drivers.
pub struct PassDevice<P: Platform> {
    dev_id: u32,
    speed: UsbSpeed,
    link: Arc<Link>,
    iso: Vec<IsoEnd<IsoReader, IsoWriter>>,
    _platform: PhantomData<fn() -> P>,
}

impl<P: Platform> PassDevice<P> {
    /// Takes the device from the class drivers. -EBUSY for a protected or claimed one. `wake`
    /// is bumped when a packet moved or the device went.
    pub fn claim(dev_id: u32, wake: &'static AtomicU32) -> Result<Self, i32> {
        let speed = registry::reserve::<P>(dev_id)?;
        // From here on dropping it hands the device back, a failed claim included.
        let device = Self { dev_id, speed, link: Arc::new(Link::new(wake)), iso: Vec::new(), _platform: PhantomData };
        match registry::run_job::<P>(dev_id, Req::Claim { link: device.link.clone() }).0 {
            0 => Ok(device),
            e => Err(e as i32),
        }
    }
    pub fn speed(&self) -> UsbSpeed {
        self.speed
    }
    pub fn is_connected(&self) -> bool {
        !self.link.gone.load(Acquire)
    }
    fn job(&self, req: Req) -> Result<(usize, Option<Req>), UsbError> {
        let (result, req) = registry::run_job::<P>(self.dev_id, req);
        usize::try_from(result).map(|n| (n, req)).map_err(|_| usb_error(result))
    }
    pub fn control(&mut self, setup: SetupPacket, data: &mut [u8]) -> Result<usize, UsbError> {
        let (n, req) = self.job(Req::PassControl { setup, buf: data.to_vec() })?;
        if let (true, Some(Req::PassControl { buf, .. })) = (setup.device_to_host(), req) {
            data.copy_from_slice(&buf);
        }
        Ok(n)
    }
    /// The endpoints of every interface's setting 0 in `config`, which the device selected;
    /// none for an empty one.
    pub fn configure(&mut self, config: &[u8]) -> Result<(), UsbError> {
        let result = self.job(Req::PassConfigure { config: config.into() });
        self.follow_iso();
        result.map(drop)
    }
    pub fn set_interface(&mut self, interface: u8, setting: u8) -> Result<(), UsbError> {
        let result = self.job(Req::PassInterface { interface, setting });
        self.follow_iso();
        result.map(drop)
    }
    /// Lets go of the streams a job closed and fetches the ones it opened.
    fn follow_iso(&mut self) {
        self.iso.retain(|end| {
            let (IsoEnd::In(IsoReader(ring)) | IsoEnd::Out(IsoWriter(ring))) = end;
            !ring.closed.load(Acquire)
        });
        self.iso.append(&mut self.link.opened.lock::<P>());
    }
    pub fn reset_endpoint(&mut self, address: u8) -> Result<(), UsbError> {
        self.job(Req::PassReset { address }).map(drop)
    }
    fn poll(&self, address: u8, packet: impl FnOnce() -> Vec<u8>, take: impl FnOnce(&[u8])) -> Result<Option<usize>, UsbError> {
        let (ask, result) = self.link.poll::<P>(address, packet, take);
        if ask {
            registry::nudge::<P>(self.dev_id);
        }
        result
    }
    /// The next packet of a bulk or interrupt IN endpoint, whose largest fits `buf`; `None`
    /// while there is none.
    pub fn poll_in(&mut self, address: u8, buf: &mut [u8]) -> Result<Option<usize>, UsbError> {
        let room = buf.len();
        self.poll(address, || alloc::vec![0; room], |data| buf[..data.len()].copy_from_slice(data))
    }
    /// Sends one packet to a bulk or interrupt OUT endpoint. `None` until the device took it:
    /// call again with the same packet.
    pub fn poll_out(&mut self, address: u8, data: &[u8]) -> Result<Option<usize>, UsbError> {
        self.poll(address, || data.to_vec(), |_| {})
    }
    /// The oldest finished packet of an isochronous IN endpoint, whose largest fits `buf`;
    /// `None` while there is none. Never waits, as `iso_out`.
    pub fn iso_in(&mut self, address: u8, buf: &mut [u8]) -> Result<Option<IsoPacket>, UsbError> {
        if !self.is_connected() {
            return Err(UsbError::Disconnected);
        }
        for end in &mut self.iso {
            let IsoEnd::In(ring) = end else { continue };
            if ring.0.address != address {
                continue;
            }
            let Some((data, status)) = ring.front() else { return Ok(None) };
            let len = data.len().min(buf.len());
            buf[..len].copy_from_slice(&data[..len]);
            ring.take();
            return Ok(Some(IsoPacket { len, status, behind: ring.waiting() }));
        }
        Ok(None)
    }
    /// Queues one interval's packet for an isochronous OUT endpoint. False when there is no
    /// room, or no such endpoint open.
    pub fn iso_out(&mut self, address: u8, data: &[u8]) -> Result<bool, UsbError> {
        if !self.is_connected() {
            return Err(UsbError::Disconnected);
        }
        for end in &mut self.iso {
            let IsoEnd::Out(ring) = end else { continue };
            if ring.0.address != address {
                continue;
            }
            let Some(room) = ring.room() else { return Ok(false) };
            room.get_mut(..data.len()).ok_or(UsbError::InvalidArg)?.copy_from_slice(data);
            ring.put(data.len(), IsoStatus::Ok);
            return Ok(true);
        }
        Ok(false)
    }
}

impl<P: Platform> Drop for PassDevice<P> {
    fn drop(&mut self) {
        // -ENODEV when it was unplugged: nothing is left to give back.
        registry::run_job::<P>(self.dev_id, Req::Release);
    }
}

/// The bulk and interrupt endpoints of every setting 0 in `config`.
pub(super) fn data_endpoints(config: &[u8]) -> Vec<(EndpointDesc, Option<SsEpCompanionDesc>)> {
    let mut eps = Vec::new();
    let mut wanted = false;
    walk_config(config, |item| match item {
        ConfigItem::Interface(i) => wanted = i.alt == 0,
        ConfigItem::Endpoint(ep) if wanted && matches!(ep.transfer_type(), TransferType::Bulk | TransferType::Interrupt) => eps.push((ep, None)),
        ConfigItem::Other { kind: DESC_SS_EP_COMPANION, body } if wanted => {
            if let Some((_, companion @ None)) = eps.last_mut() {
                *companion = parse_ss_ep_companion(body);
            }
        }
        _ => {}
    });
    eps
}

/// Whether `address` belongs to a setting of `interface` in `config`.
pub(super) fn is_endpoint_of(config: &[u8], interface: u8, address: u8) -> bool {
    let (mut inside, mut found) = (false, false);
    walk_config(config, |item| match item {
        ConfigItem::Interface(i) => inside = i.number == interface,
        ConfigItem::Endpoint(ep) => found |= inside && ep.address == address,
        _ => {}
    });
    found
}
