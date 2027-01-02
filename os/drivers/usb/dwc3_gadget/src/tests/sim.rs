//! The other side of the driver: a controller that acts on registers, commands and TRBs as the
//! core does, and a host that enumerates it and moves packets.
use crate::dwc3::*;
use crate::usb_desc::Pipe;
use crate::{Error, GadgetDma, Identity, Queues, UsbGadget, DMA_BYTES};
use makepad_os_core::drv::{Clock, DmaMem, Mmio};
use makepad_os_core::safe_hw::{UsbDeviceCap, UsbError};
use makepad_os_core::usb::{parse_device, DeviceDesc, EndpointDesc, SetupPacket, SsEpCompanionDesc, UsbSpeed};
use std::boxed::Box;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::vec;
use std::vec::Vec;

const BUS: u64 = 0x1_2000_0000;

#[derive(Clone, Copy, Default)]
struct Endpoint {
    configured: bool,
    stalled: bool,
    running: bool,
    /// Met a TRB it does not own; only an update makes it look again.
    dry: bool,
    trb: usize,
    /// Bytes of the current TRB already moved.
    done: usize,
    /// The running transfer's.
    resource: u32,
    /// When its last transfer was ended.
    ended: Option<u64>,
}

/// Commands that go wrong: `times` of them, after `skip` good ones.
#[derive(Clone, Copy)]
pub struct Fault {
    pub endpoint: Option<u8>,
    pub command: Command,
    pub skip: usize,
    pub times: usize,
    /// They never finish.
    pub hang: bool,
}
impl Fault {
    pub fn fail(command: Command) -> Self {
        Self { endpoint: None, command, skip: 0, times: usize::MAX, hang: false }
    }
    pub fn hang(command: Command, endpoint: u8) -> Self {
        Self { endpoint: Some(endpoint), hang: true, ..Self::fail(command) }
    }
}

pub struct Core {
    pub regs: BTreeMap<u32, u32>,
    pub memory: Vec<u8>,
    endpoints: [Endpoint; 16],
    event_at: usize,
    /// The endpoint and what was written to its command register.
    pub commands: Vec<(u8, u32)>,
    pub fault: Option<Fault>,
    now: Rc<Cell<u64>>,
    started: u32,
    /// How often the DMA memory was given back.
    pub freed: usize,
    /// Read events, and no barrier since.
    events_read: Cell<bool>,
    pub reset_sticks: bool,
    pub halt_sticks: bool,
    /// Written since the last barrier before a doorbell.
    unordered: bool,
    /// Read a TRB the driver owns, and no barrier since.
    unguarded: Cell<bool>,
    pub speed: u32,
    /// The host fills this pipe's buffers with empty packets as fast as the driver offers them.
    pub floods: Option<Pipe>,
}
impl Core {
    pub fn stalled(&self) -> bool {
        self.endpoints[0].stalled
    }
    /// Takes the newest event back.
    pub fn take_event(&mut self) -> u32 {
        self.event_at = (self.event_at + 4092) % 4096;
        *self.regs.get_mut(&GEVNTCOUNT).unwrap() -= 4;
        self.word(Self::offset(self.reg(GEVNTADRLO), self.reg(GEVNTADRHI)) + self.event_at)
    }
    fn reg(&self, off: u32) -> u32 {
        self.regs.get(&off).copied().unwrap_or(0)
    }
    fn word(&self, at: usize) -> u32 {
        u32::from_le_bytes(self.memory[at..at + 4].try_into().unwrap())
    }
    fn set_word(&mut self, at: usize, v: u32) {
        self.memory[at..at + 4].copy_from_slice(&v.to_le_bytes())
    }
    fn offset(low: u32, high: u32) -> usize {
        ((u64::from(low) | u64::from(high) << 32) - BUS) as usize
    }
    pub fn event(&mut self, raw: u32) {
        let base = Self::offset(self.reg(GEVNTADRLO), self.reg(GEVNTADRHI));
        self.set_word(base + self.event_at, raw);
        self.event_at = (self.event_at + 4) % 4096;
        *self.regs.entry(GEVNTCOUNT).or_default() += 4;
    }
    fn endpoint_event(&mut self, ep: usize, kind: u32, status: u32) {
        self.event((ep as u32) << 1 | kind << 6 | status << 12)
    }
    fn write(&mut self, off: u32, v: u32) {
        match off {
            GEVNTADRLO => {
                assert!(!self.unordered, "the event buffer is handed over after a barrier");
                self.event_at = 0;
                self.regs.insert(off, v);
            }
            GEVNTCOUNT if self.events_read.get() => panic!("events are read before their space goes back"),
            GEVNTCOUNT => *self.regs.entry(off).or_default() -= v & 0xfffc,
            DCTL => {
                let reset = v & DCTL_SOFT_RESET != 0 && !self.reset_sticks;
                self.regs.insert(off, if reset { v & !DCTL_SOFT_RESET } else { v });
                let halted = v & DCTL_RUN == 0 && !self.halt_sticks;
                if halted {
                    self.endpoints.iter_mut().for_each(|e| e.running = false)
                }
                let speed = self.speed;
                self.regs.insert(DSTS, speed | if halted { DSTS_HALTED } else { 0 });
            }
            _ if off >= DEPCMD_BLOCK && off % 16 == 12 && v & 1 << 10 != 0 => {
                let ep = (off - DEPCMD_BLOCK) / 16;
                let result = self.command(ep as usize, off - 12, v);
                self.regs.insert(off, result);
            }
            _ => {
                self.regs.insert(off, v);
            }
        }
    }
    fn command(&mut self, ep: usize, block: u32, v: u32) -> u32 {
        const FAILED: u32 = 1 << 12;
        self.commands.push((ep as u8, v));
        if let Some(fault) = &mut self.fault {
            if fault.command as u32 == v & 15 && fault.endpoint.is_none_or(|e| usize::from(e) == ep) && fault.times != 0 {
                if fault.skip == 0 {
                    fault.times -= 1;
                    return if fault.hang { v } else { v & 15 | FAILED };
                }
                fault.skip -= 1;
            }
        }
        let now = self.now.get();
        let kind = self.word(self.endpoints[ep].trb + 12) >> 4 & 63;
        let mut result = 0;
        let (p1, p0) = (self.reg(block + 4), self.reg(block + 8));
        let state = &mut self.endpoints[ep];
        let ok = match v & 15 {
            1 => {
                assert_eq!(p1 >> 25 & 31, ep as u32, "endpoint number and place agree");
                if ep & 1 == 1 {
                    assert_eq!(p0 >> 17 & 31, ep as u32 / 2, "an IN endpoint has its own FIFO")
                }
                if p0 >> 31 == 0 {
                    *state = Endpoint { configured: true, ..Default::default() }
                }
                true
            }
            2 | 9 => true,
            4 => {
                state.stalled = true;
                state.configured
            }
            5 => {
                assert_eq!(v & COMMAND_CLEAR_PENDING_IN != 0, ep & 1 == 1, "only an IN endpoint has packets to drop");
                state.stalled = false;
                state.configured && !state.running
            }
            6 => {
                assert!(!self.unordered, "a transfer starts after a barrier");
                let retired = state.ended.is_none_or(|at| now - at >= 100_000);
                assert!(retired, "the core may still use the memory of the transfer before");
                let ok = state.configured && !state.running;
                // Any number the core likes, another one each time.
                self.started += 1;
                state.resource = (self.started * 37 + 5) % 127 + 1;
                result = state.resource;
                (state.running, state.dry, state.done, state.trb) = (true, false, 0, Self::offset(p1, p0));
                ok
            }
            7 => {
                assert!(!self.unordered, "an update comes after a barrier");
                state.dry = false;
                state.running && v >> 16 & 127 == state.resource
            }
            8 => {
                let ok = state.running && v >> 16 & 127 == state.resource;
                assert!(!(ok && kind == TrbKind::ControlSetup as u32), "nothing ends the wait for a setup packet");
                if ok {
                    (state.running, state.ended) = (false, Some(now))
                }
                ok
            }
            other => panic!("unknown command {other}"),
        };
        v & 15 | result << 16 | if ok { 0 } else { FAILED }
    }
    /// The TRB the endpoint works on, when it has one: its place, kind, buffer and size.
    fn current(&mut self, ep: usize) -> Option<(usize, u32, usize, usize)> {
        let enabled = self.reg(DALEPENA) >> ep & 1 != 0;
        let state = self.endpoints[ep];
        if !enabled || !state.running || state.stalled || state.dry {
            return None;
        }
        let mut at = state.trb;
        loop {
            let control = self.word(at + 12);
            if control & 1 == 0 {
                self.endpoints[ep].dry = true;
                return None;
            }
            let buffer = Self::offset(self.word(at), self.word(at + 4));
            if control >> 4 & 63 != TrbKind::Link as u32 {
                return Some((at, control, buffer, (self.word(at + 8) & 0xff_ffff) as usize));
            }
            at = buffer;
            self.endpoints[ep].trb = at;
        }
    }
    fn retire(&mut self, ep: usize, at: usize, control: u32, left: usize) {
        self.set_word(at + 8, left as u32);
        self.set_word(at + 12, control & !1);
        (self.endpoints[ep].trb, self.endpoints[ep].done) = (at + 16, 0);
        if control & Trb::LAST != 0 {
            self.endpoints[ep].running = false;
            self.endpoint_event(ep, 1, 0)
        } else if control & Trb::INTERRUPT != 0 {
            self.endpoint_event(ep, 2, 4)
        }
    }
    /// The host went on to a new setup packet: the endpoint's transfer ends here.
    pub fn supersede(&mut self, ep: usize) {
        let (at, control, _, left) = self.current(ep).expect("a transfer to give up");
        self.retire(ep, at, control & !Trb::CHAIN | Trb::LAST, left | (Trb::SETUP_PENDING as usize) << 28)
    }
    /// The endpoint's transfer ends though nothing asked for it.
    pub fn terminate(&mut self, ep: usize, status: u32) {
        assert!(core::mem::take(&mut self.endpoints[ep].running));
        self.endpoint_event(ep, 1, status)
    }
    /// The TRB the endpoint works on: its place.
    pub fn trb(&mut self, ep: usize) -> usize {
        self.current(ep).expect("a TRB of the core's").0
    }
    /// The host sends one packet. False when the endpoint is not ready for it.
    pub fn packet_out(&mut self, ep: usize, data: &[u8], max: usize) -> bool {
        let Some((at, control, buffer, size)) = self.current(ep) else { return false };
        let done = self.endpoints[ep].done;
        assert!(done + data.len() <= size, "a buffer holds whole packets");
        self.memory[buffer + done..buffer + done + data.len()].copy_from_slice(data);
        self.endpoints[ep].done += data.len();
        let done = done + data.len();
        if data.len() < max || done == size {
            self.retire(ep, at, control, size - done)
        }
        true
    }
    /// The host asks for one packet.
    pub fn packet_in(&mut self, ep: usize, max: usize) -> Option<Vec<u8>> {
        let mut packet = Vec::new();
        loop {
            let (at, control, buffer, size) = self.current(ep)?;
            let done = self.endpoints[ep].done;
            let n = (size - done).min(max - packet.len());
            packet.extend_from_slice(&self.memory[buffer + done..buffer + done + n]);
            self.endpoints[ep].done += n;
            if done + n == size {
                self.retire(ep, at, control, 0)
            }
            // A full packet ends here even when the TRB is chained to an empty one.
            if packet.len() == max || control & Trb::CHAIN == 0 {
                return Some(packet);
            }
        }
    }
}

#[derive(Clone)]
pub struct Shared(pub Rc<RefCell<Core>>);
impl Shared {
    pub fn new() -> Self {
        Self::at(&Time::default())
    }
    pub fn at(time: &Time) -> Self {
        Self(Rc::new(RefCell::new(Core {
            // As a loader left it: running, wrong role, 8-bit PHY bus, everything enabled.
            regs: BTreeMap::from([
                (GSNPSID, 0x5533_300a), (GCTL, 1 << 12 | GCTL_HIBERNATION), (DCTL, DCTL_RUN | DCTL_U1_U2),
                (GUSB2PHYCFG, 9 << 10 | PHY_SUSPEND | PHY_SLEEP), (DCFG, 4 | DCFG_LPM | 5 << 3),
            ]),
            memory: vec![0; DMA_BYTES],
            endpoints: Default::default(),
            event_at: 0,
            commands: Vec::new(),
            fault: None,
            now: time.now.clone(),
            started: 0,
            freed: 0,
            events_read: Cell::new(false),
            reset_sticks: false,
            halt_sticks: false,
            unordered: false,
            unguarded: Cell::new(false),
            speed: 0,
            floods: None,
        })))
    }
    pub fn reg(&self, off: u32) -> u32 {
        self.0.borrow().reg(off)
    }
}
impl Mmio for Shared {
    fn r8(&self, _: u32) -> u8 { unreachable!() }
    fn r16(&self, _: u32) -> u16 { unreachable!() }
    fn r32(&self, off: u32) -> u32 { self.reg(off) }
    fn w8(&self, _: u32, _: u8) { unreachable!() }
    fn w16(&self, _: u32, _: u16) { unreachable!() }
    fn w32(&self, off: u32, v: u32) { self.0.borrow_mut().write(off, v) }
}
/// The DMA memory: one owner, and the core sees it go.
pub struct Memory(pub Shared);
impl Drop for Memory {
    fn drop(&mut self) { self.0.0.borrow_mut().freed += 1 }
}
impl DmaMem for Memory {
    fn bus(&self) -> u64 { BUS }
    fn len(&self) -> usize { self.0.0.borrow().memory.len() }
    fn read(&self, off: usize, dst: &mut [u8]) {
        let core = self.0.0.borrow();
        assert!(!core.unguarded.get(), "a barrier comes between ownership and data");
        dst.copy_from_slice(&core.memory[off..off + dst.len()])
    }
    fn write(&self, off: usize, src: &[u8]) {
        let mut core = self.0.0.borrow_mut();
        core.unordered = true;
        core.memory[off..off + src.len()].copy_from_slice(src)
    }
    fn r32(&self, off: usize) -> u32 {
        let core = self.0.0.borrow();
        let value = core.word(off);
        if off < 4096 {
            core.events_read.set(true)
        }
        if off >= 4096 && off % 16 == 12 {
            core.unguarded.set(value & 1 == 0)
        } else {
            assert!(!core.unguarded.get(), "a barrier comes between ownership and data")
        }
        value
    }
    fn w32(&self, off: usize, v: u32) {
        let mut core = self.0.0.borrow_mut();
        let hands_over = off >= 4096 && off % 16 == 12 && v & Trb::OWNED != 0;
        assert!(!(hands_over && core.unordered), "a TRB is whole before the core owns it");
        core.unordered = true;
        // A buffer of that pipe comes back at once, empty.
        let normal = v >> 4 & 63 == TrbKind::Normal as u32;
        let ring = core.floods.filter(|_| hands_over && normal).map(|pipe| core.endpoints[index(pipe.address())].trb);
        let ours = ring.is_some_and(|at| off.abs_diff(at) < 33 * 16);
        core.set_word(off, if ours { v & !Trb::OWNED } else { v })
    }
    fn r64(&self, off: usize) -> u64 {
        let mut b = [0; 8];
        self.read(off, &mut b);
        u64::from_le_bytes(b)
    }
    fn w64(&self, off: usize, v: u64) { self.write(off, &v.to_le_bytes()) }
}
impl GadgetDma for Memory {
    fn before_doorbell(&self) {
        let mut core = self.0.0.borrow_mut();
        core.unordered = false;
        core.events_read.set(false)
    }
    fn after_ownership(&self) { self.0.0.borrow().unguarded.set(false) }
}
/// Time passes only while somebody waits, and no more than `nap` of it at once.
#[derive(Clone)]
pub struct Time {
    pub now: Rc<Cell<u64>>,
    pub nap: Rc<Cell<u64>>,
}
impl Default for Time {
    fn default() -> Self {
        Self { now: Rc::default(), nap: Rc::new(Cell::new(u64::MAX)) }
    }
}
impl Clock for Time {
    fn now_ns(&self) -> u64 { self.now.get() }
    fn wait(&self, ns: u64) { self.now.set(self.now.get() + ns.min(self.nap.get())) }
}

pub type Gadget = UsbGadget<'static, Shared, Memory, Time>;
pub const UNIT: u64 = 0x1234_5678_9abc;

pub struct Host {
    pub core: Shared,
    pub time: Time,
    pub gadget: Gadget,
    pub config: Vec<u8>,
    /// The device sends each frame back.
    pub echo: bool,
}
impl Host {
    /// A device on the bus after its reset, not enumerated yet.
    pub fn attach(speed: u32) -> Self {
        let time = Time::default();
        let core = Shared::at(&time);
        core.0.borrow_mut().speed = speed;
        let queues = Box::leak(Box::new(Queues::new()));
        let gadget = UsbGadget::new(core.clone(), Memory(core.clone()), time.clone(), Identity::development(UNIT), queues).unwrap();
        let mut host = Self { core, time, gadget, config: Vec::new(), echo: false };
        host.gadget.connect().unwrap();
        host.bus_reset();
        host
    }
    pub fn bus_reset(&mut self) {
        self.device_event(1, 0);
        self.device_event(2, 0);
    }
    pub fn device_event(&mut self, kind: u32, info: u32) {
        self.queue_event(kind, info);
        self.gadget.poll().unwrap();
    }
    /// For the next poll, with what else comes until then.
    pub fn queue_event(&mut self, kind: u32, info: u32) {
        self.core.0.borrow_mut().event(1 | kind << 8 | info << 16)
    }
    pub fn enumerated(speed: u32) -> Self {
        let mut host = Self::attach(speed);
        host.enumerate();
        host
    }
    pub fn enumerate(&mut self) {
        let mut b = [0; 255];
        assert_eq!(self.control(SetupPacket::get_descriptor(1, 0, 18), &mut b), Ok(18));
        self.control(SetupPacket::new(0, 5, 7, 0, 0), &mut []).unwrap();
        let n = self.control(SetupPacket::get_descriptor(2, 0, 255), &mut b).unwrap();
        self.config = b[..n].to_vec();
        self.control(SetupPacket::set_configuration(1), &mut []).unwrap();
    }
    /// The next setup packet on the bus; the core has a TRB for it.
    pub fn send_setup(&mut self, setup: SetupPacket) -> Result<(), Error> {
        self.queue_setup(setup);
        self.gadget.poll()
    }
    pub fn queue_setup(&mut self, setup: SetupPacket) {
        let mut core = self.core.0.borrow_mut();
        core.endpoints[0].stalled = false;
        assert!(matches!(core.current(0), Some((_, control, ..)) if control >> 4 & 63 == TrbKind::ControlSetup as u32));
        assert!(core.packet_out(0, &setup.to_u64().to_le_bytes(), 64));
    }
    /// The host's token finds no TRB, and the core says so.
    pub fn not_ready(&mut self, ep: usize, status: u32) -> Result<(), UsbError> {
        self.core.0.borrow_mut().endpoint_event(ep, 3, status);
        self.gadget.poll().map_err(|_| UsbError::Io)?;
        if self.core.0.borrow().endpoints[0].stalled { Err(UsbError::Stall) } else { Ok(()) }
    }
    pub fn control(&mut self, setup: SetupPacket, data: &mut [u8]) -> Result<usize, UsbError> {
        self.send_setup(setup).map_err(|_| UsbError::Io)?;
        if self.core.0.borrow().endpoints[0].stalled {
            return Err(UsbError::Stall);
        }
        let mut n = 0;
        let to_host = setup.device_to_host();
        if !data.is_empty() && to_host {
            while n < data.len() {
                let packet = self.core.0.borrow_mut().packet_in(1, 64).expect("a data stage without its data");
                data[n..n + packet.len()].copy_from_slice(&packet);
                n += packet.len();
                if packet.len() < 64 {
                    break;
                }
            }
        } else if !data.is_empty() {
            assert!(self.core.0.borrow_mut().packet_out(0, data, 64));
            n = data.len();
        }
        self.gadget.poll().map_err(|_| UsbError::Io)?;
        if self.core.0.borrow().endpoints[0].stalled {
            return Err(UsbError::Stall);
        }
        let status = usize::from(!to_host || data.is_empty());
        self.not_ready(status, 2)?;
        let kind = if data.is_empty() { TrbKind::ControlStatus2 } else { TrbKind::ControlStatus3 };
        let mut core = self.core.0.borrow_mut();
        assert_eq!(core.current(status).expect("no status stage").1 >> 4 & 63, kind as u32);
        assert!(core.packet_out(status, &[], 64));
        drop(core);
        self.gadget.poll().map_err(|_| UsbError::Io)?;
        Ok(n)
    }
    pub fn reads(&mut self, request_type: u8, request: u8, value: u16, index: u16, n: u16) -> Result<Vec<u8>, UsbError> {
        let mut b = vec![0; n.into()];
        let got = self.control(SetupPacket::new(request_type, request, value, index, n), &mut b)?;
        b.truncate(got);
        Ok(b)
    }
    pub fn asks(&mut self, request_type: u8, request: u8, value: u16, index: u16) -> Result<(), UsbError> {
        self.control(SetupPacket::new(request_type, request, value, index, 0), &mut []).map(drop)
    }
    fn max_packet(&self) -> usize {
        if self.core.0.borrow().speed == 0 { 512 } else { 64 }
    }
    /// Raw packets of one pipe, without the driver's help in between.
    pub fn put_packet(&mut self, pipe: Pipe, data: &[u8]) -> bool {
        let max = self.max_packet();
        self.core.0.borrow_mut().packet_out(index(pipe.address()), data, max)
    }
    pub fn take_packet(&mut self, pipe: Pipe) -> Option<Vec<u8>> {
        let max = if pipe.is_notify() { 16 } else { self.max_packet() };
        self.core.0.borrow_mut().packet_in(index(pipe.address()), max)
    }
    /// What was written for each `command` on the pipe.
    pub fn written(&self, pipe: Pipe, command: Command) -> Vec<u32> {
        let (core, ep) = (self.core.0.borrow(), index(pipe.address()));
        core.commands.iter().filter(|c| usize::from(c.0) == ep && c.1 & 15 == command as u32).map(|c| c.1).collect()
    }
    pub fn count(&self, command: Command) -> usize {
        self.core.0.borrow().commands.iter().filter(|c| c.1 & 15 == command as u32).count()
    }
}
pub fn index(address: u8) -> usize {
    usize::from(address & 15) * 2 + usize::from(address >> 7)
}

/// Our own class drivers use the gadget through this.
impl UsbDeviceCap for Host {
    fn device_desc(&self) -> DeviceDesc {
        parse_device(&[18, 1, 0, 2, 0xef, 2, 1, 64, 9, 0x12, 9, 0, 0, 1, 1, 2, 3, 1]).unwrap()
    }
    fn speed(&self) -> UsbSpeed { UsbSpeed::High }
    fn config_desc(&self) -> &[u8] { &self.config }
    fn control_transfer(&mut self, setup: SetupPacket, data: &mut [u8], _: u32) -> Result<usize, UsbError> {
        self.control(setup, data)
    }
    fn bulk_in(&mut self, ep: u8, buf: &mut [u8], _: u32) -> Result<usize, UsbError> {
        self.gadget.poll().map_err(|_| UsbError::Io)?;
        let (mut n, max) = (0, self.max_packet());
        while n < buf.len() {
            let Some(packet) = self.core.0.borrow_mut().packet_in(index(ep), max) else {
                return Err(UsbError::Timeout);
            };
            buf[n..n + packet.len()].copy_from_slice(&packet);
            n += packet.len();
            if packet.len() < max {
                break;
            }
        }
        Ok(n)
    }
    fn bulk_out(&mut self, ep: u8, data: &[u8], _: u32) -> Result<usize, UsbError> {
        let max = self.max_packet();
        for packet in data.chunks(max).chain(data.is_empty().then_some(data)) {
            if !self.core.0.borrow_mut().packet_out(index(ep), packet, max) {
                return Err(UsbError::Timeout);
            }
        }
        self.gadget.poll().map_err(|_| UsbError::Io)?;
        if self.echo {
            let mut frame = None;
            self.gadget.receive_frame(|f| frame.replace(f.to_vec()).is_none());
            assert!(frame.is_none_or(|f| self.gadget.send_frame(&f)))
        }
        Ok(data.len())
    }
    fn interrupt_in(&mut self, ep: u8, buf: &mut [u8], _: u32) -> Result<usize, UsbError> {
        self.gadget.poll().map_err(|_| UsbError::Io)?;
        let packet = self.core.0.borrow_mut().packet_in(index(ep), 16).ok_or(UsbError::Timeout)?;
        buf[..packet.len()].copy_from_slice(&packet);
        Ok(packet.len())
    }
    fn reset_endpoint(&mut self, ep: u8) -> Result<(), UsbError> {
        self.control(SetupPacket::clear_endpoint_halt(ep), &mut []).map(drop)
    }
    fn set_interface(&mut self, interface: u8, alt: u8) -> Result<(), UsbError> {
        self.control(SetupPacket::set_interface(interface, alt), &mut []).map(drop)
    }
    fn configure_endpoints(&mut self, _: &[(EndpointDesc, Option<SsEpCompanionDesc>)]) -> Result<(), UsbError> {
        Ok(())
    }
}
