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

use alloc::collections::VecDeque;
use alloc::vec;
use alloc::vec::Vec;
use makepad_os_core::hal::HalError;

/// RTKit application endpoints of DCP's AFK services.
pub const EP_SYSTEM: u8 = 0x20;
pub const EP_DPTX: u8 = 0x2a;
pub const EP_DCPEXPERT: u8 = 0x37;

/// Endpoint message type, bits 63:48.
pub const MSG_TYPE_SHIFT: u32 = 48;
pub const AFK_INIT: u16 = 0x80;
pub const AFK_INIT_ACK: u16 = 0xa0;
/// GETBUF: the coprocessor asks for the shared buffer, size in 0x40-byte blocks in bits 31:16.
pub const AFK_GETBUF: u16 = 0x89;
/// GETBUF_ACK: the buffer's IOVA in bits 47:0.
pub const AFK_GETBUF_ACK: u16 = 0xa1;
/// INIT_TX / INIT_RX: a ring at block offset bits 31:16, size in blocks bits 47:32. TX is the
/// ring the coprocessor transmits on (the AP receives), RX the one it receives on.
pub const AFK_INIT_TX: u16 = 0x8a;
pub const AFK_INIT_RX: u16 = 0x8b;
pub const AFK_START: u16 = 0xa3;
pub const AFK_START_ACK: u16 = 0x86;
/// SEND (AP) / RECV (coprocessor): the sender's new write pointer, bits 31:0.
pub const AFK_SEND: u16 = 0xa2;
pub const AFK_RECV: u16 = 0x85;
pub const AFK_SHUTDOWN: u16 = 0xc0;
pub const AFK_SHUTDOWN_ACK: u16 = 0xc1;

pub const BLOCK: usize = 0x40;
/// Ring header: buffer size, read pointer and write pointer, each on its own 64-byte line.
pub const RING_BUFSZ: usize = 0x00;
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

pub const fn msg(ty: u16, payload: u64) -> u64 {
    (ty as u64) << MSG_TYPE_SHIFT | (payload & ((1 << MSG_TYPE_SHIFT) - 1))
}
pub const fn msg_type(m: u64) -> u16 {
    (m >> MSG_TYPE_SHIFT) as u16
}
pub const fn ring_msg(ty: u16, offset_blocks: u16, size_blocks: u16) -> u64 {
    msg(ty, (size_blocks as u64) << 32 | (offset_blocks as u64) << 16)
}

const fn align_block(n: usize) -> usize {
    (n + BLOCK - 1) & !(BLOCK - 1)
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
    fn data(&self) -> usize {
        self.base + RING_HEADER
    }

    /// Writes the header of a fresh ring (the side that owns the ring does this).
    pub fn init(&self, mem: &mut impl SharedMem) {
        mem.w32(self.base + RING_BUFSZ, self.capacity() as u32);
        mem.w32(self.base + RING_RPTR, 0);
        mem.w32(self.base + RING_WPTR, 0);
    }

    /// Appends a QE; returns the new write pointer. A QE that does not fit before the end
    /// leaves a QE header there (so the reader knows) and starts again at 0.
    pub fn push(&self, mem: &mut impl SharedMem, channel: u32, ty: u32, payload: &[u8]) -> Result<u32, AfkError> {
        let cap = self.capacity();
        let need = align_block(QE_HEADER + payload.len());
        let (rptr, wptr) = (mem.r32(self.base + RING_RPTR) as usize, mem.r32(self.base + RING_WPTR) as usize);
        if rptr >= cap || wptr >= cap {
            return Err(AfkError::Corrupt);
        }
        let used = (wptr + cap - rptr) % cap;
        let free = cap - used - BLOCK; // one block stays empty: full and empty differ
        let wraps = wptr + need > cap;
        let cost = if wraps { cap - wptr + need } else { need };
        if need > cap - BLOCK || cost > free {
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
        let at = if wraps {
            if cap - wptr >= QE_HEADER {
                mem.write(self.data() + wptr, &header(payload.len()));
            }
            0
        } else {
            wptr
        };
        mem.write(self.data() + at, &header(payload.len()));
        mem.write(self.data() + at + QE_HEADER, payload);
        let new_wptr = ((at + need) % cap) as u32;
        mem.w32(self.base + RING_WPTR, new_wptr);
        Ok(new_wptr)
    }

    /// Takes the next QE, if any, and advances the read pointer.
    pub fn pop(&self, mem: &mut impl SharedMem) -> Result<Option<Qe>, AfkError> {
        let cap = self.capacity();
        let (mut rptr, wptr) = (mem.r32(self.base + RING_RPTR) as usize, mem.r32(self.base + RING_WPTR) as usize);
        if rptr >= cap || wptr >= cap {
            return Err(AfkError::Corrupt);
        }
        if rptr == wptr {
            return Ok(None);
        }
        let read_header = |mem: &mut dyn FnMut(usize, &mut [u8]), at: usize| {
            let mut h = [0u8; QE_HEADER];
            mem(at, &mut h);
            let w = |i: usize| u32::from_le_bytes([h[i], h[i + 1], h[i + 2], h[i + 3]]);
            (w(0), w(4) as usize, w(8), w(12))
        };
        let data = self.data();
        let mut rd = |at: usize, dst: &mut [u8]| mem.read(data + at, dst);
        let mut h = if cap - rptr >= QE_HEADER { read_header(&mut rd, rptr) } else { (QE_MAGIC, cap, 0, 0) };
        if h.0 != QE_MAGIC {
            return Err(AfkError::Corrupt);
        }
        if rptr + QE_HEADER + h.1 > cap {
            rptr = 0;
            h = read_header(&mut rd, 0);
            if h.0 != QE_MAGIC {
                return Err(AfkError::Corrupt);
            }
        }
        if QE_HEADER + h.1 > cap - rptr {
            return Err(AfkError::Corrupt);
        }
        let mut payload = vec![0u8; h.1];
        rd(rptr + QE_HEADER, &mut payload);
        let next = (rptr + align_block(QE_HEADER + h.1)) % cap;
        mem.w32(self.base + RING_RPTR, next as u32);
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
        if b.len() < EPIC_HEADER + EPIC_SUB_HEADER || b[0] != EPIC_VERSION || b[EPIC_HEADER + 4] != EPIC_SUB_VERSION {
            return Err(AfkError::Corrupt);
        }
        let s = EPIC_HEADER;
        let len = u32::from_le_bytes([b[s], b[s + 1], b[s + 2], b[s + 3]]) as usize;
        let body = &b[EPIC_HEADER + EPIC_SUB_HEADER..];
        if len > body.len() {
            return Err(AfkError::Corrupt);
        }
        Ok(Self {
            seq: u16::from_le_bytes([b[1], b[2]]),
            category: b[s + 5],
            ty: u16::from_le_bytes([b[s + 6], b[s + 7]]),
            tag: u16::from_le_bytes([b[s + 16], b[s + 17]]),
            payload: body[..len].to_vec(),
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
    Ready,
    /// A service announced itself on `channel`.
    Service { channel: u32, name: Vec<u8> },
    /// EPIC messages arrived and wait in `take`.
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
}

impl<L: AfkLink> AfkEndpoint<L> {
    pub fn new(link: L) -> Self {
        Self { link, state: AfkState::Off, shared: None, rx: None, tx: None, seq: 0, tag: 0, inbox: VecDeque::new() }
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

    /// Starts the handshake (the RTKit endpoint is already started).
    pub fn start(&mut self) -> Result<(), AfkError> {
        self.link.send(msg(AFK_INIT, 0)).map_err(AfkError::Link)?;
        self.state = AfkState::WaitGetbuf;
        Ok(())
    }

    fn ring(&self, m: u64) -> Result<Ring, AfkError> {
        let (_, len) = self.shared.ok_or(AfkError::Protocol)?;
        let ring = Ring { base: ((m >> 16) & 0xffff) as usize * BLOCK, size: ((m >> 32) & 0xffff) as usize * BLOCK };
        if ring.size <= RING_HEADER + BLOCK || ring.base + ring.size > len {
            return Err(AfkError::Protocol);
        }
        Ok(ring)
    }

    /// Handles at most one endpoint message.
    pub fn poll(&mut self) -> Result<Option<AfkEvent>, AfkError> {
        let Some(m) = self.link.recv() else { return Ok(None) };
        let ev = match msg_type(m) {
            AFK_INIT_ACK => AfkEvent::Handshake,
            AFK_GETBUF => {
                let bytes = ((m >> 16) & 0xffff) as usize * BLOCK;
                let iova = self.link.alloc_shared(bytes).map_err(AfkError::Link)?;
                self.shared = Some((iova, bytes));
                self.link.send(msg(AFK_GETBUF_ACK, iova)).map_err(AfkError::Link)?;
                self.state = AfkState::WaitRings;
                AfkEvent::Handshake
            }
            AFK_INIT_TX | AFK_INIT_RX => {
                let ring = self.ring(m)?;
                if msg_type(m) == AFK_INIT_TX {
                    self.rx = Some(ring);
                } else {
                    self.tx = Some(ring);
                }
                if self.rx.is_some() && self.tx.is_some() {
                    self.link.send(msg(AFK_START, 0)).map_err(AfkError::Link)?;
                    self.state = AfkState::WaitStartAck;
                }
                AfkEvent::Handshake
            }
            AFK_START_ACK => {
                self.state = AfkState::Ready;
                AfkEvent::Ready
            }
            AFK_RECV => return self.drain().map(Some),
            AFK_SHUTDOWN_ACK => {
                self.state = AfkState::Off;
                AfkEvent::Stopped
            }
            _ => AfkEvent::Handshake,
        };
        Ok(Some(ev))
    }

    /// Reads every QE the coprocessor queued; announcements come back as `Service` (one per
    /// call; the rest stay queued as messages).
    fn drain(&mut self) -> Result<AfkEvent, AfkError> {
        let ring = self.rx.ok_or(AfkError::Protocol)?;
        let mut service = None;
        let mut n = 0;
        while let Some(qe) = ring.pop(&mut self.link)? {
            let epic = Epic::decode(&qe.payload)?;
            if epic.category == CAT_NOTIFY && epic.ty == EPIC_TYPE_ANNOUNCE && service.is_none() {
                let end = epic.payload.iter().position(|&c| c == 0).unwrap_or(epic.payload.len());
                service = Some(AfkEvent::Service { channel: qe.channel, name: epic.payload[..end].to_vec() });
                continue;
            }
            self.inbox.push_back((qe.channel, epic));
            n += 1;
        }
        Ok(service.unwrap_or(AfkEvent::Messages(n)))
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

    pub fn shutdown(&mut self) -> Result<(), AfkError> {
        self.link.send(msg(AFK_SHUTDOWN, 0)).map_err(AfkError::Link)
    }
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
        assert_eq!(ring_msg(AFK_INIT_TX, 0x10, 0x80), 0x008a_0080_0010_0000);
    }

    /// A scripted DCP endpoint: it owns the shared buffer's rings once the AP gave it.
    #[derive(Default)]
    struct Dcp {
        mem: Vec<u8>,
        to_ap: VecDeque<u64>,
        from_ap: Vec<u64>,
        iop_tx: Option<Ring>,
        iop_rx: Option<Ring>,
        commands: Vec<Epic>,
    }

    const SHARED_IOVA: u64 = 0x5_0000_0000;

    impl SharedMem for Dcp {
        fn read(&self, off: usize, dst: &mut [u8]) {
            dst.copy_from_slice(&self.mem[off..off + dst.len()]);
        }
        fn write(&mut self, off: usize, src: &[u8]) {
            self.mem[off..off + src.len()].copy_from_slice(src);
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
                    self.to_ap.push_back(msg(AFK_INIT_ACK, 0));
                    self.to_ap.push_back(msg(AFK_GETBUF, 0x100 << 16));
                }
                AFK_GETBUF_ACK => {
                    assert_eq!(m & 0xffff_ffff_ffff, SHARED_IOVA, "the AP answers with the buffer's IOVA");
                    let (tx, rx) = (Ring { base: 0, size: 0x80 * BLOCK }, Ring { base: 0x80 * BLOCK, size: 0x80 * BLOCK });
                    tx.init(self);
                    rx.init(self);
                    self.iop_tx = Some(tx);
                    self.iop_rx = Some(rx);
                    self.to_ap.push_back(ring_msg(AFK_INIT_TX, 0, 0x80));
                    self.to_ap.push_back(ring_msg(AFK_INIT_RX, 0x80, 0x80));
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
        ep.shutdown().unwrap();
        assert_eq!(ep.poll().unwrap(), Some(AfkEvent::Stopped));
    }
}
