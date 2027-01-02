//! Clean-room AMD PM4 Type-3 packet builder and CP GFX ring buffer (`CP_RB0_*`) manager.
//!
//! Reference: `os/docs/hw/amd/sdma-and-cp-pm4.md` (`amd.sdma-and-cp-pm4 r1`).

use alloc::vec::Vec;
use makepad_os_core::drv::{Clock, Mmio};

use crate::mmu::AmdVmSpace;
use crate::regs::{cp, pm4_reg, RegBases};
use crate::{wait_done, AmdError, GpuAlloc, GpuBuf};

const RELEASE_MEM_DWORDS: usize = 8;

/// PM4 Type-3 opcodes.
pub mod pkt3 {
    pub const NOP: u8 = 0x10;
    pub const SET_BASE: u8 = 0x11;
    pub const CLEAR_STATE: u8 = 0x12;
    pub const INDEX_BUFFER_SIZE: u8 = 0x13;
    pub const DISPATCH_DIRECT: u8 = 0x15;
    pub const DISPATCH_INDIRECT: u8 = 0x16;
    pub const DRAW_INDEX_2: u8 = 0x27;
    pub const CONTEXT_CONTROL: u8 = 0x28;
    pub const INDEX_TYPE: u8 = 0x2A;
    pub const DRAW_INDEX_AUTO: u8 = 0x2D;
    pub const NUM_INSTANCES: u8 = 0x2F;
    pub const WAIT_REG_MEM: u8 = 0x3C;
    pub const INDIRECT_BUFFER: u8 = 0x3F;
    pub const EVENT_WRITE: u8 = 0x46;
    pub const RELEASE_MEM: u8 = 0x49;
    pub const ACQUIRE_MEM: u8 = 0x58;
    pub const SET_CONFIG_REG: u8 = 0x68;
    pub const SET_CONTEXT_REG: u8 = 0x69;
    pub const SET_SH_REG: u8 = 0x76;
    pub const SET_UCONFIG_REG: u8 = 0x79;
}

/// VGT / CP event types used with `EVENT_WRITE` and `RELEASE_MEM`.
pub mod event_type {
    pub const CACHE_FLUSH_AND_INV_TS_EVENT: u32 = 0x14;
    pub const CS_PARTIAL_FLUSH: u32 = 0x07;
    pub const PS_PARTIAL_FLUSH: u32 = 0x10;
    pub const FLUSH_AND_INV_CB_DATA_TS: u32 = 0x31;
    pub const BOTTOM_OF_PIPE_TS: u32 = 0x28;
    pub const VGT_FLUSH: u32 = 0x24;
    /// Custom clean-room fast color-clear event marker for `CB_COLOR0_CLEAR_WORD0`.
    pub const CB_FAST_CLEAR: u32 = 0x32;
}

/// Construct a PM4 Type-3 packet header dword.
/// `body_dwords` MUST be `>= 1`. `compute = true` sets `shader_type = 1`.
#[inline]
pub const fn pkt3_header(opcode: u8, body_dwords: usize, compute: bool) -> u32 {
    let count_m1 = (body_dwords.saturating_sub(1) as u32) & 0x3FFF;
    (3u32 << 30) | (count_m1 << 16) | ((opcode as u32) << 8) | if compute { 1 << 1 } else { 0 }
}

/// Clean-room PM4 Type-3 command buffer builder.
#[derive(Clone, Debug, Default)]
pub struct Pm4Buf {
    pub dwords: Vec<u32>,
}

impl Pm4Buf {
    pub fn new() -> Self {
        Self { dwords: Vec::new() }
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self { dwords: Vec::with_capacity(cap) }
    }

    pub fn clear(&mut self) {
        self.dwords.clear();
    }

    pub fn as_slice(&self) -> &[u32] {
        &self.dwords
    }

    pub fn len(&self) -> usize {
        self.dwords.len()
    }

    pub fn is_empty(&self) -> bool {
        self.dwords.is_empty()
    }

    /// Emit `PACKET3_NOP` with `payload_dwords` zero words (`>= 1`).
    pub fn nop(&mut self, payload_dwords: usize) {
        let n = payload_dwords.max(1);
        self.dwords.push(pkt3_header(pkt3::NOP, n, false));
        for _ in 0..n {
            self.dwords.push(0);
        }
    }

    /// Emit `PACKET3_SET_CONFIG_REG` for consecutive registers starting at absolute DWORD `reg`.
    pub fn set_config_reg(&mut self, reg: u32, values: &[u32]) {
        if values.is_empty() {
            return;
        }
        debug_assert!(reg >= pm4_reg::CONFIG_REG_BASE);
        self.dwords.push(pkt3_header(pkt3::SET_CONFIG_REG, 1 + values.len(), false));
        self.dwords.push(reg - pm4_reg::CONFIG_REG_BASE);
        self.dwords.extend_from_slice(values);
    }

    /// Emit `PACKET3_SET_CONTEXT_REG` for consecutive 3D context registers starting at `reg`.
    pub fn set_context_reg(&mut self, reg: u32, values: &[u32]) {
        if values.is_empty() {
            return;
        }
        debug_assert!(reg >= pm4_reg::CONTEXT_REG_BASE);
        self.dwords.push(pkt3_header(pkt3::SET_CONTEXT_REG, 1 + values.len(), false));
        self.dwords.push(reg - pm4_reg::CONTEXT_REG_BASE);
        self.dwords.extend_from_slice(values);
    }

    /// Emit `PACKET3_SET_SH_REG` for shader program / user-data registers starting at `reg`.
    pub fn set_sh_reg(&mut self, reg: u32, values: &[u32], compute: bool) {
        if values.is_empty() {
            return;
        }
        debug_assert!(reg >= pm4_reg::SH_REG_BASE);
        self.dwords.push(pkt3_header(pkt3::SET_SH_REG, 1 + values.len(), compute));
        self.dwords.push(reg - pm4_reg::SH_REG_BASE);
        self.dwords.extend_from_slice(values);
    }

    /// Emit `PACKET3_SET_UCONFIG_REG` for user-config registers starting at `reg`.
    pub fn set_uconfig_reg(&mut self, reg: u32, values: &[u32]) {
        if values.is_empty() {
            return;
        }
        debug_assert!(reg >= pm4_reg::UCONFIG_REG_BASE);
        self.dwords.push(pkt3_header(pkt3::SET_UCONFIG_REG, 1 + values.len(), false));
        self.dwords.push(reg - pm4_reg::UCONFIG_REG_BASE);
        self.dwords.extend_from_slice(values);
    }

    /// Emit `PACKET3_CONTEXT_CONTROL` enabling state load/shadowing.
    pub fn context_control(&mut self) {
        self.dwords.push(pkt3_header(pkt3::CONTEXT_CONTROL, 2, false));
        self.dwords.push(0x8000_0000); // load_enable
        self.dwords.push(0x8000_0000); // shadow_enable
    }

    /// Emit `PACKET3_EVENT_WRITE`.
    pub fn event_write(&mut self, event: u32, event_index: u32) {
        self.dwords.push(pkt3_header(pkt3::EVENT_WRITE, 1, false));
        self.dwords.push((event & 0x3F) | ((event_index & 0xF) << 8));
    }

    /// Emit `PACKET3_RELEASE_MEM` flushing caches and writing a 64-bit immediate fence `seq` to `gpu_va`.
    pub fn release_mem_fence(&mut self, gpu_va: u64, seq: u64, flush_caches: bool) {
        self.dwords.push(pkt3_header(pkt3::RELEASE_MEM, RELEASE_MEM_DWORDS - 1, false));
        let cache_bits = if flush_caches {
            (1u32 << 12) | (1u32 << 13) | (1u32 << 15) | (1u32 << 16) // TC/WB/GL2 flush
        } else {
            0
        };
        // dw0: BOTTOM_OF_PIPE_TS (0x28) | event_index=5 (EOP) | cache flush
        self.dwords.push(event_type::BOTTOM_OF_PIPE_TS | (5 << 8) | cache_bits);
        // dw1: data_sel=2 (64-bit immediate) | int_sel=0 (none) | dst_sel=0 (memory)
        self.dwords.push(2 << 29);
        self.dwords.push(gpu_va as u32);
        self.dwords.push((gpu_va >> 32) as u32);
        self.dwords.push(seq as u32);
        self.dwords.push((seq >> 32) as u32);
        self.dwords.push(0); // ctx_id
    }

    /// Emit `PACKET3_ACQUIRE_MEM` invalidating GPU caches across `[base_va, base_va + size)`.
    pub fn acquire_mem(&mut self, base_va: u64, size: u64, coher_cntl: u32) {
        self.dwords.push(pkt3_header(pkt3::ACQUIRE_MEM, 6, false));
        self.dwords.push(coher_cntl);
        let sz256 = size.div_ceil(256);
        self.dwords.push(sz256 as u32);
        self.dwords.push((sz256 >> 32) as u32);
        let base256 = base_va >> 8;
        self.dwords.push(base256 as u32);
        self.dwords.push((base256 >> 32) as u32);
        self.dwords.push(10); // poll_interval
    }

    /// Emit `PACKET3_WAIT_REG_MEM` polling a 32-bit memory word until `(val & mask) >= reference`.
    pub fn wait_reg_mem_ge(&mut self, gpu_va: u64, reference: u32, mask: u32) {
        self.dwords.push(pkt3_header(pkt3::WAIT_REG_MEM, 6, false));
        // func=5 (>=), mem_space=1 (memory), engine=0 (ME)
        self.dwords.push(5 | (1 << 4));
        self.dwords.push(gpu_va as u32);
        self.dwords.push((gpu_va >> 32) as u32);
        self.dwords.push(reference);
        self.dwords.push(mask);
        self.dwords.push(10); // poll_interval
    }

    /// Emit `PACKET3_INDEX_TYPE` (`0` = Uint16, `1` = Uint32).
    pub fn index_type(&mut self, is_u32: bool) {
        self.dwords.push(pkt3_header(pkt3::INDEX_TYPE, 1, false));
        self.dwords.push(u32::from(is_u32));
    }

    /// Emit `PACKET3_NUM_INSTANCES`.
    pub fn num_instances(&mut self, count: u32) {
        self.dwords.push(pkt3_header(pkt3::NUM_INSTANCES, 1, false));
        self.dwords.push(count.max(1));
    }

    /// Emit `PACKET3_DRAW_INDEX_AUTO` (non-indexed draw).
    pub fn draw_index_auto(&mut self, vertex_count: u32, draw_initiator: u32) {
        self.dwords.push(pkt3_header(pkt3::DRAW_INDEX_AUTO, 2, false));
        self.dwords.push(vertex_count);
        self.dwords.push(draw_initiator);
    }

    /// Emit `PACKET3_DRAW_INDEX_2` (indexed draw from `index_va`).
    pub fn draw_index_2(
        &mut self,
        max_size: u32,
        index_va: u64,
        index_count: u32,
        draw_initiator: u32,
    ) {
        self.dwords.push(pkt3_header(pkt3::DRAW_INDEX_2, 5, false));
        self.dwords.push(max_size);
        self.dwords.push(index_va as u32);
        self.dwords.push((index_va >> 32) as u32);
        self.dwords.push(index_count);
        self.dwords.push(draw_initiator);
    }

    /// Emit `PACKET3_DISPATCH_DIRECT` (`shader_type = 1` compute dispatch).
    pub fn dispatch_direct(&mut self, dim_x: u32, dim_y: u32, dim_z: u32, initiator: u32) {
        self.dwords.push(pkt3_header(pkt3::DISPATCH_DIRECT, 4, true));
        self.dwords.push(dim_x.max(1));
        self.dwords.push(dim_y.max(1));
        self.dwords.push(dim_z.max(1));
        self.dwords.push(initiator);
    }

    /// Emit `PACKET3_INDIRECT_BUFFER` referencing a secondary PM4 buffer at `ib_va` (`dwords` long)
    /// executed under `vmid`.
    pub fn indirect_buffer(&mut self, ib_va: u64, dwords: u32, vmid: u8) {
        self.dwords.push(pkt3_header(pkt3::INDIRECT_BUFFER, 3, false));
        self.dwords.push((ib_va as u32) & !3);
        self.dwords.push((ib_va >> 32) as u32);
        self.dwords.push((dwords & 0x000F_FFFF) | (u32::from(vmid & 0xF) << 24));
    }
}

/// Default CP GFX RB0 ring size in dwords (`4096` dwords = 16 KiB).
pub const DEFAULT_GFX_RING_DWORDS: usize = 4096;

/// Managed CP GFX RB0 command ring buffer (`CP_RB0_*`) with 64-bit fence page and BAR2 doorbell.
pub struct GfxRing {
    pub ring: GpuBuf,
    pub wb: GpuBuf,
    pub ring_dwords: usize,
    /// Monotonic write pointer in **dwords** (matches CP RB0 WPTR).
    pub wptr_dwords: u64,
    pub doorbell_dw: u32,
    pub next_fence: u64,
}

impl GfxRing {
    /// Stage DMA before publishing the context or enabling either ring.
    pub(crate) fn prepare(
        vm: &mut AmdVmSpace,
        alloc: &mut impl GpuAlloc,
        doorbell_dw: u32,
        ring_dwords: usize,
    ) -> Result<Self, AmdError> {
        if !ring_dwords.is_power_of_two() || ring_dwords < 256 {
            return Err(AmdError::InvalidArg("GFX ring_dwords must be power-of-two >= 256"));
        }
        let (ring, wb) = vm.alloc_ring_buffers(alloc, ring_dwords)?;
        Ok(Self {
            ring,
            wb,
            ring_dwords,
            wptr_dwords: 0,
            doorbell_dw,
            next_fence: 1,
        })
    }

    pub(crate) fn enable(&self, mmio: &impl Mmio, bases: &RegBases, vmid: u8) {
        let Self { ring, wb, doorbell_dw, ring_dwords, .. } = *self;
        let base = bases.gc_seg0;
        let rb_bufsz = ring_dwords.trailing_zeros().saturating_sub(1);
        let rb_blksz = 3u32; // 16-dword fetch blocks
        mmio.w32(RegBases::reg(base, cp::CP_RB0_CNTL_DW), (1 << 27) | rb_bufsz | (rb_blksz << 8));
        mmio.w32(RegBases::reg(base, cp::CP_RB0_BASE_DW), (ring.pa >> 8) as u32);
        mmio.w32(RegBases::reg(base, cp::CP_RB0_BASE_HI_DW), (ring.pa >> 40) as u32);
        mmio.w32(RegBases::reg(base, cp::CP_RB0_RPTR_ADDR_DW), wb.pa as u32);
        mmio.w32(RegBases::reg(base, cp::CP_RB0_RPTR_ADDR_HI_DW), (wb.pa >> 32) as u32);
        mmio.w32(RegBases::reg(base, cp::CP_RB0_RPTR_DW), 0);
        mmio.w32(RegBases::reg(base, cp::CP_RB0_WPTR_DW), 0);
        mmio.w32(RegBases::reg(base, cp::CP_RB0_WPTR_HI_DW), 0);
        mmio.w32(RegBases::reg(base, cp::CP_RB_VMID_DW), u32::from(vmid));
        mmio.w32(RegBases::reg(base, cp::CP_RB_DOORBELL_RANGE_LOWER_DW), doorbell_dw << 2);
        mmio.w32(
            RegBases::reg(base, cp::CP_RB_DOORBELL_RANGE_UPPER_DW),
            (doorbell_dw + 64) << 2,
        );
        mmio.w32(
            RegBases::reg(base, cp::CP_RB_DOORBELL_CONTROL_DW),
            cp::DOORBELL_EN | (doorbell_dw << cp::DOORBELL_OFFSET_SHIFT),
        );
        // Clear RPTR reset bit to enable RB0 fetching.
        mmio.w32(RegBases::reg(base, cp::CP_RB0_CNTL_DW), rb_bufsz | (rb_blksz << 8));
    }

    pub(crate) fn disable(&self, mmio: &impl Mmio, bases: &RegBases) -> bool {
        let db = RegBases::reg(bases.gc_seg0, cp::CP_RB_DOORBELL_CONTROL_DW);
        let ctl = RegBases::reg(bases.gc_seg0, cp::CP_RB0_CNTL_DW);
        mmio.w32(db, 0);
        let reset = mmio.r32(ctl) | (1 << 27);
        mmio.w32(ctl, reset);
        mmio.r32(db) & cp::DOORBELL_EN == 0 && reset != u32::MAX && mmio.r32(ctl) == reset
    }

    /// Empty again, for a CP that was reset: what it had not finished counts as retired.
    pub(crate) fn rewind(&mut self, alloc: &mut impl GpuAlloc) {
        self.wptr_dwords = 0;
        alloc.write_u64(&self.wb, 0, 0);
        alloc.write_u64(&self.wb, 64, self.next_fence.wrapping_sub(1));
    }

    /// GPU VA of the 64-bit GFX completion fence inside `wb`.
    #[inline]
    pub const fn fence_va(&self) -> u64 {
        self.wb.pa + 64
    }

    /// Observed 64-bit GFX completion fence value.
    #[inline]
    pub fn completed_fence(&self, alloc: &impl GpuAlloc) -> u64 {
        alloc.read_u64(&self.wb, 64)
    }

    /// A timed-out submit still owns its ring space and descriptor tables.
    pub fn is_idle(&self, alloc: &impl GpuAlloc) -> bool {
        self.completed_fence(alloc).wrapping_add(1).max(1) == self.next_fence
    }

    /// Reserve the trailing fence and keep one dword free to distinguish full from empty.
    pub(crate) fn fits(&self, packet_dwords: usize) -> bool {
        packet_dwords < self.ring_dwords.saturating_sub(RELEASE_MEM_DWORDS)
    }

    /// Append PM4 dwords + a trailing `RELEASE_MEM` 64-bit fence, commit WPTR, and ring BAR2 doorbell.
    pub fn submit(
        &mut self,
        mmio: &impl Mmio,
        doorbell: &impl Mmio,
        bases: &RegBases,
        alloc: &mut impl GpuAlloc,
        pkts: &[u32],
    ) -> Result<u64, AmdError> {
        if !self.fits(pkts.len()) {
            return Err(AmdError::RingFull("PM4 command stream exceeds GFX ring size"));
        }
        if !self.is_idle(alloc) {
            return Err(AmdError::RingFull("previous GFX submission still in flight"));
        }
        let seq = self.next_fence;
        self.next_fence = self.next_fence.wrapping_add(1).max(1);
        let mut tail = Pm4Buf::with_capacity(RELEASE_MEM_DWORDS);
        tail.release_mem_fence(self.fence_va(), seq, true);

        let mask = (self.ring_dwords - 1) as u64;
        for &w in pkts.iter().chain(tail.as_slice().iter()) {
            let slot = (self.wptr_dwords & mask) as usize;
            alloc.write_u32(&self.ring, slot * 4, w);
            self.wptr_dwords = self.wptr_dwords.wrapping_add(1);
        }

        let base = bases.gc_seg0;
        mmio.w32(RegBases::reg(base, cp::CP_RB0_WPTR_DW), self.wptr_dwords as u32);
        mmio.w32(RegBases::reg(base, cp::CP_RB0_WPTR_HI_DW), (self.wptr_dwords >> 32) as u32);
        doorbell.w64(self.doorbell_dw * 4, self.wptr_dwords);
        Ok(seq)
    }

    /// Poll until the GFX completion fence reaches `seq` or `timeout_ns` expires.
    pub fn wait_fence(
        &self,
        clock: &impl Clock,
        alloc: &impl GpuAlloc,
        seq: u64,
        timeout_ns: u64,
    ) -> Result<(), AmdError> {
        let ok = wait_done(clock, timeout_ns, || {
            self.completed_fence(alloc).wrapping_sub(seq) < (1u64 << 63)
        });
        if !ok {
            return Err(AmdError::Timeout("CP GFX fence"));
        }
        Ok(())
    }

    /// Submit a `NOP + RELEASE_MEM` fence probe and verify hardware writes `seq`.
    pub fn probe_fence(
        &mut self,
        mmio: &impl Mmio,
        doorbell: &impl Mmio,
        clock: &impl Clock,
        bases: &RegBases,
        alloc: &mut impl GpuAlloc,
    ) -> Result<u64, AmdError> {
        let mut buf = Pm4Buf::with_capacity(4);
        buf.nop(1);
        let seq = self.submit(mmio, doorbell, bases, alloc, buf.as_slice())?;
        self.wait_fence(clock, alloc, seq, 50_000_000)?;
        let obs = self.completed_fence(alloc);
        if obs != seq {
            return Err(AmdError::FenceMismatch { expected: seq, observed: obs });
        }
        Ok(seq)
    }

    /// Free DMA ring and writeback buffers.
    pub(crate) fn free(&mut self, alloc: &mut impl GpuAlloc) {
        alloc.free_gpu(self.ring);
        alloc.free_gpu(self.wb);
    }
}
