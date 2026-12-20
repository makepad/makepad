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
    usb::{walk_config, ConfigItem},
};

pub const OTG_BASE: u64 = 0xfe80_0000;
pub use makepad_os_apple_core::apple_dwc3::{
    depcmd_regs, DALEPENA, DCFG, DCTL, DEVTEN, DSTS, GCTL, GEVNTADRHI, GEVNTADRLO, GEVNTCOUNT, GEVNTSIZ,
    GSNPSID,
};
pub const GSBUSCFG0: u32 = 0xc100;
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
pub const DEPENDXFER: u32 = 8;
pub const DEPSTARTCFG: u32 = 9;
pub const HWO: u32 = 1;
pub const LST: u32 = 2;
pub const CHN: u32 = 4;
pub const CSP: u32 = 8;
const IOC: u32 = 1 << 11;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TrbKind {
    Normal = 1,
    Setup = 2,
    ControlStatus2 = 3,
    ControlStatus3 = 4,
    ControlData = 5,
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
const PHYSICAL_EPS: usize = 8; // EP0..3, both directions, for the five functions.
const BUFFER: usize = 512;
const SLOT_BYTES: usize = 32 + BUFFER; // two TRBs permit a terminating control ZLP.
const DMA_BYTES: usize = EVENT_BYTES + PHYSICAL_EPS * SLOT_BYTES;
#[derive(Clone, Copy)]
struct Active {
    kind: TrbKind,
    capacity: usize,
    resource: u8,
    zlp: bool,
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
    speed: Speed,
}
fn physical(address: u8) -> Result<usize> {
    let ep = usize::from((address & 15) * 2 + (address >> 7));
    if address & 0x70 == 0 && ep < PHYSICAL_EPS {
        Ok(ep)
    } else {
        Err(Error::Invalid)
    }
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
        poll_bounded(
            || self.clock.now_ns(), ns, ns.div_ceil(1000) as u32,
            || Ok((self.regs.r32(reg) & mask == value).then_some(())),
            || self.clock.wait(1000),
        ).map_err(|_| Error::Timeout)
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
        let fifo = if ep & 1 != 0 { ep as u32 / 2 } else { 0 };
        let p0 = (u32::from(modify) << 31) | (fifo << 17) | (u32::from(size) << 3) | (u32::from(kind) << 1);
        let p1 = (ep as u32) << 25 | u32::from(interval) << 16 | (1 << 10) | (1 << 8);
        self.cmd(ep, DEPCFG, p0, p1)?;
        self.sizes[ep] = size;
        Ok(())
    }
    fn end(&mut self, ep: usize) -> Result {
        if let Some(a) = self.active[ep] {
            self.cmd(ep, DEPENDXFER | (1 << 11) | (u32::from(a.resource) << 16), 0, 0)?;
            // ENDTRANSFER without command-complete interrupt requires a retirement interval.
            self.clock.wait(100_000);
            self.active[ep] = None;
        }
        Ok(())
    }
    fn slot(ep: usize) -> usize {
        EVENT_BYTES + ep * SLOT_BYTES
    }
    fn publish(&self, offset: usize, trb: Trb) {
        let m = self.mem();
        m.w32(offset, trb.bpl);
        m.w32(offset + 4, trb.bph);
        m.w32(offset + 8, trb.status);
        self.alloc.dsb_osh();
        m.w32(offset + 12, trb.ctrl | HWO)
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
        let address = (ep / 2) as u8 | if ep & 1 == 1 { 128 } else { 0 };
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
                self.sizes[2..].fill(0);
                self.regs.w32(DALEPENA, 3);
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
    fn soft_connect(&mut self) -> Result {
        if self.running {
            self.soft_disconnect()?
        }
        self.offset = 0;
        self.active.fill(None);
        self.status = None;
        self.regs.w64(GEVNTADRLO, self.mem().bus());
        self.regs.w32(GEVNTSIZ, EVENT_BYTES as u32);
        let count = self.regs.r32(GEVNTCOUNT) & 0xfffc;
        if count > 0 {
            self.regs.w32(GEVNTCOUNT, count)
        }
        self.modify(DCFG, 7 | (127 << 3), 0);
        self.regs.w32(DEVTEN, 0x1f);
        self.cmd(0, DEPSTARTCFG, 0, 0)?;
        for ep in 0..2 {
            self.config_ep(ep, 0, 64, 0, false)?;
            self.cmd(ep, DEPXFERCFG, 1, 0)?;
        }
        self.regs.w32(DALEPENA, 3);
        self.setup()?;
        self.running = true;
        self.modify(DCTL, 0, RUN_STOP);
        self.wait(DSTS, HALTED, 0, 500_000_000)
    }
    fn soft_disconnect(&mut self) -> Result {
        self.modify(DCTL, RUN_STOP, 0);
        self.wait(DSTS, HALTED, HALTED, 500_000_000)?;
        self.regs.w32(DEVTEN, 0);
        self.regs.w32(DALEPENA, 0);
        self.active.fill(None);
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
        self.sizes[2..].fill(0);
        self.regs.w32(DALEPENA, 3);
        let mut endpoints = [None; PHYSICAL_EPS - 2];
        let mut count = 0;
        walk_config(config, |d| {
            if let ConfigItem::Endpoint(e) = d {
                if let Some(slot) = endpoints.get_mut(count) { *slot = Some(e); }
                count += 1;
            }
        });
        if count > endpoints.len() { return Err(Error::Invalid); }
        let mut enabled = 3;
        if count != 0 {
            // Reserve resource indices 0 and 1 for the default pipe.
            self.cmd(0, DEPSTARTCFG | (2 << 16), 0, 0)?;
        }
        for e in endpoints.into_iter().flatten() {
            let ep = physical(e.address)?;
            if ep < 2 || enabled & (1 << ep) != 0 || e.max_packet == 0 || usize::from(e.max_packet) > BUFFER {
                return Err(Error::Invalid);
            }
            let interval = if e.interval == 0 {
                0
            } else if self.speed == Speed::Full {
                (u32::from(e.interval) * 8).ilog2() as u8
            } else {
                e.interval - 1
            };
            self.config_ep(ep, e.attributes & 3, e.max_packet, interval, false)?;
            self.cmd(ep, DEPXFERCFG, 1, 0)?;
            enabled |= 1 << ep;
        }
        self.regs.w32(DALEPENA, enabled);
        Ok(())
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
        self.cmd(physical(ep)?, if halt { DEPSSTALL } else { DEPCSTALL }, 0, 0)?;
        Ok(())
    }
    fn queue_in(&mut self, address: u8, b: &[u8]) -> Result {
        let ep = physical(address)?;
        if ep < 2 || ep & 1 == 0 || self.sizes[ep] == 0 || b.len() > usize::from(self.sizes[ep]) {
            return Err(Error::Invalid);
        }
        self.start(ep, TrbKind::Normal, b, b.len(), false)
    }
    fn arm_out(&mut self, address: u8, n: u16) -> Result {
        let ep = physical(address)?;
        if ep < 2 || ep & 1 != 0 || n == 0 || n != self.sizes[ep] {
            return Err(Error::Invalid);
        }
        self.start(ep, TrbKind::Normal, &[], usize::from(n), false)
    }
    fn poll(&mut self) -> Result<Option<Event>> {
        if !self.running {
            return Ok(None);
        }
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
                core::mem::forget(memory)
            } else {
                self.alloc.free(memory)
            }
        }
    }
}
