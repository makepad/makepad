//! The DCP's IOMFB RPC link (RTKit endpoint `0x37`): not AFK, but 64-bit mailbox words that
//! point into one `0xc0000`-byte shared buffer.
//!
//! The buffer holds four streams per direction and owner (`0x8000` bytes each) plus a shared
//! variable window; see [`AP_CALLS`]..[`SHARED_VARS`]. A call (`Axxx`, AP->DCP) or callback
//! (`Dxxx`, DCP->AP) is an [`RpcRecord`]: a four-character selector, input and output sizes,
//! then the input and output bytes. The mailbox word names the record's owner, stream, offset
//! and size; the peer answers with an ACK word once the output is written.
//!
//! Calls nest: while the AP waits for an ACK, the DCP calls back into the AP, and those
//! callbacks call into the DCP again. [`DcpLink`] keeps one frame per active call or callback,
//! places every nested record after the records still in flight on the same stream, and keeps
//! servicing the mailbox (and, through [`LinkPort::idle`], the AFK endpoints) while it waits,
//! so neither side blocks the other.
//!
//! Layouts follow `docs/hw-specs/apple-m4-t8132.md` §7. Cost per call: one record copy each way
//! and one mailbox word each way; nesting costs a frame on a small stack.
#![forbid(unsafe_code)]

use alloc::vec::Vec;
use core::fmt;

use crate::dcp::SharedMem;

/// Size of the shared buffer.
pub const SHARED_SIZE: usize = 0xc0000;
/// Size of one stream.
pub const STREAM_SIZE: usize = 0x8000;
/// Streams per region (stream id `uid` `0..=3`).
pub const STREAMS: u8 = 4;
/// AP-owned calls: top-level calls and calls nested in a callback the DCP made on our stream.
pub const AP_CALLS: usize = 0x00000;
/// Calls the AP nests inside a callback on a DCP-owned stream.
pub const DCP_CONTEXT_CALLS: usize = 0x20000;
/// Callbacks on DCP-owned streams.
pub const DCP_CALLBACKS: usize = 0x40000;
/// Callbacks the DCP makes on our stream while one of our calls is in flight.
pub const AP_CONTEXT_CALLBACKS: usize = 0x60000;
/// The pipeline's shared variables.
pub const SHARED_VARS: usize = 0x80000;
/// The announce header at buffer offset 0: heap IOVA, heap size, then the word `4`.
pub const ANNOUNCE_HEADER: usize = 16;
/// The AP's own minimum record alignment, advertised in the class-1 reply.
pub const AP_ALIGN: u16 = 4;

/// `selector`, `input_bytes`, `output_bytes`.
pub const RECORD_HEADER: usize = 12;
/// Output bytes the AP has not written yet are prefilled with this byte.
pub const OUTPUT_FILL: u8 = 0xaa;

/// Link status in bits 63:48 of an ACK.
pub const LINK_OK: u16 = 0;
pub const LINK_ERR: u16 = 1;
pub const LINK_UNSUPPORTED: u16 = 2;
pub const LINK_BAD_ARGUMENT: u16 = 4;

/// Nesting deeper than this is answered with [`LINK_ERR`] instead of recursing: the kernel
/// stack is bounded. The DCP was seen nesting three levels during boot.
pub const MAX_DEPTH: usize = 24;

/// A four-character RPC name (`A413`, `D590`), packed big-endian into a `u32` that travels
/// little-endian (`"A413"` = `0x4134_3133`, wire bytes `33 31 34 41`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Selector(pub u32);

impl Selector {
    pub const fn new(name: &[u8; 4]) -> Self {
        Self(u32::from_be_bytes(*name))
    }
    pub const fn bytes(self) -> [u8; 4] {
        self.0.to_be_bytes()
    }
    /// `D` names a DCP->AP callback, `A` an AP->DCP call.
    pub const fn is_callback(self) -> bool {
        self.bytes()[0] == b'D'
    }
    /// The decimal number after the letter (`D590` -> 590); None if not four ASCII digits.
    pub fn number(self) -> Option<u16> {
        let b = self.bytes();
        b[1..].iter().try_fold(0u16, |n, &c| c.is_ascii_digit().then(|| n * 10 + u16::from(c - b'0')))
    }
}

impl fmt::Debug for Selector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for Selector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.bytes() {
            let c = if b.is_ascii_graphic() { char::from(b) } else { '?' };
            fmt::Write::write_char(f, c)?;
        }
        Ok(())
    }
}

/// A mailbox word, decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Word {
    /// Class 0 from the DCP: its link version.
    PeerVersion(u16),
    /// Class 1 from the DCP: the interface CRC and the record alignment it requires.
    Negotiate { crc: u32, align: u16 },
    /// Class 1 confirmation emitted by t8132 DCP after the AP's class-1 reply.
    NegotiateAck { align: u16 },
    /// Class 2 ACK: the peer finished the innermost record on this stream.
    Ack { owner: bool, fresh: bool, uid: u8, status: u16 },
    /// Class 2 call: a record at `offset` in stream `uid`, `total` bytes long.
    Call { owner: bool, fresh: bool, uid: u8, offset: u16, total: u16 },
    Unknown(u64),
}

const CLASS_ACK: u64 = 0x40;

pub fn decode_word(w: u64) -> Word {
    let (owner, fresh, uid) = (w & 1 << 8 != 0, w & 1 << 9 != 0, ((w >> 10) & 0x3f) as u8);
    match w & 0x3 {
        0 if w & 0xc3 == 0 => Word::PeerVersion((w >> 16) as u16),
        1 if (w & 0xffff) == 0x0101 && (w >> 16) as u32 == 0 => Word::NegotiateAck { align: ((w >> 48) as u16).max(AP_ALIGN) },
        1 => Word::Negotiate { crc: (w >> 16) as u32, align: ((w >> 48) as u16).max(AP_ALIGN) },
        2 if w & 0xc0 == CLASS_ACK && (w >> 16) & 0xffff_ffff == 0 => Word::Ack { owner, fresh, uid, status: (w >> 48) as u16 },
        2 if w & 0xc0 == 0 => Word::Call { owner, fresh, uid, offset: (w >> 16) as u16, total: (w >> 32) as u16 },
        _ => Word::Unknown(w),
    }
}

/// The word announcing a call record.
pub const fn call_word(owner: bool, fresh: bool, uid: u8, offset: u16, total: u16) -> u64 {
    0x02 | (owner as u64) << 8 | (fresh as u64) << 9 | ((uid & 0x3f) as u64) << 10 | (offset as u64) << 16 | (total as u64) << 32
}

/// The ACK for an incoming record: keeps owner, fresh and stream, sets the ACK bit, clears
/// offset and size and carries `status`.
pub const fn reply_word(incoming: u64, status: u16) -> u64 {
    (incoming & 0xff3e) | CLASS_ACK | (status as u64) << 48
}

/// The AP's class-0 announce of the shared buffer.
pub const fn announce_word(shared_iova: u64) -> u64 {
    CLASS_ACK | shared_iova << 16
}

/// The AP's class-1 reply: its own minimum alignment.
pub const fn negotiate_reply() -> u64 {
    0x01 | (AP_ALIGN as u64) << 48
}

/// One record's header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RpcRecord {
    pub selector: Selector,
    pub input_len: u32,
    pub output_len: u32,
}

impl RpcRecord {
    pub const fn total(&self) -> usize {
        RECORD_HEADER + self.input_len as usize + self.output_len as usize
    }

    /// Writes header, input and a `0xaa`-filled output at `at` with fallible staging allocation.
    pub fn try_write(mem: &mut (impl SharedMem + ?Sized), at: usize, selector: Selector, input: &[u8], output_len: usize) -> Result<(), LinkError> {
        let total = RECORD_HEADER.checked_add(input.len()).and_then(|n| n.checked_add(output_len)).ok_or(LinkError::Protocol)?;
        let mut b = Vec::new();
        b.try_reserve_exact(total).map_err(|_| LinkError::Protocol)?;
        b.resize(total, OUTPUT_FILL);
        b[0..4].copy_from_slice(&selector.0.to_le_bytes());
        b[4..8].copy_from_slice(&(input.len() as u32).to_le_bytes());
        b[8..12].copy_from_slice(&(output_len as u32).to_le_bytes());
        b[RECORD_HEADER..RECORD_HEADER + input.len()].copy_from_slice(input);
        mem.write(at, &b);
        Ok(())
    }

    /// Writes header, input and a `0xaa`-filled output at `at`.
    pub fn write(mem: &mut (impl SharedMem + ?Sized), at: usize, selector: Selector, input: &[u8], output_len: usize) {
        Self::try_write(mem, at, selector, input, output_len).expect("RpcRecord allocation");
    }

    pub fn read(mem: &(impl SharedMem + ?Sized), at: usize) -> Self {
        let mut h = [0u8; RECORD_HEADER];
        mem.read(at, &mut h);
        let w = |i: usize| u32::from_le_bytes([h[i], h[i + 1], h[i + 2], h[i + 3]]);
        Self { selector: Selector(w(0)), input_len: w(4), output_len: w(8) }
    }
}

/// Where the record behind an incoming call word lives.
pub const fn callback_region(owner: bool) -> usize {
    if owner { DCP_CALLBACKS } else { AP_CONTEXT_CALLBACKS }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkError {
    /// The mailbox refused the word.
    Send,
    /// No word for longer than the timeout.
    Timeout,
    /// The peer ACKed with a status other than [`LINK_OK`].
    Status(u16),
    /// A record does not fit its stream, or a word does not match the call in flight.
    Protocol,
    /// Called before the handshake finished, or after a failure broke the link.
    NotReady,
}

/// The kernel's side of the link: the mailbox, the shared buffer and what to do while waiting.
pub trait LinkPort: SharedMem {
    fn send(&mut self, w: u64) -> Result<(), LinkError>;
    fn recv(&mut self) -> Option<u64>;
    fn now_ns(&self) -> u64;
    /// Called while waiting for a word: services companion endpoints, then waits briefly.
    fn idle(&mut self);
    /// True if the underlying transport has latched a permanent fault.
    fn faulted(&self) -> bool {
        false
    }
    /// True if `send()` can post a mailbox word now without blocking on a full inbox.
    fn can_send_now(&self) -> bool {
        true
    }
    /// Sets an absolute `now_ns()` deadline for bounded mailbox pumping (`None` clears it).
    fn set_pump_deadline(&mut self, _deadline_ns: Option<u64>) {}
}

/// Handles one DCP callback: fills `output` (prefilled with `0xaa`) and returns a link status.
/// It may make nested calls through `link`.
pub trait Callbacks<P: LinkPort> {
    fn on_callback(&mut self, link: &mut DcpLink<P>, selector: Selector, input: &[u8], output: &mut [u8]) -> u16;
    /// False once the callback handler has latched an unhealthy session or lifecycle fault.
    fn healthy(&self) -> bool {
        true
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinkInfo {
    pub version: Option<u16>,
    pub crc: Option<u32>,
    pub align: u16,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinkStats {
    pub calls: u32,
    pub callbacks: u32,
    /// Words that matched nothing in flight.
    pub stray: u32,
    /// Stray Class-2 ACK words seen outside an active matching call.
    pub stray_acks: u32,
    pub last_stray: u64,
    pub max_depth: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Frame {
    /// One of our records in flight: `[start, end)` within `region` stream `uid`.
    Call { owner: bool, uid: u8, region: usize, start: usize, end: usize },
    /// A DCP callback being handled; nested calls go to the matching stream.
    Callback { owner: bool, uid: u8 },
}

pub struct DcpLink<P: LinkPort> {
    port: P,
    info: LinkInfo,
    ready: bool,
    broken: bool,
    negotiate_ack_pending: bool,
    reject_stray_acks: bool,
    uid: u8,
    timeout_ns: u64,
    max_total_ns: Option<u64>,
    call_deadline_ns: Option<u64>,
    frames: Vec<Frame>,
    pub stats: LinkStats,
}

const fn align_up(n: usize, a: usize) -> usize {
    n.div_ceil(a) * a
}

impl<P: LinkPort> DcpLink<P> {
    /// A link that issues its top-level calls on stream `uid`; `timeout_ns` bounds the silence
    /// tolerated while waiting for one word.
    pub fn new(port: P, uid: u8, timeout_ns: u64) -> Self {
        Self {
            port, info: LinkInfo::default(), ready: false, broken: false, negotiate_ack_pending: false,
            reject_stray_acks: false, uid: uid % (STREAMS - 1).max(1), timeout_ns, max_total_ns: None,
            call_deadline_ns: None, frames: Vec::new(), stats: LinkStats::default(),
        }
    }

    /// Causes any unexpected Class-2 ACK word during ACK waits or idle polling to break the link
    /// (used during safety-critical teardown).
    pub fn set_reject_stray_acks(&mut self, reject: bool) {
        self.reject_stray_acks = reject;
    }

    /// Updates the per-word silence timeout and optional bounded total RPC wait budget.
    pub fn set_wait_budget(&mut self, timeout_ns: u64, max_total_ns: Option<u64>) {
        self.timeout_ns = timeout_ns;
        self.max_total_ns = max_total_ns;
    }

    pub fn port(&self) -> &P {
        &self.port
    }
    pub fn port_mut(&mut self) -> &mut P {
        &mut self.port
    }
    pub fn into_port(self) -> P {
        self.port
    }
    pub fn info(&self) -> LinkInfo {
        self.info
    }
    pub fn is_ready(&self) -> bool {
        self.ready && !self.broken
    }
    /// True once a timeout or protocol failure left a record in flight: the DCP may still
    /// touch the shared buffer, so it must stay mapped.
    pub fn is_broken(&self) -> bool {
        self.broken
    }
    /// Calls and callbacks in flight.
    pub fn depth(&self) -> usize {
        self.frames.len()
    }

    /// True while any AP call or DCP callback frame is still outstanding on the link.
    pub fn has_pending(&self) -> bool {
        !self.frames.is_empty()
    }

    /// Announces the shared buffer (at `shared_iova` in the DCP's DART) and negotiates the
    /// record alignment.
    pub fn start(&mut self, shared_iova: u64) -> Result<LinkInfo, LinkError> {
        let mut header = [0u8; ANNOUNCE_HEADER];
        header[12..16].copy_from_slice(&4u32.to_le_bytes());
        self.port.write(0, &header);
        self.port.send(announce_word(shared_iova))?;
        let start_ns = self.port.now_ns();
        let mut last = start_ns;
        let max_total = self.timeout_ns.saturating_mul(4);
        loop {
            let Some(w) = self.port.recv() else {
                if self.port.faulted() {
                    self.broken = true;
                    return Err(LinkError::Timeout);
                }
                let now = self.port.now_ns();
                if now.wrapping_sub(last) >= self.timeout_ns || now.wrapping_sub(start_ns) >= max_total {
                    self.broken = true;
                    return Err(LinkError::Timeout);
                }
                self.port.idle();
                continue;
            };
            match decode_word(w) {
                Word::PeerVersion(v) => {
                    self.info.version = Some(v);
                    last = self.port.now_ns();
                }
                Word::Negotiate { crc, align } => {
                    self.info.crc = Some(crc);
                    self.info.align = align;
                    self.port.send(negotiate_reply())?;
                    self.ready = true;
                    self.negotiate_ack_pending = true;
                    return Ok(self.info);
                }
                _ => self.stray(w),
            }
            if self.port.now_ns().wrapping_sub(start_ns) >= max_total {
                self.broken = true;
                return Err(LinkError::Timeout);
            }
        }
    }

    fn stray(&mut self, w: u64) {
        self.stats.stray += 1;
        if matches!(decode_word(w), Word::Ack { .. }) {
            self.stats.stray_acks += 1;
        }
        self.stats.last_stray = w;
    }

    fn checked_total(input_len: usize, output_len: usize) -> Result<usize, LinkError> {
        let total = RECORD_HEADER
            .checked_add(input_len)
            .and_then(|n| n.checked_add(output_len))
            .ok_or(LinkError::Protocol)?;
        if total > usize::from(u16::MAX) {
            return Err(LinkError::Protocol);
        }
        Ok(total)
    }

    fn checked_end(offset: usize, total: usize) -> Result<usize, LinkError> {
        let end = offset.checked_add(total).ok_or(LinkError::Protocol)?;
        if end > STREAM_SIZE {
            return Err(LinkError::Protocol);
        }
        Ok(end)
    }

    fn align(&self) -> usize {
        usize::from(self.info.align.max(AP_ALIGN))
    }

    /// Where the next record goes: `(owner, fresh, uid, region, offset)`.
    fn placement(&self) -> (bool, bool, u8, usize, usize) {
        let context = self.frames.iter().rev().find_map(|f| match *f {
            Frame::Callback { owner, uid } => Some((owner, uid)),
            Frame::Call { .. } => None,
        });
        let (owner, fresh, uid, region) = match context {
            None => (false, true, self.uid, AP_CALLS),
            Some((false, uid)) => (false, false, uid, AP_CALLS),
            Some((true, uid)) => (true, false, uid, DCP_CONTEXT_CALLS),
        };
        // Records still in flight on this stream stay untouched: place after the last one.
        let floor = if region == AP_CALLS && uid == 0 { align_up(ANNOUNCE_HEADER, self.align()) } else { 0 };
        let offset = self.frames.iter().rev().find_map(|f| match *f {
            Frame::Call { region: r, uid: u, end, .. } if r == region && u == uid => Some(align_up(end, self.align())),
            _ => None,
        });
        (owner, fresh, uid, region, offset.unwrap_or(floor).max(floor))
    }

    /// Calls `selector` with `input`; returns `output_len` bytes of output. Callbacks that arrive
    /// meanwhile are handled by `cb`, which may call again.
    pub fn call<C: Callbacks<P> + ?Sized>(&mut self, selector: Selector, input: &[u8], output_len: usize, cb: &mut C) -> Result<Vec<u8>, LinkError> {
        if !self.is_ready() {
            return Err(LinkError::NotReady);
        }
        let total = Self::checked_total(input.len(), output_len)?;
        let (owner, fresh, uid, region, offset) = self.placement();
        Self::checked_end(offset, total)?;
        let base = region + usize::from(uid) * STREAM_SIZE;
        RpcRecord::try_write(&mut self.port, base + offset, selector, input, output_len)?;
        let mut posted = false;
        self.finish_call(owner, fresh, uid, region, offset, total, input.len(), output_len, cb, &mut posted)
    }

    /// Like [`Self::call`], but drains pending incoming words up to the send doorbell and checks
    /// `should_send` on each clean pass so pre-send callbacks cannot spoof or stale the new call.
    /// Sets `*posted = true` as soon as the call word has been handed to the mailbox.
    pub fn call_guarded<C: Callbacks<P> + ?Sized>(
        &mut self,
        selector: Selector,
        input: &[u8],
        output_len: usize,
        cb: &mut C,
        should_send: impl FnMut(&mut C) -> bool,
        posted: &mut bool,
    ) -> Result<Vec<u8>, LinkError> {
        let uid = if self.frames.is_empty() {
            // Rotate top-level stream UIDs across 0..STREAMS-1 so consecutive guarded calls vary on
            // the wire and leave stream `STREAMS - 1` exclusively for the terminal teardown call.
            self.uid = (self.uid + 1) % (STREAMS - 1);
            Some(self.uid)
        } else {
            None
        };
        self.call_guarded_inner(selector, input, output_len, uid, cb, should_send, posted)
    }

    /// Guarded call bound to the dedicated terminal stream (`STREAMS - 1`), which no non-terminal
    /// call ever uses, ensuring delayed ACKs from earlier RPCs cannot satisfy terminal shutdown.
    pub fn call_guarded_terminal<C: Callbacks<P> + ?Sized>(
        &mut self,
        selector: Selector,
        input: &[u8],
        output_len: usize,
        cb: &mut C,
        should_send: impl FnMut(&mut C) -> bool,
        posted: &mut bool,
    ) -> Result<Vec<u8>, LinkError> {
        if !self.frames.is_empty() {
            return Err(LinkError::Protocol);
        }
        self.call_guarded_inner(selector, input, output_len, Some(STREAMS - 1), cb, should_send, posted)
    }

    fn call_guarded_inner<C: Callbacks<P> + ?Sized>(
        &mut self,
        selector: Selector,
        input: &[u8],
        output_len: usize,
        top_uid: Option<u8>,
        cb: &mut C,
        mut should_send: impl FnMut(&mut C) -> bool,
        posted: &mut bool,
    ) -> Result<Vec<u8>, LinkError> {
        *posted = false;
        if !self.is_ready() || !cb.healthy() {
            return Err(LinkError::NotReady);
        }
        let total = Self::checked_total(input.len(), output_len)?;
        let prev_uid = self.uid;
        if let Some(u) = top_uid {
            self.uid = u;
        }
        let drain_budget = self.timeout_ns.min(10_000_000);
        let start_ns = self.port.now_ns();
        let drain_deadline = start_ns.wrapping_add(drain_budget);
        let stray_acks_before = self.stats.stray_acks;
        self.port.set_pump_deadline(Some(drain_deadline));
        let ready_to_send = (|| -> Result<(bool, bool, u8, usize, usize), LinkError> {
            loop {
                if !self.service_until(drain_budget, cb, |_| true)? {
                    return Err(LinkError::Timeout);
                }
                if self.stats.stray_acks != stray_acks_before {
                    self.broken = true;
                    return Err(LinkError::Protocol);
                }
                if !should_send(cb) {
                    return Err(LinkError::NotReady);
                }
                if self.port.faulted() || !cb.healthy() {
                    self.broken = true;
                    return Err(LinkError::NotReady);
                }
                if self.port.now_ns().wrapping_sub(start_ns) >= drain_budget {
                    return Err(LinkError::Timeout);
                }
                let (owner, fresh, uid, region, offset) = self.placement();
                Self::checked_end(offset, total)?;
                self.frames.try_reserve(1).map_err(|_| LinkError::Protocol)?;
                let base = region + usize::from(uid) * STREAM_SIZE;
                RpcRecord::try_write(&mut self.port, base + offset, selector, input, output_len)?;
                if let Some(w) = self.port.recv() {
                    match decode_word(w) {
                        Word::Call { .. } => self.dispatch(w, cb)?,
                        Word::NegotiateAck { align } if self.negotiate_ack_pending && align == self.info.align => {
                            self.negotiate_ack_pending = false;
                        }
                        Word::PeerVersion(_) | Word::Negotiate { .. } | Word::NegotiateAck { .. } | Word::Ack { .. } => {
                            self.stray(w);
                            self.broken = true;
                            return Err(LinkError::Protocol);
                        }
                        Word::Unknown(_) => self.stray(w),
                    }
                    if self.port.faulted() || !cb.healthy() {
                        self.broken = true;
                        return Err(LinkError::NotReady);
                    }
                    if self.port.now_ns().wrapping_sub(start_ns) >= drain_budget {
                        self.broken = true;
                        return Err(LinkError::Timeout);
                    }
                    continue;
                }
                if self.port.faulted() || !cb.healthy() {
                    self.broken = true;
                    return Err(LinkError::NotReady);
                }
                if self.port.now_ns().wrapping_sub(start_ns) >= drain_budget {
                    return Err(LinkError::Timeout);
                }
                if !self.port.can_send_now() {
                    self.port.idle();
                    continue;
                }
                return Ok((owner, fresh, uid, region, offset));
            }
        })();
        self.port.set_pump_deadline(self.call_deadline_ns);
        let res = match ready_to_send {
            Ok((owner, fresh, uid, region, offset)) => {
                self.finish_call(owner, fresh, uid, region, offset, total, input.len(), output_len, cb, posted)
            }
            Err(e) => Err(e),
        };
        self.uid = prev_uid.min(STREAMS - 2);
        res
    }

    fn earlier_deadline(a: Option<u64>, b: Option<u64>) -> Option<u64> {
        match (a, b) {
            (Some(x), Some(y)) => Some(if y.wrapping_sub(x) < (1u64 << 63) { x } else { y }),
            (Some(x), None) | (None, Some(x)) => Some(x),
            (None, None) => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_call<C: Callbacks<P> + ?Sized>(
        &mut self,
        owner: bool,
        fresh: bool,
        uid: u8,
        region: usize,
        offset: usize,
        total: usize,
        input_len: usize,
        output_len: usize,
        cb: &mut C,
        posted: &mut bool,
    ) -> Result<Vec<u8>, LinkError> {
        let base = region + usize::from(uid) * STREAM_SIZE;
        self.frames.try_reserve(1).map_err(|_| LinkError::Protocol)?;
        let prev_deadline = self.call_deadline_ns;
        let call_limit = self.max_total_ns.unwrap_or_else(|| self.timeout_ns.saturating_mul(4));
        let budget_deadline = Self::earlier_deadline(prev_deadline, Some(self.port.now_ns().wrapping_add(call_limit)));
        self.call_deadline_ns = budget_deadline;
        if self.max_total_ns.is_some() || prev_deadline.is_some() {
            self.port.set_pump_deadline(budget_deadline);
        }
        self.frames.push(Frame::Call { owner, uid, region, start: offset, end: offset + total });
        self.stats.calls += 1;
        self.stats.max_depth = self.stats.max_depth.max(self.frames.len() as u32);
        if let Err(e) = self.port.send(call_word(owner, fresh, uid, offset as u16, total as u16)) {
            self.frames.pop();
            self.call_deadline_ns = prev_deadline;
            self.port.set_pump_deadline(prev_deadline);
            return Err(e);
        }
        *posted = true;
        let status = match self.wait_ack(owner, fresh, uid, cb) {
            Ok(s) => s,
            Err(e) => {
                // Keep the frame reserved on failure so late DCPLink traffic cannot alias it.
                self.broken = true;
                self.call_deadline_ns = prev_deadline;
                self.port.set_pump_deadline(prev_deadline);
                return Err(e);
            }
        };
        self.frames.pop();
        self.call_deadline_ns = prev_deadline;
        self.port.set_pump_deadline(prev_deadline);
        self.negotiate_ack_pending = false;
        if status != LINK_OK {
            return Err(LinkError::Status(status));
        }
        let mut out = Vec::new();
        out.try_reserve_exact(output_len).map_err(|_| LinkError::Protocol)?;
        out.resize(output_len, 0);
        self.port.read(base + offset + RECORD_HEADER + input_len, &mut out);
        Ok(out)
    }

    fn wait_ack<C: Callbacks<P> + ?Sized>(&mut self, expected_owner: bool, expected_fresh: bool, expected_uid: u8, cb: &mut C) -> Result<u16, LinkError> {
        let start_ns = self.port.now_ns();
        let mut last = start_ns;
        let max_total = self.max_total_ns.unwrap_or_else(|| self.timeout_ns.saturating_mul(4));
        let past_deadline = |now: u64, d: Option<u64>| d.is_some_and(|dl| now.wrapping_sub(dl) < (1u64 << 63));
        loop {
            let Some(w) = self.port.recv() else {
                if self.port.faulted() {
                    self.broken = true;
                    return Err(LinkError::Timeout);
                }
                let now = self.port.now_ns();
                if now.wrapping_sub(last) >= self.timeout_ns || now.wrapping_sub(start_ns) >= max_total || past_deadline(now, self.call_deadline_ns) {
                    // The record stays reserved: the DCP may still answer into it.
                    self.broken = true;
                    return Err(LinkError::Timeout);
                }
                self.port.idle();
                continue;
            };
            match decode_word(w) {
                Word::Ack { owner, fresh, uid, status } if owner == expected_owner && fresh == expected_fresh && uid == expected_uid => {
                    return Ok(status);
                }
                Word::Call { .. } => {
                    self.dispatch(w, cb)?;
                    last = self.port.now_ns();
                }
                Word::NegotiateAck { align } if self.negotiate_ack_pending && align == self.info.align => {
                    self.negotiate_ack_pending = false;
                    last = self.port.now_ns();
                }
                Word::PeerVersion(_) | Word::Negotiate { .. } | Word::NegotiateAck { .. } => {
                    self.stray(w);
                    self.broken = true;
                    return Err(LinkError::Protocol);
                }
                Word::Ack { .. } => {
                    self.stray(w);
                    if self.reject_stray_acks {
                        self.broken = true;
                        return Err(LinkError::Protocol);
                    }
                }
                Word::Unknown(_) => self.stray(w),
            }
            let now = self.port.now_ns();
            if now.wrapping_sub(start_ns) >= max_total || past_deadline(now, self.call_deadline_ns) {
                self.broken = true;
                return Err(LinkError::Timeout);
            }
        }
    }

    fn poll_batch<C: Callbacks<P> + ?Sized>(&mut self, cb: &mut C) -> Result<(usize, usize), LinkError> {
        if !self.is_ready() {
            return Err(LinkError::NotReady);
        }
        let mut words = 0;
        let mut cbs = 0;
        for _ in 0..64 {
            let Some(w) = self.port.recv() else { break };
            words += 1;
            match decode_word(w) {
                Word::Call { .. } => {
                    self.dispatch(w, cb)?;
                    cbs += 1;
                }
                Word::NegotiateAck { align } if self.negotiate_ack_pending && align == self.info.align => {
                    self.negotiate_ack_pending = false;
                }
                Word::PeerVersion(_) | Word::Negotiate { .. } | Word::NegotiateAck { .. } => {
                    self.stray(w);
                    self.broken = true;
                    return Err(LinkError::Protocol);
                }
                Word::Ack { .. } => {
                    self.stray(w);
                    if self.reject_stray_acks {
                        self.broken = true;
                        return Err(LinkError::Protocol);
                    }
                }
                Word::Unknown(_) => self.stray(w),
            }
        }
        if self.port.faulted() {
            self.broken = true;
            return Err(LinkError::Timeout);
        }
        Ok((words, cbs))
    }

    /// Handles up to 64 waiting words (callbacks the DCP makes on its own, such as swap
    /// completions); returns how many callbacks ran.
    pub fn poll<C: Callbacks<P> + ?Sized>(&mut self, cb: &mut C) -> Result<usize, LinkError> {
        self.poll_batch(cb).map(|(_, cbs)| cbs)
    }

    /// Waits up to `ns` for callbacks, checking `done` only when the mailbox has just drained empty.
    pub fn service_until<C: Callbacks<P> + ?Sized>(&mut self, ns: u64, cb: &mut C, mut done: impl FnMut(&C) -> bool) -> Result<bool, LinkError> {
        let start = self.port.now_ns();
        loop {
            let (words, _) = self.poll_batch(cb)?;
            if words < 64 {
                if done(cb) {
                    return Ok(true);
                }
                if self.port.now_ns().wrapping_sub(start) >= ns {
                    return Ok(false);
                }
                self.port.idle();
            } else if self.port.now_ns().wrapping_sub(start) >= ns {
                return Ok(false);
            }
        }
    }

    fn dispatch<C: Callbacks<P> + ?Sized>(&mut self, w: u64, cb: &mut C) -> Result<(), LinkError> {
        let Word::Call { owner, fresh, uid, offset, total } = decode_word(w) else { return Err(LinkError::Protocol) };
        self.stats.callbacks += 1;
        // Validate stream ownership and reuse: AP callbacks require an active AP call on `uid`;
        // DCP callbacks must match `fresh` against whether DCP stream `uid` is already open.
        let context_valid = if owner {
            let active = self.frames.iter().any(|f| matches!(*f, Frame::Callback { owner: true, uid: u } if u == uid));
            if fresh { !active } else { active }
        } else {
            !fresh && self.frames.iter().any(|f| matches!(*f, Frame::Call { owner: false, uid: u, .. } if u == uid))
        };
        let end = usize::from(offset).checked_add(usize::from(total));
        if !context_valid || uid >= STREAMS || end.is_none_or(|e| e > STREAM_SIZE) || usize::from(total) < RECORD_HEADER {
            self.stray(w);
            self.broken = true;
            let _ = self.send_reply(w, LINK_BAD_ARGUMENT);
            return Err(LinkError::Protocol);
        }
        let at = callback_region(owner) + usize::from(uid) * STREAM_SIZE + usize::from(offset);
        let rec = RpcRecord::read(&self.port, at);
        let rec_total = (RECORD_HEADER as u64)
            .checked_add(u64::from(rec.input_len))
            .and_then(|v| v.checked_add(u64::from(rec.output_len)));
        if rec_total != Some(u64::from(total)) {
            self.stray(w);
            self.broken = true;
            let _ = self.send_reply(w, LINK_BAD_ARGUMENT);
            return Err(LinkError::Protocol);
        }
        if self.frames.len() >= MAX_DEPTH {
            self.broken = true;
            let _ = self.send_reply(w, LINK_ERR);
            return Err(LinkError::Protocol);
        }
        let mut input = Vec::new();
        if input.try_reserve_exact(rec.input_len as usize).is_err() {
            self.broken = true;
            let _ = self.send_reply(w, LINK_ERR);
            return Err(LinkError::Protocol);
        }
        input.resize(rec.input_len as usize, 0);
        self.port.read(at + RECORD_HEADER, &mut input);
        let out_at = at + RECORD_HEADER + input.len();
        let mut output = Vec::new();
        if output.try_reserve_exact(rec.output_len as usize).is_err() {
            self.broken = true;
            let _ = self.send_reply(w, LINK_ERR);
            return Err(LinkError::Protocol);
        }
        output.resize(rec.output_len as usize, OUTPUT_FILL);
        self.port.read(out_at, &mut output);
        if self.frames.try_reserve(1).is_err() {
            self.broken = true;
            let _ = self.send_reply(w, LINK_ERR);
            return Err(LinkError::Protocol);
        }
        self.frames.push(Frame::Callback { owner, uid });
        self.stats.max_depth = self.stats.max_depth.max(self.frames.len() as u32);
        let status = cb.on_callback(self, rec.selector, &input, &mut output);
        self.frames.pop();
        if self.broken {
            return Err(LinkError::Timeout);
        }
        self.port.write(out_at, &output);
        self.send_reply(w, status)
    }

    fn send_reply(&mut self, w: u64, status: u16) -> Result<(), LinkError> {
        if let Err(e) = self.port.send(reply_word(w, status)) {
            self.broken = true;
            return Err(e);
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use alloc::collections::VecDeque;
    use alloc::string::String;
    use alloc::vec;
    use alloc::vec::Vec;

    #[test]
    fn selectors_pack_big_endian_and_travel_little_endian() {
        let s = Selector::new(b"A413");
        assert_eq!(s.0, 0x4134_3133);
        assert_eq!(s.0.to_le_bytes(), [0x33, 0x31, 0x34, 0x41]);
        assert_eq!(alloc::format!("{s}"), "A413");
        assert_eq!((s.is_callback(), Selector::new(b"D590").is_callback()), (false, true));
        assert_eq!((Selector::new(b"D590").number(), Selector::new(b"Dxyz").number()), (Some(590), None));
    }

    #[test]
    fn mailbox_word_classes() {
        assert_eq!(decode_word(0x0001_0000), Word::PeerVersion(1));
        let crc = 0x413e_de0c_u64;
        assert_eq!(decode_word(0x01 | crc << 16 | 64 << 48), Word::Negotiate { crc: 0x413e_de0c, align: 64 });
        assert_eq!(decode_word(0x01 | crc << 16), Word::Negotiate { crc: 0x413e_de0c, align: 4 }, "alignment at least 4");
        assert_eq!(announce_word(0x10f_e800_0000), 0x10f_e800_0000 << 16 | 0x40);
        assert_eq!(negotiate_reply(), 0x0004_0000_0000_0001);

        let call = call_word(true, true, 2, 0x1c0, 0x30);
        assert_eq!(call & 0x3ff, 0x302, "class 2, owner, fresh");
        assert_eq!(decode_word(call), Word::Call { owner: true, fresh: true, uid: 2, offset: 0x1c0, total: 0x30 });
        assert_eq!(call_word(false, false, 0, 0x40, 0x10) & 0x3ff, 0x002);
        let reply = reply_word(call, LINK_BAD_ARGUMENT);
        assert_eq!(reply, 0x0004_0000_0000_0b42, "keeps owner, fresh and stream; clears offset and size");
        assert_eq!(decode_word(reply), Word::Ack { owner: true, fresh: true, uid: 2, status: LINK_BAD_ARGUMENT });
        assert_eq!(decode_word(0x42 | 0x40 << 16), Word::Unknown(0x0040_0042), "an ACK carries no offset");
        assert_eq!(decode_word(0x83), Word::Unknown(0x83));
    }

    #[test]
    fn record_layout() {
        let mut mem = Shared(vec![0; 0x100]);
        RpcRecord::write(&mut mem, 0x40, Selector::new(b"A413"), &[1, 0, 0, 0, 2, 0, 0, 0], 4);
        assert_eq!(&mem.0[0x40..0x40 + 24], &[0x33, 0x31, 0x34, 0x41, 8, 0, 0, 0, 4, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 0xaa, 0xaa, 0xaa, 0xaa]);
        let rec = RpcRecord::read(&mem, 0x40);
        assert_eq!((rec.selector, rec.input_len, rec.output_len, rec.total()), (Selector::new(b"A413"), 8, 4, 24), "unrounded total");
    }

    pub(crate) struct Shared(pub Vec<u8>);
    impl SharedMem for Shared {
        fn read(&self, off: usize, dst: &mut [u8]) {
            dst.copy_from_slice(&self.0[off..off + dst.len()]);
        }
        fn write(&mut self, off: usize, src: &[u8]) {
            self.0[off..off + src.len()].copy_from_slice(src);
        }
    }

    /// A scripted DCP: answers each call by running a script of callbacks before its ACK.
    pub(crate) struct FakeDcp {
        pub mem: Vec<u8>,
        pub to_ap: VecDeque<u64>,
        pub sent: Vec<u64>,
        pub now: u64,
        /// For each AP call (by selector): callbacks to make before ACKing, as
        /// `(owner, selector, input, output_len)`.
        pub scripts: Vec<(Selector, Vec<(bool, Selector, Vec<u8>, usize)>)>,
        /// The DCP's responder: output for an AP call.
        pub answer: fn(Selector, &[u8], &mut [u8]),
        /// What the DCP saw: (selector, offset, stream region) of every AP call.
        pub seen: Vec<(Selector, usize, usize)>,
        /// Callback records the DCP is waiting to have ACKed: (word, out offset, out len, selector).
        pub waiting: Vec<(u64, usize, usize, Selector)>,
        pub callback_outputs: Vec<(Selector, Vec<u8>)>,
        pending_calls: Vec<(u64, usize, Selector)>,
        next_cb_offset: [usize; 2],
        pub silent: bool,
        pub fault: bool,
        pub can_send: bool,
        pub pump_deadlines: Vec<Option<u64>>,
    }

    impl FakeDcp {
        pub fn new(answer: fn(Selector, &[u8], &mut [u8])) -> Self {
            Self {
                mem: vec![0; SHARED_SIZE], to_ap: VecDeque::new(), sent: Vec::new(), now: 0, scripts: Vec::new(), answer,
                seen: Vec::new(), waiting: Vec::new(), callback_outputs: Vec::new(), pending_calls: Vec::new(),
                next_cb_offset: [0; 2], silent: false, fault: false, can_send: true, pump_deadlines: Vec::new(),
            }
        }

        fn issue_callback(&mut self, owner: bool, sel: Selector, input: &[u8], out_len: usize) {
            let slot = usize::from(owner);
            let off = self.next_cb_offset[slot];
            let at = callback_region(owner) + off;
            let mut m = Shared(core::mem::take(&mut self.mem));
            RpcRecord::write(&mut m, at, sel, input, out_len);
            self.mem = m.0;
            let total = RECORD_HEADER + input.len() + out_len;
            self.next_cb_offset[slot] = align_up(off + total, 64);
            let w = call_word(owner, owner, 0, off as u16, total as u16);
            self.waiting.push((w, at + RECORD_HEADER + input.len(), out_len, sel));
            self.to_ap.push_back(w);
        }

        fn run_script_or_ack(&mut self) {
            let Some(&(w, at, sel)) = self.pending_calls.last() else { return };
            if let Some(i) = self.scripts.iter().position(|(s, _)| *s == sel) {
                let (_, script) = &mut self.scripts[i];
                if !script.is_empty() {
                    let (owner, cs, input, out_len) = script.remove(0);
                    self.issue_callback(owner, cs, &input, out_len);
                    return;
                }
            }
            self.pending_calls.pop();
            let rec = RpcRecord::read(&Shared(self.mem.clone()), at);
            let n = rec.input_len as usize;
            let input = self.mem[at + RECORD_HEADER..at + RECORD_HEADER + n].to_vec();
            let out_at = at + RECORD_HEADER + input.len();
            let mut out = self.mem[out_at..out_at + rec.output_len as usize].to_vec();
            (self.answer)(sel, &input, &mut out);
            self.mem[out_at..out_at + out.len()].copy_from_slice(&out);
            self.to_ap.push_back(reply_word(w, LINK_OK));
        }
    }

    impl SharedMem for FakeDcp {
        fn read(&self, off: usize, dst: &mut [u8]) {
            dst.copy_from_slice(&self.mem[off..off + dst.len()]);
        }
        fn write(&mut self, off: usize, src: &[u8]) {
            self.mem[off..off + src.len()].copy_from_slice(src);
        }
    }

    impl LinkPort for FakeDcp {
        fn send(&mut self, w: u64) -> Result<(), LinkError> {
            self.sent.push(w);
            if self.silent {
                return Ok(());
            }
            match decode_word(w) {
                Word::Unknown(_) if w & 0xff == 0x40 => self.to_ap.push_back(0x01 | 0x413e_de0c << 16 | 64 << 48),
                Word::Call { owner, uid, offset, .. } => {
                    let region = if owner { DCP_CONTEXT_CALLS } else { AP_CALLS };
                    let at = region + usize::from(uid) * STREAM_SIZE + usize::from(offset);
                    let sel = RpcRecord::read(&Shared(self.mem.clone()), at).selector;
                    self.seen.push((sel, usize::from(offset), region));
                    self.pending_calls.push((w, at, sel));
                    self.run_script_or_ack();
                }
                Word::Ack { .. } => {
                    let Some((cw, out_at, out_len, sel)) = self.waiting.pop() else { return Ok(()) };
                    assert_eq!(w & 0xff3e, cw & 0xff3e, "the ACK names the callback's stream");
                    self.callback_outputs.push((sel, self.mem[out_at..out_at + out_len].to_vec()));
                    let slot = usize::from(cw & 1 << 8 != 0);
                    if self.waiting.iter().all(|(x, _, _, _)| (x & 1 << 8 != 0) != (slot == 1)) {
                        self.next_cb_offset[slot] = 0;
                    }
                    self.run_script_or_ack();
                }
                _ => {}
            }
            Ok(())
        }
        fn recv(&mut self) -> Option<u64> {
            self.to_ap.pop_front()
        }
        fn now_ns(&self) -> u64 {
            self.now
        }
        fn idle(&mut self) {
            self.now += 1_000_000;
        }
        fn faulted(&self) -> bool {
            self.fault
        }
        fn can_send_now(&self) -> bool {
            self.can_send
        }
        fn set_pump_deadline(&mut self, deadline_ns: Option<u64>) {
            self.pump_deadlines.push(deadline_ns);
        }
    }

    /// Records callbacks; on `D121` makes two nested calls, the second of which triggers its
    /// own callback.
    struct Recorder {
        log: Vec<String>,
    }
    impl<P: LinkPort> Callbacks<P> for Recorder {
        fn on_callback(&mut self, link: &mut DcpLink<P>, sel: Selector, input: &[u8], output: &mut [u8]) -> u16 {
            self.log.push(alloc::format!("{sel} in={} depth={}", input.len(), link.depth()));
            if sel == Selector::new(b"D121") {
                let a = link.call(Selector::new(b"A385"), &[1, 0, 0, 0], 4, self).unwrap();
                self.log.push(alloc::format!("A385 -> {}", a[0]));
                let b = link.call(Selector::new(b"A446"), &[], 4, self).unwrap();
                self.log.push(alloc::format!("A446 -> {}", b[0]));
            }
            output.fill(0);
            if let Some(b) = output.first_mut() {
                *b = 1;
            }
            LINK_OK
        }
    }

    fn answer(sel: Selector, _input: &[u8], out: &mut [u8]) {
        out.fill(0);
        match &sel.bytes() {
            b"A401" | b"A385" => out[0] = 1,
            b"A446" => out[0] = 7,
            _ => {}
        }
    }

    #[test]
    fn handshake_announces_the_buffer_and_negotiates_alignment() {
        let mut link = DcpLink::new(FakeDcp::new(answer), 0, 50_000_000);
        assert_eq!(link.call(Selector::new(b"A401"), &[], 4, &mut Recorder { log: Vec::new() }), Err(LinkError::NotReady));
        let info = link.start(0x10f_e800_0000).unwrap();
        assert_eq!(info, LinkInfo { version: None, crc: Some(0x413e_de0c), align: 64 });
        assert_eq!(link.port().sent, [announce_word(0x10f_e800_0000), negotiate_reply()]);
        assert_eq!(&link.port().mem[..16], &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0], "heap 0/0, then 4");
    }

    #[test]
    fn nested_callbacks_and_calls_never_clobber_records_in_flight() {
        let mut dcp = FakeDcp::new(answer);
        // A401 triggers D121 on our own stream; inside it the AP calls A385 and A446, and A446
        // triggers a callback on the DCP's stream before it is ACKed.
        dcp.scripts.push((Selector::new(b"A401"), vec![(false, Selector::new(b"D121"), vec![], 4)]));
        dcp.scripts.push((Selector::new(b"A446"), vec![(true, Selector::new(b"D110"), vec![9; 3], 4)]));
        let mut link = DcpLink::new(dcp, 0, 50_000_000);
        link.start(0x1000_0000).unwrap();
        let mut rec = Recorder { log: Vec::new() };
        let out = link.call(Selector::new(b"A401"), &[], 4, &mut rec).unwrap();
        assert_eq!(out, [1, 0, 0, 0]);
        assert_eq!(rec.log, ["D121 in=0 depth=2", "A385 -> 1", "D110 in=3 depth=4", "A446 -> 7"]);
        let seen = &link.port().seen;
        assert_eq!(seen[0], (Selector::new(b"A401"), 64, AP_CALLS), "the first record sits after the announce header");
        // A401's record spans [64, 64 + 16); nested calls on our stream start at the next 64-byte boundary.
        assert_eq!(seen[1], (Selector::new(b"A385"), 128, AP_CALLS));
        assert_eq!(seen[2], (Selector::new(b"A446"), 128, AP_CALLS), "A385 was ACKed: its slot is free again");
        assert_eq!(link.depth(), 0);
        assert_eq!(link.stats.max_depth, 4);
        let outs = &link.port().callback_outputs;
        assert_eq!(outs.iter().map(|(s, o)| (alloc::format!("{s}"), o[0])).collect::<Vec<_>>(), [("D110".into(), 1), ("D121".into(), 1)]);
        // Calls the AP issued from the DCP-owned callback would go to the DCP-context region.
        let calls: Vec<u64> = link.port().sent.iter().copied().filter(|&w| matches!(decode_word(w), Word::Call { .. })).collect();
        assert_eq!(calls.iter().map(|&w| w & 0x3ff).collect::<Vec<_>>(), [0x202, 0x002, 0x002], "fresh only at top level");
    }

    #[test]
    fn nested_call_from_a_dcp_owned_callback_uses_the_dcp_context_stream() {
        let mut dcp = FakeDcp::new(answer);
        dcp.issue_callback(true, Selector::new(b"D121"), &[], 4);
        let mut link = DcpLink::new(dcp, 0, 50_000_000);
        link.ready = true;
        link.info.align = 64;
        let mut rec = Recorder { log: Vec::new() };
        assert_eq!(link.poll(&mut rec), Ok(1));
        assert_eq!(link.port().seen[0], (Selector::new(b"A385"), 0, DCP_CONTEXT_CALLS));
        let w = link.port().sent.iter().copied().find(|&w| matches!(decode_word(w), Word::Call { .. })).unwrap();
        assert_eq!(w & 0x3ff, 0x102, "owner=DCP, not fresh");
    }

    #[test]
    fn bad_records_are_refused_and_silence_breaks_the_link() {
        let mut dcp = FakeDcp::new(answer);
        dcp.to_ap.push_back(call_word(true, true, 0, 0, 0x40)); // nothing written there: total 12 != 0x40
        let mut link = DcpLink::new(dcp, 0, 5_000_000);
        link.ready = true;
        let mut rec = Recorder { log: Vec::new() };
        assert_eq!(link.poll(&mut rec), Err(LinkError::Protocol));
        assert!(link.is_broken());
        assert_eq!(decode_word(*link.port().sent.last().unwrap()), Word::Ack { owner: true, fresh: true, uid: 0, status: LINK_BAD_ARGUMENT });
        assert!(rec.log.is_empty());
        let mut link_silent = DcpLink::new(FakeDcp::new(answer), 0, 5_000_000);
        link_silent.ready = true;
        link_silent.port_mut().silent = true;
        assert_eq!(link_silent.call(Selector::new(b"A401"), &[], 4, &mut rec), Err(LinkError::Timeout));
        assert!(link_silent.is_broken());
        assert_eq!(link_silent.call(Selector::new(b"A401"), &[], 4, &mut rec), Err(LinkError::NotReady));
        let big = vec![0u8; STREAM_SIZE];
        let mut fresh = DcpLink::new(FakeDcp::new(answer), 0, 5_000_000);
        fresh.ready = true;
        assert_eq!(fresh.call(Selector::new(b"A407"), &big, 4, &mut rec), Err(LinkError::Protocol), "larger than a stream");
    }

    #[test]
    fn mismatched_ack_and_long_callback_bursts_do_not_bypass_limits() {
        let mut dcp = FakeDcp::new(answer);
        dcp.silent = true;
        // Inject ACKs for the wrong stream/uid/freshness; call must ignore them and time out.
        dcp.to_ap.push_back(reply_word(call_word(true, true, 0, 0, 16), LINK_OK));
        dcp.to_ap.push_back(reply_word(call_word(false, false, 0, 0, 16), LINK_OK));
        dcp.to_ap.push_back(reply_word(call_word(false, true, 1, 0, 16), LINK_OK));
        let mut link = DcpLink::new(dcp, 0, 3_000_000);
        link.ready = true;
        let mut rec = Recorder { log: Vec::new() };
        assert_eq!(link.call(Selector::new(b"A401"), &[], 4, &mut rec), Err(LinkError::Timeout));
        assert_eq!(link.stats.stray, 3);

        // Burst of >64 callbacks is bounded to 64 per poll() call and drained across two polls.
        let mut burst = FakeDcp::new(answer);
        for _ in 0..70 {
            burst.issue_callback(true, Selector::new(b"D110"), &[], 4);
        }
        let mut bounded = DcpLink::new(burst, 0, 5_000_000);
        bounded.ready = true;
        let mut rec2 = Recorder { log: Vec::new() };
        assert_eq!(bounded.poll(&mut rec2), Ok(64));
        assert_eq!(bounded.poll(&mut rec2), Ok(6));

        // service_until drains queued callbacks before returning on an already-true predicate.
        let mut eager = FakeDcp::new(answer);
        eager.issue_callback(true, Selector::new(b"D110"), &[], 4);
        let mut eager_link = DcpLink::new(eager, 0, 5_000_000);
        eager_link.ready = true;
        let mut rec3 = Recorder { log: Vec::new() };
        assert_eq!(eager_link.service_until(1_000_000, &mut rec3, |_| true), Ok(true));
        assert_eq!(rec3.log.len(), 1);

        // 64 stray words before a real callback must still be drained past the first batch.
        let mut mixed = FakeDcp::new(answer);
        for i in 0..64u64 {
            mixed.to_ap.push_back(reply_word(call_word(true, true, 0, i as u16 * 4, 16), LINK_OK));
        }
        mixed.issue_callback(true, Selector::new(b"D110"), &[], 4);
        let mut mixed_link = DcpLink::new(mixed, 0, 5_000_000);
        mixed_link.ready = true;
        let mut rec4 = Recorder { log: Vec::new() };
        assert_eq!(mixed_link.service_until(1_000_000, &mut rec4, |_| true), Ok(true));
        assert_eq!(rec4.log.len(), 1);
    }

    #[test]
    fn faulted_port_and_call_guarded_enforce_invariants() {
        let mut dcp = FakeDcp::new(answer);
        dcp.fault = true;
        let mut link = DcpLink::new(dcp, 0, 5_000_000);
        link.ready = true;
        let mut rec = Recorder { log: Vec::new() };
        assert_eq!(link.service_until(1_000_000, &mut rec, |_| true), Err(LinkError::Timeout));
        assert!(link.is_broken());

        let dcp2 = FakeDcp::new(answer);
        let mut link2 = DcpLink::new(dcp2, 0, 5_000_000);
        link2.start(0x1000_0000).unwrap();
        link2.port_mut().issue_callback(true, Selector::new(b"D110"), &[], 4);
        let mut rec2 = Recorder { log: Vec::new() };
        let mut drained_before_send = false;
        let mut posted = false;
        let out = link2.call_guarded(
            Selector::new(b"A401"),
            &[],
            4,
            &mut rec2,
            |r| {
                if !r.log.is_empty() {
                    r.log.clear();
                    drained_before_send = true;
                }
                true
            },
            &mut posted,
        ).unwrap();
        assert!(drained_before_send);
        assert!(posted);
        assert!(rec2.log.is_empty());
        assert_eq!(out, [1, 0, 0, 0]);

        link.broken = true;
        let mut posted2 = true;
        assert_eq!(link.call_guarded(Selector::new(b"A401"), &[], 4, &mut rec2, |_| true, &mut posted2), Err(LinkError::NotReady));
        assert!(!posted2);

        // can_send_now == false causes call_guarded to wait/time out without posting and clears pump_deadline.
        link2.port_mut().pump_deadlines.clear();
        link2.port_mut().can_send = false;
        let mut posted3 = true;
        assert_eq!(link2.call_guarded(Selector::new(b"A401"), &[], 4, &mut rec2, |_| true, &mut posted3), Err(LinkError::Timeout));
        assert!(!posted3);
        assert!(matches!(link2.port().pump_deadlines.as_slice(), [Some(_), None]));

        // Stale AP-context callback (owner=false) outside an active AP call breaks the link without running cb.
        let mut stale_dcp = FakeDcp::new(answer);
        stale_dcp.issue_callback(false, Selector::new(b"D590"), &[1, 0, 0, 0], 0);
        let mut stale_link = DcpLink::new(stale_dcp, 0, 5_000_000);
        stale_link.ready = true;
        let mut stale_rec = Recorder { log: Vec::new() };
        assert_eq!(stale_link.poll(&mut stale_rec), Err(LinkError::Protocol));
        assert!(stale_link.is_broken());
        assert!(stale_rec.log.is_empty());

        // Local rejection at MAX_DEPTH replies LINK_ERR and breaks the link (teardown veto).
        let mut deep_dcp = FakeDcp::new(answer);
        deep_dcp.issue_callback(true, Selector::new(b"D001"), &[], 4);
        let mut deep_link = DcpLink::new(deep_dcp, 0, 5_000_000);
        deep_link.ready = true;
        deep_link.frames.resize(MAX_DEPTH, Frame::Callback { owner: true, uid: 1 });
        let mut deep_rec = Recorder { log: Vec::new() };
        assert_eq!(deep_link.poll(&mut deep_rec), Err(LinkError::Protocol));
        assert!(deep_link.is_broken());
        assert_eq!(decode_word(*deep_link.port().sent.last().unwrap()), Word::Ack { owner: true, fresh: true, uid: 0, status: LINK_ERR });

        // DCP-owned non-fresh callback outside an active DCP stream on that uid is rejected.
        let mut reuse_dcp = FakeDcp::new(answer);
        reuse_dcp.to_ap.push_back(call_word(true, false, 0, 0, 16));
        let mut reuse_link = DcpLink::new(reuse_dcp, 0, 5_000_000);
        reuse_link.ready = true;
        let mut reuse_rec = Recorder { log: Vec::new() };
        assert_eq!(reuse_link.poll(&mut reuse_rec), Err(LinkError::Protocol));
        assert!(reuse_link.is_broken());
        assert!(reuse_rec.log.is_empty());

        // Duplicate fresh DCP-owned callback on an already-open DCP uid is rejected.
        let mut dup_dcp = FakeDcp::new(answer);
        dup_dcp.issue_callback(true, Selector::new(b"D590"), &[1, 0, 0, 0], 0);
        let mut dup_link = DcpLink::new(dup_dcp, 0, 5_000_000);
        dup_link.ready = true;
        dup_link.frames.push(Frame::Callback { owner: true, uid: 0 });
        let mut dup_rec = Recorder { log: Vec::new() };
        assert_eq!(dup_link.poll(&mut dup_rec), Err(LinkError::Protocol));
        assert!(dup_link.is_broken());
        assert!(dup_rec.log.is_empty());

        // Unexpected class-0 / class-1 renegotiation after ready breaks the link; one matching
        // t8132 NegotiateAck immediately after start() is absorbed before the first call completes,
        // and any subsequent NegotiateAck breaks the link.
        for reneg in [0x0002_0000u64, 0x01 | (0x413e_de0c << 16) | (64 << 48)] {
            let mut rlink = DcpLink::new(FakeDcp::new(answer), 0, 5_000_000);
            rlink.start(0x1000_0000).unwrap();
            rlink.port_mut().to_ap.push_back(reneg);
            let mut rrec = Recorder { log: Vec::new() };
            assert_eq!(rlink.poll(&mut rrec), Err(LinkError::Protocol));
            assert!(rlink.is_broken());
        }
        let mut nlink = DcpLink::new(FakeDcp::new(answer), 0, 5_000_000);
        nlink.start(0x1000_0000).unwrap();
        let neg_ack = 0x0040_0000_0000_0101u64;
        assert_eq!(decode_word(neg_ack), Word::NegotiateAck { align: 64 });
        nlink.port_mut().to_ap.push_back(neg_ack);
        let mut nrec = Recorder { log: Vec::new() };
        assert_eq!(nlink.call(Selector::new(b"A401"), &[], 4, &mut nrec).unwrap(), [1, 0, 0, 0]);
        nlink.port_mut().to_ap.push_back(neg_ack);
        assert_eq!(nlink.poll(&mut nrec), Err(LinkError::Protocol));
        assert!(nlink.is_broken());

        // Duplicate queued ACK before call_guarded rejects without posting, and usize::MAX overflows cleanly.
        let mut ack_link = DcpLink::new(FakeDcp::new(answer), 0, 5_000_000);
        ack_link.start(0x1000_0000).unwrap();
        ack_link.port_mut().to_ap.push_back(reply_word(call_word(false, true, 0, 0x40, 16), LINK_OK));
        let mut ack_posted = true;
        assert_eq!(
            ack_link.call_guarded(Selector::new(b"A500"), &[], 0, &mut Recorder { log: Vec::new() }, |_| true, &mut ack_posted),
            Err(LinkError::Protocol)
        );
        assert!(!ack_posted);
        assert!(ack_link.is_broken());

        let mut ov_link = DcpLink::new(FakeDcp::new(answer), 0, 5_000_000);
        ov_link.start(0x1000_0000).unwrap();
        let mut ov_posted = true;
        assert_eq!(ov_link.call(Selector::new(b"A401"), &[], usize::MAX, &mut Recorder { log: Vec::new() }), Err(LinkError::Protocol));
        assert_eq!(
            ov_link.call_guarded(Selector::new(b"A401"), &[], usize::MAX, &mut Recorder { log: Vec::new() }, |_| true, &mut ov_posted),
            Err(LinkError::Protocol)
        );
        assert!(!ov_posted);

        // Existing test call_guarded assertions updated for bool predicate + terminal UID 3 isolation.
        let mut seq_link = DcpLink::new(FakeDcp::new(answer), 0, 5_000_000);
        seq_link.start(0x1000_0000).unwrap();
        seq_link.set_reject_stray_acks(true);
        let mut seq_rec = Recorder { log: Vec::new() };
        let mut posted1 = false;
        let mut posted2 = false;
        let mut seen_uids = Vec::new();
        for _ in 0..4 {
            assert!(seq_link.call_guarded(Selector::new(b"A414"), &[], 8, &mut seq_rec, |_| true, &mut posted1).is_ok());
            seen_uids.push((seq_link.port().sent.last().unwrap() >> 10) & 0x3f);
        }
        assert!(seen_uids.iter().all(|&u| u < u64::from(STREAMS - 1)), "non-terminal guarded calls never touch terminal UID");
        assert!(seq_link.call_guarded_terminal(Selector::new(b"A500"), &[], 0, &mut seq_rec, |_| true, &mut posted2).is_ok());
        assert!(posted1 && posted2);
        let term_uid = (seq_link.port().sent.last().unwrap() >> 10) & 0x3f;
        assert_eq!(term_uid, u64::from(STREAMS - 1));
        // Inject a delayed ACK for an earlier non-terminal UID: poll() rejects it and breaks the link.
        seq_link.port_mut().to_ap.push_back(reply_word(call_word(false, true, seen_uids[0] as u8, 0x40, 16), LINK_OK));
        assert_eq!(seq_link.poll(&mut seq_rec), Err(LinkError::Protocol));
        assert!(seq_link.is_broken());

        // Returning false from should_send cancels call_guarded before posting any mailbox word.
        let mut cancel_link = DcpLink::new(FakeDcp::new(answer), 0, 5_000_000);
        cancel_link.start(0x1000_0000).unwrap();
        let sent_before = cancel_link.port().sent.len();
        let mut cancel_posted = true;
        assert_eq!(
            cancel_link.call_guarded(Selector::new(b"A408"), &[], 12, &mut seq_rec, |_| false, &mut cancel_posted),
            Err(LinkError::NotReady)
        );
        assert!(!cancel_posted);
        assert_eq!(cancel_link.port().sent.len(), sent_before);
    }
}
