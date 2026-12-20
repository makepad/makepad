//! The Display Coprocessor (`apple,dcp`): its AFK ring-buffer endpoints and EPIC framing.
//!
//! DCP is an RTKit coprocessor (booted by `apple_rtkit`). Each of its services (display
//! power, modes, DisplayPort) sits on an RTKit application endpoint that speaks *AFK*: the AP
//! gives the coprocessor one shared buffer, the coprocessor carves two rings out of it (one per
//! direction), and 64-bit endpoint messages only move ring pointers. Every ring entry is a
//! queue entry (QE: magic `"IOP "`, size, channel, type) holding an *EPIC* message (an EPIC
//! header and a sub-header with category, type and tag, then the payload).
//!
//! This module is the AP's side of that contract, host-tested against a scripted coprocessor:
//! [`AfkEndpoint`] runs the handshake (INIT, GETBUF, INIT_TX / INIT_RX, START) and moves EPIC
//! messages through the rings; [`DisplayOp`] / [`DisplayMode`] are MakepadOS's encoding of the
//! display power and mode requests carried in them.
//!
//! Cost: a message is one ring copy and one 64-bit endpoint message; draining the receive ring
//! is O(bytes queued).
#![forbid(unsafe_code)]

use alloc::collections::VecDeque;
use alloc::vec;
use alloc::vec::Vec;
use makepad_os_core::hal::HalError;

/// RTKit application endpoints of DCP's AFK services.
pub const EP_SYSTEM: u8 = 0x20;
pub const EP_DCPEXPERT: u8 = 0x22;
pub const EP_DPTX: u8 = 0x2a;
/// The IOMFB RPC link: not AFK (see [`crate::dcplink`]).
pub const EP_DCPLINK: u8 = 0x37;

/// Endpoint message type, bits 63:48.
pub const MSG_TYPE_SHIFT: u32 = 48;
pub const AFK_INIT: u16 = 0x80;
pub const AFK_INIT_VERSION: u64 = 0x100;
pub const AFK_INIT_ACK: u16 = 0xa0;
/// GETBUF: the coprocessor asks for the shared buffer, size in 0x40-byte blocks in bits 31:16.
pub const AFK_GETBUF: u16 = 0x89;
/// GETBUF_ACK: the buffer's IOVA in bits 47:0.
pub const AFK_GETBUF_ACK: u16 = 0xa1;
/// INIT_TX / INIT_RX describe the AP's transmit and receive rings respectively.
/// Both encode a block offset in bits 47:32 and a block count in bits 31:16.
pub const AFK_INIT_TX: u16 = 0x8a;
pub const AFK_INIT_RX: u16 = 0x8b;
pub const AFK_START: u16 = 0xa3;
pub const AFK_START_ACK: u16 = 0x86;
/// Both SEND and RECV from the IOP notify a non-empty receive ring.
pub const AFK_SEND: u16 = 0xa2;
pub const AFK_RECV: u16 = 0x85;
pub const AFK_SHUTDOWN: u16 = 0xc0;
pub const AFK_SHUTDOWN_ACK: u16 = 0xc1;

pub const BLOCK: usize = 0x40;
/// Ring header: buffer size, flags, read pointer and write pointer, each on its own 64-byte line.
pub const RING_BUFSZ: usize = 0x00;
pub const RING_FLAGS: usize = 0x04;
pub const RING_FLAGS_CLASSIC_QE: u32 = 0x0007_0000;
pub const RING_RPTR: usize = 0x40;
pub const RING_WPTR: usize = 0x80;
pub const RING_HEADER: usize = 0xc0;
/// QE: magic, payload size, channel, type; then the payload. QEs start on 64-byte blocks.
pub const QE_MAGIC: u32 = u32::from_le_bytes(*b"IOP ");
pub const QE_HEADER: usize = 16;
pub const QE_NOTIFY: u32 = 0;
pub const QE_COMMAND: u32 = 3;
pub const QE_REPLY: u32 = 4;
pub const QE_NOTIFY_ACK: u32 = 8;

/// EPIC header (16 bytes) and sub-header (24 bytes).
pub const EPIC_HEADER: usize = 16;
pub const EPIC_SUB_HEADER: usize = 24;
pub const EPIC_VERSION: u8 = 2;
pub const EPIC_SUB_VERSION: u8 = 4;
pub const CAT_REPORT: u8 = 0x00;
pub const CAT_NOTIFY: u8 = 0x10;
pub const CAT_REPLY: u8 = 0x20;
pub const CAT_COMMAND: u8 = 0x30;
/// A notification announcing a service on a channel; the payload starts with its name.
pub const EPIC_TYPE_ANNOUNCE: u16 = 0x30;
/// AFKEPV2 report type byte at offset 16 inside a v2 packet announcing a service name at 24..56.
pub const AFK_V2_PUBLISH_REPORT: u8 = 0x11;
/// AFKEPV2 internal control opcodes (channel 0, 4-byte LE payload at offset 8).
pub const AFK_V2_OP_AP_READY: u32 = 4;
pub const AFK_V2_OP_INIT_DONE: u8 = 5;

/// Decodes an AFKEPV2 `PublishReport` packet (`[seq, flags, ch:u16, len:u32, ts:u64, 0x11, ..., name[32]]`).
pub fn decode_v2_publish(payload: &[u8]) -> Option<(u32, Vec<u8>)> {
    if payload.len() < 56 { return None; }
    let ch = u16::from_le_bytes([payload[2], payload[3]]);
    let body_len = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
    if ch == 0 || body_len != payload.len() - 8 || payload[16] != AFK_V2_PUBLISH_REPORT { return None; }
    let raw_name = &payload[24..56];
    let end = raw_name.iter().position(|&c| c == 0).unwrap_or(raw_name.len());
    if end == 0 || !raw_name[..end].iter().all(|&c| (0x20..=0x7e).contains(&c)) { return None; }
    let mut name = Vec::new();
    name.try_reserve_exact(end).ok()?;
    name.extend_from_slice(&raw_name[..end]);
    Some((u32::from(ch), name))
}

/// Returns `Some(op)` for an AFKEPV2 channel-0 internal control packet.
pub fn decode_v2_internal(payload: &[u8]) -> Option<u8> {
    if payload.len() != 12 { return None; }
    let ch = u16::from_le_bytes([payload[2], payload[3]]);
    let body_len = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
    (ch == 0 && body_len == 4).then_some(payload[8])
}

pub const fn msg(ty: u16, payload: u64) -> u64 {
    (ty as u64) << MSG_TYPE_SHIFT | (payload & ((1 << MSG_TYPE_SHIFT) - 1))
}
pub const fn msg_type(m: u64) -> u16 {
    (m >> MSG_TYPE_SHIFT) as u16
}
pub const fn ring_msg(ty: u16, offset_blocks: u16, size_blocks: u16) -> u64 {
    msg(ty, (offset_blocks as u64) << 32 | (size_blocks as u64) << 16)
}

const fn align_to(n: usize, align: usize) -> usize {
    (n + align - 1) & !(align - 1)
}

/// The shared buffer, as the AP sees it.
pub trait SharedMem {
    fn read(&self, off: usize, dst: &mut [u8]);
    fn write(&mut self, off: usize, src: &[u8]);
    fn r32(&self, off: usize) -> u32 {
        let mut b = [0u8; 4];
        self.read(off, &mut b);
        u32::from_le_bytes(b)
    }
    fn w32(&mut self, off: usize, v: u32) {
        self.write(off, &v.to_le_bytes())
    }
}

/// One AFK endpoint of the DCP (an RTKit application endpoint) and its shared buffer.
pub trait AfkLink: SharedMem {
    fn send(&mut self, m: u64) -> Result<(), HalError>;
    fn recv(&mut self) -> Option<u64>;
    /// Allocates the shared buffer (mapped in DCP's DART) and returns its IOVA.
    fn alloc_shared(&mut self, bytes: usize) -> Result<u64, HalError>;
    /// Relinquishes the endpoint's buffer on SHUTDOWN_ACK or endpoint destruction. A link
    /// dropped before ACK must quiesce the device or retain memory still accessible to DMA.
    fn release_shared(&mut self) {}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfkError {
    Link(HalError),
    /// No room in the ring now; retry after the other side read.
    RingFull,
    /// A QE without the magic, or one that runs past its ring.
    Corrupt,
    /// A ring outside the shared buffer, or a message before the handshake finished.
    Protocol,
}

/// A ring inside the shared buffer: `base` is its header's offset, `size` the whole region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ring {
    pub base: usize,
    pub size: usize,
}

/// One queue entry read from a ring.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Qe {
    pub channel: u32,
    pub ty: u32,
    pub payload: Vec<u8>,
}

impl Ring {
    pub const fn capacity(&self) -> usize {
        self.size - RING_HEADER
    }

    /// Detects the ring's cache-line stride (`0x40` or `0x80` on M4) from its header `bufsz`.
    pub fn stride_and_cap(&self, mem: &impl SharedMem) -> Result<(usize, usize), AfkError> {
        let bufsz = mem.r32(self.base + RING_BUFSZ) as usize;
        let hdr = self.size.checked_sub(bufsz).ok_or(AfkError::Corrupt)?;
        let stride = hdr / 3;
        if (hdr == 3 * BLOCK || hdr == 3 * 0x80) && bufsz <= 0x1_0000 && bufsz >= 2 * stride && bufsz % stride == 0 {
            Ok((stride, bufsz))
        } else {
            Err(AfkError::Corrupt)
        }
    }

    pub fn header_words(&self, mem: &impl SharedMem) -> [u32; 4] {
        let stride = self.stride_and_cap(mem).map_or(BLOCK, |(s, _)| s);
        [
            mem.r32(self.base + RING_BUFSZ),
            mem.r32(self.base + RING_FLAGS),
            mem.r32(self.base + stride),
            mem.r32(self.base + 2 * stride),
        ]
    }

    /// Writes the header of a fresh 64-byte-stride ring (the side that owns the ring does this).
    pub fn init(&self, mem: &mut impl SharedMem) {
        mem.w32(self.base + RING_BUFSZ, self.capacity() as u32);
        mem.w32(self.base + RING_RPTR, 0);
        mem.w32(self.base + RING_WPTR, 0);
    }

    /// Appends a QE; returns the new write pointer. A QE that does not fit before the end
    /// leaves a QE header there (so the reader knows) and starts again at 0.
    pub fn push(&self, mem: &mut impl SharedMem, channel: u32, ty: u32, payload: &[u8]) -> Result<u32, AfkError> {
        let (stride, cap) = self.stride_and_cap(mem)?;
        let need = align_to(QE_HEADER + payload.len(), stride);
        let (rptr, wptr) = (mem.r32(self.base + stride) as usize, mem.r32(self.base + 2 * stride) as usize);
        if rptr >= cap || wptr >= cap || rptr % stride != 0 || wptr % stride != 0 {
            return Err(AfkError::Corrupt);
        }
        let used = (wptr + cap - rptr) % cap;
        let free = (cap - used).checked_sub(stride).ok_or(AfkError::RingFull)?; // one block stays empty: full and empty differ
        let wraps = wptr + need > cap;
        let cost = if wraps { cap - wptr + need } else { need };
        if need > cap - stride || cost > free {
            return Err(AfkError::RingFull);
        }
        let header = |size: usize| {
            let mut h = [0u8; QE_HEADER];
            h[0..4].copy_from_slice(&QE_MAGIC.to_le_bytes());
            h[4..8].copy_from_slice(&(size as u32).to_le_bytes());
            h[8..12].copy_from_slice(&channel.to_le_bytes());
            h[12..16].copy_from_slice(&ty.to_le_bytes());
            h
        };
        let data = self.base + 3 * stride;
        let at = if wraps {
            if cap - wptr >= QE_HEADER {
                mem.write(data + wptr, &header(payload.len()));
            }
            0
        } else {
            wptr
        };
        mem.write(data + at, &header(payload.len()));
        mem.write(data + at + QE_HEADER, payload);
        let new_wptr = ((at + need) % cap) as u32;
        mem.w32(self.base + 2 * stride, new_wptr);
        Ok(new_wptr)
    }

    /// Appends a flags-aware QE (supporting 64B and 128B M4 ring strides) and returns
    /// `(old_wptr, new_wptr, rptr)` for the `AFK_RECV` (`0x85`) doorbell (§6.1).
    pub fn push_v2(&self, mem: &mut impl SharedMem, payload: &[u8]) -> Result<(u32, u32, u32), AfkError> {
        let (stride, cap) = self.stride_and_cap(mem)?;
        let need = align_to(QE_HEADER + payload.len(), stride);
        let flags = mem.r32(self.base + RING_FLAGS);
        let classic = (flags & 0xffff_0000) == RING_FLAGS_CLASSIC_QE;
        let (rptr, wptr) = (mem.r32(self.base + stride) as usize, mem.r32(self.base + 2 * stride) as usize);
        if rptr >= cap || wptr >= cap || rptr % stride != 0 || wptr % stride != 0 { return Err(AfkError::Corrupt); }
        let used = (wptr + cap - rptr) % cap;
        let free = (cap - used).checked_sub(stride).ok_or(AfkError::RingFull)?;
        let wraps = wptr + need > cap;
        let cost = if wraps { cap - wptr + need } else { need };
        if need > cap - stride || cost > free { return Err(AfkError::RingFull); }
        let header = |size: usize| {
            let mut h = [0u8; QE_HEADER];
            if classic {
                h[0..4].copy_from_slice(&QE_MAGIC.to_le_bytes());
                h[4..8].copy_from_slice(&(size as u32).to_le_bytes());
            } else {
                h[0..4].copy_from_slice(&(size as u32).to_le_bytes());
                h[12..16].copy_from_slice(&QE_MAGIC.to_le_bytes());
            }
            h
        };
        let data = self.base + 3 * stride;
        let at = if wraps {
            if cap - wptr >= QE_HEADER { mem.write(data + wptr, &header(payload.len())); }
            0
        } else {
            wptr
        };
        mem.write(data + at, &header(payload.len()));
        mem.write(data + at + QE_HEADER, payload);
        let new_wptr = ((at + need) % cap) as u32;
        mem.w32(self.base + 2 * stride, new_wptr);
        Ok((wptr as u32, new_wptr, rptr as u32))
    }

    /// Takes the next QE, if any, and advances the read pointer.
    pub fn pop(&self, mem: &mut impl SharedMem) -> Result<Option<Qe>, AfkError> {
        let (stride, _) = self.stride_and_cap(mem)?;
        let wptr = mem.r32(self.base + 2 * stride);
        self.pop_until(mem, wptr)
    }

    fn pop_until(&self, mem: &mut impl SharedMem, published: u32) -> Result<Option<Qe>, AfkError> {
        let (stride, cap) = self.stride_and_cap(mem)?;
        let mut rptr = mem.r32(self.base + stride) as usize;
        let wptr = published as usize;
        if rptr >= cap || wptr >= cap || rptr % stride != 0 || wptr % stride != 0 {
            return Err(AfkError::Corrupt);
        }
        if rptr == wptr {
            return Ok(None);
        }
        let read_header = |mem: &mut dyn FnMut(usize, &mut [u8]), at: usize| {
            let mut h = [0u8; QE_HEADER];
            mem(at, &mut h);
            let w = |i: usize| u32::from_le_bytes([h[i], h[i + 1], h[i + 2], h[i + 3]]);
            let (w0, w1, w2, w3) = (w(0), w(4), w(8), w(12));
            if w0 == QE_MAGIC { (QE_MAGIC, w1 as usize, w2, w3) }
            else if w3 == QE_MAGIC { (QE_MAGIC, w0 as usize, w1, w2) }
            else { (w0, w1 as usize, w2, w3) }
        };
        let data = self.base + 3 * stride;
        let mut rd = |at: usize, dst: &mut [u8]| mem.read(data + at, dst);
        let mut h = if cap - rptr >= QE_HEADER { read_header(&mut rd, rptr) } else { (QE_MAGIC, cap, 0, 0) };
        if h.0 != QE_MAGIC {
            return Err(AfkError::Corrupt);
        }
        if h.1 > (cap - rptr).saturating_sub(QE_HEADER) || cap - rptr < QE_HEADER {
            if wptr >= rptr || wptr < QE_HEADER { return Err(AfkError::Corrupt); }
            rptr = 0;
            h = read_header(&mut rd, 0);
        }
        // Only consume blocks committed by the producer. This also guarantees forward
        // progress when the payload is opaque and the drain cannot validate EPIC framing.
        let available = if wptr >= rptr { wptr - rptr } else { cap - rptr };
        if h.0 != QE_MAGIC || available < QE_HEADER || h.1 > available - QE_HEADER {
            return Err(AfkError::Corrupt);
        }
        let need = align_to(QE_HEADER + h.1, stride);
        if need > available { return Err(AfkError::Corrupt); }
        let mut payload = Vec::new();
        payload.try_reserve_exact(h.1).map_err(|_| AfkError::Link(HalError::NoSpace))?;
        payload.resize(h.1, 0);
        rd(rptr + QE_HEADER, &mut payload);
        let next = (rptr + need) % cap;
        mem.w32(self.base + stride, next as u32);
        Ok(Some(Qe { channel: h.2, ty: h.3, payload }))
    }
}

/// One EPIC message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Epic {
    pub seq: u16,
    pub category: u8,
    pub ty: u16,
    pub tag: u16,
    pub payload: Vec<u8>,
}

/// EPIC fields at known offsets, including the firmware's actual version bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawEpic {
    pub version: u8,
    pub seq: u16,
    pub sub_version: u8,
    pub category: u8,
    pub ty: u16,
    pub tag: u16,
    pub payload: Vec<u8>,
}

impl RawEpic {
    fn known_version(&self) -> bool { self.version == EPIC_VERSION && self.sub_version == EPIC_SUB_VERSION }
    fn into_epic(self) -> Epic {
        Epic { seq: self.seq, category: self.category, ty: self.ty, tag: self.tag, payload: self.payload }
    }
}

impl Epic {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = vec![0u8; EPIC_HEADER + EPIC_SUB_HEADER + self.payload.len()];
        b[0] = EPIC_VERSION;
        b[1..3].copy_from_slice(&self.seq.to_le_bytes());
        let s = EPIC_HEADER;
        b[s..s + 4].copy_from_slice(&(self.payload.len() as u32).to_le_bytes());
        b[s + 4] = EPIC_SUB_VERSION;
        b[s + 5] = self.category;
        b[s + 6..s + 8].copy_from_slice(&self.ty.to_le_bytes());
        b[s + 16..s + 18].copy_from_slice(&self.tag.to_le_bytes());
        b[EPIC_HEADER + EPIC_SUB_HEADER..].copy_from_slice(&self.payload);
        b
    }

    pub fn decode(b: &[u8]) -> Result<Self, AfkError> {
        Self::decode_lenient(b).filter(RawEpic::known_version).map(RawEpic::into_epic).ok_or(AfkError::Corrupt)
    }

    pub fn decode_lenient(b: &[u8]) -> Option<RawEpic> {
        let s = EPIC_HEADER;
        let body = b.get(EPIC_HEADER + EPIC_SUB_HEADER..)?;
        let len = u32::from_le_bytes(b[s..s + 4].try_into().ok()?) as usize;
        let slice = body.get(..len)?;
        let mut payload = Vec::new();
        payload.try_reserve_exact(slice.len()).ok()?;
        payload.extend_from_slice(slice);
        Some(RawEpic {
            version: b[0],
            seq: u16::from_le_bytes([b[1], b[2]]),
            sub_version: b[s + 4],
            category: b[s + 5],
            ty: u16::from_le_bytes([b[s + 6], b[s + 7]]),
            tag: u16::from_le_bytes([b[s + 16], b[s + 17]]),
            payload,
        })
    }
}

/// MakepadOS's display requests on the DCP service channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayOp {
    SetPower(bool),
    GetMode,
}

pub const OP_SET_POWER: u16 = 0x0001;
pub const OP_GET_MODE: u16 = 0x0002;

impl DisplayOp {
    pub fn encode(self, seq: u16, tag: u16) -> Epic {
        let (ty, payload) = match self {
            DisplayOp::SetPower(on) => (OP_SET_POWER, vec![u8::from(on), 0, 0, 0]),
            DisplayOp::GetMode => (OP_GET_MODE, vec![]),
        };
        Epic { seq, category: CAT_COMMAND, ty, tag, payload }
    }
}

/// The answer to `GetMode`: width, height, refresh in mHz and the pixel format's fourcc.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    pub refresh_mhz: u32,
    pub format: u32,
}

impl DisplayMode {
    pub fn encode(&self) -> Vec<u8> {
        [self.width, self.height, self.refresh_mhz, self.format].iter().flat_map(|w| w.to_le_bytes()).collect()
    }
    pub fn decode(b: &[u8]) -> Option<Self> {
        if b.len() < 16 {
            return None;
        }
        let w = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        Some(Self { width: w(0), height: w(4), refresh_mhz: w(8), format: w(12) })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfkState {
    Off,
    WaitGetbuf,
    WaitRings,
    WaitStartAck,
    Ready,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AfkEvent {
    Handshake,
    Unknown(u64),
    Ready,
    /// A service announced itself on `channel`.
    Service { channel: u32, name: Vec<u8> },
    /// Entries arrived and wait in `take` or `take_raw`.
    Messages(usize),
    Stopped,
}

pub struct AfkEndpoint<L: AfkLink> {
    link: L,
    state: AfkState,
    shared: Option<(u64, usize)>,
    rx: Option<Ring>,
    tx: Option<Ring>,
    seq: u16,
    tag: u16,
    inbox: VecDeque<(u32, Epic)>,
    raw_inbox: VecDeque<Qe>,
    services: VecDeque<AfkEvent>,
    more_rx: bool,
    /// AFKEPV2 framing: every entry goes to `take_raw` undecoded (see [`crate::epic::parse`]).
    v2: bool,
    shutting_down: bool,
}

impl<L: AfkLink> AfkEndpoint<L> {
    pub fn new(link: L) -> Self {
        Self { link, state: AfkState::Off, shared: None, rx: None, tx: None, seq: 0, tag: 0,
            inbox: VecDeque::new(), raw_inbox: VecDeque::new(), services: VecDeque::new(), more_rx: false, v2: false, shutting_down: false }
    }
    /// Selects AFKEPV2 framing (see [`crate::epic`]) for received entries.
    pub fn set_v2(&mut self, v2: bool) {
        self.v2 = v2;
    }
    pub fn state(&self) -> AfkState {
        self.state
    }
    pub fn link(&self) -> &L {
        &self.link
    }
    pub fn link_mut(&mut self) -> &mut L {
        &mut self.link
    }
    pub fn shared(&self) -> Option<(u64, usize)> {
        self.shared
    }
    pub fn rings(&self) -> (Option<Ring>, Option<Ring>) { (self.tx, self.rx) }

    /// Starts the handshake (the RTKit endpoint is already started).
    pub fn start(&mut self) -> Result<(), AfkError> {
        self.shutting_down = false;
        self.link.send(msg(AFK_INIT, AFK_INIT_VERSION)).map_err(AfkError::Link)?;
        self.state = AfkState::WaitGetbuf;
        Ok(())
    }

    fn ring(&self, m: u64) -> Result<Ring, AfkError> {
        let (_, len) = self.shared.ok_or(AfkError::Protocol)?;
        let ring = Ring { base: ((m >> 32) & 0xffff) as usize * BLOCK, size: ((m >> 16) & 0xffff) as usize * BLOCK };
        // Doorbells encode data-area offsets in 16 bits (data capacity <= 64 KiB, plus 3 header blocks).
        if ring.size <= RING_HEADER + BLOCK || ring.size > 0x1_0000 + 3 * 0x80 || ring.base + ring.size > len {
            return Err(AfkError::Protocol);
        }
        Ok(ring)
    }

    /// Handles at most one endpoint message.
    pub fn poll(&mut self) -> Result<Option<AfkEvent>, AfkError> {
        if let Some(service) = self.services.pop_front() { return Ok(Some(service)); }
        let Some(m) = self.link.recv() else {
            return if self.more_rx { self.drain().map(Some) } else { Ok(None) };
        };
        let ev = match msg_type(m) {
            AFK_INIT_ACK | AFK_GETBUF | AFK_INIT_TX | AFK_INIT_RX | AFK_START_ACK if self.shutting_down => {
                // Reject lifecycle reinitialization while awaiting AFK_SHUTDOWN_ACK so a later
                // 0xc1 cannot release the still-owned shared buffer handle.
                self.shutting_down = false;
                return Err(AfkError::Protocol);
            }
            AFK_INIT_ACK => {
                if self.state != AfkState::WaitGetbuf {
                    return Err(AfkError::Protocol);
                }
                AfkEvent::Handshake
            }
            AFK_GETBUF => {
                if self.state != AfkState::WaitGetbuf || self.shared.is_some() {
                    return Err(AfkError::Protocol);
                }
                let bytes = ((m >> 16) & 0xffff) as usize * BLOCK;
                let iova = self.link.alloc_shared(bytes).map_err(AfkError::Link)?;
                self.shared = Some((iova, bytes));
                self.link.send(msg(AFK_GETBUF_ACK, iova)).map_err(AfkError::Link)?;
                self.state = AfkState::WaitRings;
                AfkEvent::Handshake
            }
            AFK_INIT_TX | AFK_INIT_RX => {
                if self.state != AfkState::WaitRings || self.shared.is_none() {
                    return Err(AfkError::Protocol);
                }
                let ring = self.ring(m)?;
                let is_tx = msg_type(m) == AFK_INIT_TX;
                if (is_tx && self.tx.is_some()) || (!is_tx && self.rx.is_some()) {
                    return Err(AfkError::Protocol);
                }
                let other = if is_tx { self.rx } else { self.tx };
                if let Some(o) = other {
                    let overlaps = ring.base < o.base + o.size && o.base < ring.base + ring.size;
                    if overlaps {
                        return Err(AfkError::Protocol);
                    }
                }
                if is_tx {
                    self.tx = Some(ring);
                } else {
                    self.rx = Some(ring);
                }
                if self.rx.is_some() && self.tx.is_some() {
                    self.link.send(msg(AFK_START, 0)).map_err(AfkError::Link)?;
                    self.state = AfkState::WaitStartAck;
                }
                AfkEvent::Handshake
            }
            AFK_START_ACK => {
                if self.state != AfkState::WaitStartAck {
                    return Err(AfkError::Protocol);
                }
                self.state = AfkState::Ready;
                AfkEvent::Ready
            }
            AFK_RECV | AFK_SEND => {
                if self.state != AfkState::Ready {
                    return Err(AfkError::Protocol);
                }
                return self.drain().map(Some);
            }
            AFK_SHUTDOWN_ACK => {
                if !self.shutting_down {
                    return Err(AfkError::Protocol);
                }
                // Account for any QEs published after the last RX poll before releasing the ring.
                for _ in 0..2 {
                    let _ = self.drain_rx()?;
                    if !self.more_rx {
                        break;
                    }
                }
                if let Some(ring) = self.rx {
                    let (stride, cap) = ring.stride_and_cap(&self.link)?;
                    let rptr = self.link.r32(ring.base + stride) as usize;
                    let wptr = self.link.r32(ring.base + 2 * stride) as usize;
                    if rptr >= cap || wptr >= cap || rptr % stride != 0 || wptr % stride != 0 || rptr != wptr {
                        return Err(AfkError::Corrupt);
                    }
                }
                self.shutting_down = false;
                self.release_shared();
                self.state = AfkState::Off;
                AfkEvent::Stopped
            }
            _ => AfkEvent::Unknown(m),
        };
        Ok(Some(ev))
    }

    /// Multiple service announcements can share a single mailbox notification.
    fn drain(&mut self) -> Result<AfkEvent, AfkError> {
        let ring = self.rx.ok_or(AfkError::Protocol)?;
        let mut n = 0;
        // A continually publishing IOP must give the caller a turn to check its deadline.
        // Finish this batch at the observed write pointer, even if another batch arrives.
        self.more_rx = false;
        let (stride, cap) = ring.stride_and_cap(&self.link)?;
        let published = self.link.r32(ring.base + 2 * stride);
        let budget = (cap / stride).max(1);
        let mut popped = 0;
        while popped < budget {
            self.raw_inbox.try_reserve(1).map_err(|_| AfkError::Link(HalError::NoSpace))?;
            if !self.v2 {
                self.services.try_reserve(1).map_err(|_| AfkError::Link(HalError::NoSpace))?;
                self.inbox.try_reserve(1).map_err(|_| AfkError::Link(HalError::NoSpace))?;
            }
            let Some(qe) = ring.pop_until(&mut self.link, published)? else { break };
            popped += 1;
            // In AFKEPV2 mode the caller parses publishes and envelopes itself (it needs tokens).
            // Never let legacy decoding absorb a packet that looks like an out-of-line V2 IPC.
            if !self.v2 && !crate::epic::is_out_of_line(&qe.payload) {
                if let Some((ch, name)) = decode_v2_publish(&qe.payload) {
                    self.services.push_back(AfkEvent::Service { channel: ch, name });
                    continue;
                }
                if let Some(raw) = Epic::decode_lenient(&qe.payload) {
                    let announce = matches!(raw.category, CAT_REPORT | CAT_NOTIFY) && raw.ty == EPIC_TYPE_ANNOUNCE;
                    let first_service = announce && self.services.is_empty();
                    if announce {
                        let end = raw.payload.iter().position(|&c| c == 0).unwrap_or(raw.payload.len());
                        let mut name = Vec::new();
                        name.try_reserve_exact(end).map_err(|_| AfkError::Link(HalError::NoSpace))?;
                        name.extend_from_slice(&raw.payload[..end]);
                        self.services.push_back(AfkEvent::Service { channel: qe.channel, name });
                    }
                    if raw.known_version() {
                        if !first_service {
                            self.inbox.push_back((qe.channel, raw.into_epic()));
                            n += 1;
                        }
                        continue;
                    }
                }
            }
            self.raw_inbox.push_back(qe);
            n += 1;
        }
        self.more_rx = self.link.r32(ring.base + stride) != published || self.link.r32(ring.base + 2 * stride) != published;
        Ok(self.services.pop_front().unwrap_or(AfkEvent::Messages(n)))
    }

    /// Sends an AFKEPV2 channel-0 control packet (`op`, e.g. `4` = AP ready; `body_len` 4).
    pub fn send_v2_internal(&mut self, op: u32) -> Result<(), AfkError> {
        let mut pkt = crate::epic::try_encode_control(0, op).ok_or(AfkError::Link(HalError::NoSpace))?;
        self.send_v2_slice(&mut pkt)
    }

    /// Sends one AFKEPV2 packet: stamps byte 0 with the next sequence number, queues it and
    /// rings the doorbell (`0x85`: old write pointer, new write pointer, read pointer).
    pub fn send_v2(&mut self, mut pkt: Vec<u8>) -> Result<(), AfkError> {
        self.send_v2_slice(&mut pkt)
    }

    /// Mutable-slice form of [`Self::send_v2`] so queued retries do not clone payloads.
    pub fn send_v2_slice(&mut self, pkt: &mut [u8]) -> Result<(), AfkError> {
        if self.state != AfkState::Ready || pkt.is_empty() { return Err(AfkError::Protocol); }
        let ring = self.tx.ok_or(AfkError::Protocol)?;
        let (_, cap) = ring.stride_and_cap(&self.link)?;
        if cap > 0x1_0000 { return Err(AfkError::Protocol); }
        pkt[0] = self.seq as u8;
        let (old_wptr, new_wptr, rptr) = ring.push_v2(&mut self.link, pkt)?;
        self.seq = self.seq.wrapping_add(1);
        let payload = ((u64::from(rptr) & 0xffff) << 32) | ((u64::from(new_wptr) & 0xffff) << 16) | (u64::from(old_wptr) & 0xffff);
        self.link.send(msg(AFK_RECV, payload)).map_err(AfkError::Link)
    }

    /// Drains any QEs currently present in the RX ring even without a new mailbox doorbell.
    pub fn drain_rx(&mut self) -> Result<Option<AfkEvent>, AfkError> {
        let Some(ring) = self.rx else { return Ok(None) };
        let (stride, cap) = ring.stride_and_cap(&self.link)?;
        let rptr = self.link.r32(ring.base + stride) as usize;
        let wptr = self.link.r32(ring.base + 2 * stride) as usize;
        if rptr >= cap || wptr >= cap || rptr % stride != 0 || wptr % stride != 0 {
            return Err(AfkError::Corrupt);
        }
        if rptr == wptr { return Ok(None); }
        self.drain().map(Some)
    }

    /// Sends an EPIC message of QE type `qe_type` on `channel`.
    pub fn send(&mut self, channel: u32, qe_type: u32, epic: &Epic) -> Result<(), AfkError> {
        if self.state != AfkState::Ready {
            return Err(AfkError::Protocol);
        }
        let ring = self.tx.ok_or(AfkError::Protocol)?;
        let wptr = ring.push(&mut self.link, channel, qe_type, &epic.encode())?;
        self.link.send(msg(AFK_SEND, u64::from(wptr))).map_err(AfkError::Link)
    }

    /// Sends a display request as a command; returns its tag (the reply carries it).
    pub fn display(&mut self, channel: u32, op: DisplayOp) -> Result<u16, AfkError> {
        let (seq, tag) = (self.seq, self.tag);
        self.send(channel, QE_COMMAND, &op.encode(seq, tag))?;
        self.seq = self.seq.wrapping_add(1);
        self.tag = self.tag.wrapping_add(1);
        Ok(tag)
    }

    /// The oldest received EPIC message and its channel.
    pub fn take(&mut self) -> Option<(u32, Epic)> {
        self.inbox.pop_front()
    }

    /// The original channel, QE type and all payload bytes, including any unknown headers.
    pub fn take_raw(&mut self) -> Option<Qe> { self.raw_inbox.pop_front() }

    fn release_shared(&mut self) {
        self.more_rx = false;
        self.rx = None;
        self.tx = None;
        if self.shared.take().is_some() { self.link.release_shared(); }
    }

    pub fn shutdown(&mut self) -> Result<(), AfkError> {
        self.shutting_down = true;
        if let Err(e) = self.link.send(msg(AFK_SHUTDOWN, 0)) {
            self.shutting_down = false;
            return Err(AfkError::Link(e));
        }
        Ok(())
    }
}

impl<L: AfkLink> Drop for AfkEndpoint<L> {
    fn drop(&mut self) { self.release_shared(); }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Mem(Vec<u8>);

    impl SharedMem for Mem {
        fn read(&self, off: usize, dst: &mut [u8]) {
            dst.copy_from_slice(&self.0[off..off + dst.len()]);
        }
        fn write(&mut self, off: usize, src: &[u8]) {
            self.0[off..off + src.len()].copy_from_slice(src);
        }
    }

    #[test]
    fn ring_push_pop_wraps_and_detects_corruption() {
        let mut mem = Mem(vec![0; 0x400]);
        let ring = Ring { base: 0x40, size: 0x3c0 }; // 0x300 bytes of data: 12 blocks
        ring.init(&mut mem);
        assert_eq!(mem.r32(0x40), 0x300, "bufsz is the data capacity");
        assert_eq!(ring.pop(&mut mem), Ok(None));
        let mut expect = VecDeque::new();
        for i in 0..40u32 {
            let payload = vec![i as u8; (i as usize * 13) % 150 + 1];
            match ring.push(&mut mem, i % 3, QE_COMMAND, &payload) {
                Ok(_) => expect.push_back((i % 3, payload)),
                Err(AfkError::RingFull) => {
                    let (ch, p) = expect.pop_front().expect("only a ring with entries is full");
                    assert_eq!(ring.pop(&mut mem).unwrap().map(|q| (q.channel, q.payload)), Some((ch, p)));
                    let _ = ring.push(&mut mem, i % 3, QE_COMMAND, &payload).map(|_| expect.push_back((i % 3, payload)));
                }
                Err(e) => panic!("push {i}: {e:?}"),
            }
        }
        while let Some(q) = ring.pop(&mut mem).unwrap() {
            assert_eq!(Some((q.channel, q.payload)), expect.pop_front(), "FIFO order across wraps");
        }
        assert!(expect.is_empty());
        assert_eq!(ring.push(&mut mem, 0, 0, &[0; 0x300]), Err(AfkError::RingFull), "larger than the ring");

        ring.push(&mut mem, 1, QE_NOTIFY, b"x").unwrap();
        let rptr = mem.r32(0x40 + RING_RPTR) as usize;
        mem.0[0x40 + RING_HEADER + rptr] ^= 0xff;
        assert_eq!(ring.pop(&mut mem), Err(AfkError::Corrupt), "a QE without its magic");

        ring.init(&mut mem);
        ring.push(&mut mem, 1, QE_NOTIFY, &[0; BLOCK]).unwrap();
        mem.w32(ring.base + RING_WPTR, BLOCK as u32);
        assert_eq!(ring.pop(&mut mem), Err(AfkError::Corrupt), "only the first of two QE blocks was published");
        assert_eq!(mem.r32(ring.base + RING_RPTR), 0);
    }

    #[test]
    fn epic_and_display_framing() {
        let e = DisplayOp::SetPower(true).encode(7, 0x55);
        let b = e.encode();
        assert_eq!(b.len(), EPIC_HEADER + EPIC_SUB_HEADER + 4);
        assert_eq!((b[0], b[EPIC_HEADER + 4], b[EPIC_HEADER + 5]), (EPIC_VERSION, EPIC_SUB_VERSION, CAT_COMMAND));
        assert_eq!(u16::from_le_bytes([b[EPIC_HEADER + 16], b[EPIC_HEADER + 17]]), 0x55, "tag at sub-header offset 16");
        assert_eq!(Epic::decode(&b), Ok(e));
        assert_eq!(Epic::decode(&b[..20]), Err(AfkError::Corrupt), "short");
        let mut bad = b.clone();
        bad[EPIC_HEADER] = 200;
        assert_eq!(Epic::decode(&bad), Err(AfkError::Corrupt), "length past the end");
        let mode = DisplayMode { width: 3024, height: 1964, refresh_mhz: 120_000, format: u32::from_le_bytes(*b"l10r") };
        assert_eq!(DisplayMode::decode(&mode.encode()), Some(mode));
        assert_eq!(msg(AFK_GETBUF, 0x100 << 16), 0x0089_0000_0100_0000);
        assert_eq!(ring_msg(AFK_INIT_TX, 0x10, 0x80), 0x008a_0010_0080_0000);
    }

    /// A scripted DCP endpoint: it owns the shared buffer's rings once the AP gave it.
    #[derive(Default)]
    struct Dcp {
        mem: Vec<u8>,
        to_ap: VecDeque<u64>,
        from_ap: Vec<u64>,
        iop_tx: Option<Ring>,
        iop_rx: Option<Ring>,
        publish_during_drain: Option<Qe>,
        commands: Vec<Epic>,
        releases: alloc::rc::Rc<core::cell::Cell<usize>>,
    }

    const SHARED_IOVA: u64 = 0x5_0000_0000;

    impl SharedMem for Dcp {
        fn read(&self, off: usize, dst: &mut [u8]) {
            dst.copy_from_slice(&self.mem[off..off + dst.len()]);
        }
        fn write(&mut self, off: usize, src: &[u8]) {
            self.mem[off..off + src.len()].copy_from_slice(src);
            if let Some(ring) = self.iop_tx.filter(|r| r.base + RING_RPTR == off) {
                if let Some(qe) = self.publish_during_drain.take() {
                    ring.push(self, qe.channel, qe.ty, &qe.payload).unwrap();
                }
            }
        }
    }

    impl Dcp {
        fn iop_push(&mut self, channel: u32, ty: u32, e: &Epic) {
            let ring = self.iop_tx.unwrap();
            let wptr = ring.push(self, channel, ty, &e.encode()).unwrap();
            self.to_ap.push_back(msg(AFK_RECV, u64::from(wptr)));
        }
    }

    impl AfkLink for Dcp {
        fn send(&mut self, m: u64) -> Result<(), HalError> {
            self.from_ap.push(m);
            match msg_type(m) {
                AFK_INIT => {
                    assert_eq!(m, 0x0080_0000_0000_0100);
                    self.to_ap.push_back(msg(AFK_INIT_ACK, 0));
                    self.to_ap.push_back(msg(AFK_GETBUF, 0x100 << 16));
                }
                AFK_GETBUF_ACK => {
                    assert_eq!(m & 0xffff_ffff_ffff, SHARED_IOVA, "the AP answers with the buffer's IOVA");
                    let (tx, rx) = (Ring { base: 0, size: 0x80 * BLOCK }, Ring { base: 0x80 * BLOCK, size: 0x80 * BLOCK });
                    tx.init(self);
                    rx.init(self);
                    self.iop_rx = Some(tx);
                    self.iop_tx = Some(rx);
                    self.to_ap.push_back(0x008a_0000_0080_0000);
                    self.to_ap.push_back(0x008b_0080_0080_0000);
                }
                AFK_START => {
                    self.to_ap.push_back(msg(AFK_START_ACK, 0));
                    let mut name = b"dcpav-service-epic".to_vec();
                    name.resize(32, 0);
                    self.iop_push(9, QE_NOTIFY, &Epic { seq: 0, category: CAT_NOTIFY, ty: EPIC_TYPE_ANNOUNCE, tag: 0, payload: name });
                }
                AFK_SEND => {
                    let ring = self.iop_rx.unwrap();
                    assert_eq!(m as u32, self.r32(ring.base + RING_WPTR), "SEND carries the ring's write pointer");
                    while let Some(qe) = ring.pop(self).unwrap() {
                        let cmd = Epic::decode(&qe.payload).unwrap();
                        if cmd.ty == OP_GET_MODE {
                            let mode = DisplayMode { width: 3456, height: 2234, refresh_mhz: 120_000, format: u32::from_le_bytes(*b"l10r") };
                            self.iop_push(qe.channel, QE_REPLY, &Epic { seq: cmd.seq, category: CAT_REPLY, ty: OP_GET_MODE, tag: cmd.tag, payload: mode.encode() });
                        }
                        self.commands.push(cmd);
                    }
                }
                AFK_SHUTDOWN => self.to_ap.push_back(msg(AFK_SHUTDOWN_ACK, 0)),
                _ => {}
            }
            Ok(())
        }
        fn recv(&mut self) -> Option<u64> {
            self.to_ap.pop_front()
        }
        fn release_shared(&mut self) {
            self.releases.set(self.releases.get() + 1);
            self.mem.clear();
        }
        fn alloc_shared(&mut self, bytes: usize) -> Result<u64, HalError> {
            self.mem = vec![0; bytes];
            Ok(SHARED_IOVA)
        }
    }

    #[test]
    fn dcp_afk_handshake_and_display_requests() {
        let mut ep = AfkEndpoint::new(Dcp::default());
        assert_eq!(ep.display(9, DisplayOp::GetMode), Err(AfkError::Protocol), "nothing is sent before the handshake");
        ep.start().unwrap();
        let mut events = Vec::new();
        while let Some(ev) = ep.poll().unwrap() {
            events.push(ev);
        }
        assert_eq!(ep.state(), AfkState::Ready);
        assert_eq!(ep.rings(), (ep.link().iop_rx, ep.link().iop_tx));
        assert_eq!(ep.shared(), Some((SHARED_IOVA, 0x4000)), "GETBUF of 0x100 blocks = 16 KiB");
        assert!(events.contains(&AfkEvent::Ready));
        assert!(events.contains(&AfkEvent::Service { channel: 9, name: b"dcpav-service-epic".to_vec() }), "the announcement names the service and its channel: {events:?}");
        let order: Vec<u16> = ep.link().from_ap.iter().map(|&m| msg_type(m)).collect();
        assert_eq!(order, [AFK_INIT, AFK_GETBUF_ACK, AFK_START], "INIT -> GETBUF_ACK -> START");

        ep.display(9, DisplayOp::SetPower(true)).unwrap();
        let tag = ep.display(9, DisplayOp::GetMode).unwrap();
        assert_eq!(ep.link().commands.iter().map(|c| (c.category, c.ty)).collect::<Vec<_>>(), [(CAT_COMMAND, OP_SET_POWER), (CAT_COMMAND, OP_GET_MODE)]);
        assert_eq!(ep.link().commands[0].payload, [1, 0, 0, 0], "power on");
        assert_eq!(ep.poll().unwrap(), Some(AfkEvent::Messages(1)));
        let (channel, reply) = ep.take().unwrap();
        assert_eq!((channel, reply.category, reply.tag), (9, CAT_REPLY, tag), "the reply comes back on the channel with the command's tag");
        assert_eq!(DisplayMode::decode(&reply.payload).map(|m| (m.width, m.height, m.refresh_mhz)), Some((3456, 2234, 120_000)));
        let releases = ep.link().releases.clone();
        ep.shutdown().unwrap();
        assert_eq!(releases.get(), 0, "the DCP can use shared memory until its ACK");
        assert_eq!(ep.poll().unwrap(), Some(AfkEvent::Stopped));
        assert_eq!(ep.shared(), None);
        drop(ep);
        assert_eq!(releases.get(), 1, "ACK followed by drop releases exactly once");
    }

    #[test]
    fn unknown_mailbox_and_raw_entries_survive_discovery() {
        let mut ep = AfkEndpoint::new(Dcp::default());
        ep.start().unwrap();
        while ep.poll().unwrap().is_some() {}
        let unknown = msg(0xd1, 0xabcd_1234_5678);
        ep.link_mut().to_ap.push_back(unknown);
        assert_eq!(ep.poll(), Ok(Some(AfkEvent::Unknown(unknown))));

        let reply = DisplayOp::GetMode.encode(3, 5);
        let mut announce = Epic { category: CAT_REPORT, ty: EPIC_TYPE_ANNOUNCE, payload: b"service-name\0".to_vec(), ..reply.clone() }.encode();
        announce[0] = 3;
        announce[EPIC_HEADER + 4] = 9;
        announce.extend([0xf1, 0xf2]); // unknown trailer is outside the declared EPIC body
        assert_eq!(Epic::decode(&announce), Err(AfkError::Corrupt));
        let raw = Epic::decode_lenient(&announce).unwrap();
        assert_eq!((raw.version, raw.sub_version, raw.seq, raw.tag), (3, 9, 3, 5));
        let ring = ep.link().iop_tx.unwrap();
        ring.push(ep.link_mut(), 7, QE_NOTIFY, &[0xde, 0xad]).unwrap();
        ring.push(ep.link_mut(), 8, QE_NOTIFY, &announce).unwrap();
        ring.push(ep.link_mut(), 9, QE_REPLY, &reply.encode()).unwrap();
        let next = Epic { category: CAT_NOTIFY, ty: EPIC_TYPE_ANNOUNCE, payload: b"another\0".to_vec(), ..reply.clone() };
        ring.push(ep.link_mut(), 10, QE_NOTIFY, &next.encode()).unwrap();
        ep.link_mut().to_ap.push_back(msg(AFK_SEND, 0));
        assert_eq!(ep.poll(), Ok(Some(AfkEvent::Service { channel: 8, name: b"service-name".to_vec() })));
        assert_eq!(ep.take_raw(), Some(Qe { channel: 7, ty: QE_NOTIFY, payload: vec![0xde, 0xad] }));
        assert_eq!(ep.take_raw(), Some(Qe { channel: 8, ty: QE_NOTIFY, payload: announce }));
        assert_eq!(ep.take(), Some((9, reply)));
        assert_eq!(ep.poll(), Ok(Some(AfkEvent::Service { channel: 10, name: b"another".to_vec() })));
        assert_eq!(ep.take(), Some((10, next)));
        ring.push(ep.link_mut(), 11, QE_NOTIFY, &[1]).unwrap();
        let later = Qe { channel: 12, ty: QE_NOTIFY, payload: vec![2] };
        ep.link_mut().publish_during_drain = Some(later.clone());
        ep.link_mut().to_ap.push_back(msg(AFK_RECV, 0));
        assert_eq!(ep.poll(), Ok(Some(AfkEvent::Messages(1))), "stop at the published pointer");
        assert_eq!(ep.take_raw().unwrap().channel, 11);
        assert_eq!(ep.poll(), Ok(Some(AfkEvent::Messages(1))), "resume without a second doorbell");
        assert_eq!(ep.take_raw(), Some(later));
        let releases = ep.link().releases.clone();
        drop(ep);
        assert_eq!(releases.get(), 1);
    }

    #[test]
    fn m4_128b_ring_and_v2_publish_round_trip() {
        let mut dcp = Dcp::default();
        dcp.mem = vec![0; 0x8000];
        let (tx, rx) = (Ring { base: 0, size: 0x4000 }, Ring { base: 0x4000, size: 0x4000 });
        for r in [tx, rx] {
            dcp.w32(r.base + RING_BUFSZ, 0x3e80);
            dcp.w32(r.base + RING_FLAGS, RING_FLAGS_CLASSIC_QE | 6);
        }
        assert_eq!(tx.stride_and_cap(&dcp), Ok((0x80, 0x3e80)));
        assert_eq!(tx.header_words(&dcp), [0x3e80, 0x0007_0006, 0, 0]);
        let mut ep = AfkEndpoint::new(dcp);
        ep.shared = Some((SHARED_IOVA, 0x8000));
        ep.tx = Some(tx);
        ep.rx = Some(rx);
        ep.state = AfkState::Ready;
        ep.send_v2_internal(AFK_V2_OP_AP_READY).unwrap();
        assert_eq!(ep.link().from_ap, [msg(AFK_RECV, 0x0000_0080_0000)]);
        assert_eq!(ep.link().r32(tx.base + 0x100), 0x80, "128B-stride wptr at +0x100");
        assert_eq!(ep.link().r32(tx.base + 0x180), QE_MAGIC);
        assert_eq!(ep.link().r32(tx.base + 0x180 + QE_HEADER + 4), 4, "control body_len is 4");
        assert_eq!(ep.link().r32(tx.base + 0x180 + QE_HEADER + 8), AFK_V2_OP_AP_READY);
        ep.set_v2(true);
        let cmd = crate::epic::encode_command(0, &crate::epic::Command { channel: 3, token: 0, correlation: 1, cmd: 8, flags: 8, payload: &[0; 0x20] });
        ep.send_v2(cmd.clone()).unwrap();
        assert_eq!(ep.link().from_ap[1], msg(AFK_RECV, 0x0000_0180_0080), "old wptr 0x80, new 0x180, rptr 0");
        let mut sent = vec![0u8; cmd.len()];
        ep.link().read(tx.base + 0x180 + 0x80 + QE_HEADER, &mut sent);
        assert_eq!((sent[0], &sent[1..]), (1, &cmd[1..]), "the second packet carries sequence 1");

        let mut pub_pkt = vec![0u8; 56];
        pub_pkt[2..4].copy_from_slice(&9u16.to_le_bytes());
        pub_pkt[4..8].copy_from_slice(&48u32.to_le_bytes());
        pub_pkt[16] = AFK_V2_PUBLISH_REPORT;
        let name = b"dispextE:dcpdptx-port-epic:0";
        pub_pkt[24..24 + name.len()].copy_from_slice(name);
        let mut done_pkt = [0u8; 12];
        done_pkt[4..8].copy_from_slice(&4u32.to_le_bytes());
        done_pkt[8] = AFK_V2_OP_INIT_DONE;
        rx.push_v2(ep.link_mut(), &pub_pkt).unwrap();
        rx.push_v2(ep.link_mut(), &done_pkt).unwrap();
        // A v2 command whose bytes would also pass as an EPIC v1 header stays raw in v2 mode.
        let mut tricky = crate::epic::encode_report(2, 9, 0, 0, &[0; 0x20]);
        tricky[EPIC_HEADER + 4] = EPIC_SUB_VERSION;
        rx.push_v2(ep.link_mut(), &tricky).unwrap();
        assert_eq!(ep.drain_rx(), Ok(Some(AfkEvent::Messages(3))));
        let publish = ep.take_raw().expect("publish queued raw in v2 mode");
        assert_eq!(crate::epic::parse(&publish.payload), Ok(crate::epic::Packet::Publish { channel: 9, token: 0, name: name.to_vec() }));
        let done = ep.take_raw().expect("INIT_DONE queued as raw QE");
        assert_eq!(decode_v2_internal(&done.payload), Some(AFK_V2_OP_INIT_DONE));
        assert_eq!(ep.take_raw().map(|q| q.payload), Some(tricky));
        assert_eq!(ep.take(), None);
        assert_eq!(ep.drain_rx(), Ok(None));
        assert_eq!(ep.link().r32(rx.base + 0x80), 0x200, "128B-stride rptr at +0x80 after 0x80 + 0x80 + 0x100");
    }

    #[test]
    fn unsolicited_shutdown_ack_is_rejected_without_releasing_shared() {
        let mut ep = AfkEndpoint::new(Dcp::default());
        ep.start().unwrap();
        while ep.poll().unwrap().is_some() {}
        assert_eq!(ep.state(), AfkState::Ready);
        let releases = ep.link().releases.clone();
        ep.link_mut().to_ap.push_back(msg(AFK_SHUTDOWN_ACK, 0));
        assert_eq!(ep.poll(), Err(AfkError::Protocol));
        assert_eq!(ep.state(), AfkState::Ready);
        assert!(ep.shared().is_some());
        assert_eq!(releases.get(), 0);
        drop(ep);
        assert_eq!(releases.get(), 1);

        // A 64 KiB data area + 3*0x80 header fits 16-bit doorbell pointers; larger sizes fail.
        let mut big = AfkEndpoint::new(Dcp::default());
        big.shared = Some((SHARED_IOVA, 0x2_0000));
        let max_blocks = ((0x1_0000 + 3 * 0x80) / BLOCK) as u16;
        assert!(big.ring(ring_msg(AFK_INIT_TX, 0, max_blocks)).is_ok());
        assert_eq!(big.ring(ring_msg(AFK_INIT_TX, 0, max_blocks + 1)), Err(AfkError::Protocol));

        // Out-of-range or unaligned equal RX pointers must return Corrupt instead of Ok(None).
        let mut bad_rx = Dcp::default();
        bad_rx.mem = vec![0; 0x4000];
        let r = Ring { base: 0, size: 0x4000 };
        r.init(&mut bad_rx);
        bad_rx.w32(r.base + RING_RPTR, 0x20);
        bad_rx.w32(r.base + RING_WPTR, 0x20);
        let mut bad_ep = AfkEndpoint::new(bad_rx);
        bad_ep.rx = Some(r);
        assert_eq!(bad_ep.drain_rx(), Err(AfkError::Corrupt));

        // A 64-byte-stride RX ring claiming data capacity above 64 KiB must fail validation too.
        let mut big_rx = Dcp::default();
        big_rx.mem = vec![0; 0x1_0000 + 3 * 0x80];
        let over_r = Ring { base: 0, size: 0x1_0000 + 3 * 0x80 };
        big_rx.w32(over_r.base + RING_BUFSZ, (0x1_0000 + 3 * BLOCK) as u32);
        big_rx.w32(over_r.base + RING_FLAGS, RING_FLAGS_CLASSIC_QE);
        let mut over_ep = AfkEndpoint::new(big_rx);
        over_ep.rx = Some(over_r);
        assert_eq!(over_ep.drain_rx(), Err(AfkError::Corrupt));

        // Any reinitialization message after AFK_SHUTDOWN fails and keeps shared intact across 0xc1.
        for reinit in [
            msg(AFK_INIT_ACK, AFK_INIT_VERSION),
            msg(AFK_GETBUF, ((0x1_0000 / BLOCK) as u64) << 16),
            ring_msg(AFK_INIT_TX, 0, 0x10),
            ring_msg(AFK_INIT_RX, 0x10, 0x10),
            msg(AFK_START_ACK, 0),
        ] {
            let mut sep = AfkEndpoint::new(Dcp::default());
            sep.start().unwrap();
            while sep.poll().unwrap().is_some() {}
            let srel = sep.link().releases.clone();
            sep.shutdown().unwrap();
            sep.link_mut().to_ap.clear();
            sep.link_mut().to_ap.push_back(reinit);
            sep.link_mut().to_ap.push_back(msg(AFK_SHUTDOWN_ACK, 0));
            assert_eq!(sep.poll(), Err(AfkError::Protocol));
            assert!(sep.shared().is_some());
            assert_eq!(sep.poll(), Err(AfkError::Protocol));
            assert!(sep.shared().is_some());
            assert_eq!(srel.get(), 0);
            drop(sep);
            assert_eq!(srel.get(), 1);
        }

        // Overlapping TX and RX rings must be rejected before sending AFK_START.
        let mut ov = AfkEndpoint::new(Dcp::default());
        ov.shared = Some((SHARED_IOVA, 0x8000));
        ov.state = AfkState::WaitRings;
        ov.link_mut().to_ap.push_back(ring_msg(AFK_INIT_TX, 0, 0x40));
        ov.link_mut().to_ap.push_back(ring_msg(AFK_INIT_RX, 0x20, 0x40));
        assert_eq!(ov.poll(), Ok(Some(AfkEvent::Handshake)));
        assert_eq!(ov.poll(), Err(AfkError::Protocol));
        assert!(ov.rx.is_none());
        assert!(ov.link().from_ap.is_empty());

        // Unexpected lifecycle messages (INIT_TX/RX replacement or out-of-state START_ACK) fail.
        let mut repl = AfkEndpoint::new(Dcp::default());
        repl.start().unwrap();
        while repl.poll().unwrap().is_some() {}
        assert_eq!(repl.state(), AfkState::Ready);
        repl.link_mut().to_ap.push_back(ring_msg(AFK_INIT_TX, 0, 0x20));
        assert_eq!(repl.poll(), Err(AfkError::Protocol));
        repl.link_mut().to_ap.push_back(msg(AFK_START_ACK, 0));
        assert_eq!(repl.poll(), Err(AfkError::Protocol));

        let mut early_start = AfkEndpoint::new(Dcp::default());
        early_start.shared = Some((SHARED_IOVA, 0x8000));
        early_start.state = AfkState::WaitRings;
        early_start.link_mut().to_ap.push_back(msg(AFK_START_ACK, 0));
        assert_eq!(early_start.poll(), Err(AfkError::Protocol));
        assert_eq!(early_start.state(), AfkState::WaitRings);

        // AFK_SHUTDOWN_ACK drains unread RX entries before relinquishing the shared buffer.
        let mut tail_ep = AfkEndpoint::new(Dcp::default());
        tail_ep.set_v2(true);
        tail_ep.start().unwrap();
        while tail_ep.poll().unwrap().is_some() {}
        let _ = tail_ep.take_raw();
        let iop_tx = tail_ep.link().iop_tx.unwrap();
        iop_tx.push(tail_ep.link_mut(), 3, QE_NOTIFY, &[0xaa, 0xbb, 0xcc]).unwrap();
        tail_ep.shutdown().unwrap();
        assert_eq!(tail_ep.poll(), Ok(Some(AfkEvent::Stopped)));
        assert_eq!(tail_ep.shared(), None);
        assert_eq!(tail_ep.take_raw().map(|q| (q.channel, q.payload)), Some((3, vec![0xaa, 0xbb, 0xcc])));
    }
}
