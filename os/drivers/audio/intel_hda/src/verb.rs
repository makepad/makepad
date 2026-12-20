//! Single outstanding solicited verb. Unsolicited responses share the RIRB.
use crate::{alloc_dma, regs::*, wait_until, HdaError};
use alloc::collections::VecDeque;
use core::mem::ManuallyDrop;
use core::sync::atomic::{fence, Ordering};
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Verb(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CorbPhase {
    Stop,
    ResetAssert,
    ResetRelease,
    Start,
    Reply(Verb),
}

// Capture the pointers before controller shutdown destroys the distinction
// between a command left in memory and one fetched but never answered.
fn timeout(mmio: &impl Mmio, phase: CorbPhase) -> HdaError {
    HdaError::CorbTimeout {
        phase,
        corbwp: mmio.r16(REG_CORBWP),
        corbrp: mmio.r16(REG_CORBRP),
        rirbwp: mmio.r16(REG_RIRBWP),
        corbctl: mmio.r8(REG_CORBCTL),
        rirbctl: mmio.r8(REG_RIRBCTL),
        corbsts: mmio.r8(REG_CORBSTS),
        rirbsts: mmio.r8(REG_RIRBSTS),
    }
}

impl Verb {
    pub const fn short(cad: u8, nid: u8, verb12: u16, param8: u8) -> Self {
        Self(
            ((cad as u32 & 15) << 28) | ((nid as u32) << 20) | ((verb12 as u32 & 0xfff) << 8) | param8 as u32,
        )
    }
    pub const fn long(cad: u8, nid: u8, verb4: u8, param16: u16) -> Self {
        Self(((cad as u32 & 15) << 28) | ((nid as u32) << 20) | ((verb4 as u32 & 15) << 16) | param16 as u32)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UnsolEvent {
    pub cad: u8,
    pub tag: u8,
    pub payload: u32,
}

// CAD 15 is reserved. Mark the last consumed entry so that an exact ring
// revolution is distinguishable from a redundant RINTFL at the same pointer.
const RETIRED: u32 = u32::MAX;

#[must_use = "shut down the rings to release their DMA buffers"]
pub struct CorbRirb<B: DmaMem> {
    corb: ManuallyDrop<B>,
    rirb: ManuallyDrop<B>,
    wp: u16,
    rp: u16,
    corb_mask: u16,
    rirb_mask: u16,
    events: VecDeque<UnsolEvent>,
    fault: Option<HdaError>,
}

fn ring_size(mmio: &impl Mmio, reg: u32) -> Result<u16, HdaError> {
    let caps = mmio.r8(reg);
    for (select, entries) in [(2, 256), (1, 16), (0, 2)] {
        if caps & (0x10 << select) != 0 {
            mmio.w8(reg, select);
            return Ok(entries);
        }
    }
    Err(HdaError::CorbMemoryError)
}

impl<B: DmaMem> CorbRirb<B> {
    pub fn init<M: Mmio, A: DmaAlloc<Buf = B>>(
        mmio: &M,
        dma: &mut A,
        clock: &impl Clock,
        below_4g: bool,
    ) -> Result<Self, HdaError> {
        mmio.w8(REG_CORBCTL, 0);
        mmio.w8(REG_RIRBCTL, 0);
        if !wait_until(clock, 10_000_000, || (mmio.r8(REG_CORBCTL) | mmio.r8(REG_RIRBCTL)) & 2 == 0) {
            return Err(timeout(mmio, CorbPhase::Stop));
        }
        let nc = ring_size(mmio, REG_CORBSIZE)?;
        let nr = ring_size(mmio, REG_RIRBSIZE)?;
        let corb = alloc_dma(dma, usize::from(nc) * 4, below_4g)?;
        let rirb = match alloc_dma(dma, usize::from(nr) * 8, below_4g) {
            Ok(b) => b,
            Err(e) => {
                dma.free(corb);
                return Err(e);
            }
        };
        rirb.w32(4, RETIRED); // RP initially points to entry zero.
        fence(Ordering::Release);
        mmio.w64(REG_CORBLBASE, corb.bus());
        mmio.w64(REG_RIRBLBASE, rirb.bus());
        // Intel HDA 1.0a §§4.4.1.3, 3.3.21: set the base before resetting
        // the read pointer. Both edges need acknowledgement while DMA is off.
        for (reset, phase) in [(0x8000, CorbPhase::ResetAssert), (0, CorbPhase::ResetRelease)] {
            mmio.w16(REG_CORBRP, reset);
            if !wait_until(clock, 10_000_000, || mmio.r16(REG_CORBRP) & 0x80ff == reset) {
                let error = timeout(mmio, phase);
                dma.free(corb);
                dma.free(rirb);
                return Err(error);
            }
        }
        mmio.w16(REG_CORBWP, 0);
        mmio.w16(REG_RIRBWP, 0x8000);
        mmio.w16(REG_RINTCNT, 1);
        mmio.w8(REG_CORBSTS, 1);
        mmio.w8(REG_RIRBSTS, 5);
        let rings = Self {
            corb: ManuallyDrop::new(corb),
            rirb: ManuallyDrop::new(rirb),
            wp: 0,
            rp: 0,
            corb_mask: nc - 1,
            rirb_mask: nr - 1,
            events: VecDeque::with_capacity(usize::from(nr)),
            fault: None,
        };
        mmio.w8(REG_RIRBCTL, 7);
        mmio.w8(REG_CORBCTL, 3);
        // Intel HDA 1.0a §3.3.22 requires reading back CORBRUN.
        if !wait_until(clock, 10_000_000, || mmio.r8(REG_CORBCTL) & mmio.r8(REG_RIRBCTL) & 2 != 0) {
            let error = timeout(mmio, CorbPhase::Start);
            rings.shutdown(mmio, dma);
            return Err(error);
        }
        Ok(rings)
    }

    fn receive(&mut self, mmio: &impl Mmio, cad: Option<u8>) -> Result<Option<u32>, HdaError> {
        if let Some(e) = self.fault {
            return Err(e);
        }
        let sts = mmio.r8(REG_RIRBSTS);
        let cme = mmio.r8(REG_CORBSTS) & 1;
        // Acknowledge before taking the pointer snapshot so later arrivals reassert IRQ.
        if sts & 5 != 0 {
            mmio.w8(REG_RIRBSTS, sts & 5);
        }
        if cme != 0 {
            mmio.w8(REG_CORBSTS, cme);
        }
        if cme != 0 || sts & 4 != 0 {
            let e = if cme != 0 { HdaError::CorbMemoryError } else { HdaError::RirbOverrun };
            self.fault = Some(e);
            return Err(e);
        }
        let end = mmio.r16(REG_RIRBWP) & self.rirb_mask;
        fence(Ordering::Acquire);
        let mut count = end.wrapping_sub(self.rp) & self.rirb_mask;
        if count == 0 {
            if sts & 1 == 0 || self.rirb.r32(usize::from(end) * 8 + 4) == RETIRED {
                return Ok(None);
            }
            count = self.rirb_mask + 1;
        }
        let mut reply = None;
        for _ in 0..count {
            self.rp = (self.rp + 1) & self.rirb_mask;
            let raw = self.rirb.r64(usize::from(self.rp) * 8);
            let payload = raw as u32;
            let ex = (raw >> 32) as u8;
            let from = ex & 15;
            if ex & 16 != 0 {
                self.events.push_back(UnsolEvent {
                    cad: from,
                    tag: (payload >> 26) as u8,
                    payload: payload & 0x03ff_ffff,
                });
            } else if cad == Some(from) {
                reply = Some(payload);
            }
        }
        self.rirb.w32(usize::from(self.rp) * 8 + 4, RETIRED);
        Ok(reply)
    }

    pub fn exec(&mut self, mmio: &impl Mmio, clock: &impl Clock, verb: Verb) -> Result<u32, HdaError> {
        let start = clock.now_ns();
        let cad = (verb.0 >> 28) as u8;
        self.receive(mmio, None)?;
        self.wp = (self.wp + 1) & self.corb_mask;
        self.corb.w32(usize::from(self.wp) * 4, verb.0);
        fence(Ordering::Release);
        mmio.w16(REG_CORBWP, self.wp);
        loop {
            if let Some(value) = self.receive(mmio, Some(cad))? {
                return Ok(value);
            }
            if clock.now_ns().wrapping_sub(start) >= 10_000_000 {
                // A late response has no transaction ID. Reinitialization is required.
                let error = timeout(mmio, CorbPhase::Reply(verb));
                self.fault = Some(error);
                return Err(error);
            }
            clock.wait(10_000);
        }
    }

    pub(crate) fn service(&mut self, mmio: &impl Mmio) -> Result<(), HdaError> {
        self.receive(mmio, None).map(|_| ())
    }
    pub fn drain_unsolicited(&mut self, mmio: &impl Mmio, out: &mut [UnsolEvent]) -> usize {
        let _ = self.service(mmio);
        let n = out.len().min(self.events.len());
        for slot in &mut out[..n] {
            *slot = self.events.pop_front().unwrap();
        }
        n
    }
    pub(crate) fn pop_event(&mut self) -> Option<UnsolEvent> {
        self.events.pop_front()
    }

    pub fn shutdown<M: Mmio, A: DmaAlloc<Buf = B>>(self, mmio: &M, dma: &mut A) {
        mmio.w8(REG_CORBCTL, 0);
        mmio.w8(REG_RIRBCTL, 0);
        // Never return memory still owned by a nonresponding controller to the allocator.
        if (mmio.r8(REG_CORBCTL) | mmio.r8(REG_RIRBCTL)) & 2 != 0 {
            return;
        }
        self.release(dma);
    }

    /// The caller has stopped DMA or completed a global controller reset.
    pub(crate) fn release<A: DmaAlloc<Buf = B>>(self, dma: &mut A) {
        dma.free(ManuallyDrop::into_inner(self.corb));
        dma.free(ManuallyDrop::into_inner(self.rirb));
    }
}
