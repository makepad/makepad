//! `AVE` RTKit v12 coprocessor handshake and transport seam.
//!
//! Provides [`AveRtkitTransport`] (which the kernel binds directly to `apple_rtkit::Rtkit`) and a
//! self-contained pure-safe [`AscRtkitSession`] implementing the RTKit v12 management handshake
//! (`HELLO` -> `EPMAP` -> `STARTEP` -> `IOP_PWR_STATE`) directly over [`AscMailbox`].
#![forbid(unsafe_code)]

use crate::regs::{AscMailbox, AveError, MboxMsg};
use makepad_os_apple_core::apple_dart::{DartStreamMapper, IovaAllocator};
use makepad_os_apple_core::apple_silicon::PAGE_SIZE_16K;
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use makepad_os_core::hal::HalError;
use makepad_os_core::safe_hw::{drain_bounded, poll_bounded};

pub const RTKIT_EP_MGMT: u8 = 0;
pub const RTKIT_EP_CRASHLOG: u8 = 1;
pub const RTKIT_EP_SYSLOG: u8 = 2;
pub const RTKIT_EP_DEBUG: u8 = 3;
pub const RTKIT_EP_IOREPORT: u8 = 4;
pub const RTKIT_EP_OSLOG: u8 = 8;
pub const RTKIT_EP_APP_FIRST: u8 = 0x20;

const MGMT_TYPE_SHIFT: u32 = 52;
const MGMT_HELLO: u64 = 1;
const MGMT_HELLO_REPLY: u64 = 2;
const MGMT_STARTEP: u64 = 5;
const MGMT_IOP_PWR_STATE: u64 = 6;
const MGMT_IOP_PWR_STATE_ACK: u64 = 7;
const MGMT_EPMAP: u64 = 8;
const MGMT_AP_PWR_STATE: u64 = 11;

const BUF_REQ_TYPE: u64 = 1;
const PWR_STATE_ON: u64 = 0x20;
const PWR_STATE_SLEEP: u64 = 0x01;
const RTKIT_MIN_VER: u64 = 11;
const RTKIT_MAX_VER: u64 = 12;

const HANDSHAKE_TIMEOUT_NS: u64 = 2_000_000_000;
// A failed handshake may also have to send a sleep request before returning.
const CONTROL_TIMEOUT_NS: u64 = 8_000_000;
const POLL_STEP_NS: u64 = 50_000;
// Permit one message for every possible endpoint while awaiting a reply.
const MAX_WAIT_MESSAGES: usize = 1 << u8::BITS;

#[derive(Clone, Copy)]
struct Deadline {
    start: u64,
    budget: u64,
}

impl Deadline {
    fn new(clock: &impl Clock, budget: u64) -> Self {
        Self { start: clock.now_ns(), budget }
    }

    fn remaining(self, clock: &impl Clock) -> u64 {
        self.budget.saturating_sub(clock.now_ns().wrapping_sub(self.start))
    }

    fn control_window(self, clock: &impl Clock) -> Self {
        let start = clock.now_ns();
        let budget = self.budget.saturating_sub(start.wrapping_sub(self.start)).min(CONTROL_TIMEOUT_NS);
        Self { start, budget }
    }
}

/// Summary of an active `AVE` RTKit v12 boot handshake.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RtkitBootInfo {
    pub version: u16,
    /// Bitmask of advertised endpoints `0..64` (bits `32..63` are application endpoints `0x20..0x3f`).
    pub ep_mask_lo: u64,
    /// Bitmask of advertised endpoints `64..128`.
    pub ep_mask_hi: u64,
    pub iop_power_state: u16,
}

impl RtkitBootInfo {
    pub const fn has_endpoint(&self, ep: u8) -> bool {
        if ep < 64 {
            (self.ep_mask_lo & (1u64 << ep)) != 0
        } else if ep < 128 {
            (self.ep_mask_hi & (1u64 << (ep - 64))) != 0
        } else {
            false
        }
    }

    pub const fn app_endpoints_lo(&self) -> u32 {
        (self.ep_mask_lo >> 32) as u32
    }
}

/// RTKit coprocessor transport seam for `AVE`.
pub trait AveRtkitTransport {
    fn boot(&mut self) -> Result<RtkitBootInfo, AveError>;
    fn start_endpoint(&mut self, ep: u8) -> Result<(), AveError>;
    fn send(&mut self, ep: u8, data: u64) -> Result<(), AveError>;
    fn recv(&mut self) -> Result<Option<MboxMsg>, AveError>;
    fn shutdown(&mut self) -> Result<(), AveError>;
}

struct SystemBuffer<B> {
    ep: u8,
    iova: u64,
    bytes: usize,
    before: IovaAllocator,
    buf: B,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionState {
    Off,
    Active,
    Stopping,
    Halted,
}

/// Standalone pure-safe RTKit v12 session over [`AscMailbox`] + [`DmaAlloc`] + [`DartStreamMapper`].
pub struct AscRtkitSession<M: Mmio, C: Clock, A: DmaAlloc, D: DartStreamMapper> {
    mbox: AscMailbox<M>,
    clock: C,
    dma: A,
    dart: D,
    iova: IovaAllocator,
    sid: u8,
    sys_bufs: alloc::vec::Vec<SystemBuffer<A::Buf>>,
    state: SessionState,
    info: RtkitBootInfo,
}

impl<M: Mmio, C: Clock, A: DmaAlloc, D: DartStreamMapper> AscRtkitSession<M, C, A, D> {
    pub fn new(mbox: AscMailbox<M>, clock: C, dma: A, dart: D, iova: IovaAllocator, sid: u8) -> Self {
        Self {
            mbox,
            clock,
            dma,
            dart,
            iova,
            sid,
            sys_bufs: alloc::vec::Vec::new(),
            state: SessionState::Off,
            info: RtkitBootInfo::default(),
        }
    }

    pub fn boot_info(&self) -> RtkitBootInfo {
        self.info
    }

    pub fn iova_alloc_mut(&mut self) -> &mut IovaAllocator {
        &mut self.iova
    }

    pub fn dart_mut(&mut self) -> &mut D {
        &mut self.dart
    }

    fn send_blocking(&self, msg: MboxMsg, deadline: Deadline) -> Result<(), AveError> {
        let remaining = deadline.remaining(&self.clock).min(CONTROL_TIMEOUT_NS);
        poll_bounded(
            || self.clock.now_ns(), remaining, remaining.div_ceil(POLL_STEP_NS) as u32,
            || Ok(match self.mbox.try_send(msg) {
                Err(AveError::MailboxFull) => None,
                result => Some(result),
            }),
            || self.clock.wait(POLL_STEP_NS),
        ).map_err(|_| AveError::Timeout)?
    }

    fn recv_blocking(&self, deadline: Deadline, burst: &mut Deadline) -> Result<MboxMsg, AveError> {
        let remaining = deadline.remaining(&self.clock);
        let msg = poll_bounded(
            || self.clock.now_ns(), remaining, remaining.div_ceil(POLL_STEP_NS) as u32,
            || Ok(self.mbox.try_recv()),
            || {
                self.clock.wait(POLL_STEP_NS);
                // Only an empty outbox ends the burst. Every control reply
                // also remains subject to the original handshake deadline.
                *burst = deadline.control_window(&self.clock);
            },
        ).map_err(|_| AveError::Timeout)?;
        if msg == MboxMsg::new(RTKIT_EP_MGMT, 0) || burst.remaining(&self.clock) == 0 {
            return Err(AveError::Timeout);
        }
        Ok(msg)
    }

    fn release_last_buffer(&mut self) -> Result<(), AveError> {
        let Some(slot) = self.sys_bufs.pop() else { return Ok(()) };
        if let Err(e) = self.dart.unmap_range(self.sid, slot.iova, slot.bytes) {
            self.sys_bufs.push(slot);
            return Err(e.into());
        }
        self.dma.free(slot.buf);
        // The client may also have allocated through iova_alloc_mut(). Only
        // rewind a contiguous tail of our own reservations.
        let mut after = slot.before;
        if after.alloc(slot.bytes) == Ok(slot.iova) && after == self.iova {
            self.iova = slot.before;
        }
        Ok(())
    }

    fn handle_sys_buf_request(&mut self, ep: u8, data: u64, deadline: Deadline) -> Result<(), AveError> {
        let msg_type = (data >> MGMT_TYPE_SHIFT) & 0xff;
        if msg_type != BUF_REQ_TYPE {
            return Ok(());
        }
        let pages = ((data >> 44) & 0xff) as usize;
        let requested_iova = data & 0x0fff_ffff_ffff;
        if requested_iova != 0 || pages == 0 {
            // Firmware supplied its own pre-mapped address or zero-length notification; ack as-is.
            return self.send_blocking(MboxMsg::new(ep, data), deadline);
        }
        if !self.info.has_endpoint(ep) || !matches!(ep, RTKIT_EP_CRASHLOG | RTKIT_EP_SYSLOG | RTKIT_EP_IOREPORT | RTKIT_EP_OSLOG) {
            return Err(AveError::RtkitProtocol);
        }
        let bytes = pages.saturating_mul(PAGE_SIZE_16K);
        let iova = if let Some(slot) = self.sys_bufs.iter().find(|slot| slot.ep == ep) {
            if slot.bytes != bytes || ep == RTKIT_EP_CRASHLOG {
                return Err(AveError::RtkitProtocol);
            }
            slot.iova
        } else {
            self.sys_bufs.try_reserve(1).map_err(|_| HalError::OutOfMemory)?;
            let mut next = self.iova;
            let iova = next.alloc(bytes)?;
            if iova > 0x0fff_ffff_ffff {
                return Err(AveError::RtkitProtocol);
            }
            let buf = self.dma.alloc(bytes, false)?;
            let mapped = self.dart.map_range(self.sid, iova, buf.bus(), bytes, true, true);
            // DART validates and reserves the entire span before publication.
            // An I/O error can leave cached translations. A reservation error
            // cannot, and unmapping AlreadyMapped would tear down another user.
            if let Err(e) = mapped {
                if e != HalError::Io {
                    self.dma.free(buf);
                    return Err(e.into());
                }
            }
            self.sys_bufs.push(SystemBuffer { ep, iova, bytes, before: self.iova, buf });
            self.iova = next;
            if let Err(e) = mapped {
                if self.release_last_buffer().is_err() {
                    self.state = SessionState::Stopping;
                }
                return Err(e.into());
            }
            iova
        };
        let reply = (BUF_REQ_TYPE << MGMT_TYPE_SHIFT) | ((pages as u64) << 44) | (iova & 0x0fff_ffff_ffff);
        self.send_blocking(MboxMsg::new(ep, reply), deadline)
    }

    fn start_message(ep: u8) -> MboxMsg {
        let payload = (MGMT_STARTEP << MGMT_TYPE_SHIFT) | (u64::from(ep) << 32) | (1u64 << 1);
        MboxMsg::new(RTKIT_EP_MGMT, payload)
    }

    fn handshake(&mut self) -> Result<RtkitBootInfo, AveError> {
        let mut got_hello = false;
        let mut got_epmap_last = false;
        let mut iop_on = false;
        let deadline = Deadline::new(&self.clock, HANDSHAKE_TIMEOUT_NS);
        let mut burst = deadline.control_window(&self.clock);
        for _ in 0..MAX_WAIT_MESSAGES {
            let msg = self.recv_blocking(deadline, &mut burst)?;
            if msg.ep == RTKIT_EP_MGMT {
                let mtype = (msg.data >> MGMT_TYPE_SHIFT) & 0xff;
                match mtype {
                    MGMT_HELLO => {
                        let min_v = msg.data & 0xffff;
                        let max_v = (msg.data >> 16) & 0xffff;
                        let chosen = max_v.min(RTKIT_MAX_VER);
                        if chosen < RTKIT_MIN_VER || chosen < min_v {
                            return Err(AveError::RtkitProtocol);
                        }
                        self.info.version = chosen as u16;
                        let reply = (MGMT_HELLO_REPLY << MGMT_TYPE_SHIFT) | (chosen << 16) | chosen;
                        self.send_blocking(MboxMsg::new(RTKIT_EP_MGMT, reply), burst)?;
                        got_hello = true;
                    }
                    MGMT_EPMAP => {
                        let base_idx = ((msg.data >> 32) & 0x7) as u32;
                        let is_last = ((msg.data >> 51) & 1) != 0;
                        let bitmap = msg.data & 0xffff_ffff;
                        match base_idx {
                            0 => self.info.ep_mask_lo |= bitmap,
                            1 => self.info.ep_mask_lo |= bitmap << 32,
                            2 => self.info.ep_mask_hi |= bitmap,
                            3 => self.info.ep_mask_hi |= bitmap << 32,
                            _ => {}
                        }
                        let mut reply = (MGMT_EPMAP << MGMT_TYPE_SHIFT) | (u64::from(base_idx) << 32);
                        if !is_last {
                            reply |= 1u64 << 0; // more
                        }
                        self.send_blocking(MboxMsg::new(RTKIT_EP_MGMT, reply), burst)?;
                        if is_last {
                            got_epmap_last = true;
                            // Start advertised system endpoints (`1..16`), then request IOP power ON.
                            for ep in 1u8..16 {
                                if self.info.has_endpoint(ep) {
                                    self.send_blocking(Self::start_message(ep), burst)?;
                                }
                            }
                            let pwr = (MGMT_IOP_PWR_STATE << MGMT_TYPE_SHIFT) | PWR_STATE_ON;
                            self.send_blocking(MboxMsg::new(RTKIT_EP_MGMT, pwr), burst)?;
                        }
                    }
                    MGMT_IOP_PWR_STATE_ACK => {
                        self.info.iop_power_state = (msg.data & 0xffff) as u16;
                        if u64::from(self.info.iop_power_state) == PWR_STATE_ON {
                            let ap_on = (MGMT_AP_PWR_STATE << MGMT_TYPE_SHIFT) | PWR_STATE_ON;
                            self.send_blocking(MboxMsg::new(RTKIT_EP_MGMT, ap_on), burst)?;
                            iop_on = true;
                        }
                    }
                    _ => {}
                }
            } else if msg.ep < RTKIT_EP_APP_FIRST {
                self.handle_sys_buf_request(msg.ep, msg.data, burst)?;
            }
            if got_hello && got_epmap_last && iop_on {
                return Ok(self.info);
            }
        }
        Err(AveError::Timeout)
    }

    fn sleep(&self) -> Result<(), AveError> {
        let deadline = Deadline::new(&self.clock, CONTROL_TIMEOUT_NS);
        let sleep = (MGMT_IOP_PWR_STATE << MGMT_TYPE_SHIFT) | PWR_STATE_SLEEP;
        self.send_blocking(MboxMsg::new(RTKIT_EP_MGMT, sleep), deadline)?;
        let mut burst = deadline;
        for _ in 0..MAX_WAIT_MESSAGES {
            let msg = self.recv_blocking(deadline, &mut burst)?;
            if msg.ep == RTKIT_EP_MGMT && (msg.data >> MGMT_TYPE_SHIFT) & 0xff == MGMT_IOP_PWR_STATE_ACK
                && msg.data & 0xff == PWR_STATE_SLEEP {
                return Ok(());
            }
        }
        Err(AveError::Timeout)
    }
}

impl<M: Mmio, C: Clock, A: DmaAlloc, D: DartStreamMapper> AveRtkitTransport for AscRtkitSession<M, C, A, D> {
    fn boot(&mut self) -> Result<RtkitBootInfo, AveError> {
        if self.state != SessionState::Off {
            return Err(AveError::BadState);
        }
        self.info = RtkitBootInfo::default();
        self.mbox.enable_outbox();
        self.mbox.start_cpu();
        self.state = SessionState::Active;
        let result = self.handshake();
        if result.is_err() {
            self.shutdown()?;
        }
        result
    }

    fn start_endpoint(&mut self, ep: u8) -> Result<(), AveError> {
        let msg = Self::start_message(ep);
        self.send(msg.ep, msg.data)
    }

    fn send(&mut self, ep: u8, data: u64) -> Result<(), AveError> {
        if self.state != SessionState::Active {
            return Err(AveError::BadState);
        }
        self.send_blocking(MboxMsg::new(ep, data), Deadline::new(&self.clock, CONTROL_TIMEOUT_NS))
    }

    fn recv(&mut self) -> Result<Option<MboxMsg>, AveError> {
        if self.state != SessionState::Active {
            return Err(AveError::BadState);
        }
        let deadline = Deadline::new(&self.clock, CONTROL_TIMEOUT_NS);
        let mut result = Ok(None);
        let count = drain_bounded(MAX_WAIT_MESSAGES, || {
            let msg = self.mbox.try_recv()?;
            if msg == MboxMsg::new(RTKIT_EP_MGMT, 0) || deadline.remaining(&self.clock) == 0 {
                result = Err(AveError::Timeout);
            } else if msg.ep > RTKIT_EP_MGMT && msg.ep < RTKIT_EP_APP_FIRST {
                match self.handle_sys_buf_request(msg.ep, msg.data, deadline) {
                    Ok(()) => return Some(()),
                    Err(e) => result = Err(e),
                }
            } else {
                result = Ok(Some(msg));
            }
            None
        }, |_| {});
        if count == MAX_WAIT_MESSAGES { Err(AveError::Timeout) } else { result }
    }

    fn shutdown(&mut self) -> Result<(), AveError> {
        if self.state == SessionState::Off {
            return Ok(());
        }
        if self.state != SessionState::Halted {
            self.state = SessionState::Stopping;
            self.sleep()?;
            self.mbox.halt_cpu();
            self.state = SessionState::Halted;
        }
        while !self.sys_bufs.is_empty() {
            self.release_last_buffer()?;
        }
        self.state = SessionState::Off;
        Ok(())
    }
}

impl<M: Mmio, C: Clock, A: DmaAlloc, D: DartStreamMapper> Drop for AscRtkitSession<M, C, A, D> {
    fn drop(&mut self) {
        if self.state == SessionState::Active {
            let _ = self.shutdown();
        }
        // A missing sleep or DART acknowledgement leaves DMA ownership with
        // the coprocessor. Do not run any buffer destructors for these pages.
        for slot in self.sys_bufs.drain(..) {
            core::mem::forget(slot.buf);
        }
    }
}
