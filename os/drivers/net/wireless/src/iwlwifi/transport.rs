//! The iwlwifi PCIe transport: TX queues of TFH transfer descriptors (TFDs), the RX queue of
//! receive buffers, and the context-info blocks the firmware boots from.
//!
//! The layouts are Intel's, used under the BSD-3-Clause option of its driver
//! (`THIRD_PARTY_NOTICES.md` at the repo root), for the families of [`IwlFamily`]:
//!
//! - A TFD is 256 bytes: `num_tbs: u16`, then 25 packed transfer buffers of `len: u16,
//!   addr: u64`. Each queue is a ring of TFDs plus a byte-count table the scheduler reads.
//! - RX: the driver stocks a free ring with 4 KiB receive buffers, each tagged with a buffer id
//!   (`vid` 1..); the device fills one, names it in the used ring and advances a closed counter
//!   in a status word. Gen2 has 8-byte free / 4-byte used entries, Gen3 16 / 32 bytes, Bz 16 / 4.
//!
//! Every ring the device reads must be 256-byte aligned and every receive buffer 4 KiB aligned;
//! an allocator that hands out anything else is refused (and what was taken is given back).
//!
//! Cost: a TX push writes one slot buffer, one TFD and one byte-count word; an RX poll reads the
//! status word, one used entry and one buffer per received packet and restocks it at once.
#![forbid(unsafe_code)]

use super::regs::*;
use super::IwlError;
use alloc::vec::Vec;
use makepad_os_core::drv::{DmaAlloc, DmaMem};

pub const TFD_LEN: usize = 256;
pub const TFH_NUM_TBS: usize = 25;
/// The first transfer buffer of a TFD carries at most this much (the command header).
pub const FIRST_TB_LEN: usize = 20;
pub const CMD_QUEUE_ID: u16 = 0;
pub const CMD_QUEUE_SLOTS: usize = 32;
pub const DATA_QUEUE_SLOTS: usize = 64;
/// One slot: TX command header (32 bytes at most) and an 802.11 MPDU of up to 2304 bytes of
/// body plus header and security overhead.
pub const TX_SLOT_BYTES: usize = 2560;
pub const BC_TABLE_ENTRIES: usize = 1024;
pub const RX_RING: usize = 128;
/// Buffers in circulation: the free ring keeps 8 entries open, as the write index moves in 8s.
pub const RX_BUFFERS: usize = RX_RING - 8;
pub const RB_BYTES: usize = 4096;
pub const RING_ALIGN: u64 = 256;

/// `log2(slots) - 3`, as the context info and the scheduler take a TFD ring's size.
pub const fn tfd_queue_cb_size(slots: usize) -> u32 {
    slots.trailing_zeros() - 3
}

/// `log2(slots)` of an RX ring.
pub const fn rx_queue_cb_size(slots: usize) -> u32 {
    slots.trailing_zeros()
}

fn check_align(bus: u64, align: u64, what: &'static str) -> Result<(), IwlError> {
    if bus % align != 0 {
        return Err(IwlError::Misaligned { what, bus });
    }
    Ok(())
}

fn alloc_zeroed<A: DmaAlloc>(dma: &mut A, bytes: usize) -> Result<A::Buf, IwlError> {
    let buf = dma.alloc(bytes, false).map_err(IwlError::Dma)?;
    buf.write(0, &alloc::vec![0; bytes]);
    Ok(buf)
}

/// Allocates every size in `sizes`, each aligned to its `align`; on any failure gives back what
/// it took.
pub(crate) fn alloc_set<A: DmaAlloc>(dma: &mut A, sizes: &[(usize, u64, &'static str)]) -> Result<Vec<A::Buf>, IwlError> {
    let mut out: Vec<A::Buf> = Vec::with_capacity(sizes.len());
    for &(bytes, align, what) in sizes {
        let got = alloc_zeroed(dma, bytes).and_then(|b| match check_align(b.bus(), align, what) {
            Ok(()) => Ok(b),
            Err(e) => {
                dma.free(b);
                Err(e)
            }
        });
        match got {
            Ok(b) => out.push(b),
            Err(e) => {
                for b in out {
                    dma.free(b);
                }
                return Err(e);
            }
        }
    }
    Ok(out)
}

fn w16<B: DmaMem>(b: &B, off: usize, v: u16) {
    b.write(off, &v.to_le_bytes());
}

// --- TX ------------------------------------------------------------------------------------------

/// One TX queue: its TFD ring, byte-count table and slot buffers.
pub struct TxQueue<B: DmaMem> {
    pub id: u16,
    family: IwlFamily,
    slots: usize,
    tfds: B,
    bc: B,
    bufs: B,
    write: usize,
    read: usize,
}

impl<B: DmaMem> TxQueue<B> {
    pub fn alloc<A: DmaAlloc<Buf = B>>(dma: &mut A, id: u16, slots: usize, family: IwlFamily) -> Result<Self, IwlError> {
        debug_assert!(slots.is_power_of_two() && slots >= 16);
        let mut set = alloc_set(dma, &[(slots * TFD_LEN, RING_ALIGN, "TFD ring"), (BC_TABLE_ENTRIES * 2, 64, "byte-count table"), (slots * TX_SLOT_BYTES, 64, "TX slots")])?;
        let bufs = set.pop().unwrap();
        let bc = set.pop().unwrap();
        let tfds = set.pop().unwrap();
        Ok(Self { id, family, slots, tfds, bc, bufs, write: 0, read: 0 })
    }

    pub fn free<A: DmaAlloc<Buf = B>>(self, dma: &mut A) {
        dma.free(self.tfds);
        dma.free(self.bc);
        dma.free(self.bufs);
    }

    pub fn tfd_bus(&self) -> u64 {
        self.tfds.bus()
    }

    pub fn bc_bus(&self) -> u64 {
        self.bc.bus()
    }

    pub fn slots(&self) -> usize {
        self.slots
    }

    /// The ring index the next push takes.
    pub fn next_index(&self) -> u16 {
        self.write as u16
    }

    pub fn in_flight(&self) -> usize {
        (self.write + self.slots - self.read) % self.slots
    }

    /// The `HBUS_TARG_WRPTR` value that hands the device everything pushed so far.
    pub fn doorbell(&self) -> u32 {
        self.write as u32 | u32::from(self.id) << 16
    }

    /// Copies `parts` back to back into the next slot and builds its TFD: TB0 the first
    /// [`FIRST_TB_LEN`] bytes, TB1 the rest. With `byte_count`, the scheduler's byte-count entry
    /// gets `byte_count` (the MPDU length of a data frame). Returns the slot's index.
    ///
    /// A full ring is [`IwlError::QueueFull`]: nothing is written and the caller sends again
    /// after the device reclaims slots.
    pub fn push(&mut self, parts: &[&[u8]], byte_count: Option<u16>) -> Result<u16, IwlError> {
        let len: usize = parts.iter().map(|p| p.len()).sum();
        if len > TX_SLOT_BYTES || len == 0 {
            return Err(IwlError::FrameTooLong { len });
        }
        if self.in_flight() + 1 >= self.slots {
            return Err(IwlError::QueueFull);
        }
        let idx = self.write;
        let base = idx * TX_SLOT_BYTES;
        let mut at = base;
        for p in parts {
            self.bufs.write(at, p);
            at += p.len();
        }
        let bus = self.bufs.bus() + base as u64;
        let first = len.min(FIRST_TB_LEN);
        let mut tbs: [(u16, u64); 2] = [(first as u16, bus), ((len - first) as u16, bus + first as u64)];
        let num_tbs = if len > first { 2 } else { 1 };
        let tfd = idx * TFD_LEN;
        self.tfds.write(tfd, &[0; TFD_LEN]);
        w16(&self.tfds, tfd, num_tbs as u16);
        for (i, (tb_len, addr)) in tbs.iter_mut().take(num_tbs).enumerate() {
            w16(&self.tfds, tfd + 2 + i * 10, *tb_len);
            self.tfds.write(tfd + 4 + i * 10, &addr.to_le_bytes());
        }
        if let Some(bytes) = byte_count {
            w16(&self.bc, idx * 2, bc_entry(self.family, bytes, num_tbs));
        }
        self.write = (self.write + 1) % self.slots;
        Ok(idx as u16)
    }

    /// Gives back every slot up to and including `idx` (the device is done with them).
    pub fn reclaim_through(&mut self, idx: u16) {
        let idx = usize::from(idx) % self.slots;
        if (idx + self.slots - self.read) % self.slots < self.in_flight() {
            self.read = (idx + 1) % self.slots;
        }
    }
}

/// A scheduler byte-count entry: the length and how many 64-byte chunks of the TFD to fetch
/// beyond the first. AX210 and later count bytes, the 22000 dwords.
pub const fn bc_entry(family: IwlFamily, len: u16, num_tbs: usize) -> u16 {
    let filled_tfd = 2 + num_tbs * 10;
    let chunks = (filled_tfd.div_ceil(64) - 1) as u16;
    match family {
        IwlFamily::Gen2 => len.div_ceil(4) | chunks << 12,
        IwlFamily::Gen3 | IwlFamily::Bz => len | chunks << 14,
    }
}

// --- RX ------------------------------------------------------------------------------------------

/// One received packet: `iwl_rx_packet` without its length word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RxPacket<'a> {
    pub cmd: u8,
    pub group: u8,
    pub seq: u16,
    pub payload: &'a [u8],
}

pub const fn rx_free_entry_len(family: IwlFamily) -> usize {
    match family {
        IwlFamily::Gen2 => 8,
        IwlFamily::Gen3 | IwlFamily::Bz => 16,
    }
}

pub const fn rx_used_entry_len(family: IwlFamily) -> usize {
    match family {
        IwlFamily::Gen2 | IwlFamily::Bz => 4,
        IwlFamily::Gen3 => 32,
    }
}

/// The buffer id field of a used-ring entry.
pub const fn rx_used_vid_offset(family: IwlFamily) -> usize {
    match family {
        IwlFamily::Gen2 | IwlFamily::Bz => 0,
        IwlFamily::Gen3 => 4,
    }
}

pub struct RxQueue<B: DmaMem> {
    family: IwlFamily,
    free_ring: B,
    used_ring: B,
    status: B,
    rbs: B,
    /// The next used-ring entry to read.
    read: usize,
    /// Free-ring entries stocked so far (mod `RX_RING`).
    write: usize,
    /// Packets that did not parse or named an unknown buffer; the buffer is skipped.
    pub malformed: u32,
    scratch: Vec<u8>,
}

impl<B: DmaMem> RxQueue<B> {
    pub fn alloc<A: DmaAlloc<Buf = B>>(dma: &mut A, family: IwlFamily) -> Result<Self, IwlError> {
        let mut set = alloc_set(
            dma,
            &[
                (RX_RING * rx_free_entry_len(family), RING_ALIGN, "RX free ring"),
                (RX_RING * rx_used_entry_len(family), RING_ALIGN, "RX used ring"),
                (16, 16, "RX status"),
                (RX_BUFFERS * RB_BYTES, RB_BYTES as u64, "RX buffers"),
            ],
        )?;
        let rbs = set.pop().unwrap();
        let status = set.pop().unwrap();
        let used_ring = set.pop().unwrap();
        let free_ring = set.pop().unwrap();
        let mut q = Self { family, free_ring, used_ring, status, rbs, read: 0, write: 0, malformed: 0, scratch: alloc::vec![0; RB_BYTES] };
        for vid in 1..=RX_BUFFERS as u16 {
            q.stock(vid);
        }
        Ok(q)
    }

    pub fn free<A: DmaAlloc<Buf = B>>(self, dma: &mut A) {
        dma.free(self.free_ring);
        dma.free(self.used_ring);
        dma.free(self.status);
        dma.free(self.rbs);
    }

    pub fn free_ring_bus(&self) -> u64 {
        self.free_ring.bus()
    }
    pub fn used_ring_bus(&self) -> u64 {
        self.used_ring.bus()
    }
    pub fn status_bus(&self) -> u64 {
        self.status.bus()
    }

    fn rb_bus(&self, vid: u16) -> u64 {
        self.rbs.bus() + u64::from(vid - 1) * RB_BYTES as u64
    }

    /// Puts buffer `vid` in the next free-ring entry.
    fn stock(&mut self, vid: u16) {
        let at = self.write * rx_free_entry_len(self.family);
        let bus = self.rb_bus(vid);
        match self.family {
            IwlFamily::Gen2 => self.free_ring.w64(at, bus | u64::from(vid)),
            IwlFamily::Gen3 | IwlFamily::Bz => {
                self.free_ring.write(at, &[0; 16]);
                w16(&self.free_ring, at, vid);
                self.free_ring.w64(at + 8, bus);
            }
        }
        self.write = (self.write + 1) % RX_RING;
    }

    /// The register and value that publish the stocked buffers (the index moves in 8s).
    pub fn doorbell(&self) -> (u32, u32) {
        let actual = (self.write & !7) as u32;
        match self.family {
            IwlFamily::Gen2 => (rfh_q_frbdcb_widx_trg(0), actual),
            IwlFamily::Gen3 | IwlFamily::Bz => (HBUS_TARG_WRPTR, actual | hbus_targ_wrptr_rx_q(0)),
        }
    }

    /// Hands every packet the device closed since the last poll to `each`, restocks the buffers
    /// and returns how many buffers were processed (0: nothing new, no doorbell needed).
    pub fn poll(&mut self, mut each: impl FnMut(RxPacket<'_>)) -> usize {
        let closed = (self.status.r32(0) & 0xFFF) as usize % RX_RING;
        let mut done = 0;
        let mut rb = core::mem::take(&mut self.scratch);
        while self.read != closed {
            let at = self.read * rx_used_entry_len(self.family) + rx_used_vid_offset(self.family);
            let vid = (self.used_ring.r32(at & !3) >> (8 * (at & 3)) & 0xFFF) as u16;
            self.read = (self.read + 1) % RX_RING;
            done += 1;
            if vid == 0 || usize::from(vid) > RX_BUFFERS {
                self.malformed += 1;
                continue;
            }
            self.rbs.read(usize::from(vid - 1) * RB_BYTES, &mut rb);
            if !for_each_packet(&rb, &mut each) {
                self.malformed += 1;
            }
            self.stock(vid);
        }
        self.scratch = rb;
        done
    }
}

/// The packets of one receive buffer, each 64-byte aligned, up to the invalid-frame marker.
/// `false` when a length runs past the buffer.
pub fn for_each_packet(rb: &[u8], each: &mut impl FnMut(RxPacket<'_>)) -> bool {
    let mut off = 0;
    while off + 8 <= rb.len() {
        let len_n_flags = u32::from_le_bytes([rb[off], rb[off + 1], rb[off + 2], rb[off + 3]]);
        if len_n_flags == 0 || len_n_flags == FH_RSCSR_FRAME_INVALID {
            return true;
        }
        let len = (len_n_flags & FH_RSCSR_FRAME_SIZE_MSK) as usize;
        if len < 4 || off + 4 + len > rb.len() {
            return false;
        }
        let h = &rb[off + 4..off + 8];
        each(RxPacket { cmd: h[0], group: h[1], seq: u16::from_le_bytes([h[2], h[3]]), payload: &rb[off + 8..off + 4 + len] });
        off += (4 + len).next_multiple_of(FH_RSCSR_FRAME_ALIGN);
    }
    true
}

// --- context info --------------------------------------------------------------------------------

pub const IWL_MAX_DRAM_ENTRY: usize = 64;

/// Gen2 `iwl_context_info`: 1792 bytes.
pub mod ctxt_gen2 {
    pub const LEN: usize = 1792;
    pub const MAC_ID: usize = 0;
    pub const VERSION: usize = 2;
    pub const SIZE: usize = 4;
    pub const CONTROL_FLAGS: usize = 8;
    pub const FREE_RBD_ADDR: usize = 24;
    pub const USED_RBD_ADDR: usize = 32;
    pub const STATUS_WR_PTR: usize = 40;
    pub const CMD_QUEUE_ADDR: usize = 48;
    pub const CMD_QUEUE_SIZE: usize = 56;
    /// `iwl_context_info_dram`: UMAC, LMAC, then paging section addresses, 64 of each.
    pub const DRAM_UMAC: usize = 192;
    pub const DRAM_LMAC: usize = DRAM_UMAC + 8 * super::IWL_MAX_DRAM_ENTRY;
    pub const DRAM_VIRTUAL: usize = DRAM_LMAC + 8 * super::IWL_MAX_DRAM_ENTRY;

    pub const FLAG_TFD_FORMAT_LONG: u32 = 1 << 8;
    pub const RB_CB_SIZE_POS: u32 = 4;
    pub const RB_SIZE_POS: u32 = 9;
    pub const RB_SIZE_4K: u32 = 0x4;
}

/// Gen3 `iwl_context_info_gen3` (104 bytes, packed) and `iwl_prph_scratch`. The PRPH info page
/// holds the TX/RX index arrays the firmware publishes.
pub mod ctxt_gen3 {
    pub const LEN: usize = 104;
    pub const VERSION: usize = 0;
    pub const SIZE: usize = 2;
    pub const PRPH_INFO_BASE: usize = 8;
    pub const CR_HEAD_IDX_ARR: usize = 16;
    pub const TR_TAIL_IDX_ARR: usize = 24;
    pub const CR_TAIL_IDX_ARR: usize = 32;
    pub const TR_HEAD_IDX_ARR: usize = 40;
    pub const MTR_BASE: usize = 52;
    pub const MCR_BASE: usize = 60;
    pub const MTR_SIZE: usize = 68;
    pub const MCR_SIZE: usize = 70;
    pub const PRPH_SCRATCH_BASE: usize = 88;
    pub const PRPH_SCRATCH_SIZE: usize = 96;

    pub const PRPH_INFO_LEN: usize = 4096;

    pub const SCRATCH_LEN: usize = DRAM_UMAC + 3 * 8 * super::IWL_MAX_DRAM_ENTRY;
    pub const SCRATCH_MAC_ID: usize = 0;
    pub const SCRATCH_SIZE: usize = 4;
    pub const SCRATCH_CONTROL_FLAGS: usize = 8;
    pub const SCRATCH_FREE_RBD_ADDR: usize = 48;
    pub const DRAM_UMAC: usize = 124;
    pub const DRAM_LMAC: usize = DRAM_UMAC + 8 * super::IWL_MAX_DRAM_ENTRY;
    pub const DRAM_VIRTUAL: usize = DRAM_LMAC + 8 * super::IWL_MAX_DRAM_ENTRY;

    pub const FLAG_RB_SIZE_4K: u32 = 1 << 16;
    pub const FLAG_MTR_MODE: u32 = 1 << 17;
    pub const FLAG_MTR_FORMAT_256B: u32 = 0x000C_0000;
}

/// What a context info points the firmware at.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RingAddrs {
    pub free_rbd: u64,
    pub used_rbd: u64,
    pub rb_status: u64,
    pub cmd_queue: u64,
}

/// Fills the Gen2 context info in `ci`; `dram` gives UMAC, LMAC and paging section addresses.
pub fn write_ctxt_info_gen2<B: DmaMem>(ci: &B, hw_rev: u32, rings: RingAddrs, dram: [&[u64]; 3]) {
    use ctxt_gen2::*;
    w16(ci, MAC_ID, hw_rev as u16);
    w16(ci, VERSION, 0);
    w16(ci, SIZE, (LEN / 4) as u16);
    ci.w32(CONTROL_FLAGS, FLAG_TFD_FORMAT_LONG | rx_queue_cb_size(RX_RING) << RB_CB_SIZE_POS | RB_SIZE_4K << RB_SIZE_POS);
    ci.w64(FREE_RBD_ADDR, rings.free_rbd);
    ci.w64(USED_RBD_ADDR, rings.used_rbd);
    ci.w64(STATUS_WR_PTR, rings.rb_status);
    ci.w64(CMD_QUEUE_ADDR, rings.cmd_queue);
    ci.write(CMD_QUEUE_SIZE, &[tfd_queue_cb_size(CMD_QUEUE_SLOTS) as u8]);
    for (base, addrs) in [DRAM_UMAC, DRAM_LMAC, DRAM_VIRTUAL].into_iter().zip(dram) {
        for (i, a) in addrs.iter().enumerate() {
            ci.w64(base + 8 * i, *a);
        }
    }
}

/// Fills the Gen3 context info `ci`, its PRPH scratch `scratch` and points it at the PRPH info
/// page `info_bus`.
pub fn write_ctxt_info_gen3<B: DmaMem>(ci: &B, scratch: &B, info_bus: u64, hw_rev: u32, rings: RingAddrs, dram: [&[u64]; 3]) {
    use ctxt_gen3::*;
    w16(scratch, SCRATCH_MAC_ID, hw_rev as u16);
    w16(scratch, SCRATCH_SIZE, (SCRATCH_LEN / 4) as u16);
    scratch.w32(SCRATCH_CONTROL_FLAGS, FLAG_RB_SIZE_4K | FLAG_MTR_MODE | FLAG_MTR_FORMAT_256B);
    scratch.w64(SCRATCH_FREE_RBD_ADDR, rings.free_rbd);
    for (base, addrs) in [DRAM_UMAC, DRAM_LMAC, DRAM_VIRTUAL].into_iter().zip(dram) {
        for (i, a) in addrs.iter().enumerate() {
            scratch.w64(base + 8 * i, *a);
        }
    }
    w16(ci, VERSION, 0);
    w16(ci, SIZE, (LEN / 4) as u16);
    ci.w64(PRPH_INFO_BASE, info_bus);
    ci.w64(CR_HEAD_IDX_ARR, rings.rb_status);
    ci.w64(TR_TAIL_IDX_ARR, info_bus + PRPH_INFO_LEN as u64 / 2);
    ci.w64(CR_TAIL_IDX_ARR, info_bus + 3 * PRPH_INFO_LEN as u64 / 4);
    ci.w64(TR_HEAD_IDX_ARR, 0);
    ci.w64(MTR_BASE, rings.cmd_queue);
    ci.w64(MCR_BASE, rings.used_rbd);
    w16(ci, MTR_SIZE, tfd_queue_cb_size(CMD_QUEUE_SLOTS) as u16);
    w16(ci, MCR_SIZE, rx_queue_cb_size(RX_RING) as u16);
    ci.w64(PRPH_SCRATCH_BASE, scratch.bus());
    ci.w32(PRPH_SCRATCH_SIZE, SCRATCH_LEN as u32);
}
