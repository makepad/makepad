//! Channel ring buffers, monotonic stamp fences, register lists, and SKU command stream encoders.
//!
//! Implements the ring and `AGXSKUEncoder` binary packet formats from
//! `docs/hw-specs/apple-m4-agx-g16g.md` (§3.3, §4): coherent `DataMasterRing` (`0x1800`),
//! `DeviceControlRing` (`0x4000`), `Event`/`Fault`/`FWLog` reader, monotonic stamp tracking,
//! `9`/`14`/`20`-entry register lists, and `FastBlit` / `TA` / `3D` / `Event` / `TimeStamp` streams.
//! The firmware channel table, ring pointer blocks, and channel message codecs live in `channels`.
#![forbid(unsafe_code)]

use alloc::vec::Vec;

use crate::regs::{AgxMemError, UatMemory};

mod channels;
mod g16g;
pub use g16g::*;
pub use channels::*;

pub const DATA_MASTER_ENTRY_BYTES: usize = 24;
pub const DATA_MASTER_RING_CAPACITY: usize = 256;
pub const DATA_MASTER_RING_BYTES: usize = DATA_MASTER_ENTRY_BYTES * DATA_MASTER_RING_CAPACITY; // 0x1800

pub const DEVICE_CONTROL_ENTRY_BYTES: usize = 64;
pub const DEVICE_CONTROL_RING_CAPACITY: usize = 256;
pub const DEVICE_CONTROL_RING_BYTES: usize = DEVICE_CONTROL_ENTRY_BYTES * DEVICE_CONTROL_RING_CAPACITY; // 0x4000

pub const MEM_DESCRIPTOR_ENTRY_BYTES: usize = 24;
pub const MAX_REG_LIST_ENTRIES: usize = (u16::MAX as usize) / REG_LIST_ENTRY_BYTES; // 5461
pub const MAX_IN_FLIGHT_STAMPS: u32 = 1 << 30;

const _: () = assert!(DATA_MASTER_RING_BYTES == 0x1800);
const _: () = assert!(DEVICE_CONTROL_RING_BYTES == 0x4000);

/// SKU stream record opcodes (`u32 @ +0x00`, `§3.3`).
pub const SKU_OP_TIMESTAMP: u32 = 0x0000_0003;
pub const SKU_OP_TIMESTAMP_END: u32 = 0x8000_0003;
pub const SKU_OP_EVENT: u32 = 0x0000_0004;
pub const SKU_OP_EVENT_ALT: u32 = 0x0800_0004;
pub const SKU_OP_EVENT_END: u32 = 0x8000_0004;
pub const SKU_OP_EVENT_3D_END: u32 = 0x8800_0004;
pub const SKU_OP_TA: u32 = 0x0000_0006;
pub const SKU_OP_3D: u32 = 0x0000_0007;
pub const SKU_OP_3D_SUB: u32 = 0x0000_0008;
pub const SKU_OP_FAST_BLIT: u32 = 0x0000_000a;
pub const SKU_OP_TERMINATOR: u32 = 0x4000_0002;

pub const SKU_SIZE_TIMESTAMP: usize = 0x4c;
pub const SKU_SIZE_EVENT: usize = 0x14;
pub const SKU_SIZE_TA: usize = 0x94;
pub const SKU_SIZE_3D: usize = 0x1e8;
pub const SKU_SIZE_3D_SUB: usize = 0xbc;
pub const SKU_SIZE_FAST_BLIT: usize = 0x84;
pub const SKU_SIZE_TERMINATOR: usize = 0x04;
const SKU_3D_EMBED_OFF: usize = 0xb0;

/// G16 SKU config tag (`0xf518`, `§3.3`, `§4.1`, `§4.2`).
pub const G16_SKU_CONFIG_TAG: u32 = 0xf518;
pub const REG_LIST_ENTRY_BYTES: usize = 12;
pub const REG_LIST_INIT_HEADER: u32 = 0x000c_0001;

pub const FAST_BLIT_REG_IDS: [u32; 9] = [
    0x15378, 0x15380, 0x15368, 0x15370, 0x15130, 0x15138, 0x10018, 0x100b0, 0x16030,
];

pub const TA_REG_IDS: [u32; 14] = [
    0x10140, 0x10148, 0x10138, 0x10110, 0x10118, 0x1c038, 0x1c0a0, 0x1c030, 0x1c050, 0x1c060,
    0x1c9c8, 0x1c9c0, 0x1c9b0, 0x1c9b8,
];

pub const THREE_D_REG_IDS: [u32; 20] = [
    0x10008, 0x10018, 0x100a0, 0x100b0, 0x100d8, 0x10790, 0x15378, 0x15380, 0x15368, 0x15370,
    0x15130, 0x15138, 0x15068, 0x15070, 0x15108, 0x15100, 0x0a300, 0x16058, 0x16030, 0x16098,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RingError {
    Full,
    Empty,
    InvalidCapacity,
    InvalidAddress,
    CorruptIndices,
    TooManyInFlightStamps,
    TooManyRegEntries(usize),
    InvalidRegId(u32),
    UnsupportedSubRecordCount(u32),
    BufferTooSmall,
    UnknownOpcode(u32),
    TruncatedRecord { opcode: u32, needed: usize, remaining: usize },
    MissingTerminator,
    TrailingBytesAfterTerminator(usize),
    /// A firmware channel message whose length matches no layout of its type.
    InvalidMsgLength(usize),
    UnknownMsgType(u32),
    MsgTypeMismatch { expected: u32, got: u32 },
    Memory(AgxMemError),
}

impl From<AgxMemError> for RingError {
    fn from(e: AgxMemError) -> Self {
        Self::Memory(e)
    }
}

/// Physical addresses of ring scratch indices (`AGXAcceleratorRingScratchRAM`, `§3.3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RingScratchAddrs {
    pub read_idx_pa: u64,
    pub write_idx_pa: u64,
    pub cfi_idx_pa: u64,
}

impl RingScratchAddrs {
    pub const fn validate(self) -> Result<(), RingError> {
        if (self.read_idx_pa & 3) != 0 || (self.write_idx_pa & 3) != 0 || (self.cfi_idx_pa & 3) != 0 {
            return Err(RingError::InvalidAddress);
        }
        if self.read_idx_pa == self.write_idx_pa
            || self.read_idx_pa == self.cfi_idx_pa
            || self.write_idx_pa == self.cfi_idx_pa
        {
            return Err(RingError::InvalidAddress);
        }
        Ok(())
    }
}

/// Power-of-two ring buffer backed by coherent [`UatMemory`].
pub struct RingChannel<const ENTRY_BYTES: usize, const CAPACITY: usize> {
    ring_pa: u64,
    scratch: RingScratchAddrs,
    local_read_idx: u32,
    local_write_idx: u32,
}

impl<const ENTRY_BYTES: usize, const CAPACITY: usize> RingChannel<ENTRY_BYTES, CAPACITY> {
    /// Attaches to an existing ring in shared RAM and syncs `read_idx`/`write_idx` coherently.
    pub fn attach(
        mem: &mut impl UatMemory,
        ring_pa: u64,
        scratch: RingScratchAddrs,
    ) -> Result<Self, RingError> {
        let mut ring = Self::new_unattached(ring_pa, scratch)?;
        ring.sync_from_mem(mem)?;
        Ok(ring)
    }

    pub fn new_unattached(ring_pa: u64, scratch: RingScratchAddrs) -> Result<Self, RingError> {
        if CAPACITY == 0
            || !CAPACITY.is_power_of_two()
            || CAPACITY > (u32::MAX as usize / 2)
            || ENTRY_BYTES == 0
        {
            return Err(RingError::InvalidCapacity);
        }
        scratch.validate()?;
        let ring_bytes = CAPACITY
            .checked_mul(ENTRY_BYTES)
            .and_then(|b| u64::try_from(b).ok())
            .ok_or(RingError::InvalidCapacity)?;
        if (ring_pa & 3) != 0 || ring_pa.checked_add(ring_bytes).is_none() {
            return Err(RingError::InvalidAddress);
        }
        let ring_end = ring_pa + ring_bytes;
        for scratch_pa in [scratch.read_idx_pa, scratch.write_idx_pa, scratch.cfi_idx_pa] {
            let Some(scratch_end) = scratch_pa.checked_add(4) else {
                return Err(RingError::InvalidAddress);
            };
            if scratch_pa < ring_end && ring_pa < scratch_end {
                return Err(RingError::InvalidAddress);
            }
        }
        Ok(Self {
            ring_pa,
            scratch,
            local_read_idx: 0,
            local_write_idx: 0,
        })
    }

    pub const fn capacity(&self) -> usize {
        CAPACITY
    }

    pub const fn ring_pa(&self) -> u64 {
        self.ring_pa
    }

    pub fn sync_from_mem(&mut self, mem: &mut impl UatMemory) -> Result<(u32, u32), RingError> {
        let r = mem.read_u32_coherent(self.scratch.read_idx_pa)?;
        let w = mem.read_u32_coherent(self.scratch.write_idx_pa)?;
        if w.wrapping_sub(r) > CAPACITY as u32 {
            return Err(RingError::CorruptIndices);
        }
        self.local_read_idx = r;
        self.local_write_idx = w;
        Ok((r, w))
    }

    pub fn used_slots(&self) -> u32 {
        self.local_write_idx.wrapping_sub(self.local_read_idx)
    }

    pub fn is_full(&self) -> bool {
        self.used_slots() >= CAPACITY as u32
    }

    pub fn is_empty(&self) -> bool {
        self.used_slots() == 0
    }

    pub const fn write_idx(&self) -> u32 {
        self.local_write_idx
    }

    pub const fn read_idx(&self) -> u32 {
        self.local_read_idx
    }

    /// Enqueues a single entry (producer path), returning the new `write_idx`.
    pub fn push(&mut self, mem: &mut impl UatMemory, entry: &[u8; ENTRY_BYTES]) -> Result<u32, RingError> {
        self.local_read_idx = mem.read_u32_coherent(self.scratch.read_idx_pa)?;
        let used = self.used_slots();
        if used > CAPACITY as u32 {
            return Err(RingError::CorruptIndices);
        }
        if used == CAPACITY as u32 {
            return Err(RingError::Full);
        }
        let slot = (self.local_write_idx as usize) & (CAPACITY - 1);
        let slot_pa = self.ring_pa + (slot * ENTRY_BYTES) as u64;
        mem.write_bytes(slot_pa, entry)?;
        mem.clean_invalidate(slot_pa, ENTRY_BYTES);

        let next_write = self.local_write_idx.wrapping_add(1);
        mem.write_u32(self.scratch.write_idx_pa, next_write)?;
        mem.clean_invalidate(self.scratch.write_idx_pa, 4);
        mem.dsb_sy();
        self.local_write_idx = next_write;
        Ok(next_write)
    }

    /// Dequeues one entry (consumer path for `Event` / `Fault` / `FWLog` rings).
    pub fn pop(&mut self, mem: &mut impl UatMemory, out: &mut [u8; ENTRY_BYTES]) -> Result<bool, RingError> {
        self.local_write_idx = mem.read_u32_coherent(self.scratch.write_idx_pa)?;
        let used = self.used_slots();
        if used > CAPACITY as u32 {
            return Err(RingError::CorruptIndices);
        }
        if used == 0 {
            return Ok(false);
        }
        let slot = (self.local_read_idx as usize) & (CAPACITY - 1);
        let slot_pa = self.ring_pa + (slot * ENTRY_BYTES) as u64;
        mem.invalidate_range(slot_pa, ENTRY_BYTES);
        mem.read_bytes(slot_pa, out)?;

        let next_read = self.local_read_idx.wrapping_add(1);
        mem.write_u32(self.scratch.read_idx_pa, next_read)?;
        mem.clean_invalidate(self.scratch.read_idx_pa, 4);
        mem.dsb_sy();
        self.local_read_idx = next_read;
        Ok(true)
    }
}

pub type DataMasterRing = RingChannel<DATA_MASTER_ENTRY_BYTES, DATA_MASTER_RING_CAPACITY>;
pub type DeviceControlRing = RingChannel<DEVICE_CONTROL_ENTRY_BYTES, DEVICE_CONTROL_RING_CAPACITY>;

/// 24-byte `AGFIAcceleratorDataMasterEntry` wrapper (`[NEEDS-LIVE-PROBE]` inner offsets, `§3.3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DataMasterEntry(pub [u8; DATA_MASTER_ENTRY_BYTES]);

impl DataMasterEntry {
    pub fn from_provisional_parts(stream_gpu_va: u64, context_id: u32, stamp_value: u32, flags: u32) -> Self {
        let mut raw = [0u8; DATA_MASTER_ENTRY_BYTES];
        raw[0..8].copy_from_slice(&stream_gpu_va.to_le_bytes());
        raw[8..12].copy_from_slice(&context_id.to_le_bytes());
        raw[12..16].copy_from_slice(&stamp_value.to_le_bytes());
        raw[16..20].copy_from_slice(&flags.to_le_bytes());
        Self(raw)
    }

    pub const fn as_bytes(&self) -> &[u8; DATA_MASTER_ENTRY_BYTES] {
        &self.0
    }
}

/// 64-byte `AGFIAcceleratorDeviceControlEntry` copied as four 16-byte `q0..q3` vectors (`§3.3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceControlEntry(pub [u8; DEVICE_CONTROL_ENTRY_BYTES]);

impl DeviceControlEntry {
    pub fn from_qwords(q: [u64; 8]) -> Self {
        let mut raw = [0u8; DEVICE_CONTROL_ENTRY_BYTES];
        for (i, word) in q.iter().enumerate() {
            raw[i * 8..(i + 1) * 8].copy_from_slice(&word.to_le_bytes());
        }
        Self(raw)
    }

    pub const fn as_bytes(&self) -> &[u8; DEVICE_CONTROL_ENTRY_BYTES] {
        &self.0
    }
}

/// Monotonic fence / stamp allocator & coherent GPU writeback completion tracker (`§3.3`, `0x8800_0004`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StampTracker {
    next_stamp: u32,
    last_submitted: u32,
    last_completed: u32,
}

impl Default for StampTracker {
    fn default() -> Self {
        Self::new(1)
    }
}

impl StampTracker {
    pub const fn new(initial_next: u32) -> Self {
        let start = if initial_next == 0 { 1 } else { initial_next };
        let prev = if start == 1 { 0 } else { start - 1 };
        Self {
            next_stamp: start,
            last_submitted: prev,
            last_completed: prev,
        }
    }

    /// Allocates the next non-zero monotonic stamp value, enforcing an unambiguous window `< 2^30`.
    pub fn alloc_stamp(&mut self) -> Result<u32, RingError> {
        if self.pending_count() >= MAX_IN_FLIGHT_STAMPS {
            return Err(RingError::TooManyInFlightStamps);
        }
        let val = if self.next_stamp == 0 { 1 } else { self.next_stamp };
        self.last_submitted = val;
        let next = val.wrapping_add(1);
        self.next_stamp = if next == 0 { 1 } else { next };
        Ok(val)
    }

    pub const fn last_submitted(&self) -> u32 {
        self.last_submitted
    }

    pub const fn last_completed(&self) -> u32 {
        self.last_completed
    }

    /// Reads the GPU-updated stamp word coherently and advances `last_completed` only for
    /// non-zero stamps within `[last_completed, last_submitted]`.
    pub fn poll(&mut self, mem: &mut impl UatMemory, stamp_pa: u64) -> Result<u32, RingError> {
        let val = mem.read_u32_coherent(stamp_pa)?;
        if val != 0
            && is_stamp_reached(val, self.last_completed)
            && is_stamp_reached(self.last_submitted, val)
        {
            self.last_completed = val;
        }
        Ok(self.last_completed)
    }

    pub const fn is_complete(&self, target_stamp: u32) -> bool {
        target_stamp != 0 && self.last_completed != 0 && is_stamp_reached(self.last_completed, target_stamp)
    }

    pub const fn pending_count(&self) -> u32 {
        let diff = self.last_submitted.wrapping_sub(self.last_completed);
        if self.last_submitted < self.last_completed && self.last_completed != 0 {
            diff.wrapping_sub(1)
        } else {
            diff
        }
    }
}

#[inline]
pub const fn is_stamp_reached(observed: u32, target: u32) -> bool {
    (observed.wrapping_sub(target) as i32) >= 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegWrite {
    pub reg_id: u32,
    pub is_64bit: bool,
    pub value: u64,
}

impl RegWrite {
    pub const fn new32(reg_id: u32, value: u32) -> Self {
        Self { reg_id, is_64bit: false, value: value as u64 }
    }

    pub const fn new64(reg_id: u32, value: u64) -> Self {
        Self { reg_id, is_64bit: true, value }
    }
}

pub fn encode_reg_list(entries: &[RegWrite]) -> Result<Vec<u8>, RingError> {
    if entries.len() > MAX_REG_LIST_ENTRIES {
        return Err(RingError::TooManyRegEntries(entries.len()));
    }
    for entry in entries {
        if entry.reg_id >= (1u32 << 31) {
            return Err(RingError::InvalidRegId(entry.reg_id));
        }
    }
    let count = entries.len() as u16;
    let byte_size = (entries.len() * REG_LIST_ENTRY_BYTES) as u16;
    let mut out = Vec::with_capacity(4 + entries.len() * REG_LIST_ENTRY_BYTES);
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&byte_size.to_le_bytes());
    for entry in entries {
        let reg_word = entry.reg_id | (u32::from(entry.is_64bit) << 31);
        out.extend_from_slice(&reg_word.to_le_bytes());
        out.extend_from_slice(&entry.value.to_le_bytes());
    }
    Ok(out)
}

pub fn decode_reg_list(buf: &[u8]) -> Result<Vec<RegWrite>, RingError> {
    if buf.len() < 4 {
        return Err(RingError::BufferTooSmall);
    }
    let count = u16::from_le_bytes([buf[0], buf[1]]) as usize;
    let byte_size = u16::from_le_bytes([buf[2], buf[3]]) as usize;
    if byte_size != count * REG_LIST_ENTRY_BYTES || buf.len() < 4 + byte_size {
        return Err(RingError::BufferTooSmall);
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let off = 4 + i * REG_LIST_ENTRY_BYTES;
        let reg_word = read_u32_le(buf, off);
        let val = read_u64_le(buf, off + 4);
        out.push(RegWrite {
            reg_id: reg_word & 0x7fff_ffff,
            is_64bit: (reg_word >> 31) != 0,
            value: val,
        });
    }
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkuTimeStamp {
    pub is_end: bool,
    pub timestamp_gpu_va: u64,
    pub payload: [u8; 64],
}

impl Default for SkuTimeStamp {
    fn default() -> Self {
        Self { is_end: false, timestamp_gpu_va: 0, payload: [0u8; 64] }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkuEvent {
    pub opcode: u32,
    pub stamp_value: u32,
    pub flags: u32,
    pub stamp_gpu_va: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkuTaCommand {
    pub reg_list_gpu_va: u64,
    pub context_id: u32,
    pub config_tag: u32,
    pub active_flag: u32,
}

impl Default for SkuTaCommand {
    fn default() -> Self {
        Self {
            reg_list_gpu_va: 0,
            context_id: 0,
            config_tag: G16_SKU_CONFIG_TAG,
            active_flag: 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sku3dCommand {
    pub reg_list_gpu_va: u64,
    pub sub_record_count: u32,
    pub config_tag: u32,
    pub active_flag: u32,
    pub embedded_sub: Option<[u8; SKU_SIZE_3D_SUB - 4]>,
}

impl Default for Sku3dCommand {
    fn default() -> Self {
        Self {
            reg_list_gpu_va: 0,
            sub_record_count: 0,
            config_tag: G16_SKU_CONFIG_TAG,
            active_flag: 1,
            embedded_sub: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkuFastBlit {
    pub reg_list_gpu_va: u64,
    pub tile_extent_w11: u32,
    pub tile_extent_w12: u32,
    pub mode_w10: u32,
    pub state_q0: [u8; 16],
    pub state_q1: [u8; 16],
    pub flags_count: u32,
    pub aux_ptr_x14: u64,
    pub config_tag: u32,
    pub enable_byte: u8,
}

impl Default for SkuFastBlit {
    fn default() -> Self {
        Self {
            reg_list_gpu_va: 0,
            tile_extent_w11: 0,
            tile_extent_w12: 0,
            mode_w10: 0,
            state_q0: [0u8; 16],
            state_q1: [0u8; 16],
            flags_count: 0,
            aux_ptr_x14: 0,
            config_tag: G16_SKU_CONFIG_TAG,
            enable_byte: 1,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkuRecord {
    TimeStamp(SkuTimeStamp),
    Event(SkuEvent),
    Ta(SkuTaCommand),
    ThreeD(Sku3dCommand),
    ThreeDSub([u8; SKU_SIZE_3D_SUB - 4]),
    FastBlit(SkuFastBlit),
    Terminator,
}

/// Bounds-checked `AGXSKUEncoder` stream builder (`§3.3`, `§4`).
#[derive(Clone, Debug, Default)]
pub struct SkuStreamEncoder {
    bytes: Vec<u8>,
}

impl SkuStreamEncoder {
    pub fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    pub fn push_timestamp(&mut self, ts: &SkuTimeStamp) {
        let op = if ts.is_end { SKU_OP_TIMESTAMP_END } else { SKU_OP_TIMESTAMP };
        let start = self.bytes.len();
        self.bytes.resize(start + SKU_SIZE_TIMESTAMP, 0);
        let rec = &mut self.bytes[start..start + SKU_SIZE_TIMESTAMP];
        rec[0x00..0x04].copy_from_slice(&op.to_le_bytes());
        rec[0x04..0x0c].copy_from_slice(&ts.timestamp_gpu_va.to_le_bytes());
        rec[0x0c..0x4c].copy_from_slice(&ts.payload);
    }

    pub fn push_event(&mut self, ev: &SkuEvent) -> Result<(), RingError> {
        if !matches!(
            ev.opcode,
            SKU_OP_EVENT | SKU_OP_EVENT_ALT | SKU_OP_EVENT_END | SKU_OP_EVENT_3D_END
        ) {
            return Err(RingError::UnknownOpcode(ev.opcode));
        }
        let start = self.bytes.len();
        self.bytes.resize(start + SKU_SIZE_EVENT, 0);
        let rec = &mut self.bytes[start..start + SKU_SIZE_EVENT];
        rec[0x00..0x04].copy_from_slice(&ev.opcode.to_le_bytes());
        rec[0x04..0x08].copy_from_slice(&ev.stamp_value.to_le_bytes());
        rec[0x08..0x0c].copy_from_slice(&ev.flags.to_le_bytes());
        rec[0x0c..0x14].copy_from_slice(&ev.stamp_gpu_va.to_le_bytes());
        Ok(())
    }

    pub fn push_ta(&mut self, ta: &SkuTaCommand) {
        let start = self.bytes.len();
        self.bytes.resize(start + SKU_SIZE_TA, 0);
        let rec = &mut self.bytes[start..start + SKU_SIZE_TA];
        rec[0x00..0x04].copy_from_slice(&SKU_OP_TA.to_le_bytes());
        rec[0x04..0x0c].copy_from_slice(&ta.reg_list_gpu_va.to_le_bytes());
        rec[0x0c..0x10].copy_from_slice(&ta.context_id.to_le_bytes());
        rec[0x78..0x7c].copy_from_slice(&ta.config_tag.to_le_bytes());
        rec[0x84..0x88].copy_from_slice(&ta.active_flag.to_le_bytes());
    }

    pub fn push_3d(&mut self, cmd: &Sku3dCommand) -> Result<(), RingError> {
        let count = u32::from(cmd.embedded_sub.is_some());
        if cmd.sub_record_count != 0 && cmd.sub_record_count != count {
            return Err(RingError::UnsupportedSubRecordCount(cmd.sub_record_count));
        }
        let start = self.bytes.len();
        self.bytes.resize(start + SKU_SIZE_3D, 0);
        let rec = &mut self.bytes[start..start + SKU_SIZE_3D];
        rec[0x00..0x04].copy_from_slice(&SKU_OP_3D.to_le_bytes());
        rec[0x04..0x0c].copy_from_slice(&cmd.reg_list_gpu_va.to_le_bytes());
        rec[0x0c..0x10].copy_from_slice(&count.to_le_bytes());
        rec[0xa0..0xa4].copy_from_slice(&cmd.config_tag.to_le_bytes());
        rec[0xa4..0xa8].copy_from_slice(&cmd.active_flag.to_le_bytes());
        if let Some(sub) = &cmd.embedded_sub {
            rec[SKU_3D_EMBED_OFF..SKU_3D_EMBED_OFF + 4].copy_from_slice(&SKU_OP_3D_SUB.to_le_bytes());
            rec[SKU_3D_EMBED_OFF + 4..SKU_3D_EMBED_OFF + SKU_SIZE_3D_SUB].copy_from_slice(sub);
        }
        Ok(())
    }

    pub fn push_3d_sub(&mut self, body: &[u8; SKU_SIZE_3D_SUB - 4]) {
        let start = self.bytes.len();
        self.bytes.resize(start + SKU_SIZE_3D_SUB, 0);
        let rec = &mut self.bytes[start..start + SKU_SIZE_3D_SUB];
        rec[0x00..0x04].copy_from_slice(&SKU_OP_3D_SUB.to_le_bytes());
        rec[0x04..SKU_SIZE_3D_SUB].copy_from_slice(body);
    }

    pub fn push_fast_blit(&mut self, fb: &SkuFastBlit) {
        let start = self.bytes.len();
        self.bytes.resize(start + SKU_SIZE_FAST_BLIT, 0);
        let rec = &mut self.bytes[start..start + SKU_SIZE_FAST_BLIT];
        rec[0x00..0x04].copy_from_slice(&SKU_OP_FAST_BLIT.to_le_bytes());
        rec[0x04..0x0c].copy_from_slice(&fb.reg_list_gpu_va.to_le_bytes());
        rec[0x14..0x18].copy_from_slice(&fb.tile_extent_w11.to_le_bytes());
        rec[0x18..0x1c].copy_from_slice(&fb.tile_extent_w12.to_le_bytes());
        rec[0x34..0x38].copy_from_slice(&fb.mode_w10.to_le_bytes());
        rec[0x38..0x48].copy_from_slice(&fb.state_q0);
        rec[0x48..0x58].copy_from_slice(&fb.state_q1);
        rec[0x58..0x5c].copy_from_slice(&fb.flags_count.to_le_bytes());
        rec[0x5c..0x64].copy_from_slice(&fb.aux_ptr_x14.to_le_bytes());
        rec[0x64..0x68].copy_from_slice(&fb.config_tag.to_le_bytes());
        rec[0x68] = fb.enable_byte;
        rec[0x83] = 0x00;
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.bytes.extend_from_slice(&SKU_OP_TERMINATOR.to_le_bytes());
        self.bytes
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
}

pub fn decode_sku_stream(bytes: &[u8]) -> Result<Vec<SkuRecord>, RingError> {
    let mut out = Vec::new();
    let mut off = 0usize;
    let mut terminated = false;
    while off < bytes.len() {
        let rem = bytes.len() - off;
        if rem < 4 {
            return Err(RingError::TruncatedRecord { opcode: 0, needed: 4, remaining: rem });
        }
        let op = read_u32_le(bytes, off);
        let size = match op {
            SKU_OP_TIMESTAMP | SKU_OP_TIMESTAMP_END => SKU_SIZE_TIMESTAMP,
            SKU_OP_EVENT | SKU_OP_EVENT_ALT | SKU_OP_EVENT_END | SKU_OP_EVENT_3D_END => SKU_SIZE_EVENT,
            SKU_OP_TA => SKU_SIZE_TA,
            SKU_OP_3D => SKU_SIZE_3D,
            SKU_OP_3D_SUB => SKU_SIZE_3D_SUB,
            SKU_OP_FAST_BLIT => SKU_SIZE_FAST_BLIT,
            SKU_OP_TERMINATOR => SKU_SIZE_TERMINATOR,
            other => return Err(RingError::UnknownOpcode(other)),
        };
        if rem < size {
            return Err(RingError::TruncatedRecord { opcode: op, needed: size, remaining: rem });
        }
        let rec = &bytes[off..off + size];
        let parsed = match op {
            SKU_OP_TIMESTAMP | SKU_OP_TIMESTAMP_END => {
                let mut payload = [0u8; 64];
                payload.copy_from_slice(&rec[0x0c..0x4c]);
                SkuRecord::TimeStamp(SkuTimeStamp {
                    is_end: op == SKU_OP_TIMESTAMP_END,
                    timestamp_gpu_va: read_u64_le(rec, 0x04),
                    payload,
                })
            }
            SKU_OP_EVENT | SKU_OP_EVENT_ALT | SKU_OP_EVENT_END | SKU_OP_EVENT_3D_END => {
                SkuRecord::Event(SkuEvent {
                    opcode: op,
                    stamp_value: read_u32_le(rec, 0x04),
                    flags: read_u32_le(rec, 0x08),
                    stamp_gpu_va: read_u64_le(rec, 0x0c),
                })
            }
            SKU_OP_TA => SkuRecord::Ta(SkuTaCommand {
                reg_list_gpu_va: read_u64_le(rec, 0x04),
                context_id: read_u32_le(rec, 0x0c),
                config_tag: read_u32_le(rec, 0x78),
                active_flag: read_u32_le(rec, 0x84),
            }),
            SKU_OP_3D => {
                let sub_record_count = read_u32_le(rec, 0x0c);
                let embedded_sub = match sub_record_count {
                    0 => None,
                    1 => {
                        let sub_op = read_u32_le(rec, SKU_3D_EMBED_OFF);
                        if sub_op != SKU_OP_3D_SUB {
                            return Err(RingError::UnknownOpcode(sub_op));
                        }
                        let mut body = [0u8; SKU_SIZE_3D_SUB - 4];
                        body.copy_from_slice(&rec[SKU_3D_EMBED_OFF + 4..SKU_3D_EMBED_OFF + SKU_SIZE_3D_SUB]);
                        Some(body)
                    }
                    other => return Err(RingError::UnsupportedSubRecordCount(other)),
                };
                SkuRecord::ThreeD(Sku3dCommand {
                    reg_list_gpu_va: read_u64_le(rec, 0x04),
                    sub_record_count,
                    config_tag: read_u32_le(rec, 0xa0),
                    active_flag: read_u32_le(rec, 0xa4),
                    embedded_sub,
                })
            }
            SKU_OP_3D_SUB => {
                let mut body = [0u8; SKU_SIZE_3D_SUB - 4];
                body.copy_from_slice(&rec[0x04..SKU_SIZE_3D_SUB]);
                SkuRecord::ThreeDSub(body)
            }
            SKU_OP_FAST_BLIT => {
                let mut q0 = [0u8; 16];
                let mut q1 = [0u8; 16];
                q0.copy_from_slice(&rec[0x38..0x48]);
                q1.copy_from_slice(&rec[0x48..0x58]);
                SkuRecord::FastBlit(SkuFastBlit {
                    reg_list_gpu_va: read_u64_le(rec, 0x04),
                    tile_extent_w11: read_u32_le(rec, 0x14),
                    tile_extent_w12: read_u32_le(rec, 0x18),
                    mode_w10: read_u32_le(rec, 0x34),
                    state_q0: q0,
                    state_q1: q1,
                    flags_count: read_u32_le(rec, 0x58),
                    aux_ptr_x14: read_u64_le(rec, 0x5c),
                    config_tag: read_u32_le(rec, 0x64),
                    enable_byte: rec[0x68],
                })
            }
            SKU_OP_TERMINATOR => {
                terminated = true;
                out.push(SkuRecord::Terminator);
                off += size;
                if off != bytes.len() {
                    return Err(RingError::TrailingBytesAfterTerminator(bytes.len() - off));
                }
                break;
            }
            _ => unreachable!(),
        };
        out.push(parsed);
        off += size;
    }
    if !terminated {
        return Err(RingError::MissingTerminator);
    }
    Ok(out)
}

/// The first `N` bytes of `src` as an array, or `None` when `src` is shorter.
pub(crate) fn array_prefix<const N: usize>(src: &[u8]) -> Option<&[u8; N]> {
    src.get(..N).and_then(|head| head.try_into().ok())
}

#[inline]
pub(crate) fn read_u32_le(src: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([src[off], src[off + 1], src[off + 2], src[off + 3]])
}

#[inline]
pub(crate) fn read_u64_le(src: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        src[off], src[off + 1], src[off + 2], src[off + 3], src[off + 4], src[off + 5],
        src[off + 6], src[off + 7],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regs::mock::MockUatMemory;

    #[test]
    fn ring_wraparound_attach_and_stamp_false_completion_guards() {
        let mut mem = MockUatMemory::new(0x10_0000_0000);
        let ring_pa = mem.alloc_page_16k().unwrap();
        let scratch_pa = mem.alloc_page_16k().unwrap();
        let scratch = RingScratchAddrs {
            read_idx_pa: scratch_pa,
            write_idx_pa: scratch_pa + 4,
            cfi_idx_pa: scratch_pa + 8,
        };

        assert_eq!(
            DeviceControlRing::new_unattached(
                ring_pa,
                RingScratchAddrs { read_idx_pa: ring_pa + 64, ..scratch }
            )
            .err(),
            Some(RingError::InvalidAddress)
        );
        mem.write_u32(scratch.read_idx_pa, u32::MAX - 2).unwrap();
        mem.write_u32(scratch.write_idx_pa, u32::MAX - 2).unwrap();
        let mut dc_ring = DeviceControlRing::attach(&mut mem, ring_pa, scratch).unwrap();

        for i in 0..DEVICE_CONTROL_RING_CAPACITY {
            let entry = DeviceControlEntry::from_qwords([i as u64, 1, 2, 3, 4, 5, 6, 7]);
            dc_ring.push(&mut mem, entry.as_bytes()).unwrap();
        }
        assert!(dc_ring.is_full());
        assert_eq!(dc_ring.push(&mut mem, &[0u8; DEVICE_CONTROL_ENTRY_BYTES]), Err(RingError::Full));

        for i in 0..4u64 {
            let mut out = [0u8; DEVICE_CONTROL_ENTRY_BYTES];
            assert!(dc_ring.pop(&mut mem, &mut out).unwrap());
            assert_eq!(u64::from_le_bytes(out[0..8].try_into().unwrap()), i);
        }
        assert!(!dc_ring.is_full());

        // Zero-initialized or ahead-of-submitted stamp values must NOT complete pending stamps.
        let stamp_pa = scratch_pa + 0x100;
        let mut tracker = StampTracker::new(u32::MAX - 1);
        let s1 = tracker.alloc_stamp().unwrap();
        let s2 = tracker.alloc_stamp().unwrap();
        let s3 = tracker.alloc_stamp().unwrap();
        assert_eq!((s1, s2, s3), (u32::MAX - 1, u32::MAX, 1));
        assert_eq!(tracker.pending_count(), 3);

        mem.write_u32(stamp_pa, 0).unwrap();
        assert_eq!(tracker.poll(&mut mem, stamp_pa).unwrap(), u32::MAX - 2);
        assert!(!tracker.is_complete(s1));

        mem.write_u32(stamp_pa, 500).unwrap();
        assert_eq!(tracker.poll(&mut mem, stamp_pa).unwrap(), u32::MAX - 2);
        assert!(!tracker.is_complete(s1));

        mem.write_u32(stamp_pa, s2).unwrap();
        tracker.poll(&mut mem, stamp_pa).unwrap();
        assert!(tracker.is_complete(s1));
        assert!(tracker.is_complete(s2));
        assert!(!tracker.is_complete(s3));

        mem.write_u32(stamp_pa, s3).unwrap();
        tracker.poll(&mut mem, stamp_pa).unwrap();
        assert!(tracker.is_complete(s3));
        assert_eq!(tracker.pending_count(), 0);
    }

    #[test]
    fn reg_list_and_sku_stream_roundtrip() {
        let regs = [
            RegWrite::new64(FAST_BLIT_REG_IDS[0], 0xdead_beef_1234_5678),
            RegWrite::new32(FAST_BLIT_REG_IDS[8], 0x42),
        ];
        let raw_regs = encode_reg_list(&regs).unwrap();
        assert_eq!(decode_reg_list(&raw_regs).unwrap(), regs);
        let single = encode_reg_list(&[RegWrite::new64(0x15378, 0)]).unwrap();
        assert_eq!(u32::from_le_bytes(single[0..4].try_into().unwrap()), REG_LIST_INIT_HEADER);

        let mut enc = SkuStreamEncoder::new();
        assert_eq!(
            enc.push_event(&SkuEvent { opcode: SKU_OP_TERMINATOR, stamp_value: 0, flags: 0, stamp_gpu_va: 0 }),
            Err(RingError::UnknownOpcode(SKU_OP_TERMINATOR))
        );
        let ts = SkuTimeStamp { is_end: false, timestamp_gpu_va: 0x1000_4000, payload: [0xaa; 64] };
        let fb = SkuFastBlit { reg_list_gpu_va: 0x2000_0000, tile_extent_w11: 60, tile_extent_w12: 34, ..SkuFastBlit::default() };
        let ta = SkuTaCommand { reg_list_gpu_va: 0x4000_0000, context_id: 2, ..SkuTaCommand::default() };
        let d3 = Sku3dCommand {
            reg_list_gpu_va: 0x5000_0000,
            sub_record_count: 1,
            embedded_sub: Some([0x55; SKU_SIZE_3D_SUB - 4]),
            ..Sku3dCommand::default()
        };
        let ev = SkuEvent { opcode: SKU_OP_EVENT_3D_END, stamp_value: 7, flags: 0x10, stamp_gpu_va: 0x6000_0000 };
        enc.push_timestamp(&ts);
        enc.push_fast_blit(&fb);
        enc.push_ta(&ta);
        enc.push_3d(&d3).unwrap();
        enc.push_event(&ev).unwrap();
        let mut stream = enc.finish();

        let decoded = decode_sku_stream(&stream).unwrap();
        assert_eq!(decoded, [
            SkuRecord::TimeStamp(ts),
            SkuRecord::FastBlit(fb),
            SkuRecord::Ta(ta),
            SkuRecord::ThreeD(d3),
            SkuRecord::Event(ev),
            SkuRecord::Terminator,
        ]);

        stream.extend_from_slice(&[1, 2, 3, 4]);
        assert_eq!(decode_sku_stream(&stream), Err(RingError::TrailingBytesAfterTerminator(4)));
    }
}
