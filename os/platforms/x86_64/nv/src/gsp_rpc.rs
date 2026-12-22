//! GSP-RM's RPC transport. GB202 R570 uses crossed cursors and page slots (see [gb202]).
//! The Mock-Blackwell has two rings, each a 4 KiB header page and 64-byte slots. A message is one
//! element: `GspMsgElementHeader` (checksum, sequence, slot count), the `VRPC` v3 header
//! (`RpcMessageHeaderV3`), the payload, padded to whole slots; one element holds at most
//! `GSP_MSG_MAX_ELEM_BYTES`, and a longer RPC goes on in `CONTINUATION_RECORD` elements.
//!
//! The checksum is the XOR of the element's 64-bit words (checksum field zero), folded to 32
//! bits. Each queue numbers its elements from 0; a gap or a repeat is an error, as is a bad
//! checksum, signature or header version.
//!
//! On top: the CPU sequencer GSP-RM asks for while it boots (`GSP_RUN_CPU_SEQUENCER`), and the
//! RM object calls (`ALLOC_ROOT`, `GSP_RM_ALLOC`, `GSP_RM_CONTROL`, `FREE`).

use crate::regs::*;
use crate::transport::{DmaBuf, NvTransport};
use crate::{NvConfig, NvError};
use std::collections::VecDeque;
use std::sync::atomic::{fence, Ordering};

pub mod gb202;

pub const VRPC_SIGNATURE: u32 = 0x4350_5256; // "VRPC"
pub const VRPC_HEADER_VERSION_V3: u32 = 0x0300_0000;
pub const GSP_MSG_ELEM_ALIGN: usize = 64;
pub const GSP_MSG_ELEM_HEADER_LEN: usize = 48;
pub const RPC_HEADER_LEN: usize = 24;
pub const GSP_MSG_HEADERS_LEN: usize = GSP_MSG_ELEM_HEADER_LEN + RPC_HEADER_LEN;
/// The longest element; an RPC with more payload continues in further elements.
pub const GSP_MSG_MAX_ELEM_BYTES: usize = 4096;
pub const GSP_MSG_MAX_CHUNK: usize = GSP_MSG_MAX_ELEM_BYTES - GSP_MSG_HEADERS_LEN;
/// The largest whole RPC either side may send: a reply that says more is malformed firmware.
pub const GSP_MAX_RPC_PAYLOAD_BYTES: usize = 2 << 20;
/// Events `send_rpc` keeps for `poll_event` before it calls the GSP's traffic a flood.
pub const GSP_MAX_BUFFERED_EVENTS: usize = 256;

/// A queue's header page: the producer's fields, and at `QUEUE_RX_OFF` the consumer's read
/// pointer. Pointers count slots.
pub const QUEUE_HEADER_LEN: usize = 4096;
pub const QH_VERSION: usize = 0;
pub const QH_SIZE: usize = 4;
pub const QH_MSG_SIZE: usize = 8;
pub const QH_MSG_COUNT: usize = 12;
pub const QH_WRITE_PTR: usize = 16;
pub const QH_FLAGS: usize = 20;
pub const QH_RX_HDR_OFF: usize = 24;
pub const QH_ENTRY_OFF: usize = 28;
pub const QUEUE_RX_OFF: usize = 0x40;
pub const QUEUE_VERSION: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct GspMsgElementHeader {
    pub auth_tag: [u8; 16],
    pub aad: [u8; 16],
    pub checksum: u32,
    pub sequence: u32,
    pub elem_count: u32,
    pub pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct RpcMessageHeaderV3 {
    pub signature: u32,
    pub header_version: u32,
    pub rpc_result: u32,
    pub rpc_result_private: u32,
    pub function: u32,
    /// The first element: the whole RPC's payload bytes. A continuation: its own bytes.
    pub length: u32,
}

const _: () = assert!(core::mem::size_of::<GspMsgElementHeader>() == GSP_MSG_ELEM_HEADER_LEN);
const _: () = assert!(core::mem::size_of::<RpcMessageHeaderV3>() == RPC_HEADER_LEN);

pub fn le32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}
pub fn le64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}
pub fn put32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
pub fn put64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

/// XOR of the 64-bit words, folded to 32 bits.
pub fn element_checksum(bytes: &[u8]) -> u32 {
    let x = bytes.chunks(8).fold(0u64, |a, c| {
        let mut w = [0u8; 8];
        w[..c.len()].copy_from_slice(c);
        a ^ u64::from_le_bytes(w)
    });
    (x as u32) ^ (x >> 32) as u32
}

/// One decoded element.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RpcElement {
    pub sequence: u32,
    pub function: u32,
    pub rpc_result: u32,
    pub rpc_result_private: u32,
    pub length: u32,
    /// This element's payload bytes.
    pub chunk: Vec<u8>,
}

/// One element, whole slots, checksummed.
pub fn encode_element(sequence: u32, function: u32, rpc_result: u32, length: u32, chunk: &[u8]) -> Vec<u8> {
    assert!(chunk.len() <= GSP_MSG_MAX_CHUNK);
    let total = (GSP_MSG_HEADERS_LEN + chunk.len()).next_multiple_of(GSP_MSG_ELEM_ALIGN);
    let mut e = vec![0u8; total];
    let slots = (total / GSP_MSG_ELEM_ALIGN) as u32;
    e[36..40].copy_from_slice(&sequence.to_le_bytes());
    e[40..44].copy_from_slice(&slots.to_le_bytes());
    let h = 48;
    for (i, v) in [VRPC_SIGNATURE, VRPC_HEADER_VERSION_V3, rpc_result, 0, function, length].into_iter().enumerate() {
        e[h + 4 * i..h + 4 * i + 4].copy_from_slice(&v.to_le_bytes());
    }
    e[GSP_MSG_HEADERS_LEN..GSP_MSG_HEADERS_LEN + chunk.len()].copy_from_slice(chunk);
    let sum = element_checksum(&e);
    e[32..36].copy_from_slice(&sum.to_le_bytes());
    e
}

/// The payload bytes element `index` of an RPC of `total` bytes carries.
fn chunk_len(total: usize, first: bool, length_field: u32) -> usize {
    if first {
        total.min(GSP_MSG_MAX_CHUNK)
    } else {
        length_field as usize
    }
}

/// Checks and decodes one element (`bytes` is whole slots), continuations under the mock's
/// function number.
pub fn decode_element(bytes: &[u8]) -> Result<RpcElement, NvError> {
    decode_element_with(bytes, NV_VGPU_MSG_FUNCTION_CONTINUATION_RECORD)
}

/// `decode_element` for a firmware whose continuation records carry `continuation_fn`. A first
/// element announcing more than `GSP_MAX_RPC_PAYLOAD_BYTES`, and an empty or oversized
/// continuation, are refused.
pub fn decode_element_with(bytes: &[u8], continuation_fn: u32) -> Result<RpcElement, NvError> {
    if bytes.len() < GSP_MSG_ELEM_ALIGN || bytes.len() % GSP_MSG_ELEM_ALIGN != 0 {
        return Err(NvError::FirmwareBad("an RPC element of no whole slots"));
    }
    let slots = le32(bytes, 40) as usize;
    if slots * GSP_MSG_ELEM_ALIGN != bytes.len() {
        return Err(NvError::FirmwareBad("an RPC element's slot count is wrong"));
    }
    let mut copy = bytes.to_vec();
    copy[32..36].fill(0);
    if element_checksum(&copy) != le32(bytes, 32) {
        return Err(NvError::FirmwareBad("an RPC element fails its checksum"));
    }
    let h = 48;
    if le32(bytes, h) != VRPC_SIGNATURE || le32(bytes, h + 4) != VRPC_HEADER_VERSION_V3 {
        return Err(NvError::FirmwareBad("an RPC element without the VRPC v3 header"));
    }
    let function = le32(bytes, h + 16);
    let length = le32(bytes, h + 20);
    let first = function != continuation_fn;
    if first && length as usize > GSP_MAX_RPC_PAYLOAD_BYTES {
        return Err(NvError::FirmwareBad("an RPC larger than the driver takes"));
    }
    if !first && (length == 0 || length as usize > GSP_MSG_MAX_CHUNK) {
        return Err(NvError::FirmwareBad("an empty or oversized continuation record"));
    }
    let n = chunk_len(length as usize, first, length);
    if GSP_MSG_HEADERS_LEN + n > bytes.len() {
        return Err(NvError::FirmwareBad("an RPC element shorter than its length"));
    }
    Ok(RpcElement {
        sequence: le32(bytes, 36),
        function,
        rpc_result: le32(bytes, h + 8),
        rpc_result_private: le32(bytes, h + 12),
        length,
        chunk: bytes[GSP_MSG_HEADERS_LEN..GSP_MSG_HEADERS_LEN + n].to_vec(),
    })
}

/// An RPC as its elements, sequence numbers from `first_seq`.
pub fn split_rpc(first_seq: u32, function: u32, rpc_result: u32, payload: &[u8]) -> Vec<Vec<u8>> {
    split_rpc_with(first_seq, function, NV_VGPU_MSG_FUNCTION_CONTINUATION_RECORD, rpc_result, payload)
}

/// `split_rpc` with the firmware's own continuation-record function number.
pub fn split_rpc_with(first_seq: u32, function: u32, continuation_fn: u32, rpc_result: u32, payload: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let first = &payload[..payload.len().min(GSP_MSG_MAX_CHUNK)];
    out.push(encode_element(first_seq, function, rpc_result, payload.len() as u32, first));
    let mut at = first.len();
    while at < payload.len() {
        let chunk = &payload[at..payload.len().min(at + GSP_MSG_MAX_CHUNK)];
        let seq = first_seq.wrapping_add(out.len() as u32);
        out.push(encode_element(seq, continuation_fn, 0, chunk.len() as u32, chunk));
        at += chunk.len();
    }
    out
}

/// Gathers elements into whole RPCs, checking their sequence.
pub struct Reassembler {
    pub next_seq: u32,
    partial: Option<(u32, u32, usize, Vec<u8>)>, // function, result, total, bytes
    continuation_fn: u32,
}

impl Default for Reassembler {
    fn default() -> Self {
        Self::with_continuation(NV_VGPU_MSG_FUNCTION_CONTINUATION_RECORD)
    }
}

/// A whole RPC: function, result, payload.
pub type Rpc = (u32, u32, Vec<u8>);

impl Reassembler {
    /// A reassembler for a firmware whose continuation records carry `continuation_fn`.
    pub fn with_continuation(continuation_fn: u32) -> Self {
        Reassembler { next_seq: 0, partial: None, continuation_fn }
    }

    pub fn feed(&mut self, e: RpcElement) -> Result<Option<Rpc>, NvError> {
        if e.sequence != self.next_seq {
            return Err(NvError::FirmwareBad("an RPC element out of sequence"));
        }
        self.next_seq = self.next_seq.wrapping_add(1);
        if e.function == self.continuation_fn {
            if e.chunk.is_empty() {
                return Err(NvError::FirmwareBad("an empty continuation record"));
            }
            let (function, result, total, mut bytes) = self.partial.take().ok_or(NvError::FirmwareBad("a continuation record without an RPC"))?;
            bytes.extend_from_slice(&e.chunk);
            if bytes.len() > total {
                return Err(NvError::FirmwareBad("an RPC longer than it said"));
            }
            return Ok(self.finish(function, result, total, bytes));
        }
        if self.partial.is_some() {
            return Err(NvError::FirmwareBad("a new RPC before the last one ended"));
        }
        if e.length as usize > GSP_MAX_RPC_PAYLOAD_BYTES {
            return Err(NvError::FirmwareBad("an RPC larger than the driver takes"));
        }
        Ok(self.finish(e.function, e.rpc_result, e.length as usize, e.chunk))
    }

    fn finish(&mut self, function: u32, result: u32, total: usize, bytes: Vec<u8>) -> Option<Rpc> {
        if bytes.len() == total {
            Some((function, result, bytes))
        } else {
            self.partial = Some((function, result, total, bytes));
            None
        }
    }
}

/// Memory one ring lives in (the driver's DMA buffer, or the device's view of it).
pub trait RingMem {
    fn read(&self, off: usize, dst: &mut [u8]) -> bool;
    fn write(&self, off: usize, src: &[u8]) -> bool;
    fn sync_range(&self, _off: usize, _len: usize) -> Result<(), NvError> {
        Ok(())
    }
    fn rd32(&self, off: usize) -> u32 {
        let mut b = [0u8; 4];
        self.read(off, &mut b);
        u32::from_le_bytes(b)
    }
    fn wr32(&self, off: usize, v: u32) {
        self.write(off, &v.to_le_bytes());
    }
}

impl<T: NvTransport> RingMem for DmaBuf<'_, T> {
    fn read(&self, off: usize, dst: &mut [u8]) -> bool {
        if off % 4 == 0 && dst.len() == 4 {
            let Ok(word) = self.read_u32(off) else { return false };
            dst.copy_from_slice(&word.to_le_bytes());
            return true;
        }
        DmaBuf::read(self, off, dst).is_ok()
    }
    fn write(&self, off: usize, src: &[u8]) -> bool {
        // A cursor must be published as a single aligned word, never four byte stores.
        if off % 4 == 0 && src.len() == 4 {
            return self.write_u32(off, le32(src, 0)).is_ok();
        }
        DmaBuf::write(self, off, src).is_ok()
    }
    fn sync_range(&self, off: usize, len: usize) -> Result<(), NvError> {
        DmaBuf::sync_range(self, off, len)
    }
}

/// Lays out an empty queue of `ring_bytes` in `mem` (the header page first).
pub fn queue_init(mem: &impl RingMem, ring_bytes: usize) {
    let slots = (ring_bytes / GSP_MSG_ELEM_ALIGN) as u32;
    for (off, v) in [
        (QH_VERSION, QUEUE_VERSION),
        (QH_SIZE, ring_bytes as u32),
        (QH_MSG_SIZE, GSP_MSG_ELEM_ALIGN as u32),
        (QH_MSG_COUNT, slots),
        (QH_WRITE_PTR, 0),
        (QH_FLAGS, 0),
        (QH_RX_HDR_OFF, QUEUE_RX_OFF as u32),
        (QH_ENTRY_OFF, QUEUE_HEADER_LEN as u32),
    ] {
        mem.wr32(off, v);
    }
    mem.wr32(QUEUE_RX_OFF, 0);
    // The header is complete before anything (the GSP's arguments) points the other side at it.
    fence(Ordering::Release);
}

/// The queue's slot count, checked against what the header says.
pub fn queue_slots(mem: &impl RingMem) -> Result<u32, NvError> {
    let slots = mem.rd32(QH_MSG_COUNT);
    if mem.rd32(QH_VERSION) != QUEUE_VERSION || mem.rd32(QH_MSG_SIZE) != GSP_MSG_ELEM_ALIGN as u32 || slots < 2 || mem.rd32(QH_SIZE) != slots * GSP_MSG_ELEM_ALIGN as u32 {
        return Err(NvError::FirmwareBad("a GSP queue header"));
    }
    Ok(slots)
}

fn ring_copy_in(mem: &impl RingMem, slots: u32, at: u32, bytes: &[u8]) {
    let ring = QUEUE_HEADER_LEN;
    let first = ((slots - at) as usize * GSP_MSG_ELEM_ALIGN).min(bytes.len());
    mem.write(ring + at as usize * GSP_MSG_ELEM_ALIGN, &bytes[..first]);
    if first < bytes.len() {
        mem.write(ring, &bytes[first..]);
    }
}

fn ring_copy_out(mem: &impl RingMem, slots: u32, at: u32, out: &mut [u8]) {
    let ring = QUEUE_HEADER_LEN;
    let first = ((slots - at) as usize * GSP_MSG_ELEM_ALIGN).min(out.len());
    mem.read(ring + at as usize * GSP_MSG_ELEM_ALIGN, &mut out[..first]);
    if first < out.len() {
        mem.read(ring, &mut out[first..]);
    }
}

/// Adds one element (which may wrap around the ring's end). False when the ring has no room
/// for it now.
pub fn ring_push(mem: &impl RingMem, slots: u32, element: &[u8]) -> bool {
    let need = (element.len() / GSP_MSG_ELEM_ALIGN) as u32;
    let (w, r) = (mem.rd32(QH_WRITE_PTR) % slots, mem.rd32(QUEUE_RX_OFF) % slots);
    // The consumer's read pointer is seen before the slots it freed are written over.
    fence(Ordering::Acquire);
    let free = (r + slots - w - 1) % slots;
    if need > free {
        return false;
    }
    ring_copy_in(mem, slots, w, element);
    // The element is complete before the write pointer shows it.
    fence(Ordering::Release);
    mem.wr32(QH_WRITE_PTR, (w + need) % slots);
    true
}

/// Takes the next element off the ring, or `None` when it is empty.
pub fn ring_pop(mem: &impl RingMem, slots: u32) -> Result<Option<Vec<u8>>, NvError> {
    let (w, r) = (mem.rd32(QH_WRITE_PTR) % slots, mem.rd32(QUEUE_RX_OFF) % slots);
    if w == r {
        return Ok(None);
    }
    // The producer's write pointer is seen before the element bytes it published are read.
    fence(Ordering::Acquire);
    let mut head = [0u8; GSP_MSG_ELEM_ALIGN];
    ring_copy_out(mem, slots, r, &mut head);
    let count = le32(&head, 40);
    let used = (w + slots - r) % slots;
    if count == 0 || count > used || count as usize * GSP_MSG_ELEM_ALIGN > GSP_MSG_MAX_ELEM_BYTES {
        return Err(NvError::FirmwareBad("an RPC element's slot count"));
    }
    let mut e = vec![0u8; count as usize * GSP_MSG_ELEM_ALIGN];
    ring_copy_out(mem, slots, r, &mut e);
    // The element is read out before its slots are given back.
    fence(Ordering::Release);
    mem.wr32(QUEUE_RX_OFF, (r + count) % slots);
    Ok(Some(e))
}

// ---------------------------------------------------------------------------------------------
// The CPU sequencer
// ---------------------------------------------------------------------------------------------

pub const GSP_SEQ_BUF_OPCODE_REG_WRITE: u32 = 0;
pub const GSP_SEQ_BUF_OPCODE_REG_MODIFY: u32 = 1;
pub const GSP_SEQ_BUF_OPCODE_REG_POLL: u32 = 2;
pub const GSP_SEQ_BUF_OPCODE_DELAY_US: u32 = 3;
pub const GSP_SEQ_BUF_OPCODE_REG_STORE: u32 = 4;
pub const GSP_SEQ_BUF_OPCODE_CORE_RESET: u32 = 5;
pub const GSP_SEQ_BUF_OPCODE_CORE_START: u32 = 6;
pub const GSP_SEQ_BUF_OPCODE_CORE_WAIT_FOR_HALT: u32 = 7;
pub const GSP_SEQ_BUF_OPCODE_CORE_RESUME: u32 = 8;
/// Registers `REG_STORE` may save to.
pub const GSP_SEQ_SAVE_AREA: usize = 8;
const SEQ_HEADER_LEN: usize = 8 + 4 * GSP_SEQ_SAVE_AREA;

/// Payload words of each opcode.
fn seq_op_words(op: u32) -> Option<usize> {
    Some(match op {
        GSP_SEQ_BUF_OPCODE_REG_WRITE => 2,
        GSP_SEQ_BUF_OPCODE_REG_MODIFY => 3,
        GSP_SEQ_BUF_OPCODE_REG_POLL => 5,
        GSP_SEQ_BUF_OPCODE_DELAY_US => 1,
        GSP_SEQ_BUF_OPCODE_REG_STORE => 2,
        GSP_SEQ_BUF_OPCODE_CORE_RESET | GSP_SEQ_BUF_OPCODE_CORE_START | GSP_SEQ_BUF_OPCODE_CORE_WAIT_FOR_HALT | GSP_SEQ_BUF_OPCODE_CORE_RESUME => 0,
        _ => return None,
    })
}

/// A sequencer script as GSP-RM sends it: `{ buffer_size_dwords, cmd_index, save_area[8] }`
/// then `opcode, args...` words.
pub fn encode_sequencer(ops: &[(u32, &[u32])]) -> Vec<u8> {
    let mut words = Vec::new();
    for (op, args) in ops {
        words.push(*op);
        words.extend_from_slice(args);
    }
    let mut out = Vec::new();
    put32(&mut out, words.len() as u32);
    put32(&mut out, 0);
    out.resize(SEQ_HEADER_LEN, 0);
    for w in words {
        put32(&mut out, w);
    }
    out
}

/// What a sequencer run did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SequencerRun {
    pub ops: u32,
    pub save_area: [u32; GSP_SEQ_SAVE_AREA],
    pub resumed: bool,
}

/// Runs a sequencer script against BAR0. `CORE_RESUME` hands the GSP the first saved register
/// in MAILBOX0 and restarts its core.
pub fn run_sequencer<T: NvTransport>(tx: &T, payload: &[u8]) -> Result<SequencerRun, NvError> {
    execute_sequencer(tx, payload, false)
}

fn sequencer_size(payload: &[u8]) -> Result<usize, NvError> {
    if payload.len() < SEQ_HEADER_LEN {
        return Err(NvError::FirmwareBad("a short sequencer buffer"));
    }
    let n = le32(payload, 0) as usize;
    if n > (payload.len() - SEQ_HEADER_LEN) / 4 {
        return Err(NvError::FirmwareBad("a sequencer buffer longer than its RPC"));
    }
    Ok(n)
}

/// Validate the entire cold-boot script before issuing even its first MMIO.
/// See nvidia.gb202-gsp, "Sequencer MMIO validation and safety bounds".
pub fn run_sequencer_r570<T: NvTransport>(tx: &T, payload: &[u8], log_sink: Option<fn(&str)>) -> Result<SequencerRun, NvError> {
    let n = sequencer_size(payload)?;
    let index = le32(payload, 4);
    if index != 0 {
        if let Some(log) = log_sink {
            log(&format!("R570 sequencer unsupported cmdIndex={index}"));
        }
        return Err(NvError::FirmwareBad("nonzero R570 cold sequencer cmdIndex"));
    }
    let word = |i: usize| le32(payload, SEQ_HEADER_LEN + 4 * i);
    let mut i = 0;
    let mut rejection = None;
    while i < n {
        let opcode = word(i);
        let count = seq_op_words(opcode);
        let valid_size = count.is_some_and(|k| k <= n - i - 1);
        let arg = |j: usize| if j < count.unwrap_or(0) && j < n - i - 1 { word(i + 1 + j) } else { 0 };
        let (addr, mask, val) = match opcode {
            GSP_SEQ_BUF_OPCODE_REG_MODIFY | GSP_SEQ_BUF_OPCODE_REG_POLL => (arg(0), arg(1), arg(2)),
            GSP_SEQ_BUF_OPCODE_DELAY_US => (0, 0, arg(0)),
            _ => (arg(0), 0, arg(1)),
        };
        if let Some(log) = log_sink {
            log(&format!("R570 sequencer op={opcode:#x} addr={addr:#010x} mask={mask:#010x} val={val:#010x} timeout_us={} error={:#x}", arg(3), arg(4)));
        }
        let error = NvError::SequencerRejected { opcode, addr };
        if !valid_size {
            return Err(error);
        }
        let aligned = addr & 3 == 0 && addr <= 0x0400_0000 - 4;
        let allowed = match opcode {
            GSP_SEQ_BUF_OPCODE_REG_WRITE | GSP_SEQ_BUF_OPCODE_REG_MODIFY => {
                aligned && addr != NV_PGSP_RISCV_CPUCTL && matches!(addr,
                    0x0011_0000..0x0011_2000 | 0x0011_8000..0x0011_c000 |
                    0x0010_0000..0x0010_1000 | 0x001f_a000..0x001f_b000 |
                    0x0084_0000..0x0084_2000 | 0x008f_0000..0x008f_3000)
            }
            GSP_SEQ_BUF_OPCODE_REG_POLL => aligned && arg(3) <= 4_000_000,
            GSP_SEQ_BUF_OPCODE_DELAY_US => val <= 4_000_000,
            GSP_SEQ_BUF_OPCODE_REG_STORE => aligned && val < GSP_SEQ_SAVE_AREA as u32,
            _ => false,
        };
        if !allowed {
            rejection.get_or_insert(error);
        }
        i += 1 + count.unwrap();
    }
    if let Some(err) = rejection {
        return Err(err);
    }
    execute_sequencer(tx, payload, true)
}

fn execute_sequencer<T: NvTransport>(tx: &T, payload: &[u8], r570: bool) -> Result<SequencerRun, NvError> {
    let n = sequencer_size(payload)?;
    let word = |i: usize| le32(payload, SEQ_HEADER_LEN + 4 * i);
    let read = |addr| {
        let value = tx.bar0_read32(addr);
        if r570 && crate::gsp_boot::gb202::boot::resources::is_pri_invalid(value) {
            return Err(NvError::FirmwareBad("R570 sequencer register inaccessible"));
        }
        Ok(value)
    };
    let mut run = SequencerRun::default();
    if r570 {
        run.save_area = core::array::from_fn(|i| le32(payload, 8 + 4 * i));
    }
    let mut i = 0;
    while i < n {
        let op = word(i);
        let k = seq_op_words(op).ok_or(NvError::FirmwareBad("an unknown sequencer opcode"))?;
        if i + 1 + k > n {
            return Err(NvError::FirmwareBad("a sequencer op past the buffer"));
        }
        let a = |j: usize| word(i + 1 + j);
        match op {
            GSP_SEQ_BUF_OPCODE_REG_WRITE => tx.bar0_write32(a(0), a(1)),
            GSP_SEQ_BUF_OPCODE_REG_MODIFY => {
                let v = read(a(0))?;
                tx.bar0_write32(a(0), (v & !a(1)) | (a(2) & a(1)));
            }
            GSP_SEQ_BUF_OPCODE_REG_POLL => {
                let deadline = tx.monotonic_ns().saturating_add(u64::from(a(3).max(1)) * 1000);
                while read(a(0))? & a(1) != a(2) {
                    if tx.monotonic_ns() >= deadline {
                        return Err(NvError::GspTimeout("a sequencer register poll"));
                    }
                    tx.delay_us(1);
                }
            }
            GSP_SEQ_BUF_OPCODE_DELAY_US => tx.delay_us(u64::from(a(0))),
            GSP_SEQ_BUF_OPCODE_REG_STORE => {
                let slot = a(1) as usize;
                *run.save_area.get_mut(slot).ok_or(NvError::FirmwareBad("a sequencer save index"))? = read(a(0))?;
            }
            GSP_SEQ_BUF_OPCODE_CORE_RESET => tx.bar0_write32(NV_PGSP_RISCV_CPUCTL, NV_PGSP_RISCV_CPUCTL_HALT),
            GSP_SEQ_BUF_OPCODE_CORE_START => tx.bar0_write32(NV_PGSP_RISCV_CPUCTL, NV_PGSP_RISCV_CPUCTL_STARTCPU),
            GSP_SEQ_BUF_OPCODE_CORE_WAIT_FOR_HALT => {
                let deadline = tx.monotonic_ns() + 100_000_000;
                while tx.bar0_read32(NV_PGSP_RISCV_CPUCTL) & NV_PGSP_RISCV_CPUCTL_HALTED == 0 {
                    if tx.monotonic_ns() >= deadline {
                        return Err(NvError::GspTimeout("the GSP core halting"));
                    }
                    tx.delay_us(10);
                }
            }
            GSP_SEQ_BUF_OPCODE_CORE_RESUME => {
                tx.bar0_write32(NV_PGSP_FALCON_MAILBOX0, run.save_area[0]);
                tx.bar0_write32(NV_PGSP_RISCV_CPUCTL, NV_PGSP_RISCV_CPUCTL_STARTCPU);
                run.resumed = true;
            }
            _ => unreachable!(),
        }
        run.ops += 1;
        i += 1 + k;
    }
    Ok(run)
}

// ---------------------------------------------------------------------------------------------
// The channel
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default)]
pub struct RpcStats {
    pub sent: u32,
    pub replies: u32,
    pub events: u32,
    pub sequencer_ops: u32,
}

enum RpcTransport<'a, T: NvTransport> {
    Mock {
        cmdq: DmaBuf<'a, T>,
        msgq: DmaBuf<'a, T>,
        cmd_slots: u32,
        msg_slots: u32,
        tx_seq: u32,
        rx: Reassembler,
    },
    R570 {
        shared: DmaBuf<'a, T>,
        queues: gb202::R570QueueState,
    },
}

/// The CPU's end of the two queues.
pub struct GspRpcChannel<'a, T: NvTransport> {
    tx: &'a T,
    transport: RpcTransport<'a, T>,
    log_sink: Option<fn(&str)>,
    irq: Option<u32>,
    irq_seq: u32,
    events: VecDeque<(u32, Vec<u8>)>,
    abi: &'static GspAbiProfile,
    pub(crate) rc_faulted: bool,
    // Called at the sole event receiver, even when a control or boost
    // exchange consumes the notice. None indicates no verified RC header.
    pub(crate) guest_rc: Option<Box<dyn Fn(Option<ChannelFault>) -> bool + Send + Sync>>,
    pub(crate) teardown_drain: bool,
    pub timeout_ms: u32,
    pub stats: RpcStats,
    records: RecordLog,
}

pub(crate) struct ChannelFault {
    pub engine: u32,
    pub chid: u32,
    pub xid: u32,
    pub mmu_va: Option<u64>,
}

impl ChannelFault {
    // R570 rpc_rc_triggered_v17_02 (gb202-gsp.md). Only a PF-local,
    // fatal channel-scope report requiring no RM callback is routable.
    // MMU_FAULT_QUEUED alone carries no verified ownership information.
    fn parse(payload: &[u8]) -> Option<Self> {
        if payload.len() < 48 || le32(payload, 8) != 0 || le32(payload, 12) != 2
            || le32(payload, 16) == 0 || le32(payload, 20) != 1 || payload[40] != 0
            || le32(payload, 44) as usize != payload.len() - 48 { return None; }
        let va = le64(payload, 28);
        Some(Self { engine: le32(payload, 0), chid: le32(payload, 4), xid: le32(payload, 16),
            mmu_va: (va != 0 || le32(payload, 36) != 0).then_some(va) })
    }
}

/// The firmware posts one record per failed check, in a polling loop hundreds of the same:
/// each is logged once, with its count when another message follows. The next `dump`
/// records are also logged whole, as the bytes that name the check.
#[derive(Default)]
struct RecordLog {
    last: Option<String>,
    repeats: u32,
    dump: u8,
}

impl RecordLog {
    fn message(&mut self, function: u32, payload: &[u8], log: Option<fn(&str)>) {
        let Some(log) = log else { return };
        let record = function == NV_VGPU_MSG_EVENT_R570_GSP_POST_NOCAT_RECORD;
        if record && self.dump != 0 {
            self.dump -= 1;
            log(&format!("R570 NOCAT record of {} bytes (zero rows left out)", payload.len()));
            for (row, bytes) in payload.chunks(16).enumerate().filter(|(_, bytes)| bytes.iter().any(|&b| b != 0)) {
                let words: Vec<String> = bytes.chunks(4).map(|word| word.iter().map(|b| format!("{b:02x}")).collect()).collect();
                log(&format!("R570 NOCAT +{:03x} {}", row * 16, words.join(" ")));
            }
        }
        let text = record.then(|| ascii_runs(payload.get(24..).unwrap_or_default(), 240));
        if text.is_some() && text == self.last {
            self.repeats += 1;
            return;
        }
        let repeats = core::mem::take(&mut self.repeats);
        if repeats != 0 {
            log(&format!("R570 NOCAT {repeats} more of the last"));
        }
        if let Some(text) = &text {
            log(&format!("R570 NOCAT text={text}"));
        }
        self.last = text;
    }
}

/// An event under `abi`'s numbers (or the protocol's event range).
fn profile_is_event(abi: &GspAbiProfile, function: u32) -> bool {
    function == abi.rpc_ev_gsp_init_done || function == abi.rpc_ev_run_cpu_sequencer || function == abi.rpc_ev_rc_triggered || is_event(function)
}

fn ascii_runs(bytes: &[u8], max_chars: usize) -> String {
    let mut out = String::new();
    let mut run = Vec::new();
    for &b in bytes {
        if (0x20..=0x7e).contains(&b) {
            run.push(b);
        } else {
            if run.len() >= 4 {
                if !out.is_empty() {
                    out.push('|');
                }
                if let Ok(s) = core::str::from_utf8(&run) {
                    out.push_str(s.trim());
                }
                if out.len() >= max_chars {
                    out.truncate(max_chars);
                    return out;
                }
            }
            run.clear();
        }
    }
    if run.len() >= 4 && out.len() < max_chars {
        if !out.is_empty() {
            out.push('|');
        }
        if let Ok(s) = core::str::from_utf8(&run) {
            out.push_str(s.trim());
        }
        if out.len() > max_chars {
            out.truncate(max_chars);
        }
    }
    out
}

fn r570_notice(function: u32, payload: &[u8], log_sink: Option<fn(&str)>) -> Option<&'static str> {
    if let Some(log) = log_sink {
        match function {
            NV_VGPU_MSG_EVENT_R570_UCODE_LIBOS_PRINT => {
                for chunk in payload.chunks(256) {
                    let text: String = String::from_utf8_lossy(chunk).chars()
                        .map(|c| if c.is_control() { ' ' } else { c }).collect();
                    if !text.trim().is_empty() {
                        log(&format!("R570 LIBOS_PRINT {}", text.trim_end()));
                    }
                }
            }
            NV_VGPU_MSG_EVENT_R570_OS_ERROR_LOG | NV_VGPU_MSG_EVENT_R570_RC_TRIGGERED |
            NV_VGPU_MSG_EVENT_R570_MMU_FAULT_QUEUED | NV_VGPU_MSG_EVENT_R570_GSP_LOCKDOWN_NOTICE |
            NV_VGPU_MSG_EVENT_R570_FECS_ERROR | NV_VGPU_MSG_EVENT_R570_RECOVERY_ACTION => {
                log(&format!("R570 event={function:#x} bytes={} prefix={:02x?}", payload.len(), &payload[..payload.len().min(64)]));
                if function == NV_VGPU_MSG_EVENT_R570_RC_TRIGGERED && payload.len() >= 48 {
                    let fault_va = (u64::from(le32(payload, 0x20)) << 32) | u64::from(le32(payload, 0x1c));
                    log(&format!(
                        "R570 RC hdr eng={:#x} chid={} level={} xid={} scope={} mmu_va={fault_va:#x} mmu_type={:#x} journal={}B",
                        le32(payload, 0x00), le32(payload, 0x04), le32(payload, 0x0c),
                        le32(payload, 0x10), le32(payload, 0x14), le32(payload, 0x24), le32(payload, 0x2c)
                    ));
                    let j = &payload[48..];
                    let words_end = j.len().min(256) & !3;
                    let mut hex = String::new();
                    for chunk in j[..words_end].chunks_exact(4) {
                        let w = u32::from_le_bytes(chunk.try_into().unwrap());
                        if !hex.is_empty() {
                            hex.push(' ');
                        }
                        hex.push_str(&format!("{w:08x}"));
                    }
                    if !hex.is_empty() {
                        log(&format!("R570 RC j[0..{words_end}]={hex}"));
                    }
                    let txt = ascii_runs(j, 400);
                    if !txt.is_empty() {
                        log(&format!("R570 RC text={txt}"));
                    }
                }
            }
            _ => {}
        }
    }
    match function {
        NV_VGPU_MSG_EVENT_R570_RC_TRIGGERED => Some("R570 RC_TRIGGERED"),
        NV_VGPU_MSG_EVENT_R570_MMU_FAULT_QUEUED => Some("R570 MMU_FAULT_QUEUED"),
        _ => None,
    }
}

impl<'a, T: NvTransport> GspRpcChannel<'a, T> {
    /// Two queues of `cmdq_bytes` / `msgq_bytes` of ring, each after its header page, speaking
    /// the Mock-Blackwell's RPC numbers.
    pub fn new(tx: &'a T, cmdq_bytes: usize, msgq_bytes: usize, irq: u32) -> Result<Self, NvError> {
        Self::new_with_abi(tx, cmdq_bytes, msgq_bytes, irq, &ABI_PROFILE_MOCK)
    }

    /// `new` for the firmware `abi` was resolved for (`gsp_boot::resolve_abi_profile`): every
    /// RPC and event number below comes from it.
    pub fn new_with_abi(tx: &'a T, cmdq_bytes: usize, msgq_bytes: usize, irq: impl Into<Option<u32>>, abi: &'static GspAbiProfile) -> Result<Self, NvError> {
        if abi.uses_r570_queues || abi.kind != FirmwareAbiKind::MockBlackwell {
            return Err(NvError::InvalidArg("separate GSP queues are only valid for Mock-Blackwell"));
        }
        let cmdq = DmaBuf::new(tx, QUEUE_HEADER_LEN + cmdq_bytes, 0)?;
        let msgq = DmaBuf::new(tx, QUEUE_HEADER_LEN + msgq_bytes, 0)?;
        queue_init(&cmdq, cmdq_bytes);
        queue_init(&msgq, msgq_bytes);
        let (cmd_slots, msg_slots) = (queue_slots(&cmdq)?, queue_slots(&msgq)?);
        // The count as it is now: a warm reboot's handle may have counted already.
        let irq = irq.into();
        let irq_seq = irq.map(|handle| tx.irq_seq(handle)).transpose()?.unwrap_or(0);
        let rx = Reassembler::with_continuation(abi.rpc_fn_continuation);
        let transport = RpcTransport::Mock { cmdq, msgq, cmd_slots, msg_slots, tx_seq: 0, rx };
        Ok(Self {
            tx, transport, log_sink: None, irq, irq_seq, events: VecDeque::new(), abi,
            rc_faulted: false, guest_rc: None, teardown_drain: false, timeout_ms: 2000, stats: RpcStats::default(), records: RecordLog::default(),
        })
    }

    /// Prepare both requests and make all queue pages visible before exposing RMARGS.
    pub(crate) fn new_r570(
        tx: &'a T, mut shared: DmaBuf<'a, T>, platform: &gb202::startup::PlatformInfo,
        registry: &[u8], cfg: &NvConfig,
    ) -> Result<Self, NvError> {
        use crate::gsp_boot::gb202::boot::{DmaRegion, SystemMemory};
        let region = DmaRegion { address: shared.dma(), capacity: shared.len() as u64, memory: SystemMemory::Coherent };
        let mut startup = gb202::Queues::initialize(&mut shared, region)?;
        // nvidia.gb202-gsp r3. Queue state carries this PF's cpuRmGfid
        // at slot +76 for startup and every subsequent request.
        const PF_GFID: u32 = 0;
        if !startup.try_startup(&platform.serialize()?, registry, PF_GFID)? {
            return Err(NvError::FirmwareBad("no room for R570 startup"));
        }
        let queues = startup.state;
        shared.sync()?;
        Ok(Self {
            tx, transport: RpcTransport::R570 { shared, queues }, log_sink: cfg.log_sink,
            irq: None, irq_seq: 0, events: VecDeque::new(), abi: &ABI_PROFILE_R570_144,
            rc_faulted: false, guest_rc: None, teardown_drain: false, timeout_ms: cfg.rpc_timeout_ms, stats: RpcStats::default(), records: RecordLog::default(),
        })
    }

    pub(crate) fn r570_rmargs(&self) -> Result<[u8; crate::gsp_boot::PAGE], NvError> {
        // nvidia.gb202-gsp r3, RMARGS +44 for one discrete non-MIG PF.
        const GPU_INSTANCE: u32 = 0;
        match &self.transport {
            RpcTransport::R570 { queues, .. } => Ok(queues.rmargs(GPU_INSTANCE)),
            _ => Err(NvError::InvalidArg("R570 arguments requested on mock queues")),
        }
    }

    pub(crate) fn confirm_idle(&mut self) -> Result<(), NvError> {
        match &self.transport {
            RpcTransport::R570 { shared, queues } => queues.confirm_idle(shared),
            _ => Err(NvError::InvalidArg("R570 shutdown requested on mock queues")),
        }
    }

    /// Logs the next `records` firmware records whole (0 stops), for a check to be named by its bytes.
    pub(crate) fn dump_records(&mut self, records: u8) {
        self.records.dump = records;
    }

    /// The profile this channel speaks.
    pub fn abi(&self) -> &'static GspAbiProfile {
        self.abi
    }

    /// `(cmdq bus address, cmdq ring bytes, msgq bus address, msgq ring bytes)` for the GSP's
    /// arguments.
    pub fn queue_geometry(&self) -> (u64, u32, u64, u32) {
        match &self.transport {
            RpcTransport::Mock { cmdq, cmd_slots, msgq, msg_slots, .. } => {
                (cmdq.dma(), cmd_slots * GSP_MSG_ELEM_ALIGN as u32, msgq.dma(), msg_slots * GSP_MSG_ELEM_ALIGN as u32)
            }
            RpcTransport::R570 { queues, .. } => queues.geometry(),
        }
    }

    fn push(&mut self, function: u32, payload: &[u8]) -> Result<(), NvError> {
        if payload.len() > GSP_MAX_RPC_PAYLOAD_BYTES {
            return Err(NvError::InvalidArg("an RPC larger than GSP_MAX_RPC_PAYLOAD_BYTES"));
        }
        let notify = || {
            // The producer cursor must reach DMA memory before ringing the doorbell.
            fence(Ordering::SeqCst);
            self.tx.bar0_write32(NV_PGSP_QUEUE_HEAD0, 0);
        };
        let wait = |deadline| {
            notify();
            if self.tx.monotonic_ns() >= deadline {
                return Err(NvError::GspTimeout("room in the command queue"));
            }
            self.tx.delay_us(10);
            Ok(())
        };
        match &mut self.transport {
            RpcTransport::Mock { cmdq, cmd_slots, tx_seq, .. } => {
                let elements = split_rpc_with(*tx_seq, function, self.abi.rpc_fn_continuation, 0, payload);
                for e in &elements {
                    let deadline = self.tx.monotonic_ns().saturating_add(u64::from(self.timeout_ms) * 1_000_000);
                    while !ring_push(cmdq, *cmd_slots, e) {
                        wait(deadline)?;
                    }
                    *tx_seq = tx_seq.wrapping_add(1);
                }
            }
            RpcTransport::R570 { shared, queues } => {
                let context = queues.context.ok_or(NvError::InvalidArg("missing R570 startup"))?;
                let deadline = self.tx.monotonic_ns().saturating_add(u64::from(self.timeout_ms) * 1_000_000);
                queues.push_rpc_elements(shared, function, payload, context, || wait(deadline))?;
            }
        }
        notify();
        self.stats.sent += 1;
        Ok(())
    }

    /// Check for published statuses before waiting. During early R570 startup
    /// MSI-X may be unavailable, or a status may arrive without an interrupt.
    /// Returns any R570 fault event reason alongside the message so synchronous
    /// RPC waits can consume the matching reply before surfacing the fault.
    fn recv_raw(&mut self, timeout_ms: u32) -> Result<Option<(Rpc, Option<&'static str>)>, NvError> {
        let deadline = self.tx.monotonic_ns().saturating_add(u64::from(timeout_ms) * 1_000_000);
        loop {
            match &mut self.transport {
                RpcTransport::Mock { msgq, msg_slots, rx, .. } => {
                    while let Some(e) = ring_pop(msgq, *msg_slots)? {
                        if let Some(rpc) = rx.feed(decode_element_with(&e, self.abi.rpc_fn_continuation)?)? {
                            return Ok(Some((rpc, None)));
                        }
                    }
                }
                RpcTransport::R570 { shared, queues } => {
                    if let Some(status) = queues.try_status(shared, true, self.log_sink)? {
                        self.records.message(status.function, status.payload, self.log_sink);
                        let mut fault = r570_notice(status.function, status.payload, self.log_sink);
                        if fault.is_some() {
                            let rc = if status.function == NV_VGPU_MSG_EVENT_R570_RC_TRIGGERED && status.result == NV_OK {
                                ChannelFault::parse(status.payload)
                            } else { None };
                            if self.guest_rc.as_ref().is_some_and(|route| route(rc)) {
                                fault = None;
                            } else {
                                self.rc_faulted = true;
                            }
                        }
                        return Ok(Some(((status.function, status.result, status.payload.to_vec()), fault)));
                    }
                }
            }
            let now = self.tx.monotonic_ns();
            if now >= deadline {
                return Ok(None);
            }
            let Some(irq) = self.irq else {
                self.tx.delay_us((deadline - now).div_ceil(1000).min(200));
                continue;
            };
            let left = ((deadline - now) / 1_000_000).clamp(1, u64::from(u32::MAX)) as u32;
            match self.tx.wait_irq(irq, self.irq_seq, left) {
                Ok(seq) => self.irq_seq = seq,
                Err(NvError::GspTimeout(_)) => {}
                Err(e) => return Err(e),
            }
        }
    }

    #[cfg(test)]
    fn recv(&mut self, timeout_ms: u32) -> Result<Option<Rpc>, NvError> {
        match self.recv_raw(timeout_ms)? {
            Some((_, Some(reason))) if !self.teardown_drain => Err(NvError::FirmwareBad(reason)),
            Some((rpc, _)) => Ok(Some(rpc)),
            None => Ok(None),
        }
    }

    /// Send UNLOADING_GUEST_DRIVER after a faulted trial, draining any late
    /// fault events or orphaned replies from a failed RM teardown so GSP still
    /// executes a clean cooperative halt and WPR2 clear.
    pub(crate) fn send_unload_recover(&mut self, function: u32, payload: &[u8]) -> Result<Vec<u8>, NvError> {
        if !self.abi.uses_r570_queues {
            return self.send_rpc(function, payload);
        }
        self.push(function, payload)?;
        let deadline = self.tx.monotonic_ns().saturating_add(u64::from(self.timeout_ms) * 1_000_000);
        loop {
            let msg = match &mut self.transport {
                RpcTransport::R570 { shared, queues } => queues.try_status(shared, true, self.log_sink)?
                    .map(|s| {
                        self.records.message(s.function, s.payload, self.log_sink);
                        let _ = r570_notice(s.function, s.payload, self.log_sink);
                        (s.function, s.result, s.payload.to_vec())
                    }),
                RpcTransport::Mock { .. } => return self.send_rpc(function, payload),
            };
            if let Some((f, result, body)) = msg {
                if f == function {
                    if result != NV_OK {
                        return Err(NvError::GspRpc { function, status: result });
                    }
                    self.stats.replies += 1;
                    return Ok(body);
                }
                if f == NV_VGPU_MSG_EVENT_R570_GSP_RUN_CPU_SEQUENCER {
                    self.run_cpu_sequencer(&body)?;
                }
                continue;
            }
            if self.tx.monotonic_ns() >= deadline {
                return Err(NvError::GspTimeout("R570 UNLOADING_GUEST_DRIVER"));
            }
            self.tx.delay_us(200);
        }
    }

    /// Service boot-time requests immediately on R570. Keep client events for
    /// `poll_event` without letting an event stream renew the reply timeout.
    pub fn send_rpc(&mut self, function: u32, payload: &[u8]) -> Result<Vec<u8>, NvError> {
        let (status, body) = self.exchange(function, payload)?;
        if status != NV_OK { return Err(NvError::GspRpc { function, status }); }
        Ok(body)
    }

    // Keep the body on an outer failure so a diagnostic can report both
    // status words without retrying a potentially state-changing operation.
    fn exchange(&mut self, function: u32, payload: &[u8]) -> Result<(u32, Vec<u8>), NvError> {
        self.push(function, payload)?;
        let deadline = self.tx.monotonic_ns().saturating_add(u64::from(self.timeout_ms) * 1_000_000);
        let mut left = self.timeout_ms;
        let mut deferred_fault: Option<&'static str> = None;
        loop {
            let Some(((f, result, body), fault)) = self.recv_raw(left)? else {
                return Err(NvError::GspTimeout("an RPC reply"));
            };
            if profile_is_event(self.abi, f) {
                if let Some(reason) = fault {
                    deferred_fault.get_or_insert(reason);
                }
                if self.abi.uses_r570_queues {
                    let now = self.tx.monotonic_ns();
                    if now >= deadline {
                        return Err(NvError::GspTimeout("an RPC reply"));
                    }
                    let handled = match f {
                        NV_VGPU_MSG_EVENT_R570_GSP_RUN_CPU_SEQUENCER => {
                            self.run_cpu_sequencer(&body)?;
                            true
                        }
                        NV_VGPU_MSG_EVENT_R570_RC_TRIGGERED | NV_VGPU_MSG_EVENT_R570_MMU_FAULT_QUEUED |
                        NV_VGPU_MSG_EVENT_R570_UCODE_LIBOS_PRINT | NV_VGPU_MSG_EVENT_R570_OS_ERROR_LOG |
                        NV_VGPU_MSG_EVENT_R570_GSP_LOCKDOWN_NOTICE | NV_VGPU_MSG_EVENT_R570_GSP_POST_NOCAT_RECORD |
                        NV_VGPU_MSG_EVENT_R570_FECS_ERROR | NV_VGPU_MSG_EVENT_R570_RECOVERY_ACTION => true,
                        _ => self.teardown_drain,
                    };
                    left = deadline.saturating_sub(self.tx.monotonic_ns()).div_ceil(1_000_000) as u32;
                    if handled {
                        self.stats.events += 1;
                        continue;
                    }
                }
                if self.events.len() >= GSP_MAX_BUFFERED_EVENTS {
                    return Err(NvError::FirmwareBad("more GSP events than the driver buffers"));
                }
                self.stats.events += 1;
                self.events.push_back((f, body));
                continue;
            }
            if f != function {
                return Err(NvError::FirmwareBad("an RPC reply to another function"));
            }
            self.stats.replies += 1;
            if !self.teardown_drain {
                if let Some(reason) = deferred_fault {
                    return Err(NvError::FirmwareBad(reason));
                }
            }
            return Ok((result, body));
        }
    }

    /// The next event the GSP posted, waiting up to `timeout_ms`.
    pub fn poll_event(&mut self, timeout_ms: u32) -> Result<Option<(u32, Vec<u8>)>, NvError> {
        if let Some(e) = self.events.pop_front() {
            return Ok(Some(e));
        }
        match self.recv_raw(timeout_ms)? {
            Some(((f, _, body), fault)) => {
                if !self.teardown_drain {
                    if let Some(reason) = fault {
                        return Err(NvError::FirmwareBad(reason));
                    }
                }
                if profile_is_event(self.abi, f) {
                    self.stats.events += 1;
                    Ok(Some((f, body)))
                } else {
                    Err(NvError::FirmwareBad("an RPC reply nobody asked for"))
                }
            }
            None => Ok(None),
        }
    }

    /// Runs a `GSP_RUN_CPU_SEQUENCER` script GSP-RM sent.
    pub fn run_cpu_sequencer(&mut self, seq_payload: &[u8]) -> Result<(), NvError> {
        let run = if self.abi.uses_r570_queues {
            run_sequencer_r570(self.tx, seq_payload, self.log_sink)?
        } else {
            run_sequencer(self.tx, seq_payload)?
        };
        self.stats.sequencer_ops += run.ops;
        Ok(())
    }

    // --- RM objects ---

    fn rm_rpc(&mut self, step: &str, function: u32, payload: &[u8], inner_at: Option<usize>) -> Result<Vec<u8>, NvError> {
        if !self.abi.uses_r570_queues { return self.send_rpc(function, payload); }
        let (outer, body) = self.exchange(function, payload).inspect_err(|err| {
            if let Some(log) = self.log_sink {
                log(&format!("[nv-m1d] {step} rpc={function} no valid reply ({err})"));
            }
        })?;
        // ALLOC_MEMORY has no inline NV_STATUS. Never mistake a returned
        // page descriptor, missing response, or transport failure for NV_OK.
        let inner = inner_at.filter(|&at| at + 4 <= body.len()).map(|at| le32(&body, at));
        if outer != NV_OK || inner.is_some_and(|s| s != NV_OK) || inner_at.is_some() && inner.is_none() {
            if let Some(log) = self.log_sink {
                let value = inner.map_or_else(|| "unavailable".to_owned(), |s| format!("{s:#010x}"));
                log(&format!("[nv-m1d] {step} rpc_status={outer:#010x} inner_status={value} rpc={function} bytes={}", body.len()));
            }
            if outer != NV_OK { return Err(NvError::GspRpc { function, status: outer }); }
            if let Some(status) = inner { return Err(NvError::GspRpc { function, status }); }
            return Err(NvError::FirmwareBad("missing R570 inner status"));
        }
        Ok(body)
    }

    pub fn rm_alloc_root(&mut self, h_client: u32) -> Result<(), NvError> {
        if self.abi.uses_r570_queues {
            if h_client == 0 { return Err(NvError::InvalidArg("null R570 client")); }
            // GB202 R570.144 physical page lists require a kernel RM client.
            return self.rm_alloc_step("alloc_root", h_client, 0, h_client, NV01_ROOT,
                &gb202::wire::root(h_client)).map(|_| ());
        }
        let mut p = Vec::new();
        put32(&mut p, h_client);
        put32(&mut p, 0); // process id
        p.extend_from_slice(&{
            let mut name = [0u8; 32];
            name[..10].copy_from_slice(b"makepad-os");
            name
        });
        self.send_rpc(self.abi.rpc_fn_alloc_root, &p).map(|_| ())
    }

    /// Allocates object `h_object` of `class` under `h_parent`; the reply's parameters.
    pub fn rm_alloc(&mut self, h_client: u32, h_parent: u32, h_object: u32, class: u32, params: &[u8]) -> Result<Vec<u8>, NvError> {
        self.rm_alloc_step("rm_alloc", h_client, h_parent, h_object, class, params)
    }

    fn rm_alloc_step(&mut self, step: &str, h_client: u32, h_parent: u32, h_object: u32, class: u32, params: &[u8]) -> Result<Vec<u8>, NvError> {
        let head = self.abi.rm_alloc_header_bytes;
        if !matches!(head, 32 | 44) || params.len() > GSP_MAX_RPC_PAYLOAD_BYTES - head {
            return Err(NvError::InvalidArg("invalid RM_ALLOC request size"));
        }
        let mut p = Vec::with_capacity(head + params.len());
        for v in [h_client, h_parent, h_object, class, NV_OK, params.len() as u32, 0, 0] {
            put32(&mut p, v);
        }
        p.resize(head, 0);
        p.extend_from_slice(params);
        let f = self.abi.rpc_fn_rm_alloc;
        let reply = self.rm_rpc(step, f, &p, Some(16))?;
        self.rm_reply(f, &reply, head, 16)
    }

    pub fn rm_control(&mut self, h_client: u32, h_object: u32, cmd: u32, params: &[u8]) -> Result<Vec<u8>, NvError> {
        const HEAD: usize = 24;
        if params.len() > GSP_MAX_RPC_PAYLOAD_BYTES - HEAD {
            return Err(NvError::InvalidArg("an RPC larger than GSP_MAX_RPC_PAYLOAD_BYTES"));
        }
        let mut p = Vec::with_capacity(HEAD + params.len());
        for v in [h_client, h_object, cmd, NV_OK, params.len() as u32, 0] {
            put32(&mut p, v);
        }
        p.extend_from_slice(params);
        let f = self.abi.rpc_fn_rm_control;
        let step = match cmd {
            NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 => "get_engines",
            NV2080_CTRL_CMD_GPU_GET_CONSTRUCTED_FALCON_INFO => "falcon_info",
            NV2080_CTRL_CMD_GPU_PROMOTE_CTX => "promote_ctx",
            NV2080_CTRL_CMD_GPU_EVICT_CTX => "evict_ctx",
            NV2080_CTRL_CMD_CE_GET_FAULT_METHOD_BUFFER_SIZE => "mthdbuf_size",
            NV0080_CTRL_CMD_DMA_SET_PAGE_DIRECTORY => "set_pdb",
            NV0080_CTRL_CMD_DMA_UNSET_PAGE_DIRECTORY => "unset_pdb",
            NVA06F_CTRL_CMD_BIND => {
                if self.abi.uses_r570_queues && params.len() != 4 {
                    return Err(NvError::InvalidArg("invalid R570 GPFIFO bind size"));
                }
                "bind"
            }
            NVA06C_CTRL_CMD_GPFIFO_SCHEDULE | NVA06F_CTRL_CMD_GPFIFO_SCHEDULE => {
                if self.abi.uses_r570_queues && !matches!(params, [0 | 1, 0]) {
                    return Err(NvError::InvalidArg("invalid R570 GPFIFO schedule parameters"));
                }
                if params.first() == Some(&0) { "disable" } else { "schedule" }
            }
            NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN => "token",
            _ => "rm_control",
        };
        let reply = self.rm_rpc(step, f, &p, Some(12))?;
        self.rm_reply(f, &reply, HEAD, 12)
    }

    pub fn rm_free(&mut self, h_client: u32, h_parent: u32, h_object: u32) -> Result<(), NvError> {
        let mut p = Vec::new();
        for v in [h_client, h_parent, h_object, NV_OK] {
            put32(&mut p, v);
        }
        let f = self.abi.rpc_fn_free;
        let reply = self.rm_rpc("free", f, &p, Some(12))?;
        if reply.len() < 16 {
            return Err(NvError::FirmwareBad("a short FREE reply"));
        }
        if self.abi.uses_r570_queues && reply.len() != 16 {
            return Err(NvError::FirmwareBad("unexpected R570 FREE reply size"));
        }
        match le32(&reply, 12) {
            NV_OK => Ok(()),
            status => Err(NvError::GspRpc { function: f, status }),
        }
    }

    // Both headers put paramsSize immediately after status. R570 slot padding
    // lies outside the RPC length, so the inline bytes must match it exactly.
    fn rm_reply(&self, function: u32, reply: &[u8], head: usize, status_at: usize) -> Result<Vec<u8>, NvError> {
        let params = reply.get(head..).ok_or(NvError::FirmwareBad("a short RM reply"))?;
        let status = le32(reply, status_at);
        if status != NV_OK {
            return Err(NvError::GspRpc { function, status });
        }
        let n = le32(reply, status_at + 4) as usize;
        if self.abi.uses_r570_queues {
            if params.len() != n {
                return Err(NvError::FirmwareBad("unexpected R570 RM parameter extent"));
            }
            if function == self.abi.rpc_fn_rm_alloc && le32(reply, 28) != 0 {
                return Err(NvError::FirmwareBad("nonzero R570 RM_ALLOC reserved field"));
            }
        }
        params.get(..n).map(<[u8]>::to_vec).ok_or(NvError::FirmwareBad("RM reply parameters past the reply"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::SimNvTransport;
    use std::cell::RefCell;

    #[test]
    fn only_complete_pf_fatal_reports_without_callbacks_can_be_routed() {
        let mut bytes = [0; 52];
        for (off, value) in [(0, 1u32), (4, 17), (12, 2), (16, 32), (20, 1), (24, 0xe9), (44, 4)] {
            bytes[off..off + 4].copy_from_slice(&value.to_le_bytes());
        }
        let rc = ChannelFault::parse(&bytes).unwrap();
        assert_eq!((rc.engine, rc.chid, rc.xid, rc.mmu_va), (1, 17, 32, None));
        bytes[36] = 3;
        assert_eq!(ChannelFault::parse(&bytes).unwrap().mmu_va, Some(0));
        for n in 0..bytes.len() { assert!(ChannelFault::parse(&bytes[..n]).is_none()); }
        for (off, value) in [(8, 1), (12, 1), (16, 0), (20, 2), (40, 1), (44, 3)] {
            let mut other = bytes;
            other[off] = value;
            assert!(ChannelFault::parse(&other).is_none());
        }
    }

    struct VecRing(RefCell<Vec<u8>>);
    impl RingMem for VecRing {
        fn read(&self, off: usize, dst: &mut [u8]) -> bool {
            dst.copy_from_slice(&self.0.borrow()[off..off + dst.len()]);
            true
        }
        fn write(&self, off: usize, src: &[u8]) -> bool {
            self.0.borrow_mut()[off..off + src.len()].copy_from_slice(src);
            true
        }
    }

    #[test]
    fn a_record_the_firmware_repeats_is_logged_once_with_its_count() {
        static LOG: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        let mut records = RecordLog::default();
        let record = |text: &[u8]| [&[0; 24], text].concat();
        let (a, b) = (record(b"ASSERT\0\0one"), record(b"ASSERT\0\0other"));
        const NOCAT: u32 = NV_VGPU_MSG_EVENT_R570_GSP_POST_NOCAT_RECORD;
        for (function, payload) in [(NOCAT, &a), (NOCAT, &a), (NOCAT, &a), (NOCAT, &b), (76, &b), (76, &b), (NOCAT, &b)] {
            records.message(function, payload, Some(|s| LOG.lock().unwrap().push(s.to_owned())));
        }
        assert_eq!(*LOG.lock().unwrap(), ["R570 NOCAT text=ASSERT", "R570 NOCAT 2 more of the last", "R570 NOCAT text=ASSERT|other", "R570 NOCAT text=ASSERT|other"]);
    }

    #[test]
    fn an_armed_record_is_logged_whole_once() {
        static LOG: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        let mut records = RecordLog { dump: 1, ..RecordLog::default() };
        let mut payload = vec![0u8; 48];
        payload[4..8].copy_from_slice(&0x65u32.to_le_bytes());
        payload[32..38].copy_from_slice(b"ASSERT");
        const NOCAT: u32 = NV_VGPU_MSG_EVENT_R570_GSP_POST_NOCAT_RECORD;
        for function in [76, NOCAT, NOCAT] {
            records.message(function, &payload, Some(|s| LOG.lock().unwrap().push(s.to_owned())));
        }
        assert_eq!(*LOG.lock().unwrap(), [
            "R570 NOCAT record of 48 bytes (zero rows left out)",
            "R570 NOCAT +000 00000000 65000000 00000000 00000000",
            "R570 NOCAT +020 41535345 52540000 00000000 00000000",
            "R570 NOCAT text=ASSERT",
        ]);
    }

    #[test]
    fn framing_checksum_continuation_and_cpu_sequencer() {
        // One element: header fields, padding to whole slots, the checksum.
        let e = encode_element(7, NV_VGPU_MSG_FUNCTION_GSP_RM_CONTROL, 0, 5, b"hello");
        assert_eq!(e.len(), 128, "72 bytes of headers + 5 of payload take two 64-byte slots");
        assert_eq!((le32(&e, 40), le32(&e, 48), le32(&e, 52)), (2, VRPC_SIGNATURE, VRPC_HEADER_VERSION_V3));
        let d = decode_element(&e).expect("a fresh element decodes");
        assert_eq!((d.sequence, d.function, d.length, d.chunk.as_slice()), (7, NV_VGPU_MSG_FUNCTION_GSP_RM_CONTROL, 5, &b"hello"[..]));
        // Any flipped bit, in the payload, the headers or the checksum, is caught.
        for at in [0usize, 33, 36, 50, 72, 76, 127] {
            let mut bad = e.clone();
            bad[at] ^= 0x10;
            assert!(decode_element(&bad).is_err(), "a flipped bit at {at} is caught");
        }

        // A 10 000-byte RPC: three elements, reassembled across the ring's wraparound, twice.
        let payload: Vec<u8> = (0..10_000u32).map(|i| (i * 7 + i / 255) as u8).collect();
        let parts = split_rpc(0, NV_VGPU_MSG_FUNCTION_GSP_RM_ALLOC, 0, &payload);
        assert_eq!(parts.len(), 3, "4024 + 4024 + 1952 bytes");
        assert_eq!(le32(&parts[1], 48 + 16), NV_VGPU_MSG_FUNCTION_CONTINUATION_RECORD);
        let ring = VecRing(RefCell::new(vec![0u8; QUEUE_HEADER_LEN + 16 * 1024]));
        queue_init(&ring, 16 * 1024);
        let slots = queue_slots(&ring).unwrap();
        assert_eq!(slots, 256);
        // Move the pointers near the end, so the elements wrap.
        ring.wr32(QH_WRITE_PTR, 250);
        ring.wr32(QUEUE_RX_OFF, 250);
        let mut rx = Reassembler::default();
        for round in 0..2u32 {
            let seq = 3 * round;
            for p in split_rpc(seq, NV_VGPU_MSG_FUNCTION_GSP_RM_ALLOC, 0, &payload) {
                assert!(ring_push(&ring, slots, &p), "room in the ring");
            }
            let mut got = None;
            while let Some(e) = ring_pop(&ring, slots).unwrap() {
                got = rx.feed(decode_element(&e).unwrap()).unwrap().or(got);
            }
            assert_eq!(got, Some((NV_VGPU_MSG_FUNCTION_GSP_RM_ALLOC, 0, payload.clone())), "round {round} reassembles byte for byte");
        }
        assert_eq!(ring.rd32(QH_WRITE_PTR), ring.rd32(QUEUE_RX_OFF), "the ring is empty again");
        // A full ring refuses; an element out of sequence and a stray continuation are refused.
        let big = encode_element(0, 1, 0, GSP_MSG_MAX_CHUNK as u32, &vec![0u8; GSP_MSG_MAX_CHUNK]);
        let mut pushed = 0;
        while ring_push(&ring, slots, &big) {
            pushed += 1;
        }
        assert_eq!(pushed, 3, "three 64-slot elements fill 255 usable slots");
        let mut fresh = Reassembler::default();
        assert!(fresh.feed(decode_element(&encode_element(1, 5, 0, 0, &[])).unwrap()).is_err(), "sequence 1 before 0");
        let mut fresh = Reassembler::default();
        assert!(fresh.feed(decode_element(&encode_element(0, NV_VGPU_MSG_FUNCTION_CONTINUATION_RECORD, 0, 1, &[9])).unwrap()).is_err(), "a stray continuation");

        // The CPU sequencer against the Mock-Blackwell's registers.
        let tx = SimNvTransport::default();
        tx.pci_cfg_write32(0x04, 0x0006).unwrap(); // memory decode and bus mastering
        let script = encode_sequencer(&[
            (GSP_SEQ_BUF_OPCODE_REG_WRITE, &[NV_PGC6_BSI_SECURE_SCRATCH_14, 0x1234_5678]),
            (GSP_SEQ_BUF_OPCODE_REG_MODIFY, &[NV_PGC6_BSI_SECURE_SCRATCH_14, 0x0000_FF00, 0x0000_AB00]),
            (GSP_SEQ_BUF_OPCODE_REG_POLL, &[NV_PGC6_AON_SECURE_SCRATCH_GROUP_05, 1, 1, 100, 0]),
            (GSP_SEQ_BUF_OPCODE_DELAY_US, &[25]),
            (GSP_SEQ_BUF_OPCODE_REG_STORE, &[NV_PMC_BOOT_42, 0]),
            (GSP_SEQ_BUF_OPCODE_REG_STORE, &[NV_PGC6_BSI_SECURE_SCRATCH_14, 3]),
        ]);
        let t0 = tx.monotonic_ns();
        let run = run_sequencer(&tx, &script).expect("the script runs");
        assert_eq!(run.ops, 6);
        assert_eq!(tx.bar0_read32(NV_PGC6_BSI_SECURE_SCRATCH_14), 0x1234_AB78, "WRITE then MODIFY of the masked byte");
        assert_eq!(run.save_area[0], MOCK_GB202_BOOT42, "STORE saved BOOT_42");
        assert_eq!(run.save_area[3], 0x1234_AB78, "STORE saved the modified register");
        assert!(tx.monotonic_ns() - t0 >= 25_000, "DELAY_US waited");
        let bad = encode_sequencer(&[(0x77, &[])]);
        assert!(run_sequencer(&tx, &bad).is_err(), "an unknown opcode is refused");
        let stuck = encode_sequencer(&[(GSP_SEQ_BUF_OPCODE_REG_POLL, &[NV_PGC6_BSI_SECURE_SCRATCH_14, 1, 1, 50, 0])]);
        assert_eq!(run_sequencer(&tx, &stuck), Err(NvError::GspTimeout("a sequencer register poll")), "a poll that never matches times out");
    }

    #[test]
    fn r570_sequencer_preflights_every_command_before_any_write() {
        use crate::transport::tap::{TapEvent, TapTransport};

        let sim = SimNvTransport::default();
        sim.pci_cfg_write32(4, 6).unwrap();
        let tx = TapTransport::new(&sim, false);
        let scratch = NV_PGC6_BSI_SECURE_SCRATCH_14;
        let valid = encode_sequencer(&[
            (0, &[scratch, 0x5555]), (1, &[scratch, 0xff, 0xabcd]),
            (2, &[scratch, 0xff, 0xcd, 10, 0]), (3, &[31]), (4, &[scratch, 7]),
        ]);
        let run = run_sequencer_r570(&tx, &valid, None).unwrap();
        assert_eq!((run.ops, run.save_area[7], run.resumed), (5, 0x55cd, false));
        assert_eq!(tx.take_events(), [TapEvent::Bar0Write(scratch, 0x5555), TapEvent::Bar0Write(scratch, 0x55cd)]);
        for (opcode, args, addr) in [
            (0, &[0x112000, 1][..], 0x112000), (1, &[0, 0, 0], 0),
            (0, &[scratch + 2, 1], scratch + 2), (0, &[NV_PGSP_RISCV_CPUCTL, 1 << 8], NV_PGSP_RISCV_CPUCTL),
            (2, &[scratch, 1, 0, 4_000_001, 0], scratch), (3, &[4_000_001], 0),
            (4, &[scratch, 8], scratch), (4, &[0x0400_0000, 0], 0x0400_0000),
            (5, &[], 0), (6, &[], 0), (7, &[], 0), (8, &[], 0), (0xff, &[], 0),
            (1, &[scratch, 1], scratch),
        ] {
            let script = encode_sequencer(&[(0, &[scratch, 123]), (opcode, args)]);
            assert_eq!(run_sequencer_r570(&tx, &script, None), Err(NvError::SequencerRejected { opcode, addr }));
            assert!(tx.take_events().is_empty());
        }
        let mut bad = valid.clone();
        bad[4] = 1;
        for bytes in [&valid[..39], &valid[..valid.len() - 1], &bad[..]] {
            assert!(run_sequencer_r570(&tx, bytes, None).is_err());
        }
        assert!(tx.take_events().is_empty());
    }

    #[test]
    fn rpc_bounds_reject_oversized_payload_and_event_flood() {
        // A first element announcing more than 2 MiB, and empty or oversized continuations.
        let huge = encode_element(0, NV_VGPU_MSG_FUNCTION_GSP_RM_CONTROL, 0, (GSP_MAX_RPC_PAYLOAD_BYTES + 1) as u32, &[1, 2, 3]);
        assert_eq!(decode_element(&huge).err(), Some(NvError::FirmwareBad("an RPC larger than the driver takes")));
        let at_limit = encode_element(0, NV_VGPU_MSG_FUNCTION_GSP_RM_CONTROL, 0, GSP_MAX_RPC_PAYLOAD_BYTES as u32, &vec![7u8; GSP_MSG_MAX_CHUNK]);
        assert!(decode_element(&at_limit).is_ok(), "exactly 2 MiB announced is taken");
        let empty = encode_element(1, NV_VGPU_MSG_FUNCTION_CONTINUATION_RECORD, 0, 0, &[]);
        assert_eq!(decode_element(&empty).err(), Some(NvError::FirmwareBad("an empty or oversized continuation record")));
        let mut rx = Reassembler::default();
        let e = RpcElement { sequence: 0, function: 9, rpc_result: 0, rpc_result_private: 0, length: (GSP_MAX_RPC_PAYLOAD_BYTES + 64) as u32, chunk: vec![0; 16] };
        assert!(rx.feed(e).is_err(), "the reassembler refuses an oversized RPC too");
        let mut rx = Reassembler::default();
        rx.feed(RpcElement { sequence: 0, function: 9, rpc_result: 0, rpc_result_private: 0, length: 8, chunk: vec![1; 4] }).unwrap();
        let cont = RpcElement { sequence: 1, function: NV_VGPU_MSG_FUNCTION_CONTINUATION_RECORD, rpc_result: 0, rpc_result_private: 0, length: 0, chunk: Vec::new() };
        assert_eq!(rx.feed(cont).err(), Some(NvError::FirmwareBad("an empty continuation record")));

        // A firmware with its own continuation number: split, decoded and reassembled by it,
        // while the mock's number is then an ordinary (first) element.
        const CONT: u32 = 0x77;
        let payload: Vec<u8> = (0..9000u32).map(|i| (i ^ (i >> 3)) as u8).collect();
        let parts = split_rpc_with(0, 0x15, CONT, 0, &payload);
        assert_eq!(parts.len(), 3);
        assert_eq!(le32(&parts[1], 48 + 16), CONT);
        let mut rx = Reassembler::with_continuation(CONT);
        let mut got = None;
        for p in &parts {
            got = rx.feed(decode_element_with(p, CONT).unwrap()).unwrap().or(got);
        }
        assert_eq!(got, Some((0x15, 0, payload.clone())), "a custom continuation id reassembles");
        assert!(Reassembler::default().feed(decode_element(&parts[0]).unwrap()).unwrap().is_none());
        let mut mock_rx = Reassembler::default();
        mock_rx.feed(decode_element(&parts[0]).unwrap()).unwrap();
        assert!(mock_rx.feed(decode_element(&parts[1]).unwrap()).is_err(), "under the mock's numbers 0x77 is a new RPC before the last one ended");

        // A channel takes its numbers from its profile, and refuses a payload over 2 MiB.
        let tx = SimNvTransport::default();
        let custom: &'static GspAbiProfile = Box::leak(Box::new(GspAbiProfile { rpc_fn_continuation: CONT, rpc_ev_rc_triggered: 0x0FFE, ..ABI_PROFILE_MOCK }));
        let mut ch = GspRpcChannel::new_with_abi(&tx, 64 << 10, 64 << 10, 0, custom).unwrap();
        assert_eq!(ch.abi().rpc_fn_continuation, CONT);
        assert!(profile_is_event(custom, 0x0FFE) && !profile_is_event(&ABI_PROFILE_MOCK, 0x0FFE), "a profile's own event number below the event range");
        assert_eq!(ch.send_rpc(1, &vec![0u8; GSP_MAX_RPC_PAYLOAD_BYTES + 1]).err(), Some(NvError::InvalidArg("an RPC larger than GSP_MAX_RPC_PAYLOAD_BYTES")));

        // An event flood: 257 events ahead of a reply overflow the 256 the channel keeps.
        let RpcTransport::Mock { msgq, msg_slots, .. } = &ch.transport else { panic!("expected mock queues") };
        for seq in 0..=GSP_MAX_BUFFERED_EVENTS as u32 {
            let ev = encode_element(seq, if seq % 2 == 0 { 0x0FFE } else { NV_VGPU_MSG_EVENT_GSP_INIT_DONE }, 0, 4, &seq.to_le_bytes());
            assert!(ring_push(msgq, *msg_slots, &ev), "room for event {seq}");
        }
        assert_eq!(ch.send_rpc(NV_VGPU_MSG_FUNCTION_GSP_RM_CONTROL, &[]).err(), Some(NvError::FirmwareBad("more GSP events than the driver buffers")));
        assert_eq!(ch.events.len(), GSP_MAX_BUFFERED_EVENTS, "exactly the bound was kept");
        assert_eq!(ch.poll_event(0).unwrap().map(|e| e.0), Some(0x0FFE), "the profile's event number was buffered as an event");
    }
}
