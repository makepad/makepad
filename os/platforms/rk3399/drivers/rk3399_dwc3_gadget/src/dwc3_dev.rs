//! RK3399 OTG0, USB2 peripheral operation. Register fields follow DWC3 device register
//! architecture (UG1087 USB3_XHCI) and the board's rk3399-soc-io-map.
//! The caller owns the powered PHY, exclusive register window and device-visible DMA.
//! On this noncoherent SoC supply uncached DMA or synchronized DmaMem accessors.
use crate::{
    gadget::*,
    usb2::{SetupPacket, Speed},
};
use alloc::vec::Vec;
use makepad_os_core::{
    drv::{Clock, DmaAlloc, DmaMem, Mmio},
    safe_hw::poll_bounded,
    usb::{walk_config, ConfigItem, EndpointDesc},
};

pub const OTG_BASE: u64 = 0xfe80_0000;
pub use makepad_os_apple_core::apple_dwc3::{
    depcmd_regs, DALEPENA, DCFG, DCTL, DEVTEN, DSTS, GCTL, GEVNTADRHI, GEVNTADRLO, GEVNTCOUNT, GEVNTSIZ,
    GSNPSID,
};
pub const GSBUSCFG0: u32 = 0xc100;
/// The core's configured endpoint counts: bits 12..=17 all of them, 18..=22 the IN ones.
pub const GHWPARAMS3: u32 = 0xc14c;
pub const GUSB2PHYCFG: u32 = 0xc200;
pub const GUSB3PIPECTL: u32 = 0xc2c0;
pub const RUN_STOP: u32 = 1 << 31;
pub const CSFTRST: u32 = 1 << 30;
const HALTED: u32 = 1 << 22;
pub const DEPCFG: u32 = 1;
pub const DEPXFERCFG: u32 = 2;
pub const DEPSSTALL: u32 = 4;
pub const DEPCSTALL: u32 = 5;
pub const DEPSTRTXFER: u32 = 6;
pub const DEPUPDXFER: u32 = 7;
pub const DEPENDXFER: u32 = 8;
pub const DEPSTARTCFG: u32 = 9;
pub const HWO: u32 = 1;
pub const LST: u32 = 2;
pub const CHN: u32 = 4;
pub const CSP: u32 = 8;
const ISP_IMI: u32 = 1 << 10;
const IOC: u32 = 1 << 11;
/// `DEPCFG` parameter 1: the events an endpoint raises.
const XFER_COMPLETE: u32 = 1 << 8;
const XFER_IN_PROGRESS: u32 = 1 << 9;
const XFER_NOT_READY: u32 = 1 << 10;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TrbKind {
    Normal = 1,
    Setup = 2,
    ControlStatus2 = 3,
    ControlStatus3 = 4,
    ControlData = 5,
    /// The first and only TRB of an isochronous interval.
    Isochronous = 6,
    Link = 8,
}
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct Trb {
    pub bpl: u32,
    pub bph: u32,
    pub status: u32,
    pub ctrl: u32,
}
const _: () = assert!(core::mem::size_of::<Trb>() == 16);

const EVENT_BYTES: usize = 1024;
/// Holds the interrupt back while events wait.
const EVENT_INTMASK: u32 = 1 << 31;
const PHYSICAL_EPS: usize = 16; // EP0 and seven more in each direction.
/// The most bytes of one transfer: a whole control data stage.
pub const BUFFER: usize = 4096;
const SLOT_BYTES: usize = 32 + BUFFER; // two TRBs permit a terminating control ZLP.
const DMA_BYTES: usize = EVENT_BYTES + PHYSICAL_EPS * SLOT_BYTES;
#[derive(Clone, Copy)]
struct Active {
    kind: TrbKind,
    capacity: usize,
    resource: u8,
    zlp: bool,
}
/// Intervals an isochronous endpoint has buffers for.
const ISO_TRBS: usize = 32;
/// Packets an isochronous IN endpoint gathers before it starts.
const ISO_PRIME: usize = 4;
/// Empty intervals in a row after which the endpoint waits for the host to ask again.
const ISO_IDLE: u8 = 8;
/// The microframe count wraps at 16 bits; `DSTS` has the low 14 of them.
const FRAMES: u16 = 0x3fff;
/// A ring of one TRB an interval that a link TRB closes, and a buffer for each. The controller
/// has `count` TRBs from `next` on.
struct Iso<B> {
    memory: B,
    /// The most bytes of an interval, and the distance of two buffers.
    size: usize,
    stride: usize,
    packet: usize,
    /// In microframes; a power of two.
    interval: u16,
    next: usize,
    count: usize,
    /// Finished OUT packets known behind `next`.
    finished: usize,
    /// The resource of the running transfer.
    running: Option<u8>,
    /// When the host first asked, in microframes, while the transfer waits to start.
    asked: Option<u16>,
    /// The controller has not been told of new TRBs.
    grown: bool,
    idle: u8,
    /// An OUT transfer ran out of buffers; it starts over once these packets are taken.
    overrun: bool,
    underruns: u32,
}
impl<B: DmaMem> Iso<B> {
    const RING: usize = (ISO_TRBS + 1) * 16;
    fn bytes(stride: usize) -> usize {
        Self::RING + ISO_TRBS * stride
    }
    /// An interrupt a millisecond at most: the thread that empties the ring needs no more.
    fn interrupts(&self, index: usize) -> bool {
        (index + 1) % (8 / usize::from(self.interval)).max(1) == 0
    }
    /// Give TRB `index` to the controller, for `len` bytes of its buffer.
    fn arm(&self, dma: &impl Dwc3Dma, index: usize, len: usize) {
        let buf = self.memory.bus() + (Self::RING + index * self.stride) as u64;
        let more_packets = (len.div_ceil(self.packet).max(1) - 1) as u32;
        publish(&self.memory, dma, index * 16, Trb {
            bpl: buf as u32,
            bph: (buf >> 32) as u32,
            status: len as u32 | more_packets << 24,
            ctrl: (TrbKind::Isochronous as u32) << 4 | CSP | if self.interrupts(index) { IOC | ISP_IMI } else { 0 },
        });
    }
    fn owned(&self, index: usize) -> bool {
        self.memory.r32(index * 16 + 12) & HWO != 0
    }
}
/// Hand a TRB to the controller: its ownership bit is written last.
fn publish(m: &impl DmaMem, dma: &impl Dwc3Dma, offset: usize, trb: Trb) {
    m.w32(offset, trb.bpl);
    m.w32(offset + 4, trb.bph);
    m.w32(offset + 8, trb.status);
    dma.dsb_osh();
    m.w32(offset + 12, trb.ctrl | HWO)
}
/// The platform supplies an outer-shareable DMA barrier (`dsb osh` on
/// RK3399). A Rust atomic fence only covers the inner-shareable domain.
pub trait Dwc3Dma: DmaAlloc {
    fn dsb_osh(&self);
}

pub struct Dwc3Device<M: Mmio, A: Dwc3Dma, C: Clock> {
    regs: M,
    alloc: A,
    clock: C,
    memory: Option<A::Buf>,
    offset: usize,
    active: [Option<Active>; PHYSICAL_EPS],
    status: Option<(usize, TrbKind)>,
    running: bool,
    sizes: [u16; PHYSICAL_EPS],
    /// The physical endpoint behind each logical one (`logical`), and the way back.
    map: [Option<usize>; 32],
    addresses: [u8; PHYSICAL_EPS],
    /// Endpoints that own a transfer resource since the last DEPSTARTCFG.
    resources: u32,
    /// Physical endpoints this core has, OUT and IN.
    limits: [usize; 2],
    iso: [Option<Iso<A::Buf>>; PHYSICAL_EPS],
    speed: Speed,
}
/// Endpoint number and direction as the controller counts them: `number * 2 + in`.
fn logical(address: u8) -> Result<usize> {
    if address & 0x70 == 0 {
        Ok(usize::from((address & 15) * 2 + (address >> 7)))
    } else {
        Err(Error::Invalid)
    }
}
fn wait(regs: &impl Mmio, clock: &impl Clock, reg: u32, mask: u32, value: u32, ns: u64) -> Result {
    poll_bounded(
        || clock.now_ns(), ns, ns.div_ceil(1000) as u32,
        || Ok((regs.r32(reg) & mask == value).then_some(())),
        || clock.wait(1000),
    ).map_err(|_| Error::Timeout)
}
/// Drop the pull-up and stop every DMA fetch, by registers alone: the kernel's
/// kexec path calls this without the driver that owns the memory. The controller
/// reports a halt only once its pending events are acknowledged.
pub fn halt(regs: &impl Mmio, clock: &impl Clock, ns: u64) -> Result {
    regs.w32(DCTL, regs.r32(DCTL) & !RUN_STOP);
    let halted = poll_bounded(
        || clock.now_ns(), ns, ns.div_ceil(1000) as u32,
        || {
            let count = regs.r32(GEVNTCOUNT) & 0xfffc;
            if count != 0 {
                regs.w32(GEVNTCOUNT, count)
            }
            Ok((regs.r32(DSTS) & HALTED != 0).then_some(()))
        },
        || clock.wait(1000),
    ).map_err(|_| Error::Timeout);
    regs.w32(DEVTEN, 0);
    regs.w32(DALEPENA, 0);
    halted
}
/// Lets waiting events raise the controller's interrupt, or holds it back; the write has reached
/// the controller on return. A connect lets them.
pub fn mask_events(regs: &impl Mmio, masked: bool) {
    regs.w32(GEVNTSIZ, EVENT_BYTES as u32 | if masked { EVENT_INTMASK } else { 0 });
    let _ = regs.r32(GEVNTSIZ);
}
pub fn events_pending(regs: &impl Mmio) -> bool {
    regs.r32(GEVNTCOUNT) & 0xfffc != 0
}
impl<M: Mmio, A: Dwc3Dma, C: Clock> Dwc3Device<M, A, C> {
    pub fn new(regs: M, mut alloc: A, clock: C) -> Result<Self> {
        if regs.r32(GSNPSID) >> 16 != 0x5533 {
            return Err(Error::Hardware);
        }
        let memory = alloc.alloc(DMA_BYTES, true).map_err(|_| Error::Hardware)?;
        if memory.len() < DMA_BYTES || memory.bus() % 16 != 0 || memory.bus() > 0x1_0000_0000 - DMA_BYTES as u64
        {
            alloc.free(memory);
            return Err(Error::Invalid);
        }
        let params = regs.r32(GHWPARAMS3);
        // A core that does not say has them all.
        let count = |bits: u32| match bits as usize { 0 => PHYSICAL_EPS, n => n };
        let total = count(params >> 12 & 63).min(PHYSICAL_EPS);
        let limits = [total, total.min(2 * count(params >> 18 & 31))];
        let mut dev = Self {
            regs,
            alloc,
            clock,
            memory: Some(memory),
            offset: 0,
            active: [None; PHYSICAL_EPS],
            status: None,
            running: false,
            sizes: [0; PHYSICAL_EPS],
            map: [None; 32],
            addresses: [0; PHYSICAL_EPS],
            resources: 0,
            limits,
            iso: core::array::from_fn(|_| None),
            speed: Speed::High,
        };
        dev.prepare()?;
        Ok(dev)
    }
    fn mem(&self) -> &A::Buf {
        self.memory.as_ref().expect("controller owns DMA")
    }
    fn modify(&self, reg: u32, clear: u32, set: u32) {
        self.regs.w32(reg, (self.regs.r32(reg) & !clear) | set)
    }
    fn wait(&self, reg: u32, mask: u32, value: u32, ns: u64) -> Result {
        wait(&self.regs, &self.clock, reg, mask, value, ns)
    }
    fn prepare(&mut self) -> Result {
        self.modify(GCTL, 0, 1 << 11);
        self.modify(GUSB2PHYCFG, 0, 1 << 31);
        self.modify(GUSB3PIPECTL, 0, 1 << 31);
        self.clock.wait(100_000_000);
        self.modify(GUSB3PIPECTL, 1 << 31, 1 << 17);
        self.modify(
            GUSB2PHYCFG,
            (1 << 31) | (1 << 6) | (1 << 8) | (15 << 10),
            (1 << 3) | (5 << 10),
        );
        self.clock.wait(100_000_000);
        self.modify(GCTL, (1 << 11) | (3 << 12), 2 << 12);
        self.modify(GSBUSCFG0, 255, 14);
        self.modify(DCTL, RUN_STOP, CSFTRST);
        self.wait(DCTL, CSFTRST, 0, 500_000_000)?;
        Ok(())
    }
    fn cmd(&self, ep: usize, opcode: u32, p0: u32, p1: u32) -> Result<u8> {
        let [r2, r1, r0, cmd] = depcmd_regs(ep as u8);
        self.regs.w32(r2, 0);
        self.regs.w32(r1, p1);
        self.regs.w32(r0, p0);
        self.regs.w32(cmd, opcode | (1 << 10));
        self.wait(cmd, 1 << 10, 0, 5_000_000)?;
        let result = self.regs.r32(cmd);
        if result & (15 << 12) != 0 {
            Err(Error::Hardware)
        } else {
            Ok(((result >> 16) & 127) as u8)
        }
    }
    fn config_ep(&mut self, ep: usize, kind: u8, size: u16, interval: u8, modify: bool) -> Result {
        // An IN endpoint is always an odd physical one, so each has a FIFO of its own.
        let fifo = if ep & 1 != 0 { ep as u32 / 2 } else { 0 };
        let usb = logical(self.addresses[ep])? as u32;
        let p0 = (u32::from(modify) << 31) | (fifo << 17) | (u32::from(size) << 3) | (u32::from(kind) << 1);
        // An isochronous transfer never completes: its TRBs report progress.
        let events = XFER_NOT_READY | if kind == 1 { XFER_IN_PROGRESS } else { XFER_COMPLETE };
        let p1 = usb << 25 | u32::from(interval) << 16 | events;
        self.cmd(ep, DEPCFG, p0, p1)?;
        if self.resources & 1 << ep == 0 {
            self.cmd(ep, DEPXFERCFG, 1, 0)?;
            self.resources |= 1 << ep;
        }
        self.sizes[ep] = size;
        Ok(())
    }
    fn physical(&self, address: u8) -> Result<usize> {
        self.map[logical(address)?].ok_or(Error::Invalid)
    }
    /// The physical endpoint of the same number when it is free, else any of that direction.
    fn place(&mut self, address: u8) -> Result<usize> {
        let wanted = logical(address)?;
        if wanted < 2 || self.map[wanted].is_some() {
            return Err(Error::Invalid);
        }
        let dir = wanted & 1;
        let ep = core::iter::once(wanted).chain((2 + dir..PHYSICAL_EPS).step_by(2))
            .find(|&ep| ep < self.limits[dir] && !self.map.contains(&Some(ep)))
            .ok_or(Error::Invalid)?;
        self.map[wanted] = Some(ep);
        self.addresses[ep] = address;
        Ok(ep)
    }
    fn remove(&mut self, address: u8) -> Result {
        let ep = self.physical(address)?;
        self.end(ep)?;
        self.free_iso(ep);
        self.sizes[ep] = 0;
        self.map[logical(address)?] = None;
        Ok(())
    }
    /// Only the control pipe is left, whatever the host had configured.
    fn forget_endpoints(&mut self) {
        for ep in 2..PHYSICAL_EPS {
            self.free_iso(ep)
        }
        self.sizes[2..].fill(0);
        self.map.fill(None);
        for (ep, address) in [(0, 0), (1, 0x80)] {
            self.map[ep] = Some(ep);
            self.addresses[ep] = address;
        }
    }
    fn enable(&self) {
        let enabled = self.map.iter().flatten().fold(0, |mask, &ep| mask | 1 << ep);
        self.regs.w32(DALEPENA, enabled);
    }
    fn add_endpoints(&mut self, config: &[u8]) -> Result {
        let mut endpoints = Vec::new();
        walk_config(config, |d| {
            if let ConfigItem::Endpoint(e) = d {
                endpoints.push(e)
            }
        });
        for e in endpoints {
            if e.attributes & 3 == 1 {
                self.add_iso(&e)?;
                continue;
            }
            if e.max_packet == 0 || e.max_packet > 1024 {
                return Err(Error::Invalid);
            }
            let ep = self.place(e.address)?;
            let interval = if e.interval == 0 {
                0
            } else if self.speed == Speed::Full {
                (u32::from(e.interval) * 8).ilog2() as u8
            } else {
                e.interval - 1
            };
            self.config_ep(ep, e.attributes & 3, e.max_packet, interval, false)?;
        }
        self.enable();
        Ok(())
    }
    fn end(&mut self, ep: usize) -> Result {
        if let Some(a) = self.active[ep] {
            self.cmd(ep, DEPENDXFER | (1 << 11) | (u32::from(a.resource) << 16), 0, 0)?;
            // ENDTRANSFER without command-complete interrupt requires a retirement interval.
            self.clock.wait(100_000);
            self.active[ep] = None;
        }
        self.end_iso(ep)
    }
    fn slot(ep: usize) -> usize {
        EVENT_BYTES + ep * SLOT_BYTES
    }
    fn publish(&self, offset: usize, trb: Trb) {
        publish(self.mem(), &self.alloc, offset, trb)
    }
    fn start(&mut self, ep: usize, kind: TrbKind, data: &[u8], capacity: usize, zlp: bool) -> Result {
        if self.active[ep].is_some() {
            return Err(Error::Busy);
        }
        if capacity > BUFFER || data.len() > capacity {
            return Err(Error::Invalid);
        }
        let slot = Self::slot(ep);
        let m = self.mem();
        let address = m.bus() + slot as u64;
        let buf = address + 32;
        m.write(slot + 32, data);
        let ctrl = (kind as u32) << 4;
        if zlp {
            self.publish(
                slot + 16,
                Trb {
                    bpl: buf as u32,
                    bph: (buf >> 32) as u32,
                    status: 0,
                    ctrl: ctrl | IOC | LST,
                },
            )
        }
        self.publish(
            slot,
            Trb {
                bpl: buf as u32,
                bph: (buf >> 32) as u32,
                status: capacity as u32,
                ctrl: ctrl | if zlp { CHN } else { IOC | LST },
            },
        );
        self.alloc.dsb_osh();
        let resource = self.cmd(ep, DEPSTRTXFER, (address >> 32) as u32, address as u32)?;
        self.active[ep] = Some(Active {
            kind,
            capacity,
            resource,
            zlp,
        });
        Ok(())
    }
    fn add_iso(&mut self, e: &EndpointDesc) -> Result {
        let (packet, size) = (usize::from(e.max_packet & 0x7ff), iso_bytes(e));
        if packet == 0 || packet > 1024 || size > 3 * packet || !(1..=16).contains(&e.interval) {
            return Err(Error::Invalid);
        }
        let ep = self.place(e.address)?;
        // At full speed the controller takes 0 and every interval is a frame.
        let (code, interval) = match self.speed {
            Speed::Full => (0, 8),
            Speed::High => ((e.interval - 1).min(13), 1 << (e.interval - 1).min(13)),
        };
        let stride = size.next_multiple_of(64);
        let bytes = Iso::<A::Buf>::bytes(stride);
        let memory = self.alloc.alloc(bytes, true).map_err(|_| Error::OutOfMemory)?;
        if memory.len() < bytes || memory.bus() % 16 != 0 || memory.bus() > 0x1_0000_0000 - bytes as u64 {
            self.alloc.free(memory);
            return Err(Error::Invalid);
        }
        let first = memory.bus();
        publish(&memory, &self.alloc, ISO_TRBS * 16, Trb {
            bpl: first as u32,
            bph: (first >> 32) as u32,
            status: 0,
            ctrl: (TrbKind::Link as u32) << 4,
        });
        self.iso[ep] = Some(Iso {
            memory, size, stride, packet, interval, next: 0, count: 0, finished: 0, running: None, asked: None,
            grown: false, idle: 0, overrun: false, underruns: 0,
        });
        self.rewind_iso(ep);
        self.config_ep(ep, 1, packet as u16, code, false)
    }
    /// No transfer runs. An OUT endpoint offers all its buffers again; an IN one keeps its packets.
    fn rewind_iso(&mut self, ep: usize) {
        let Some(iso) = &mut self.iso[ep] else { return };
        (iso.running, iso.asked, iso.grown, iso.overrun) = (None, None, false, false);
        (iso.idle, iso.finished) = (0, 0);
        if ep & 1 == 0 {
            iso.count = ISO_TRBS;
            for index in 0..ISO_TRBS {
                iso.arm(&self.alloc, index, iso.size)
            }
        }
    }
    fn end_iso(&mut self, ep: usize) -> Result {
        if let Some(resource) = self.iso[ep].as_mut().and_then(|iso| iso.running.take()) {
            self.cmd(ep, DEPENDXFER | (1 << 11) | (u32::from(resource) << 16), 0, 0)?;
            self.clock.wait(100_000);
        }
        self.rewind_iso(ep);
        Ok(())
    }
    /// The controller no longer reaches the endpoint's memory.
    fn free_iso(&mut self, ep: usize) {
        if let Some(iso) = self.iso[ep].take() {
            self.alloc.free(iso.memory)
        }
    }
    /// Start the transfer on an interval the bus has yet to reach.
    fn start_iso(&mut self, ep: usize) -> Result {
        let Some(iso) = &self.iso[ep] else { return Ok(()) };
        let Some(asked) = iso.asked.filter(|_| iso.running.is_none()) else { return Ok(()) };
        if ep & 1 == 1 && iso.count < ISO_PRIME {
            return Ok(());
        }
        let address = iso.memory.bus() + iso.next as u64 * 16;
        let interval = iso.interval;
        self.alloc.dsb_osh();
        for ahead in 1..=5u16 {
            // Microframes at high speed, frames at full speed.
            let count = (self.regs.r32(DSTS) >> 3) as u16;
            let frame = if self.speed == Speed::High { count & FRAMES } else { count << 3 & FRAMES };
            let now = asked.wrapping_add(frame.wrapping_sub(asked) & FRAMES);
            let at = now.wrapping_add(interval.max(4) * ahead) & !(interval - 1);
            let opcode = DEPSTRTXFER | u32::from(at) << 16;
            match self.cmd(ep, opcode, (address >> 32) as u32, address as u32) {
                Ok(resource) => {
                    if let Some(iso) = &mut self.iso[ep] {
                        (iso.running, iso.asked, iso.grown) = (Some(resource), None, false)
                    }
                    return Ok(());
                }
                // That interval was over before the controller could take it.
                Err(Error::Hardware) => {}
                Err(e) => return Err(e),
            }
        }
        // The host's next token asks again.
        if let Some(iso) = &mut self.iso[ep] {
            iso.asked = None
        }
        Ok(())
    }
    /// Tell the controller of the TRBs its isochronous endpoints got back since the last time.
    fn update_iso(&mut self) -> Result {
        for ep in 2..PHYSICAL_EPS {
            let Some(iso) = &mut self.iso[ep] else { continue };
            let Some(resource) = iso.running.filter(|_| core::mem::take(&mut iso.grown)) else { continue };
            self.alloc.dsb_osh();
            self.cmd(ep, DEPUPDXFER | u32::from(resource) << 16, 0, 0)?;
        }
        Ok(())
    }
    fn setup(&mut self) -> Result {
        self.start(0, TrbKind::Setup, &[], 8, false)
    }
    fn complete(&mut self, ep: usize, status: u32) -> Result<Option<Event>> {
        let Some(a) = self.active[ep].take() else {
            return Ok(None);
        };
        let slot = Self::slot(ep);
        let m = self.mem();
        // A delayed completion from a cancelled request must not consume its successor.
        self.alloc.dsb_osh();
        if m.r32(slot + if a.zlp { 28 } else { 12 }) & HWO != 0 {
            self.active[ep] = Some(a);
            return Ok(None);
        }
        self.alloc.dsb_osh();
        let result = m.r32(slot + 8);
        if ep < 2 && result >> 28 == 2 {
            self.status = None;
            self.setup()?;
            return Ok(Some(Event::ControlAborted));
        }
        if result >> 28 != 0 || status & 1 != 0 {
            return Err(Error::Hardware);
        }
        let n = a
            .capacity
            .checked_sub((result & 0xff_ffff) as usize)
            .ok_or(Error::Hardware)?;
        let address = self.addresses[ep];
        let event = if a.kind == TrbKind::Setup {
            if n != 8 {
                self.stall_ep0()?;
                return Ok(None);
            }
            let mut raw = [0; 8];
            m.read(slot + 32, &mut raw);
            Event::Setup(SetupPacket::from_u64(u64::from_le_bytes(raw)))
        } else if ep & 1 == 1 {
            Event::InComplete(address)
        } else {
            let mut data = Vec::new();
            if data.try_reserve_exact(n).is_err() {
                if ep == 0 { self.stall_ep0()?; } else { self.arm_out(address, self.sizes[ep])?; }
                return Err(Error::OutOfMemory);
            }
            data.resize(n, 0);
            m.read(slot + 32, &mut data);
            Event::Out(address, data)
        };
        if matches!(a.kind, TrbKind::ControlStatus2 | TrbKind::ControlStatus3) {
            self.setup()?
        }
        Ok(Some(event))
    }
    fn decode(&mut self, raw: u32) -> Result<Option<Event>> {
        if raw & 1 == 0 {
            let ep = ((raw >> 1) & 31) as usize;
            if ep >= PHYSICAL_EPS {
                return Ok(None);
            }
            let status = (raw >> 12) & 15;
            if let Some(iso) = &mut self.iso[ep] {
                let asked = (raw >> 6) & 15 == 3 && status & 8 == 0 && iso.running.is_none();
                if asked {
                    iso.asked = Some((raw >> 16) as u16);
                    self.start_iso(ep)?
                }
                return Ok(Some(Event::Iso(self.addresses[ep])));
            }
            match (raw >> 6) & 15 {
                1 => return self.complete(ep, status),
                3 if status & 3 == 2 => {
                    if let Some((wanted, kind)) = self.status {
                        if ep == wanted {
                            self.start(ep, kind, &[], 0, false)?;
                            self.status = None
                        }
                    }
                }
                _ => {}
            }
            return Ok(None);
        }
        if raw & 255 != 1 {
            return Ok(None);
        }
        Ok(match (raw >> 8) & 15 {
            typ @ (0 | 1) => {
                self.status = None;
                for ep in 0..PHYSICAL_EPS {
                    if !(typ == 1 && ep == 0 && self.active[0].is_some_and(|a| a.kind == TrbKind::Setup)) {
                        self.end(ep)?
                    }
                }
                self.forget_endpoints();
                self.enable();
                self.set_address(0)?;
                if typ == 0 {
                    Some(Event::Disconnect)
                } else {
                    if self.active[0].is_none() {
                        self.setup()?
                    }
                    Some(Event::Reset)
                }
            }
            2 => {
                self.speed = match self.regs.r32(DSTS) & 7 {
                    0 => Speed::High,
                    1 | 3 => Speed::Full,
                    _ => return Err(Error::Hardware),
                };
                for ep in 0..2 {
                    self.config_ep(ep, 0, 64, 0, true)?
                }
                Some(Event::ConnectDone(self.speed))
            }
            3 => match (raw >> 16) & 15 {
                0 => Some(Event::Resume),
                3 => Some(Event::Suspend),
                _ => None,
            },
            4 => Some(Event::Resume),
            _ => None,
        })
    }
    fn status(&mut self, ep: usize, stage: ControlStage) -> Result {
        if self.status.is_some() {
            return Err(Error::Busy);
        }
        self.status = Some((
            ep,
            match stage {
                ControlStage::Status2 => TrbKind::ControlStatus2,
                ControlStage::Status3 => TrbKind::ControlStatus3,
                _ => return Err(Error::Invalid),
            },
        ));
        Ok(())
    }
}
impl<M: Mmio, A: Dwc3Dma, C: Clock> GadgetTransport for Dwc3Device<M, A, C> {
    fn soft_connect(&mut self, speed: Speed) -> Result {
        if self.running {
            self.soft_disconnect()?
        }
        self.offset = 0;
        self.active.fill(None);
        self.status = None;
        self.regs.w64(GEVNTADRLO, self.mem().bus());
        mask_events(&self.regs, false);
        let count = self.regs.r32(GEVNTCOUNT) & 0xfffc;
        if count > 0 {
            self.regs.w32(GEVNTCOUNT, count)
        }
        self.modify(DCFG, 7 | (127 << 3), if speed == Speed::High { 0 } else { 1 });
        self.regs.w32(DEVTEN, 0x1f);
        self.cmd(0, DEPSTARTCFG, 0, 0)?;
        self.resources = 0;
        self.forget_endpoints();
        for ep in 0..2 {
            self.config_ep(ep, 0, 64, 0, false)?;
        }
        self.enable();
        self.setup()?;
        self.running = true;
        self.modify(DCTL, 0, RUN_STOP);
        self.wait(DSTS, HALTED, 0, 500_000_000)
    }
    fn soft_disconnect(&mut self) -> Result {
        for ep in 2..PHYSICAL_EPS {
            // A transfer that will not end is still stopped by the halt below.
            let _ = self.end(ep);
        }
        halt(&self.regs, &self.clock, 500_000_000)?;
        self.active.fill(None);
        for ep in 2..PHYSICAL_EPS {
            self.free_iso(ep)
        }
        self.status = None;
        self.running = false;
        self.clock.wait(3_000_000);
        Ok(())
    }
    fn set_address(&mut self, a: u8) -> Result {
        if a > 127 {
            return Err(Error::Invalid);
        }
        self.modify(DCFG, 127 << 3, u32::from(a) << 3);
        Ok(())
    }
    fn prepare_address(&mut self, a: u8) -> Result {
        self.set_address(a)
    }
    fn configure_endpoints(&mut self, config: &[u8]) -> Result {
        for ep in 2..PHYSICAL_EPS {
            self.end(ep)?
        }
        self.forget_endpoints();
        self.enable();
        let mut any = false;
        walk_config(config, |d| any |= matches!(d, ConfigItem::Endpoint(_)));
        if any {
            // Reserve resource indices 0 and 1 for the default pipe.
            self.cmd(0, DEPSTARTCFG | (2 << 16), 0, 0)?;
            self.resources = 3;
        }
        self.add_endpoints(config)
    }
    fn switch_endpoints(&mut self, old: &[u8], config: &[u8]) -> Result {
        for &address in old {
            self.remove(address)?
        }
        self.add_endpoints(config)
    }
    fn queue_ep0_in(&mut self, s: ControlStage, b: &[u8], zlp: bool) -> Result {
        if s == ControlStage::Data {
            self.start(1, TrbKind::ControlData, b, b.len(), zlp)
        } else {
            self.status(1, s)
        }
    }
    fn queue_ep0_out(&mut self, s: ControlStage, n: u16) -> Result {
        if s == ControlStage::Data {
            self.start(
                0,
                TrbKind::ControlData,
                &[],
                usize::from(n).next_multiple_of(64),
                false,
            )
        } else {
            self.status(0, s)
        }
    }
    fn stall_ep0(&mut self) -> Result {
        self.status = None;
        self.end(0)?;
        self.end(1)?;
        self.cmd(0, DEPSSTALL, 0, 0)?;
        self.setup()
    }
    fn halt_endpoint(&mut self, ep: u8, halt: bool) -> Result {
        self.cmd(self.physical(ep)?, if halt { DEPSSTALL } else { DEPCSTALL }, 0, 0)?;
        Ok(())
    }
    fn queue_in(&mut self, address: u8, b: &[u8]) -> Result {
        let ep = self.physical(address)?;
        if ep < 2 || ep & 1 == 0 || self.sizes[ep] == 0 || b.len() > usize::from(self.sizes[ep]) {
            return Err(Error::Invalid);
        }
        self.start(ep, TrbKind::Normal, b, b.len(), false)
    }
    fn arm_out(&mut self, address: u8, n: u16) -> Result {
        let ep = self.physical(address)?;
        if ep < 2 || ep & 1 != 0 || n == 0 || n != self.sizes[ep] {
            return Err(Error::Invalid);
        }
        self.start(ep, TrbKind::Normal, &[], usize::from(n), false)
    }
    fn iso_out(&mut self, address: u8, buf: &mut [u8]) -> Result<Option<IsoPacket>> {
        let ep = self.physical(address)?;
        let Some(iso) = self.iso[ep].as_mut().filter(|_| ep & 1 == 0) else { return Err(Error::Invalid) };
        if iso.finished == 0 {
            self.alloc.dsb_osh();
            iso.finished = (0..ISO_TRBS).take_while(|&i| !iso.owned((iso.next + i) % ISO_TRBS)).count();
            if iso.finished == 0 {
                return Ok(None);
            }
            // Order the ownership reads before the payload's.
            self.alloc.dsb_osh();
        }
        let status = iso.memory.r32(iso.next * 16 + 8);
        let len = iso.size.saturating_sub((status & 0xff_ffff) as usize);
        let status = match status >> 28 {
            0 if len <= buf.len() => IsoStatus::Ok,
            1 => IsoStatus::Missed,
            _ => IsoStatus::Error,
        };
        let len = if status == IsoStatus::Ok { len } else { 0 };
        iso.memory.read(Iso::<A::Buf>::RING + iso.next * iso.stride, &mut buf[..len]);
        let ran_dry = iso.finished == ISO_TRBS;
        iso.idle = if status == IsoStatus::Missed { iso.idle + 1 } else { 0 };
        iso.arm(&self.alloc, iso.next, iso.size);
        iso.next = (iso.next + 1) % ISO_TRBS;
        iso.finished -= 1;
        iso.grown = true;
        let behind = iso.finished as u32;
        // The controller passed the last buffer it had: the packets left count, then it starts over.
        iso.overrun |= ran_dry;
        if behind == 0 && (iso.overrun || iso.idle >= ISO_IDLE) {
            self.end_iso(ep)?
        }
        Ok(Some(IsoPacket { len, status, behind }))
    }
    fn iso_in(&mut self, address: u8, data: &[u8]) -> Result<bool> {
        let ep = self.physical(address)?;
        let Some(iso) = self.iso[ep].as_mut().filter(|iso| ep & 1 == 1 && data.len() <= iso.size) else {
            return Err(Error::Invalid);
        };
        self.alloc.dsb_osh();
        while iso.count != 0 && !iso.owned(iso.next) {
            iso.underruns += u32::from(iso.memory.r32(iso.next * 16 + 8) >> 28 != 0);
            iso.next = (iso.next + 1) % ISO_TRBS;
            iso.count -= 1;
        }
        if iso.count == ISO_TRBS {
            return Ok(false);
        }
        let ran_dry = iso.count == 0 && iso.running.is_some();
        if ran_dry {
            iso.underruns += 1;
            self.end_iso(ep)?
        }
        let Some(iso) = &mut self.iso[ep] else { return Err(Error::Invalid) };
        let index = (iso.next + iso.count) % ISO_TRBS;
        iso.memory.write(Iso::<A::Buf>::RING + index * iso.stride, data);
        iso.arm(&self.alloc, index, data.len());
        iso.count += 1;
        iso.grown = true;
        self.start_iso(ep)?;
        Ok(true)
    }
    fn iso_underruns(&mut self, address: u8) -> u32 {
        self.physical(address).ok().and_then(|ep| self.iso[ep].as_mut()).map_or(0, |iso| core::mem::take(&mut iso.underruns))
    }
    fn poll(&mut self) -> Result<Option<Event>> {
        if !self.running {
            return Ok(None);
        }
        self.update_iso()?;
        let bytes = (self.regs.r32(GEVNTCOUNT) & 0xfffc) as usize;
        if bytes > EVENT_BYTES {
            return Err(Error::Hardware);
        }
        for _ in 0..bytes / 4 {
            self.alloc.dsb_osh();
            let raw = self.mem().r32(self.offset);
            self.offset = (self.offset + 4) % EVENT_BYTES;
            self.alloc.dsb_osh();
            self.regs.w32(GEVNTCOUNT, 4);
            if let Some(e) = self.decode(raw)? {
                return Ok(Some(e));
            }
        }
        Ok(None)
    }
}
impl<M: Mmio, A: Dwc3Dma, C: Clock> Drop for Dwc3Device<M, A, C> {
    fn drop(&mut self) {
        if let Some(memory) = self.memory.take() {
            if self.running && self.soft_disconnect().is_err() {
                // Retain the mapping if the controller may still fetch descriptors.
                core::mem::forget(memory);
                for iso in &mut self.iso {
                    core::mem::forget(iso.take())
                }
            } else {
                for ep in 2..PHYSICAL_EPS {
                    self.free_iso(ep)
                }
                self.alloc.free(memory)
            }
        }
    }
}
