//! The RTKit management protocol (endpoint 0), the system endpoints and application endpoint
//! routing.

use alloc::collections::VecDeque;
use makepad_os_core::drv::Clock;
use makepad_os_core::hal::HalError;
use makepad_os_core::safe_hw::{drain_bounded, poll_bounded};

use crate::mailbox::{Mailbox, MailboxKind, MboxMsg, ASC_CPU_CONTROL, ASC_CPU_CONTROL_RUN};
use crate::mmio::{poll, MmioBus};

/// Endpoint numbers.
pub const EP_MGMT: u8 = 0;
pub const EP_CRASHLOG: u8 = 1;
pub const EP_SYSLOG: u8 = 2;
pub const EP_DEBUG: u8 = 3;
pub const EP_IOREPORT: u8 = 4;
pub const EP_OSLOG: u8 = 8;
/// The first application endpoint (e.g. SMC = 0x20).
pub const EP_APP_START: u8 = 0x20;
/// System endpoints this driver starts when the coprocessor offers them.
pub const SYSTEM_ENDPOINTS: [u8; 5] = [EP_CRASHLOG, EP_SYSLOG, EP_DEBUG, EP_IOREPORT, EP_OSLOG];

/// Management message type, bits 59:52 (also the buffer-request type field).
pub const TYPE_SHIFT: u32 = 52;
pub const TYPE_MASK: u64 = 0xff;
pub const MGMT_HELLO: u64 = 1;
pub const MGMT_HELLO_REPLY: u64 = 2;
pub const MGMT_STARTEP: u64 = 5;
pub const MGMT_IOP_PWR_STATE: u64 = 6;
pub const MGMT_IOP_PWR_STATE_ACK: u64 = 7;
pub const MGMT_EPMAP: u64 = 8;
pub const MGMT_AP_PWR_STATE: u64 = 0xb;

/// HELLO: lowest version bits 15:0, highest bits 31:16.
pub const VERSION_MIN: u16 = 10;
pub const VERSION_MAX: u16 = 12;
/// EPMAP: bitmap bits 31:0, base (in 32-endpoint units) bits 34:32, last bit 51.
pub const EPMAP_LAST: u64 = 1 << 51;
pub const EPMAP_BASE_SHIFT: u32 = 32;
pub const EPMAP_BASE_MASK: u64 = 0x7;
/// EPMAP_REPLY: more-to-come bit 0.
pub const EPMAP_REPLY_MORE: u64 = 1 << 0;
/// STARTEP (`RTBuddyManagementEndpoint::setEndpointStatus`): ep in bits 39:32, bit 1 = start, bit 0 = stop.
pub const STARTEP_EP_SHIFT: u32 = 32;
pub const STARTEP_STOP_FLAG: u64 = 1 << 0;
pub const STARTEP_FLAG: u64 = 1 << 1;

/// Power states (bits 15:0 of the power-state messages).
pub const PWR_OFF: u16 = 0x00;
pub const PWR_SLEEP: u16 = 0x01;
pub const PWR_QUIESCED: u16 = 0x10;
pub const PWR_ON: u16 = 0x20;
pub const PWR_STATE_MASK: u16 = 0xff;
pub const PWR_INIT: u16 = 0x220;

/// Buffer requests (crash log, syslog, ioreport): type 1, size in 4 KiB pages in bits 51:44,
/// IOVA in bits 41:0.
pub const BUFFER_REQUEST: u64 = 1;
pub const BUFFER_SIZE_SHIFT: u32 = 44;
pub const BUFFER_SIZE_MASK: u64 = 0xff;
pub const BUFFER_IOVA_MASK: u64 = (1 << 42) - 1;
pub const BUFFER_PAGE: usize = 4096;
/// Syslog: INIT (type 8) and LOG (type 5, entry index in bits 7:0), acknowledged by echo.
pub const SYSLOG_INIT: u64 = 8;
pub const SYSLOG_LOG: u64 = 5;
/// Ioreport notifications the AP echoes back.
pub const IOREPORT_UNKNOWN1: u64 = 8;
pub const IOREPORT_UNKNOWN2: u64 = 0xc;
/// OSLog: type in bits 63:56, size in bytes in bits 55:36, IOVA in bits 35:0.
pub const OSLOG_TYPE_SHIFT: u32 = 56;
pub const OSLOG_INIT: u64 = 1;
pub const OSLOG_ACK: u64 = 3;
pub const OSLOG_SIZE_SHIFT: u32 = 36;
pub const OSLOG_SIZE_MASK: u64 = (1 << 20) - 1;
pub const OSLOG_IOVA_MASK: u64 = (1 << 36) - 1;

/// One deadline covers the complete boot or power transition.
pub const STEP_TIMEOUT_NS: u64 = 1_000_000_000;
const POLL_NS: u64 = 10_000;
const POST_TIMEOUT_NS: u64 = 10_000_000;
// Allow an unsolicited message for every endpoint during a transition. A
// continuously asserted outbox must not spend the whole cold-boot timeout.
const MAX_WAIT_MESSAGES: usize = 1 << u8::BITS;

pub const fn mgmt_type(msg: u64) -> u64 {
    (msg >> TYPE_SHIFT) & TYPE_MASK
}
pub const fn mgmt(ty: u64, payload: u64) -> u64 {
    (ty << TYPE_SHIFT) | payload
}
pub const fn hello(min: u16, max: u16) -> u64 {
    mgmt(MGMT_HELLO, min as u64 | (max as u64) << 16)
}
pub const fn hello_reply(version: u16) -> u64 {
    mgmt(MGMT_HELLO_REPLY, version as u64 | (version as u64) << 16)
}
pub const fn epmap(base: u8, bitmap: u32, last: bool) -> u64 {
    mgmt(MGMT_EPMAP, bitmap as u64 | (base as u64 & EPMAP_BASE_MASK) << EPMAP_BASE_SHIFT | if last { EPMAP_LAST } else { 0 })
}
pub const fn epmap_reply(base: u8, last: bool) -> u64 {
    mgmt(MGMT_EPMAP, (base as u64 & EPMAP_BASE_MASK) << EPMAP_BASE_SHIFT | if last { EPMAP_LAST } else { EPMAP_REPLY_MORE })
}
pub const fn startep(ep: u8) -> u64 {
    mgmt(MGMT_STARTEP, (ep as u64) << STARTEP_EP_SHIFT | STARTEP_FLAG)
}
pub const fn stopep(ep: u8) -> u64 {
    mgmt(MGMT_STARTEP, (ep as u64) << STARTEP_EP_SHIFT | STARTEP_STOP_FLAG)
}
pub const fn pwr_state(ty: u64, state: u16) -> u64 {
    mgmt(ty, state as u64)
}
pub const fn buffer_msg(ty: u64, pages: u8, iova: u64) -> u64 {
    mgmt(ty, (pages as u64) << BUFFER_SIZE_SHIFT | (iova & BUFFER_IOVA_MASK))
}
pub const fn oslog_msg(ty: u64, size: u64, iova: u64) -> u64 {
    ty << OSLOG_TYPE_SHIFT | (size & OSLOG_SIZE_MASK) << OSLOG_SIZE_SHIFT | (iova & OSLOG_IOVA_MASK)
}

/// The kernel's side of buffer requests: a device-visible buffer mapped in the coprocessor's
/// DART, given back as the IOVA the coprocessor uses.
pub trait BufferProvider {
    fn alloc_buffer(&mut self, ep: u8, bytes: usize) -> Result<u64, HalError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootState {
    Off,
    WaitHello,
    WaitEpmap,
    WaitIopPower,
    WaitApPower,
    Running,
    Crashed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RtkitError {
    /// The coprocessor's inbox stayed full.
    MailboxFull,
    /// Application messages must be collected before polling again.
    InboxFull,
    Timeout,
    /// No protocol version both sides speak.
    Version { min: u16, max: u16 },
    Crashed,
    NotRunning,
    /// The endpoint is not in the coprocessor's map, or is not an application endpoint.
    NoEndpoint(u8),
    Buffer(HalError),
}

/// What one received message meant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RtkitEvent {
    /// Management traffic that moved the handshake on.
    Mgmt,
    /// The handshake finished: both power states are ON.
    Booted,
    /// A system endpoint was given a buffer.
    Buffer { ep: u8, iova: u64, bytes: usize },
    /// A syslog entry is ready (it was acknowledged).
    Syslog { index: u8 },
    /// The coprocessor reported a crash; its log is in the crash-log buffer.
    Crashed { log_iova: u64 },
    /// A message for an application endpoint, queued for `recv`.
    App { ep: u8 },
    /// A message this driver does not interpret (kept for diagnostics).
    Ignored(MboxMsg),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SysBuf {
    iova: u64,
    bytes: usize,
}

/// One RTKit coprocessor.
pub struct Rtkit<M: MmioBus, B: BufferProvider, C: Clock> {
    mbox: Mailbox<M>,
    asc: Option<M>,
    buffers: B,
    trace: [(bool, u8, u64); 32],
    trace_len: usize,
    clock: C,
    state: BootState,
    version: u16,
    endpoints: [u32; 8],
    started: [u32; 8],
    iop_power: u16,
    ap_power: u16,
    iop_wake_sent: bool,
    /// Start and remaining budget for all replies to a received message.
    reply_window: Option<(u64, u64)>,
    crashlog: SysBuf,
    host_buffers: [Option<Result<SysBuf, HalError>>; EP_OSLOG as usize + 1],
    /// Application messages not yet taken by their client: (endpoint, payload).
    inbox: VecDeque<(u8, u64)>,
}

fn bit(map: &[u32; 8], ep: u8) -> bool {
    map[ep as usize / 32] & (1 << (ep % 32)) != 0
}

impl<M: MmioBus, B: BufferProvider, C: Clock> Rtkit<M, B, C> {
    /// `asc` is the coprocessor's ASC block (CPU_CONTROL); None for a coprocessor whose CPU the
    /// AP does not start (it is woken through the mailbox alone).
    pub fn new(mailbox: M, kind: MailboxKind, asc: Option<M>, buffers: B, clock: C) -> Self {
        Self {
            mbox: Mailbox::new(mailbox, kind),
            asc,
            buffers,
            trace: [(false, 0, 0); 32], trace_len: 0,
            clock,
            state: BootState::Off,
            version: 0,
            endpoints: [0; 8],
            started: [0; 8],
            iop_power: PWR_OFF,
            ap_power: PWR_OFF,
            iop_wake_sent: false,
            reply_window: None,
            crashlog: SysBuf::default(),
            host_buffers: [None; EP_OSLOG as usize + 1],
            inbox: VecDeque::new(),
        }
    }

    pub fn state(&self) -> BootState { self.state }
    pub fn version(&self) -> u16 { self.version }
    pub fn iop_power(&self) -> u16 { self.iop_power }
    pub fn ap_power(&self) -> u16 { self.ap_power }
    pub fn has_endpoint(&self, ep: u8) -> bool { bit(&self.endpoints, ep) }
    pub fn is_started(&self, ep: u8) -> bool { bit(&self.started, ep) }
    pub fn mailbox(&self) -> &Mailbox<M> { &self.mbox }
    pub fn buffers(&self) -> &B { &self.buffers }

    pub fn trace(&self) -> &[(bool, u8, u64)] { &self.trace[..self.trace_len] }
    pub fn set_iop_wake_sent(&mut self) { self.iop_wake_sent = true; }
    pub fn crashlog_buf(&self) -> Option<(u64, usize)> {
        (self.crashlog.bytes != 0).then_some((self.crashlog.iova, self.crashlog.bytes))
    }

    fn record(&mut self, tx: bool, ep: u8, data: u64) {
        if let Some(slot) = self.trace.get_mut(self.trace_len) {
            *slot = (tx, ep, data);
            self.trace_len += 1;
        }
    }

    /// Sends one message, waiting while the coprocessor's inbox is full.
    fn post(&mut self, ep: u8, data: u64) -> Result<(), RtkitError> {
        let timeout = self.reply_window.map_or(POST_TIMEOUT_NS, |(start, budget)| {
            budget.saturating_sub(self.clock.now_ns().wrapping_sub(start))
        });
        poll(&self.clock, timeout, POLL_NS, || self.mbox.try_send(MboxMsg::new(ep, data)))
            .map_err(|_| RtkitError::MailboxFull)?;
        self.record(true, ep, data);
        Ok(())
    }

    /// Releases the coprocessor's CPU (if the AP owns it) and waits for its HELLO.
    pub fn start(&mut self) {
        self.trace_len = 0;
        if let Some(asc) = &self.asc {
            asc.w32(ASC_CPU_CONTROL, asc.r32(ASC_CPU_CONTROL) | ASC_CPU_CONTROL_RUN);
        }
        self.state = BootState::WaitHello;
    }

    /// `start`, then runs the handshake until both power states are ON. Application messages
    /// that arrive meanwhile stay queued for `recv`.
    pub fn boot(&mut self) -> Result<(), RtkitError> {
        let start = self.clock.now_ns();
        self.start();
        self.wait_running(start)
    }

    /// Continues a warm boot from a HELLO already taken from the outbox.
    pub fn boot_with_hello(&mut self, hello_data: u64) -> Result<(), RtkitError> {
        let start = self.clock.now_ns();
        self.state = BootState::WaitHello;
        self.trace_len = 0;
        self.dispatch(MboxMsg::new(EP_MGMT, hello_data))?;
        self.wait_running(start)
    }

    fn wait_for(&mut self, start: u64, mut handle: impl FnMut(&mut Self, MboxMsg) -> Result<bool, RtkitError>) -> Result<(), RtkitError> {
        let mut burst = start;
        for _ in 0..MAX_WAIT_MESSAGES {
            let remaining = STEP_TIMEOUT_NS.saturating_sub(self.clock.now_ns().wrapping_sub(start));
            let msg = poll_bounded(
                || self.clock.now_ns(), remaining, remaining.div_ceil(POLL_NS) as u32,
                || Ok(self.mbox.recv()),
                || {
                    self.clock.wait(POLL_NS);
                    // Only an empty outbox ends the burst. The cold-boot
                    // deadline still covers every message and empty poll.
                    burst = self.clock.now_ns();
                },
            ).map_err(|_| RtkitError::Timeout)?;
            // A gated register bank reads as non-empty with both words zero.
            if msg.ep == EP_MGMT && msg.data == 0 {
                return Err(RtkitError::Timeout);
            }
            let now = self.clock.now_ns();
            let budget = POST_TIMEOUT_NS.saturating_sub(now.wrapping_sub(burst))
                .min(STEP_TIMEOUT_NS.saturating_sub(now.wrapping_sub(start)));
            if budget == 0 {
                return Err(RtkitError::Timeout);
            }
            self.reply_window = Some((now, budget));
            let done = handle(self, msg);
            self.reply_window = None;
            let done = done?;
            if self.state == BootState::Crashed {
                return Err(RtkitError::Crashed);
            }
            if self.clock.now_ns().wrapping_sub(now) >= budget {
                return Err(RtkitError::Timeout);
            }
            if done {
                return Ok(());
            }
        }
        Err(RtkitError::Timeout)
    }

    fn wait_running(&mut self, start: u64) -> Result<(), RtkitError> {
        self.wait_for(start, |kit, msg| {
            kit.dispatch(msg)?;
            Ok(kit.state == BootState::Running)
        })
    }

    /// Handles at most one message from the coprocessor.
    pub fn poll(&mut self) -> Result<Option<RtkitEvent>, RtkitError> {
        if self.inbox.len() >= MAX_WAIT_MESSAGES {
            return Err(RtkitError::InboxFull);
        }
        let Some(msg) = self.mbox.recv() else { return Ok(None) };
        if msg == MboxMsg::new(EP_MGMT, 0) {
            return Err(RtkitError::Timeout);
        }
        self.reply_window = Some((self.clock.now_ns(), POST_TIMEOUT_NS));
        let result = self.dispatch(msg);
        self.reply_window = None;
        result.map(Some)
    }

    fn dispatch(&mut self, msg: MboxMsg) -> Result<RtkitEvent, RtkitError> {
        self.record(false, msg.ep, msg.data);
        match msg.ep {
            EP_MGMT => self.on_mgmt(msg.data),
            EP_CRASHLOG => self.on_crashlog(msg.data),
            EP_SYSLOG => self.on_syslog(msg.data),
            EP_IOREPORT => self.on_ioreport(msg.data),
            EP_OSLOG => self.on_oslog(msg.data),
            ep if ep >= EP_APP_START => {
                if self.inbox.len() >= MAX_WAIT_MESSAGES {
                    return Err(RtkitError::InboxFull);
                }
                self.inbox.try_reserve(1).map_err(|_| RtkitError::Buffer(HalError::OutOfMemory))?;
                self.inbox.push_back((ep, msg.data));
                Ok(RtkitEvent::App { ep })
            }
            _ => Ok(RtkitEvent::Ignored(msg)),
        }
    }

    fn on_mgmt(&mut self, data: u64) -> Result<RtkitEvent, RtkitError> {
        match mgmt_type(data) {
            MGMT_HELLO => {
                let (min, max) = (data as u16, (data >> 16) as u16);
                let version = max.min(VERSION_MAX);
                if version < min.max(VERSION_MIN) {
                    return Err(RtkitError::Version { min, max });
                }
                self.version = version;
                self.post(EP_MGMT, hello_reply(version))?;
                self.state = BootState::WaitEpmap;
            }
            MGMT_EPMAP => {
                let base = ((data >> EPMAP_BASE_SHIFT) & EPMAP_BASE_MASK) as usize;
                let last = data & EPMAP_LAST != 0;
                self.endpoints[base] |= data as u32;
                self.post(EP_MGMT, epmap_reply(base as u8, last))?;
                if last && self.state == BootState::WaitEpmap {
                    for ep in SYSTEM_ENDPOINTS {
                        if self.has_endpoint(ep) {
                            self.post(EP_MGMT, startep(ep))?;
                            self.started[ep as usize / 32] |= 1 << (ep % 32);
                        }
                    }
                    if self.iop_power & PWR_STATE_MASK == PWR_ON {
                        self.post(EP_MGMT, pwr_state(MGMT_AP_PWR_STATE, PWR_ON))?;
                        self.state = BootState::WaitApPower;
                    } else if self.iop_wake_sent {
                        self.state = BootState::WaitIopPower;
                    } else {
                        self.post(EP_MGMT, pwr_state(MGMT_IOP_PWR_STATE, PWR_ON))?;
                        self.state = BootState::WaitIopPower;
                    }
                }
            }
            MGMT_IOP_PWR_STATE_ACK => {
                self.iop_power = data as u16;
                if self.state == BootState::WaitIopPower && self.iop_power & PWR_STATE_MASK == PWR_ON {
                    self.post(EP_MGMT, pwr_state(MGMT_AP_PWR_STATE, PWR_ON))?;
                    self.state = BootState::WaitApPower;
                }
            }
            MGMT_AP_PWR_STATE => {
                self.ap_power = data as u16;
                if self.state == BootState::WaitApPower && self.ap_power & PWR_STATE_MASK == PWR_ON {
                    self.state = BootState::Running;
                    return Ok(RtkitEvent::Booted);
                }
            }
            _ => return Ok(RtkitEvent::Ignored(MboxMsg::new(EP_MGMT, data))),
        }
        Ok(RtkitEvent::Mgmt)
    }

    /// One host buffer per system endpoint and session. A retransmission must
    /// reuse the mapping even if posting the first reply failed.
    fn buffer(&mut self, ep: u8, bytes: usize, iova: u64, mask: u64) -> Result<SysBuf, RtkitError> {
        if iova != 0 || bytes == 0 {
            return Ok(SysBuf { iova, bytes });
        }
        // A provider can retain a partially mapped buffer on I/O failure.
        // Remember that outcome until the firmware has been quiesced.
        let slot = self.host_buffers[ep as usize].get_or_insert_with(|| {
            self.buffers.alloc_buffer(ep, bytes).map(|iova| SysBuf { iova, bytes })
        });
        let buf = (*slot).map_err(RtkitError::Buffer)?;
        if buf.bytes != bytes || buf.iova == 0 || buf.iova & !mask != 0 {
            return Err(RtkitError::Buffer(HalError::InvalidArg));
        }
        Ok(buf)
    }

    /// A buffer request: allocate when the coprocessor gave no IOVA, accept its own otherwise.
    /// For IOP-owned SRAM buffers (`orig_iova != 0`), macOS RTBuddy replies only on `EP_CRASHLOG`.
    fn serve_buffer(&mut self, ep: u8, data: u64, reply_if_iop_buf: bool) -> Result<SysBuf, RtkitError> {
        let ty = mgmt_type(data);
        let pages = ((data >> BUFFER_SIZE_SHIFT) & BUFFER_SIZE_MASK) as u8;
        let bytes = pages as usize * BUFFER_PAGE;
        let orig_iova = data & BUFFER_IOVA_MASK;
        let buf = self.buffer(ep, bytes, orig_iova, BUFFER_IOVA_MASK)?;
        if orig_iova == 0 || reply_if_iop_buf {
            self.post(ep, buffer_msg(ty, pages, buf.iova))?;
        }
        Ok(buf)
    }

    fn on_crashlog(&mut self, data: u64) -> Result<RtkitEvent, RtkitError> {
        if mgmt_type(data) != BUFFER_REQUEST {
            return Ok(RtkitEvent::Ignored(MboxMsg::new(EP_CRASHLOG, data)));
        }
        if self.crashlog.bytes != 0 {
            // The crash log already has its buffer: this request is the crash notification.
            self.state = BootState::Crashed;
            return Ok(RtkitEvent::Crashed { log_iova: self.crashlog.iova });
        }
        self.crashlog = self.serve_buffer(EP_CRASHLOG, data, true)?;
        Ok(RtkitEvent::Buffer { ep: EP_CRASHLOG, iova: self.crashlog.iova, bytes: self.crashlog.bytes })
    }

    fn on_syslog(&mut self, data: u64) -> Result<RtkitEvent, RtkitError> {
        match mgmt_type(data) {
            BUFFER_REQUEST => {
                let SysBuf { iova, bytes } = self.serve_buffer(EP_SYSLOG, data, false)?;
                Ok(RtkitEvent::Buffer { ep: EP_SYSLOG, iova, bytes })
            }
            SYSLOG_INIT => Ok(RtkitEvent::Mgmt),
            SYSLOG_LOG => {
                self.post(EP_SYSLOG, data)?;
                Ok(RtkitEvent::Syslog { index: data as u8 })
            }
            _ => Ok(RtkitEvent::Ignored(MboxMsg::new(EP_SYSLOG, data))),
        }
    }

    fn on_ioreport(&mut self, data: u64) -> Result<RtkitEvent, RtkitError> {
        match mgmt_type(data) {
            BUFFER_REQUEST => {
                let SysBuf { iova, bytes } = self.serve_buffer(EP_IOREPORT, data, false)?;
                Ok(RtkitEvent::Buffer { ep: EP_IOREPORT, iova, bytes })
            }
            IOREPORT_UNKNOWN1 => {
                self.post(EP_IOREPORT, data)?;
                Ok(RtkitEvent::Mgmt)
            }
            IOREPORT_UNKNOWN2 => {
                if self.mbox.kind() != MailboxKind::AscV6 { self.post(EP_IOREPORT, data)?; }
                Ok(RtkitEvent::Mgmt)
            }
            _ => Ok(RtkitEvent::Ignored(MboxMsg::new(EP_IOREPORT, data))),
        }
    }

    fn on_oslog(&mut self, data: u64) -> Result<RtkitEvent, RtkitError> {
        if data >> OSLOG_TYPE_SHIFT != OSLOG_INIT {
            return Ok(RtkitEvent::Ignored(MboxMsg::new(EP_OSLOG, data)));
        }
        let bytes = ((data >> OSLOG_SIZE_SHIFT) & OSLOG_SIZE_MASK) as usize;
        let orig_iova = data & OSLOG_IOVA_MASK;
        let iova = self.buffer(EP_OSLOG, bytes, orig_iova, OSLOG_IOVA_MASK)?.iova;
        if orig_iova == 0 {
            self.post(EP_OSLOG, oslog_msg(OSLOG_ACK, bytes as u64, iova))?;
        }
        Ok(RtkitEvent::Buffer { ep: EP_OSLOG, iova, bytes })
    }

    fn check_app(&self, ep: u8) -> Result<(), RtkitError> {
        match self.state {
            BootState::Running => {}
            BootState::Crashed => return Err(RtkitError::Crashed),
            _ => return Err(RtkitError::NotRunning),
        }
        if ep < EP_APP_START || !self.has_endpoint(ep) {
            return Err(RtkitError::NoEndpoint(ep));
        }
        Ok(())
    }

    /// Starts application endpoint `ep` (e.g. SMC's 0x20).
    pub fn start_endpoint(&mut self, ep: u8) -> Result<(), RtkitError> {
        self.check_app(ep)?;
        self.post(EP_MGMT, startep(ep))?;
        self.started[ep as usize / 32] |= 1 << (ep % 32);
        Ok(())
    }

    /// Stops a previously started application endpoint `ep`.
    pub fn stop_endpoint(&mut self, ep: u8) -> Result<(), RtkitError> {
        self.check_app(ep)?;
        self.post(EP_MGMT, stopep(ep))?;
        self.started[ep as usize / 32] &= !(1 << (ep % 32));
        Ok(())
    }

    /// Sends `data` to started application endpoint `ep`.
    pub fn send(&mut self, ep: u8, data: u64) -> Result<(), RtkitError> {
        self.check_app(ep)?;
        if !self.is_started(ep) {
            return Err(RtkitError::NoEndpoint(ep));
        }
        self.post(ep, data)
    }

    /// The oldest queued message for `ep`, polling the mailbox once if none is queued.
    pub fn recv(&mut self, ep: u8) -> Result<Option<u64>, RtkitError> {
        if let Some(at) = self.inbox.iter().position(|m| m.0 == ep) {
            return Ok(self.inbox.remove(at).map(|m| m.1));
        }
        if let Some(RtkitEvent::App { ep: got }) = self.poll()? {
            if got == ep {
                return Ok(self.inbox.pop_back().map(|m| m.1));
            }
        }
        Ok(None)
    }

    /// Asks the coprocessor to enter `state` (`PWR_SLEEP`, `PWR_QUIESCED`, `PWR_ON`) and waits
    /// for its acknowledgement.
    pub fn set_iop_power(&mut self, state: u16) -> Result<(), RtkitError> {
        if self.state == BootState::Crashed {
            return Err(RtkitError::Crashed);
        }
        let start = self.clock.now_ns();
        self.post(EP_MGMT, pwr_state(MGMT_IOP_PWR_STATE, state))?;
        self.wait_for(start, |kit, msg| {
            kit.dispatch(msg)?;
            Ok(msg.ep == EP_MGMT && mgmt_type(msg.data) == MGMT_IOP_PWR_STATE_ACK
                && kit.iop_power & PWR_STATE_MASK == state & PWR_STATE_MASK)
        })?;
        if state & PWR_STATE_MASK != PWR_ON {
            self.state = BootState::Off;
        }
        Ok(())
    }

    /// Waits for the reply to this request even when a previous attempt cached QUIESCED.
    fn quiesce_power(&mut self, start: u64, request: u64, ack: u64) -> Result<(), RtkitError> {
        self.post(EP_MGMT, pwr_state(request, PWR_QUIESCED))?;
        self.wait_for(start, |kit, msg| {
            // Discard leftover boot traffic without initiating another power-on.
            kit.record(false, msg.ep, msg.data);
            if msg.ep == EP_SYSLOG && mgmt_type(msg.data) == SYSLOG_LOG {
                // The coprocessor may need its log slots before it can acknowledge.
                kit.on_syslog(msg.data)?;
            } else if msg.ep == EP_CRASHLOG && mgmt_type(msg.data) == BUFFER_REQUEST && kit.crashlog.bytes != 0 {
                kit.state = BootState::Crashed;
            }
            Ok(msg.ep == EP_MGMT && mgmt_type(msg.data) == ack && (msg.data as u16 & PWR_STATE_MASK) == PWR_QUIESCED)
        })
    }

    pub fn quiesce(&mut self) -> Result<(), RtkitError> {
        if self.state == BootState::Crashed {
            return Err(RtkitError::Crashed);
        }
        self.trace_len = 0;
        let start = self.clock.now_ns();
        self.quiesce_power(start, MGMT_AP_PWR_STATE, MGMT_AP_PWR_STATE)?;
        self.ap_power = PWR_QUIESCED;
        self.quiesce_power(start, MGMT_IOP_PWR_STATE, MGMT_IOP_PWR_STATE_ACK)?;
        self.iop_power = PWR_QUIESCED;
        self.iop_wake_sent = false;
        self.state = BootState::Off;
        drain_bounded(64, || self.mbox.recv(), |_| {});
        // All of these belong to the old firmware session. A new HELLO can offer
        // different endpoints and request its first crash-log buffer again.
        self.inbox.clear();
        self.endpoints = [0; 8];
        self.started = [0; 8];
        self.crashlog = SysBuf::default();
        self.host_buffers.fill(None);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mailbox::{MailboxRegs, CONTROL_EMPTY, CONTROL_ENABLE, CONTROL_FULL};
    use crate::mmio::mock::{FakeClock, MockMmio};
    use alloc::rc::Rc;
    use alloc::vec;
    use alloc::vec::Vec;
    use core::cell::RefCell;

    const SMC_EP: u8 = 0x20;

    /// A scripted RTKit coprocessor behind a mock mailbox.
    #[derive(Default)]
    struct Iop {
        to_ap: VecDeque<(u64, u64)>,
        from_ap: Vec<MboxMsg>,
        send0: u64,
        send1_lo: u32,
        hello: (u16, u16),
        /// Endpoints it offers.
        endpoints: Vec<u8>,
        /// Buffers the AP gave, by endpoint.
        buffers: Vec<(u8, u64, u8)>,
        power_flags: u16,
        crash_after_buffers: bool,
        inbox_full: bool,
    }

    impl Iop {
        fn push(&mut self, ep: u8, data: u64) {
            self.to_ap.push_back((data, u64::from(ep)));
        }

        fn react(&mut self, msg: MboxMsg) {
            self.from_ap.push(msg);
            match (msg.ep, mgmt_type(msg.data)) {
                (EP_MGMT, MGMT_HELLO_REPLY) => {
                    let mut maps = [0u32; 8];
                    for &ep in &self.endpoints {
                        maps[ep as usize / 32] |= 1 << (ep % 32);
                    }
                    let last = maps.iter().rposition(|&m| m != 0).unwrap_or(0);
                    for base in 0..=last {
                        self.push(EP_MGMT, epmap(base as u8, maps[base], base == last));
                    }
                }
                (EP_MGMT, MGMT_IOP_PWR_STATE) => {
                    let state = msg.data as u16;
                    self.push(EP_MGMT, pwr_state(MGMT_IOP_PWR_STATE_ACK, state | self.power_flags));
                    if state == PWR_ON {
                        // Now the system endpoints ask for their buffers.
                        self.push(EP_CRASHLOG, buffer_msg(BUFFER_REQUEST, 4, 0));
                        self.push(EP_IOREPORT, buffer_msg(BUFFER_REQUEST, 2, 0));
                        self.push(EP_SYSLOG, buffer_msg(BUFFER_REQUEST, 8, 0));
                        self.push(EP_OSLOG, oslog_msg(OSLOG_INIT, 0x8000, 0));
                    } else if state == PWR_QUIESCED {
                        self.push(SMC_EP, 0xfeed); // Traffic left behind the last power ACK.
                    }
                }
                (EP_MGMT, MGMT_AP_PWR_STATE) => self.push(EP_MGMT, pwr_state(MGMT_AP_PWR_STATE, msg.data as u16 | self.power_flags)),
                (EP_MGMT, MGMT_STARTEP) if (msg.data >> STARTEP_EP_SHIFT) as u8 == SMC_EP => {
                    self.push(SMC_EP, 0x1234_5678_9abc_def0);
                }
                (EP_CRASHLOG | EP_IOREPORT | EP_SYSLOG, BUFFER_REQUEST) => {
                    self.buffers.push((msg.ep, msg.data & BUFFER_IOVA_MASK, (msg.data >> BUFFER_SIZE_SHIFT) as u8));
                    if msg.ep == EP_SYSLOG {
                        self.push(EP_SYSLOG, mgmt(SYSLOG_LOG, 3));
                    }
                    if self.crash_after_buffers && msg.ep == EP_CRASHLOG {
                        self.push(EP_CRASHLOG, buffer_msg(BUFFER_REQUEST, 4, msg.data & BUFFER_IOVA_MASK));
                    }
                }
                _ => {}
            }
        }
    }

    /// Wires `iop` behind a mock mailbox of `kind` and a mock ASC whose RUN bit makes it say HELLO.
    fn wire(kind: MailboxKind, iop: Rc<RefCell<Iop>>) -> (MockMmio, MockMmio) {
        let r: MailboxRegs = kind.regs();
        let mbox = MockMmio::new();
        let i = iop.clone();
        mbox.on_read(move |_, off| {
            let mut iop = i.borrow_mut();
            let front = iop.to_ap.front().copied();
            if off == r.a2i_control {
                return Some(if iop.inbox_full { CONTROL_FULL } else { CONTROL_EMPTY });
            }
            if off == r.i2a_control {
                return Some(if front.is_some() { 0 } else { CONTROL_EMPTY });
            }
            let (w0, w1) = front.unwrap_or((0, 0));
            match off {
                o if o == r.i2a_recv0 => Some(w0 as u32),
                o if o == r.i2a_recv0 + 4 => Some((w0 >> 32) as u32),
                o if o == r.i2a_recv1 => Some(w1 as u32),
                o if o == r.i2a_recv1 + 4 => {
                    iop.to_ap.pop_front();
                    Some((w1 >> 32) as u32)
                }
                _ => None,
            }
        });
        let i = iop.clone();
        mbox.on_write(move |_, off, v| {
            let mut iop = i.borrow_mut();
            match off {
                o if o == r.a2i_send0 => iop.send0 = (iop.send0 & !0xffff_ffff) | u64::from(v),
                o if o == r.a2i_send0 + 4 => iop.send0 = (iop.send0 & 0xffff_ffff) | u64::from(v) << 32,
                o if o == r.a2i_send1 => iop.send1_lo = v,
                o if o == r.a2i_send1 + 4 => {
                    let msg = MboxMsg::from_words(iop.send0, u64::from(iop.send1_lo) | u64::from(v) << 32);
                    iop.react(msg);
                }
                _ => return false,
            }
            true
        });
        let asc = MockMmio::new();
        let i = iop;
        asc.on_write(move |regs, off, v| {
            if off == ASC_CPU_CONTROL && v & ASC_CPU_CONTROL_RUN != 0 && regs.get(off) & ASC_CPU_CONTROL_RUN == 0 {
                let (min, max) = i.borrow().hello;
                i.borrow_mut().push(EP_MGMT, hello(min, max));
            }
            false
        });
        (mbox, asc)
    }

    /// Hands out IOVAs from 0x1_0000_0000 upwards, as the kernel's DART allocator would.
    #[derive(Default)]
    struct DartIovas {
        next: u64,
        given: Vec<(u8, usize, u64)>,
    }

    impl BufferProvider for DartIovas {
        fn alloc_buffer(&mut self, ep: u8, bytes: usize) -> Result<u64, HalError> {
            let iova = 0x1_0000_0000 + self.next;
            self.next += (bytes as u64).next_multiple_of(0x4000);
            self.given.push((ep, bytes, iova));
            Ok(iova)
        }
    }

    fn iop(min: u16, max: u16) -> Rc<RefCell<Iop>> {
        Rc::new(RefCell::new(Iop { hello: (min, max), endpoints: vec![EP_MGMT, EP_CRASHLOG, EP_SYSLOG, EP_DEBUG, EP_IOREPORT, EP_OSLOG, SMC_EP, 0x41], ..Iop::default() }))
    }

    type Kit = Rtkit<MockMmio, DartIovas, FakeClock>;

    fn rtkit(kind: MailboxKind, iop: &Rc<RefCell<Iop>>) -> Kit {
        let (mbox, asc) = wire(kind, iop.clone());
        Rtkit::new(mbox, kind, Some(asc), DartIovas::default(), FakeClock::default())
    }

    #[test]
    fn rtkit_smc_zero_mmio_and_flood_bounded_test() {
        let kind = MailboxKind::AscV6;
        let regs = kind.regs();
        let mmio = MockMmio::new();
        let mut kit = Kit::new(mmio.clone(), kind, None, DartIovas::default(), FakeClock::default());
        assert_eq!(kit.boot(), Err(RtkitError::Timeout));
        assert_eq!(kit.poll(), Err(RtkitError::Timeout));
        assert_eq!(kit.set_iop_power(PWR_SLEEP), Err(RtkitError::Timeout));
        assert_eq!(kit.quiesce(), Err(RtkitError::Timeout));
        assert!(kit.clock.now_ns() < 20_000_000);
        assert!(kit.inbox.is_empty() && kit.buffers().given.is_empty());

        // A non-empty outbox replaying an application message never advances
        // the fake clock. Neither this boot nor later polls can grow the queue.
        mmio.set(regs.i2a_recv1, u32::from(SMC_EP));
        assert_eq!(kit.boot(), Err(RtkitError::Timeout));
        assert_eq!(kit.inbox.len(), MAX_WAIT_MESSAGES);
        assert_eq!(kit.poll(), Err(RtkitError::InboxFull));
        assert_eq!(kit.recv(SMC_EP), Ok(Some(0)));
        assert_eq!(kit.poll(), Ok(Some(RtkitEvent::App { ep: SMC_EP })));
        assert_eq!(kit.inbox.len(), MAX_WAIT_MESSAGES);

        let request = buffer_msg(BUFFER_REQUEST, 2, 0);
        mmio.set(regs.i2a_recv1, u32::from(EP_SYSLOG));
        mmio.set(regs.i2a_recv0 + 4, (request >> 32) as u32);
        let mut kit = Kit::new(mmio.clone(), kind, None, DartIovas::default(), FakeClock::default());
        assert_eq!(kit.boot(), Err(RtkitError::Timeout));
        assert_eq!(kit.buffers().given.len(), 1);
        assert!(kit.clock.now_ns() < 20_000_000);
        mmio.set(regs.i2a_recv1, u32::from(EP_CRASHLOG));
        assert_eq!(kit.set_iop_power(PWR_SLEEP), Err(RtkitError::Crashed));
        assert_eq!(kit.state(), BootState::Crashed);

        // Even when every reply succeeds after 1 ms, the stream of replies
        // shares one busy-outbox budget.
        let mmio = MockMmio::new();
        mmio.set(regs.i2a_recv1, u32::from(EP_SYSLOG));
        mmio.set(regs.i2a_recv0 + 4, (request >> 32) as u32);
        let mut reads = 0;
        mmio.on_read(move |_, off| {
            if off != regs.a2i_control { return None; }
            reads += 1;
            Some(if reads % 101 == 0 { 0 } else { CONTROL_FULL })
        });
        let mut kit = Kit::new(mmio, kind, None, DartIovas::default(), FakeClock::default());
        assert_eq!(kit.boot(), Err(RtkitError::MailboxFull));
        assert_eq!(kit.clock.now_ns(), POST_TIMEOUT_NS);
        assert_eq!(kit.buffers().given.len(), 1);
    }

    #[test]
    fn mailbox_layouts_and_message_words() {
        assert_eq!(MailboxKind::from_compatible("apple,asc-mailbox-v4"), Some(MailboxKind::AscV4));
        assert_eq!(MailboxKind::from_compatible("apple,m3-mailbox"), Some(MailboxKind::M3));
        assert_eq!(MailboxKind::from_compatible("apple,m3-mailbox-v2"), Some(MailboxKind::M3), "the upstream binding's versioned fallback");
        assert_eq!(MailboxKind::from_compatible("apple,smc"), None);
        let asc = MailboxKind::AscV4.regs();
        assert_eq!((asc.a2i_control, asc.i2a_control, asc.a2i_send0, asc.a2i_send1, asc.i2a_recv0, asc.i2a_recv1), (0x110, 0x114, 0x800, 0x808, 0x830, 0x838), "ASCv4 offsets");
        let m = MailboxKind::M3.regs();
        assert_eq!((m.a2i_control, m.i2a_control, m.a2i_send0, m.a2i_send1, m.i2a_recv0, m.i2a_recv1), (0x50, 0x80, 0x60, 0x68, 0xa0, 0xa8), "M3 offsets");
        assert_eq!(MboxMsg::new(0x20, 0xdead_beef).words(), (0xdead_beef, 0x20), "payload in word 0, endpoint in word 1");

        let iop = iop(10, 12);
        iop.borrow_mut().inbox_full = true;
        let (mbox, _) = wire(MailboxKind::AscV4, iop.clone());
        let mb = Mailbox::new(mbox.clone(), MailboxKind::AscV4);
        assert!(!mb.try_send(MboxMsg::new(0, 1)), "a full inbox takes nothing");
        assert!(mbox.writes().is_empty(), "and nothing was written");
        iop.borrow_mut().inbox_full = false;
        assert!(mb.try_send(MboxMsg::new(5, 0x1122_3344_5566_7788)));
        let offs: Vec<u32> = mbox.writes().iter().map(|w| w.0).collect();
        assert_eq!(offs, [0x800, 0x804, 0x808, 0x80c], "word 0 first; writing SEND1 posts the message");
        assert_eq!(iop.borrow().from_ap, [MboxMsg::new(5, 0x1122_3344_5566_7788)]);
        assert_eq!(mb.recv(), None, "empty outbox");
        iop.borrow_mut().push(9, 77);
        assert_eq!(mb.recv(), Some(MboxMsg::new(9, 77)));
        assert_eq!(mb.recv(), None, "reading RECV1 popped it");
    }

    #[test]
    fn m2_mailbox_ascv6_compat_offsets_and_enable_outbox() {
        let kind = MailboxKind::AscV6;
        for compatible in ["iop,ascwrap-v6", "apple,asc-mailbox-v6"] {
            assert_eq!(MailboxKind::from_compatible(compatible), Some(kind));
        }
        assert_eq!(kind.regs(), MailboxKind::AscV4.regs());
        let outbox = kind.regs().i2a_control;
        let mmio = MockMmio::new();
        mmio.set(outbox, CONTROL_EMPTY);
        let mb = Mailbox::new(mmio.clone(), kind);
        mb.enable_outbox();
        mb.enable_outbox();
        assert_eq!(mmio.writes(), [(outbox, CONTROL_EMPTY | CONTROL_ENABLE)], "enable preserves status and writes once");

        let iop = iop(10, 12);
        iop.borrow_mut().power_flags = 0x200;
        let (mbox, asc) = wire(kind, iop.clone());
        let mut kit = Rtkit::new(mbox, kind, Some(asc.clone()), DartIovas::default(), FakeClock::default());
        kit.boot().unwrap();
        assert_eq!(kit.state(), BootState::Running);
        assert_eq!((kit.iop_power(), kit.ap_power()), (0x220, 0x220));
        kit.start_endpoint(SMC_EP).unwrap();
        let before = iop.borrow().from_ap.len();
        let allocations = kit.buffers().given.len();
        iop.borrow_mut().push(EP_SYSLOG, buffer_msg(BUFFER_REQUEST, 1, 0));
        iop.borrow_mut().push(EP_SYSLOG, mgmt(SYSLOG_LOG, 9));
        kit.quiesce().unwrap();
        assert!(iop.borrow().from_ap[before..].iter().any(|m| m.ep == EP_SYSLOG && m.data == mgmt(SYSLOG_LOG, 9)));
        assert_eq!(kit.buffers().given.len(), allocations, "quiesce allocated a host buffer");
        let shutdown: Vec<_> = iop.borrow().from_ap[before..].iter().filter(|m| m.ep == EP_MGMT).map(|m| m.data).collect();
        assert_eq!(shutdown, [pwr_state(MGMT_AP_PWR_STATE, PWR_QUIESCED), pwr_state(MGMT_IOP_PWR_STATE, PWR_QUIESCED)]);
        assert_eq!((kit.state(), kit.ap_power(), kit.iop_power()), (BootState::Off, PWR_QUIESCED, PWR_QUIESCED));
        assert!(iop.borrow().to_ap.is_empty(), "quiesce drained the trailing message");

        iop.borrow_mut().endpoints.retain(|&ep| ep != 0x41);
        iop.borrow_mut().push(EP_MGMT, hello(10, 11));
        let queued = kit.mailbox().recv().unwrap();
        let early_ack = pwr_state(MGMT_IOP_PWR_STATE_ACK, PWR_INIT);
        iop.borrow_mut().push(EP_MGMT, early_ack);
        let asc_writes = asc.writes();
        kit.boot_with_hello(queued.data).unwrap();
        assert_eq!(kit.iop_power(), 0x220);
        assert!(kit.trace().contains(&(false, EP_MGMT, early_ack)));
        assert!(kit.trace().contains(&(true, EP_MGMT, pwr_state(MGMT_AP_PWR_STATE, PWR_ON))));
        assert!(!kit.trace().contains(&(true, EP_MGMT, pwr_state(MGMT_IOP_PWR_STATE, PWR_ON))));
        assert_eq!(asc.writes(), asc_writes, "the queued HELLO bypasses CPU_CONTROL");
        assert_eq!((kit.state(), kit.version()), (BootState::Running, 11));
        assert!(!kit.has_endpoint(0x41) && !kit.is_started(SMC_EP), "new endpoint map and start state");
        iop.borrow_mut().push(EP_CRASHLOG, buffer_msg(BUFFER_REQUEST, 1, 0));
        while kit.poll().unwrap().is_some() {}
        assert_eq!(kit.state(), BootState::Running, "new crash-log allocation is the first of this session");
        assert_eq!(kit.recv(SMC_EP).unwrap(), None, "no application messages from the old session");

        let before = iop.borrow().from_ap.len();
        iop.borrow_mut().push(EP_MGMT, 0x0088_0001_0000_0001);
        assert_eq!(kit.poll().unwrap(), Some(RtkitEvent::Mgmt));
        assert_eq!(&iop.borrow().from_ap[before..], &[MboxMsg::new(EP_MGMT, 0x0088_0001_0000_0000)]);
        // IOP-owned SRAM buffers: only EP_CRASHLOG replies; EP_SYSLOG/EP_IOREPORT/EP_OSLOG & IOREPORT 0x0c stay silent.
        let sram_before = iop.borrow().from_ap.len();
        for (ep, msg) in [(EP_SYSLOG, buffer_msg(BUFFER_REQUEST, 1, 0x3_8de6_1000)), (EP_IOREPORT, buffer_msg(BUFFER_REQUEST, 1, 0x3_8de6_5000)),
            (EP_IOREPORT, mgmt(IOREPORT_UNKNOWN2, 0)), (EP_OSLOG, oslog_msg(OSLOG_INIT, 0x1000, 0x3_8de6_6000))] {
            iop.borrow_mut().push(ep, msg);
            kit.poll().unwrap();
        }
        assert_eq!(iop.borrow().from_ap.len(), sram_before);
        iop.borrow_mut().push(EP_IOREPORT, mgmt(IOREPORT_UNKNOWN1, 0));
        kit.poll().unwrap();
        assert_eq!(iop.borrow().from_ap.last(), Some(&MboxMsg::new(EP_IOREPORT, mgmt(IOREPORT_UNKNOWN1, 0))));
        // Pre-sent quiesced wake skips duplicate MGMT_IOP_PWR_STATE after EPMAP_LAST and fails fast on crash.
        let qiop = self::iop(12, 12);
        let mut qk: Kit = Rtkit::new(wire(kind, qiop.clone()).0, kind, None, DartIovas::default(), FakeClock::default());
        qk.set_iop_wake_sent();
        for (ep, msg) in [(EP_MGMT, hello(12, 12)), (EP_CRASHLOG, buffer_msg(BUFFER_REQUEST, 4, 0x3_8de6_0000)),
            (EP_CRASHLOG, buffer_msg(BUFFER_REQUEST, 2, 0x3_8de6_0000))] { qiop.borrow_mut().push(ep, msg); }
        assert_eq!((qk.boot(), qk.crashlog_buf()), (Err(RtkitError::Crashed), Some((0x3_8de6_0000, 0x4000))));
        assert!(!qk.trace().contains(&(true, EP_MGMT, pwr_state(MGMT_IOP_PWR_STATE, PWR_ON))));
        assert!(qk.trace().contains(&(true, EP_CRASHLOG, buffer_msg(BUFFER_REQUEST, 4, 0x3_8de6_0000))));
        for (ep, data, mask) in [(EP_SYSLOG, buffer_msg(BUFFER_REQUEST, 1, 0), BUFFER_IOVA_MASK), (EP_OSLOG, oslog_msg(OSLOG_INIT, 4096, 0), OSLOG_IOVA_MASK)] {
            kit.buffers.next = (mask + 1) - 0x1_0000_0000;
            iop.borrow_mut().push(ep, data);
            let before = iop.borrow().from_ap.len();
            assert_eq!(kit.poll(), Err(RtkitError::Buffer(HalError::InvalidArg)));
            assert_eq!(iop.borrow().from_ap.len(), before);
        }
        for _ in 0..40 { iop.borrow_mut().push(EP_DEBUG, 0); }
        while kit.poll().unwrap().is_some() {}
        assert_eq!((kit.trace().len(), kit.trace()[0]), (32, (false, EP_MGMT, queued.data)));
        let mut silent: Kit = Rtkit::new(mmio.clone(), kind, None, DartIovas::default(), FakeClock::default());
        (silent.ap_power, silent.iop_power) = (PWR_QUIESCED, PWR_QUIESCED);
        assert_eq!((silent.quiesce(), mmio.writes().len()), (Err(RtkitError::Timeout), 5));
    }

    #[test]
    fn management_message_encoding() {
        assert_eq!(hello(11, 12), (1 << 52) | (12 << 16) | 11);
        assert_eq!(hello_reply(12), (2 << 52) | (12 << 16) | 12);
        assert_eq!(epmap(1, 0x5, true), (8 << 52) | (1 << 51) | (1 << 32) | 5);
        assert_eq!(epmap_reply(0, false), (8 << 52) | 1, "more-to-come reply");
        assert_eq!(epmap_reply(2, true), (8 << 52) | (1 << 51) | (2 << 32), "final reply echoes LAST and clears MORE");
        assert_eq!(startep(0x20), (5 << 52) | (0x20 << 32) | 2);
        assert_eq!(pwr_state(MGMT_IOP_PWR_STATE, PWR_ON), (6 << 52) | 0x20);
        assert_eq!(buffer_msg(BUFFER_REQUEST, 4, 0x1_0000_4000), (1 << 52) | (4 << 44) | 0x1_0000_4000);
        assert_eq!(oslog_msg(OSLOG_ACK, 0x8000, 0x2000), (3 << 56) | (0x8000 << 36) | 0x2000);
    }

    #[test]
    fn full_boot_handshake_buffers_and_app_endpoint() {
        for kind in [MailboxKind::AscV4, MailboxKind::M3] {
            let iop = iop(10, 14);
            let mut kit = rtkit(kind, &iop);
            kit.boot().expect("the coprocessor boots");
            assert_eq!(kit.state(), BootState::Running);
            assert_eq!(kit.version(), 12, "{kind:?}: the highest version both speak");
            assert_eq!((kit.iop_power(), kit.ap_power()), (PWR_ON, PWR_ON));
            assert!(kit.has_endpoint(SMC_EP) && kit.has_endpoint(0x41) && !kit.has_endpoint(0x21), "{kind:?}: endpoint map over two EPMAP words");

            // The AP's side of the handshake, in order.
            let sent: Vec<MboxMsg> = iop.borrow().from_ap.iter().copied().filter(|m| m.ep == EP_MGMT).collect();
            let expect = [
                hello_reply(12),
                epmap_reply(0, false),
                epmap_reply(1, false),
                epmap_reply(2, true),
                startep(EP_CRASHLOG),
                startep(EP_SYSLOG),
                startep(EP_DEBUG),
                startep(EP_IOREPORT),
                startep(EP_OSLOG),
                pwr_state(MGMT_IOP_PWR_STATE, PWR_ON),
                pwr_state(MGMT_AP_PWR_STATE, PWR_ON),
            ];
            assert_eq!(sent.iter().map(|m| m.data).collect::<Vec<_>>(), expect, "{kind:?}: HELLO -> EPMAP -> STARTEP -> IOP_PWR_STATE -> AP_PWR_STATE");

            // Buffer requests that arrived after IOP power-on are served by the next polls.
            while kit.poll().unwrap().is_some() {}
            let given = kit.buffers().given.clone();
            assert_eq!(given.iter().map(|g| (g.0, g.1)).collect::<Vec<_>>(), [(EP_CRASHLOG, 0x4000), (EP_IOREPORT, 0x2000), (EP_SYSLOG, 0x8000), (EP_OSLOG, 0x8000)], "{kind:?}: DART-backed buffers per request");
            let answered = iop.borrow().buffers.clone();
            assert_eq!(answered, [(EP_CRASHLOG, given[0].2, 4), (EP_IOREPORT, given[1].2, 2), (EP_SYSLOG, given[2].2, 8)], "{kind:?}: each reply names the IOVA and echoes the size");
            assert!(iop.borrow().from_ap.contains(&MboxMsg::new(EP_SYSLOG, mgmt(SYSLOG_LOG, 3))), "{kind:?}: the syslog entry was acknowledged");
            assert!(iop.borrow().from_ap.contains(&MboxMsg::new(EP_OSLOG, oslog_msg(OSLOG_ACK, 0x8000, given[3].2))), "{kind:?}: oslog acknowledged with its IOVA");

            // The application endpoint.
            assert_eq!(kit.send(SMC_EP, 1), Err(RtkitError::NoEndpoint(SMC_EP)), "{kind:?}: an endpoint is started before use");
            kit.start_endpoint(SMC_EP).unwrap();
            assert_eq!(kit.recv(SMC_EP).unwrap(), Some(0x1234_5678_9abc_def0), "{kind:?}: the app message reaches its client");
            kit.send(SMC_EP, 0x42).unwrap();
            assert_eq!(iop.borrow().from_ap.last(), Some(&MboxMsg::new(SMC_EP, 0x42)));
            assert_eq!(kit.start_endpoint(0x21), Err(RtkitError::NoEndpoint(0x21)), "{kind:?}: not in the map");
            assert_eq!(kit.start_endpoint(EP_SYSLOG), Err(RtkitError::NoEndpoint(EP_SYSLOG)), "{kind:?}: system endpoints are not app endpoints");
            kit.stop_endpoint(SMC_EP).unwrap();
            assert!(!kit.is_started(SMC_EP) && iop.borrow().from_ap.last() == Some(&MboxMsg::new(EP_MGMT, stopep(SMC_EP))));

            kit.set_iop_power(PWR_SLEEP).unwrap();
            assert_eq!(kit.iop_power(), PWR_SLEEP);
            assert_eq!(kit.state(), BootState::Off);
        }
    }

    #[test]
    fn version_mismatch_crash_and_silence() {
        let old = iop(4, 9);
        let mut kit = rtkit(MailboxKind::AscV4, &old);
        assert_eq!(kit.boot(), Err(RtkitError::Version { min: 4, max: 9 }), "a coprocessor that speaks only v4..v9 is refused");

        let crashy = iop(11, 11);
        crashy.borrow_mut().crash_after_buffers = true;
        let mut kit = rtkit(MailboxKind::AscV4, &crashy);
        kit.boot().unwrap();
        assert_eq!(kit.version(), 11);
        let mut crash = None;
        while let Some(ev) = kit.poll().unwrap() {
            if let RtkitEvent::Crashed { log_iova } = ev {
                crash = Some(log_iova);
            }
        }
        assert_eq!(crash, Some(kit.buffers().given[0].2), "a second crash-log request is the crash, pointing at its log");
        assert_eq!(kit.state(), BootState::Crashed);
        assert_eq!(kit.quiesce(), Err(RtkitError::Crashed));
        assert_eq!(kit.send(SMC_EP, 0), Err(RtkitError::Crashed));

        let silent = MockMmio::new();
        silent.set(MailboxKind::M3.regs().i2a_control, CONTROL_EMPTY);
        let mut kit: Kit = Rtkit::new(silent, MailboxKind::M3, None, DartIovas::default(), FakeClock::default());
        assert_eq!(kit.boot(), Err(RtkitError::Timeout), "no HELLO times out instead of hanging");
    }
}
