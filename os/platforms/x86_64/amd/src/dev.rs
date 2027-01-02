//! High-level clean-room AMD GPU device controller (`AmdDevice<M, D, A>`).
//!
//! Orchestrates:
//! 1. PCI profile lookup + VRAM-top IP Discovery table parsing (with GFX9 static fallback)
//! 2. HDP write-combining coherency flush
//! 3. 4-level 48-bit GPU VM (`VM_CONTEXT0` GART + `VM_CONTEXT1..15` per-domain W^X isolation)
//! 4. SDMA0 ring initialization and fence/copy/fill operations
//! 5. CP GFX RB0 ring initialization, PM4 3D clears/draws, and compute dispatches
//! 6. DCN 2.x/3.x/3.5 UEFI-handoff display probe and tear-free VSync page-flips
//! 7. MEC async compute queues with CU reservation, brought up on first use

use alloc::vec;
use alloc::vec::Vec;
use makepad_os_core::drv::{Clock, Mmio};

use crate::discovery::{
    hwid, IpDiscoveryMap, DISCOVERY_TABLE_MAX_BYTES, DISCOVERY_TMR_OFFSET_FROM_TOP,
};
use crate::disp::DcnDisplay;
use crate::eng3d::{
    draw_desc, emit_clear_pass, emit_compute_dispatch, emit_draw, emit_render_target,
    AmdComputeDispatch, AmdDrawCall, RenderTarget,
};
use crate::mec::{
    reserved_cu_mask, MecEngine, MecPriority, MecQueue, MecState, CU_RESERVE_HOLD_NS, FULL_CU_MASK,
};
use crate::mmu::{AmdVmSpace, ExternalChunk, VmFlags, MAX_VMIDS, PAGE_SIZE};
use crate::pci::{fallback_profile, lookup_profile, AmdGpuFamily, AmdGpuProfile};
use crate::pm4::{GfxRing, Pm4Buf, DEFAULT_GFX_RING_DWORDS};
use crate::regs::{
    cp, mec, pm4_reg, sdma0, HDP_MEM_COHERENCY_FLUSH_CNTL_DW, RCC_CONFIG_MEMSIZE_BYTES, RegBases,
};
use crate::sdma::{Copy2d, SdmaRing, DEFAULT_SDMA_RING_DWORDS};
use crate::{poll, AmdError, GpuAlloc, GpuBuf};

/// Size of the reusable per-frame SPI descriptor table arena (`V#`/`T#`/`S#` records).
const DESC_RING_BYTES: usize = 64 * 1024;

/// High-level bare-metal AMD GPU driver over safe `Mmio` (BAR5), `Mmio` (BAR2 Doorbell),
/// and `GpuAlloc` (coherent DMA + optional BAR0 VRAM window).
pub struct AmdDevice<M: Mmio, D: Mmio, A: GpuAlloc> {
    pub mmio: M,
    pub doorbell: D,
    pub alloc: A,
    pub profile: AmdGpuProfile,
    pub discovery: IpDiscoveryMap,
    pub bases: RegBases,
    pub vram_size: u64,
    /// `VM_CONTEXT0` GART / driver address space.
    pub gart: AmdVmSpace,
    /// DMA awaiting completion of both VM hubs' invalidations.
    pending_gart_frees: Vec<GpuBuf>,
    pub sdma: SdmaRing,
    pub gfx: GfxRing,
    pub dcn: Option<DcnDisplay>,
    /// Per-domain isolated GPU VM contexts (`VMID 1..15`).
    domain_vms: Vec<AmdVmSpace>,
    desc_ring: GpuBuf,
    rings_enabled: bool,
    mec: MecState,
    /// Until then, low-priority MEC dispatches leave CUs to graphics and latency-bound compute.
    cu_reserved_until_ns: u64,
}

impl<M: Mmio, D: Mmio, A: GpuAlloc> AmdDevice<M, D, A> {
    /// Initialize an AMD GPU from BAR5 MMIO, BAR2 Doorbell MMIO, `clock`, `alloc`, and PCI `device_id`.
    ///
    /// Executes the full bring-up sequence:
    /// IP Discovery -> HDP flush -> `VM_CONTEXT0` GART -> SDMA0 ring + fence probe ->
    /// CP GFX RB0 ring + fence probe -> DCN active pipe detect.
    pub fn init(
        mmio: M,
        doorbell: D,
        clock: &impl Clock,
        mut alloc: A,
        device_id: u16,
    ) -> Result<Self, AmdError> {
        let mut profile = lookup_profile(device_id).unwrap_or_else(|| fallback_profile(device_id));

        // 1. Determine VRAM size from BAR0 window or `RCC_CONFIG_MEMSIZE` (in MiB).
        let vram_from_reg = {
            let mib = mmio.r32(RCC_CONFIG_MEMSIZE_BYTES);
            if mib != 0 && mib != u32::MAX {
                u64::from(mib) << 20
            } else {
                0
            }
        };
        let vram_size = alloc.vram_size().max(vram_from_reg);

        // 2. Parse VRAM-top IP Discovery table at `vram_size - 64 KiB`, else fall back cleanly.
        let discovery = if vram_size >= DISCOVERY_TMR_OFFSET_FROM_TOP {
            let mut raw = vec![0u8; DISCOVERY_TABLE_MAX_BYTES];
            let off = vram_size - DISCOVERY_TMR_OFFSET_FROM_TOP;
            if alloc.read_vram(off, &mut raw) {
                match IpDiscoveryMap::parse_binary(&raw) {
                    Ok(map) => map,
                    Err(_) if !profile.uses_ip_discovery => {
                        IpDiscoveryMap::static_fallback(profile.family)
                    }
                    Err(e) => return Err(e),
                }
            } else {
                IpDiscoveryMap::static_fallback(profile.family)
            }
        } else {
            IpDiscoveryMap::static_fallback(profile.family)
        };

        // Refine family & wave size from live IP Discovery `GC` block when present.
        if let Some(gc_ver) = discovery.ip_version(hwid::GC, 0) {
            if let Some(fam) = AmdGpuFamily::from_gc_version(gc_ver.major, gc_ver.minor) {
                profile.family = fam;
                profile.wave_size = fam.default_wave_size();
            }
        }
        let bases = RegBases::from_discovery(&discovery);

        // 3. HDP write-combining coherency flush.
        mmio.w32(RegBases::reg(bases.hdp_seg0, HDP_MEM_COHERENCY_FLUSH_CNTL_DW), 0);
        let _ = mmio.r32(RegBases::reg(bases.hdp_seg0, HDP_MEM_COHERENCY_FLUSH_CNTL_DW));

        // 4. Initialize `VM_CONTEXT0` 4-level GART address space.
        let mut gart = AmdVmSpace::new(0, &mut alloc)?;

        // Allocate SPI descriptor staging ring (`V#`/`T#`/`S#`).
        let desc_ring = match alloc.alloc_gpu(DESC_RING_BYTES, PAGE_SIZE) {
            Some(b) => b,
            None => {
                gart.free_tables(&mut alloc);
                return Err(AmdError::OutOfMemory);
            }
        };
        if let Err(e) = gart.map_buf_identity(&mut alloc, &desc_ring, VmFlags::DMA_RO) {
            alloc.free_gpu(desc_ring);
            gart.free_tables(&mut alloc);
            return Err(e);
        }

        // 5. Initialize SDMA0 ring and CP GFX RB0 ring.
        let mut sdma = match SdmaRing::prepare(
            &mut gart,
            &mut alloc,
            profile.default_sdma0_doorbell_dw,
            DEFAULT_SDMA_RING_DWORDS,
        ) {
            Ok(s) => s,
            Err(e) => {
                alloc.free_gpu(desc_ring);
                gart.free_tables(&mut alloc);
                return Err(e);
            }
        };

        let gfx = match GfxRing::prepare(
            &mut gart,
            &mut alloc,
            profile.default_gfx_doorbell_dw,
            DEFAULT_GFX_RING_DWORDS,
        ) {
            Ok(g) => g,
            Err(e) => {
                sdma.free(&mut alloc);
                alloc.free_gpu(desc_ring);
                gart.free_tables(&mut alloc);
                return Err(e);
            }
        };

        // Acquire ownership before publishing any DMA to hardware. Failed probes
        // take the same quiesce and invalidation path as normal shutdown.
        let mut dev = Self {
            mmio,
            doorbell,
            alloc,
            profile,
            discovery,
            bases,
            vram_size,
            gart,
            pending_gart_frees: Vec::new(),
            sdma,
            gfx,
            dcn: None,
            domain_vms: Vec::new(),
            desc_ring,
            rings_enabled: false,
            mec: MecState::Off,
            cu_reserved_until_ns: 0,
        };
        dev.gart.program_context(&dev.mmio, &dev.bases);
        dev.flush_gart(clock)?;
        dev.start_rings(clock)?;
        dev.dcn = DcnDisplay::probe_active(&dev.mmio, &dev.bases);
        Ok(dev)
    }

    fn start_rings(&mut self, clock: &impl Clock) -> Result<(), AmdError> {
        self.rings_enabled = true;
        self.sdma.enable(&self.mmio, &self.bases);
        self.gfx.enable(&self.mmio, &self.bases, self.gart.vmid);
        self.probe_sdma_fence(clock)?;
        self.probe_gfx_fence(clock)?;
        Ok(())
    }

    /// `err` means an engine stopped answering: only [`Self::reset_engines`] brings it back.
    pub fn is_hung(&self, err: &AmdError) -> bool {
        matches!(err, AmdError::Timeout(_)) || !self.gfx.is_idle(&self.alloc)
    }

    /// Resets the graphics, compute and copy engines and starts them again on the rings and page
    /// tables they had. Submissions they had not finished are gone and count as retired. Scanout
    /// goes on. On error no engine runs, every buffer stays allocated, and a later call may
    /// succeed.
    pub fn reset_engines(&mut self, clock: &impl Clock) -> Result<(), AmdError> {
        let gc = self.bases.gc_seg0;
        let me_cntl = RegBases::reg(gc, cp::CP_ME_CNTL_DW);
        let soft_reset = RegBases::reg(gc, cp::GRBM_SOFT_RESET_DW);
        let sdma_cntl = RegBases::reg(self.bases.sdma0_seg0, sdma0::F32_CNTL_DW);
        let mut stopped = self.sdma.disable(&self.mmio, &self.bases);
        stopped &= self.gfx.disable(&self.mmio, &self.bases);
        if let MecState::Ready(engine) = &self.mec {
            stopped &= engine.high.disable(&self.mmio, &self.bases);
            stopped &= engine.low.disable(&self.mmio, &self.bases);
        }
        self.mmio.w32(me_cntl, cp::ME_HALT_ALL);
        self.mmio.w32(sdma_cntl, sdma0::F32_HALT);
        for bits in [cp::SOFT_RESET_GFX, 0] {
            self.mmio.w32(soft_reset, bits);
            // The read posts the write.
            stopped &= self.mmio.r32(soft_reset) == bits;
            clock.wait(50_000);
        }
        let status = RegBases::reg(gc, cp::GRBM_STATUS_DW);
        stopped &= poll(clock, 10_000_000, 10_000, || self.mmio.r32(status) & cp::GUI_ACTIVE == 0);
        if !stopped {
            // The rings may still be read, so nothing in them changes.
            return Err(AmdError::Timeout("GRBM soft reset"));
        }

        self.sdma.rewind(&mut self.alloc);
        self.gfx.rewind(&mut self.alloc);
        for vm in self.domain_vms.iter().filter(|vm| !vm.retiring).chain([&self.gart]) {
            vm.program_context(&self.mmio, &self.bases);
            vm.flush_tlb(&self.mmio, clock, &self.bases)?;
        }
        self.mmio.w32(me_cntl, 0);
        self.mmio.w32(sdma_cntl, 0);
        self.start_rings(clock)?;
        self.restart_mec(clock);
        self.flush_gart(clock)
    }

    /// Queues that were up come up again with their fence numbers. Queues that failed get a new
    /// chance with the next submission.
    fn restart_mec(&mut self, clock: &impl Clock) {
        let MecState::Ready(mut engine) = core::mem::replace(&mut self.mec, MecState::Off) else { return };
        engine.rewind(&mut self.alloc);
        self.mec = match self.start_mec(clock, &mut engine.high, &mut engine.low) {
            Ok(()) => MecState::Ready(engine),
            Err(_) => self.retire_mec(clock, engine.high, engine.low),
        };
    }

    /// Flush HDP write-combining buffers before submitting GPU work.
    pub fn flush_hdp(&self) {
        self.mmio
            .w32(RegBases::reg(self.bases.hdp_seg0, HDP_MEM_COHERENCY_FLUSH_CNTL_DW), 0);
        let _ = self
            .mmio
            .r32(RegBases::reg(self.bases.hdp_seg0, HDP_MEM_COHERENCY_FLUSH_CNTL_DW));
    }

    /// Identity-map `[pa, pa + len)` into `VM_CONTEXT0` and flush its GPU TLB.
    pub fn map_identity_and_flush(
        &mut self,
        clock: &impl Clock,
        pa: u64,
        len: usize,
        flags: VmFlags,
    ) -> Result<(), AmdError> {
        self.gart.map_range_identity(&mut self.alloc, pa, len, flags)?;
        self.flush_gart(clock)
    }

    /// Take ownership of identity-mapped DMA buffers, including partially mapped allocations.
    /// On failure they remain queued for the next `flush_gart`. Do not submit them twice.
    pub fn release_gart_buffers(
        &mut self,
        clock: &impl Clock,
        buffers: impl IntoIterator<Item = GpuBuf>,
    ) -> Result<(), AmdError> {
        self.pending_gart_frees.extend(buffers);
        self.flush_gart(clock)
    }

    /// Publish VMID 0 page-table changes and reclaim DMA only after both hubs acknowledge.
    pub fn flush_gart(&mut self, clock: &impl Clock) -> Result<(), AmdError> {
        if !self.pending_gart_frees.is_empty() {
            if !self.gfx.is_idle(&self.alloc) {
                return Err(AmdError::Timeout("CP GFX fence"));
            }
            // A copy in flight finishes soon. One that does not hangs the engine.
            let last = self.sdma.next_fence.wrapping_sub(1);
            self.sdma.wait_fence(clock, &self.alloc, last, 100_000_000)?;
            if !self.sdma.is_idle(&self.alloc) {
                return Err(AmdError::Timeout("SDMA fence"));
            }
        }
        // Async compute may still read these buffers. Graphics does not wait for it:
        // they stay mapped and are reclaimed by a later flush.
        let reclaim = self.mec_idle();
        if reclaim {
            for buf in &self.pending_gart_frees {
                self.gart.unmap_range(&mut self.alloc, buf.pa, buf.len)?;
            }
        }
        self.flush_hdp();
        self.gart.flush_tlb(&self.mmio, clock, &self.bases)?;
        if reclaim {
            for buf in self.pending_gart_frees.drain(..) {
                self.alloc.free_gpu(buf);
            }
        }
        Ok(())
    }

    /// Run an SDMA0 ring NOP + FENCE probe.
    pub fn probe_sdma_fence(&mut self, clock: &impl Clock) -> Result<u32, AmdError> {
        self.sdma
            .probe_fence(&self.mmio, &self.doorbell, clock, &self.bases, &mut self.alloc)
    }

    /// Run a CP GFX RB0 ring NOP + `RELEASE_MEM` fence probe.
    pub fn probe_gfx_fence(&mut self, clock: &impl Clock) -> Result<u64, AmdError> {
        self.gfx
            .probe_fence(&self.mmio, &self.doorbell, clock, &self.bases, &mut self.alloc)
    }

    /// Copy `byte_count` bytes linearly via SDMA0 (`dst_va <- src_va`) and await completion.
    pub fn sdma_copy(
        &mut self,
        clock: &impl Clock,
        dst_va: u64,
        src_va: u64,
        byte_count: u32,
    ) -> Result<(), AmdError> {
        self.flush_hdp();
        self.sdma.copy_linear(
            &self.mmio,
            &self.doorbell,
            clock,
            &self.bases,
            &mut self.alloc,
            dst_va,
            src_va,
            byte_count,
        )
    }

    /// Fill `byte_count` bytes at `dst_va` with 32-bit `value` via SDMA0 and await completion.
    pub fn sdma_fill(
        &mut self,
        clock: &impl Clock,
        dst_va: u64,
        value: u32,
        byte_count: u32,
    ) -> Result<(), AmdError> {
        self.flush_hdp();
        self.sdma.const_fill(
            &self.mmio,
            &self.doorbell,
            clock,
            &self.bases,
            &mut self.alloc,
            dst_va,
            value,
            byte_count,
        )
    }

    /// Fill one zeroed table, leaving unbound slots and alignment gaps clear.
    fn write_draw_descriptors(table: &mut [u8], draw: &AmdDrawCall<'_>) {
        let mut write = |offset: usize, words: &[u32]| {
            let bytes = &mut table[offset..offset + core::mem::size_of_val(words)];
            for (dst, word) in bytes.chunks_exact_mut(4).zip(words) {
                dst.copy_from_slice(&word.to_le_bytes());
            }
        };
        if let Some(u) = draw.uniform_buf {
            write(draw_desc::UNIFORM, &u.words);
        }
        for (slot, vb) in draw.vertex_bufs.iter().enumerate() {
            write(draw_desc::vertex(slot), &vb.words);
        }
        for (slot, tex) in draw.textures.iter().enumerate() {
            write(draw_desc::texture(slot), &tex.words);
        }
        for (slot, sampler) in draw.samplers.iter().enumerate() {
            write(draw_desc::sampler(slot), &sampler.words);
        }
    }

    /// Submit a hardware render-target fast clear pass on CP GFX RB0 and await fence completion.
    pub fn submit_clear(
        &mut self,
        clock: &impl Clock,
        rt: RenderTarget,
        clear_rgba: [f32; 4],
    ) -> Result<u64, AmdError> {
        self.reserve_cus(clock);
        self.flush_hdp();
        let mut pm4 = Pm4Buf::with_capacity(32);
        pm4.context_control();
        emit_clear_pass(&mut pm4, self.profile.family, rt, clear_rgba);
        let seq = self
            .gfx
            .submit(&self.mmio, &self.doorbell, &self.bases, &mut self.alloc, pm4.as_slice())?;
        self.gfx.wait_fence(clock, &self.alloc, seq, 100_000_000)?;
        Ok(seq)
    }

    /// Submit a multi-draw 3D frame (optional fast clear + N draws) on CP GFX RB0 and await completion.
    pub fn submit_frame(
        &mut self,
        clock: &impl Clock,
        rt: RenderTarget,
        clear_rgba: Option<[f32; 4]>,
        draws: &[AmdDrawCall<'_>],
    ) -> Result<u64, AmdError> {
        if !self.gfx.is_idle(&self.alloc) {
            return Err(AmdError::RingFull("previous GFX submission still in flight"));
        }
        for draw in draws {
            if draw.vertex_bufs.len() > draw_desc::MAX_VERTEX_BUFS
                || draw.textures.len().max(draw.samplers.len()) > draw_desc::MAX_TEXTURES
            {
                return Err(AmdError::InvalidArg("draw exceeds SPI descriptor table limits"));
            }
        }

        self.reserve_cus(clock);
        // Each batch owns the entire arena until its end-of-pipe fence completes.
        let mut pm4 = Pm4Buf::with_capacity((64 + draws.len() * 96).min(self.gfx.ring_dwords));
        let mut tables = Vec::new();
        let mut remaining = draws;
        let mut clear = clear_rgba;
        loop {
            pm4.clear();
            tables.clear();
            pm4.context_control();
            if let Some(rgba) = clear.take() {
                emit_clear_pass(&mut pm4, self.profile.family, rt, rgba);
            } else {
                emit_render_target(&mut pm4, self.profile.family, rt);
            }
            let mut count = 0;
            for draw in remaining {
                let off = tables.len();
                let end = off + draw_desc::table_bytes(draw.textures.len().max(draw.samplers.len()));
                if end > self.desc_ring.len {
                    break;
                }
                let start = pm4.len();
                emit_draw(&mut pm4, self.profile.family, draw, self.desc_ring.pa + off as u64);
                if !self.gfx.fits(pm4.len()) {
                    pm4.dwords.truncate(start);
                    break;
                }
                tables.resize(end, 0);
                Self::write_draw_descriptors(&mut tables[off..], draw);
                count += 1;
            }
            if count == 0 && !remaining.is_empty() {
                return Err(AmdError::RingFull("single draw exceeds descriptor or GFX ring"));
            }
            self.alloc.write_buf(&self.desc_ring, 0, &tables);
            self.flush_hdp();
            let seq = self.gfx.submit(
                &self.mmio, &self.doorbell, &self.bases, &mut self.alloc, pm4.as_slice(),
            )?;
            self.gfx.wait_fence(clock, &self.alloc, seq, 250_000_000)?;
            remaining = &remaining[count..];
            if remaining.is_empty() {
                return Ok(seq);
            }
        }
    }

    /// Graphics or latency-bound compute is active: hold CUs back from the low queue.
    fn reserve_cus(&mut self, clock: &impl Clock) {
        self.cu_reserved_until_ns = clock.now_ns().saturating_add(CU_RESERVE_HOLD_NS);
    }

    /// Bring up both MEC queues if needed. A failure is remembered and leaves RB0 as it was.
    pub fn init_mec(&mut self, clock: &impl Clock) -> Result<(), AmdError> {
        match self.mec {
            MecState::Ready(_) => return Ok(()),
            MecState::Failed | MecState::Wedged => return Err(AmdError::Timeout("MEC bring-up failed")),
            MecState::Off => {}
        }
        let first = self.profile.default_mec_doorbell_dw;
        let mut high = MecQueue::prepare(&mut self.gart, &mut self.alloc, MecPriority::High, first)?;
        let mut low = match MecQueue::prepare(&mut self.gart, &mut self.alloc, MecPriority::Low, first) {
            Ok(low) => low,
            Err(e) => {
                let _ = self.release_gart_buffers(clock, [high.ring, high.wb]);
                return Err(e);
            }
        };
        self.flush_hdp();
        if let Err(e) = self.gart.flush_tlb(&self.mmio, clock, &self.bases) {
            let _ = self.release_gart_buffers(clock, [high.ring, high.wb, low.ring, low.wb]);
            return Err(e);
        }

        match self.start_mec(clock, &mut high, &mut low) {
            Ok(()) => {
                self.mec = MecState::Ready(MecEngine { high, low, realtime_seq: 0 });
                Ok(())
            }
            Err(e) => {
                self.mec = self.retire_mec(clock, high, low);
                Err(e)
            }
        }
    }

    fn start_mec(&mut self, clock: &impl Clock, high: &mut MecQueue, low: &mut MecQueue) -> Result<(), AmdError> {
        let first = self.profile.default_mec_doorbell_dw;
        // RB0's doorbell range must end below the first MEC doorbell.
        let gc = self.bases.gc_seg0;
        if self.gfx.doorbell_dw < first {
            self.mmio.w32(RegBases::reg(gc, cp::CP_RB_DOORBELL_RANGE_UPPER_DW), (first - 1) << 2);
        }
        self.mmio.w32(RegBases::reg(gc, mec::CP_MEC_DOORBELL_RANGE_LOWER_DW), first << 2);
        self.mmio.w32(
            RegBases::reg(gc, mec::CP_MEC_DOORBELL_RANGE_UPPER_DW),
            (MecPriority::Low.doorbell_dw(first) + 1) << 2,
        );

        let mut probe = Pm4Buf::with_capacity(2);
        probe.nop(1);
        for queue in [high, low] {
            if !queue.enable(&self.mmio, &self.bases, self.gart.vmid) {
                return Err(AmdError::Timeout("MEC HQD activation"));
            }
            let seq = queue.submit(&self.doorbell, &mut self.alloc, probe.as_slice())?;
            queue.wait_fence(clock, &self.alloc, seq, 50_000_000)?;
        }
        Ok(())
    }

    /// Stops queues that did not come up and releases their buffers, if they did stop.
    fn retire_mec(&mut self, clock: &impl Clock, high: MecQueue, low: MecQueue) -> MecState {
        if !(high.disable(&self.mmio, &self.bases) & low.disable(&self.mmio, &self.bases)) {
            return MecState::Wedged;
        }
        let _ = self.release_gart_buffers(clock, [high.ring, high.wb, low.ring, low.wb]);
        MecState::Failed
    }

    /// The MEC queues, once [`Self::init_mec`] succeeded.
    pub fn mec(&self) -> Option<&MecEngine> {
        match &self.mec {
            MecState::Ready(engine) => Some(engine),
            _ => None,
        }
    }

    fn mec_idle(&self) -> bool {
        match &self.mec {
            MecState::Ready(engine) => engine.is_idle(&self.alloc),
            MecState::Off | MecState::Failed => true,
            MecState::Wedged => false,
        }
    }

    /// Submit a dispatch on an async compute queue without waiting. `latency_bound` work
    /// reserves CUs against later low-queue dispatches. Returns the queue's fence sequence.
    pub fn submit_async_compute(
        &mut self,
        clock: &impl Clock,
        priority: MecPriority,
        latency_bound: bool,
        dispatch: &AmdComputeDispatch<'_>,
    ) -> Result<u64, AmdError> {
        self.init_mec(clock)?;
        if latency_bound {
            self.reserve_cus(clock);
        }
        let MecState::Ready(engine) = &self.mec else { return Err(AmdError::Timeout("MEC bring-up failed")) };
        let busy = !self.gfx.is_idle(&self.alloc) || engine.realtime_pending(&self.alloc);
        if busy {
            self.reserve_cus(clock);
        }
        let mask = if priority == MecPriority::Low && clock.now_ns() < self.cu_reserved_until_ns {
            reserved_cu_mask(self.discovery.gc_info.as_ref(), self.profile.family)
        } else {
            FULL_CU_MASK
        };
        let mut pm4 = Pm4Buf::with_capacity(64);
        pm4.set_sh_reg(pm4_reg::COMPUTE_STATIC_THREAD_MGMT_SE0, &mask[..2], true);
        pm4.set_sh_reg(pm4_reg::COMPUTE_STATIC_THREAD_MGMT_SE2, &mask[2..], true);
        emit_compute_dispatch(&mut pm4, self.profile.family, dispatch);
        self.flush_hdp();
        let MecState::Ready(engine) = &mut self.mec else { return Err(AmdError::Timeout("MEC bring-up failed")) };
        let seq = engine.queue_mut(priority).submit(&self.doorbell, &mut self.alloc, pm4.as_slice())?;
        if latency_bound && priority == MecPriority::High {
            engine.realtime_seq = seq;
        }
        Ok(seq)
    }

    /// Wait for `seq` of [`Self::submit_async_compute`].
    pub fn wait_async_compute(
        &self,
        clock: &impl Clock,
        priority: MecPriority,
        seq: u64,
        timeout_ns: u64,
    ) -> Result<(), AmdError> {
        let engine = self.mec().ok_or(AmdError::InvalidArg("MEC queues are not up"))?;
        engine.queue(priority).wait_fence(clock, &self.alloc, seq, timeout_ns)
    }

    /// Submit a compute kernel dispatch (`PKT3_DISPATCH_DIRECT`) on CP GFX RB0 and await completion.
    pub fn submit_compute(
        &mut self,
        clock: &impl Clock,
        dispatch: &AmdComputeDispatch<'_>,
    ) -> Result<u64, AmdError> {
        self.reserve_cus(clock);
        self.flush_hdp();
        let mut pm4 = Pm4Buf::with_capacity(64);
        emit_compute_dispatch(&mut pm4, self.profile.family, dispatch);
        let seq = self
            .gfx
            .submit(&self.mmio, &self.doorbell, &self.bases, &mut self.alloc, pm4.as_slice())?;
        self.gfx.wait_fence(clock, &self.alloc, seq, 250_000_000)?;
        Ok(seq)
    }

    /// Perform a tear-free double-buffered DCN scanout flip to `new_addr`.
    pub fn flip_scanout(
        &mut self,
        clock: &impl Clock,
        new_addr: u64,
        wait_vsync: bool,
    ) -> Result<u32, AmdError> {
        if self.dcn.is_none() {
            return Err(AmdError::NoActiveDisplay);
        }
        self.flush_hdp();
        let dcn = self.dcn.as_mut().unwrap();
        dcn.flip_primary(&self.mmio, clock, &self.bases, new_addr, wait_vsync)
    }

    /// Map caller-owned `chunks` into VM `vmid` (`0` = GART, used by SDMA) as one range and
    /// flush its TLB. See [`AmdVmSpace::map_external_chunks`].
    pub fn map_external_chunks(
        &mut self,
        clock: &impl Clock,
        vmid: u8,
        chunks: &[ExternalChunk],
        writable: bool,
        non_cached: bool,
    ) -> Result<u64, AmdError> {
        self.flush_hdp();
        let vm = if vmid == 0 {
            &mut self.gart
        } else {
            self.domain_vms.iter_mut().find(|v| v.vmid == vmid && !v.retiring)
                .ok_or(AmdError::InvalidArg("unknown domain vmid"))?
        };
        let va = vm.map_external_chunks(&mut self.alloc, chunks, writable, non_cached)?;
        if let Err(e) = vm.flush_tlb(&self.mmio, clock, &self.bases) {
            // The VA was never returned. Retire it; a second timeout keeps it reserved.
            let len = chunks.iter().map(|c| c.len).sum();
            let _ = vm.unmap_external_chunks(&mut self.alloc, &self.mmio, clock, &self.bases, va, len);
            return Err(e);
        }
        Ok(va)
    }

    /// Unmap an external range once the engines are idle. On error keep the chunks allocated
    /// and call again.
    pub fn unmap_external_chunks(
        &mut self,
        clock: &impl Clock,
        vmid: u8,
        va: u64,
        total_len: usize,
    ) -> Result<(), AmdError> {
        if !self.gfx.is_idle(&self.alloc) {
            return Err(AmdError::Timeout("CP GFX fence"));
        }
        if !self.sdma.is_idle(&self.alloc) {
            return Err(AmdError::Timeout("SDMA fence"));
        }
        if !self.mec_idle() {
            return Err(AmdError::Timeout("MEC fence"));
        }
        self.flush_hdp();
        let vm = if vmid == 0 {
            &mut self.gart
        } else {
            self.domain_vms.iter_mut().find(|v| v.vmid == vmid && !v.retiring)
                .ok_or(AmdError::InvalidArg("unknown domain vmid"))?
        };
        vm.unmap_external_chunks(&mut self.alloc, &self.mmio, clock, &self.bases, va, total_len)
    }

    /// Non-blocking SDMA0 2D copy between VMID 0 addresses.
    /// See [`SdmaRing::submit_copy_2d_async`].
    pub fn submit_copy_2d_async(
        &mut self,
        copy: &Copy2d,
        timeline_va: Option<u64>,
    ) -> Result<u64, AmdError> {
        self.flush_hdp();
        self.sdma.submit_copy_2d_async(
            &self.mmio,
            &self.doorbell,
            &self.bases,
            &mut self.alloc,
            self.profile.family,
            copy,
            timeline_va,
        )
    }

    /// Every active DCN pipe, for multi-head scanout.
    pub fn probe_displays(&self) -> Vec<DcnDisplay> {
        DcnDisplay::probe_all_active(&self.mmio, &self.bases)
    }

    /// Allocate an isolated per-domain 4-level GPU VM address space (`VM_CONTEXT1..15`) with GPU W^X.
    pub fn create_domain_vm(&mut self, clock: &impl Clock) -> Result<u8, AmdError> {
        let mut chosen = None;
        for vmid in 1..MAX_VMIDS {
            if !self.domain_vms.iter().any(|v| v.vmid == vmid) {
                chosen = Some(vmid);
                break;
            }
        }
        let Some(vmid) = chosen else {
            return Err(AmdError::NoFreeVmid);
        };
        self.domain_vms.try_reserve(1).map_err(|_| AmdError::OutOfMemory)?;
        let mut vm = AmdVmSpace::new(vmid, &mut self.alloc)?;
        vm.program_context(&self.mmio, &self.bases);
        if let Err(e) = vm.flush_tlb(&self.mmio, clock, &self.bases) {
            vm.retiring = true;
            vm.disable_context(&self.mmio, &self.bases);
            self.domain_vms.push(vm);
            return Err(e);
        }
        self.domain_vms.push(vm);
        Ok(vmid)
    }

    /// Map `[phys_pa, phys_pa + len)` at `gpu_va` inside isolated domain `vmid` (`1..=15`) and flush TLB.
    pub fn map_domain_range(
        &mut self,
        clock: &impl Clock,
        vmid: u8,
        gpu_va: u64,
        phys_pa: u64,
        len: usize,
        flags: VmFlags,
    ) -> Result<(), AmdError> {
        let Some(vm) = self.domain_vms.iter_mut().find(|v| v.vmid == vmid && !v.retiring) else {
            return Err(AmdError::InvalidArg("unknown domain vmid"));
        };
        vm.map_range(&mut self.alloc, gpu_va, phys_pa, len, flags)?;
        vm.flush_tlb(&self.mmio, clock, &self.bases)
    }

    /// Look up a domain's [`AmdVmSpace`] by `vmid`.
    pub fn domain_vm(&self, vmid: u8) -> Option<&AmdVmSpace> {
        self.domain_vms.iter().find(|v| v.vmid == vmid && !v.retiring)
    }

    /// Tear down an isolated domain VM (`VM_CONTEXT{vmid}`), flush TLB, and free its page tables.
    pub fn destroy_domain_vm(&mut self, clock: &impl Clock, vmid: u8) -> Result<(), AmdError> {
        let Some(pos) = self.domain_vms.iter().position(|v| v.vmid == vmid) else {
            return Err(AmdError::InvalidArg("unknown domain vmid"));
        };
        // Keep ownership and the VMID reserved until both hubs acknowledge.
        if !self.gfx.is_idle(&self.alloc) || !self.sdma.is_idle(&self.alloc) || !self.mec_idle() {
            return Err(AmdError::Timeout("domain VM still in use"));
        }
        let vm = &mut self.domain_vms[pos];
        vm.retiring = true;
        if !vm.disable_context(&self.mmio, &self.bases) {
            return Err(AmdError::Timeout("VM_CONTEXT disable"));
        }
        vm.flush_tlb(&self.mmio, clock, &self.bases)?;
        self.domain_vms.swap_remove(pos).free_tables(&mut self.alloc);
        Ok(())
    }
}

impl<M: Mmio, D: Mmio, A: GpuAlloc> Drop for AmdDevice<M, D, A> {
    fn drop(&mut self) {
        let mut safe = true;
        if self.rings_enabled {
            let mask = (self.gfx.ring_dwords - 1) as u32;
            safe = self.gfx.is_idle(&self.alloc) && self.sdma.drained(&self.alloc)
                && (self.alloc.read_u32(&self.gfx.wb, 0) & mask) == (self.gfx.wptr_dwords as u32 & mask);
            safe &= self.sdma.disable(&self.mmio, &self.bases);
            safe &= self.gfx.disable(&self.mmio, &self.bases);
        }
        match &self.mec {
            MecState::Ready(engine) => {
                safe &= engine.is_idle(&self.alloc);
                safe &= engine.high.disable(&self.mmio, &self.bases);
                safe &= engine.low.disable(&self.mmio, &self.bases);
            }
            MecState::Wedged => safe = false,
            MecState::Off | MecState::Failed => {}
        }
        for vm in self.domain_vms.iter().chain([&self.gart]) {
            safe &= vm.disable_context(&self.mmio, &self.bases);
            safe &= vm.flush_tlb(&self.mmio, &crate::Teardown, &self.bases).is_ok();
        }
        // Timeout leaves all outstanding DMA pinned for device reset.
        if !safe {
            return;
        }
        for vm in &mut self.domain_vms {
            vm.free_tables(&mut self.alloc);
        }
        self.gart.free_tables(&mut self.alloc);
        self.sdma.free(&mut self.alloc);
        self.gfx.free(&mut self.alloc);
        if let MecState::Ready(engine) = &self.mec {
            for buf in [engine.high.ring, engine.high.wb, engine.low.ring, engine.low.wb] {
                self.alloc.free_gpu(buf);
            }
        }
        self.alloc.free_gpu(self.desc_ring);
        for buf in self.pending_gart_frees.drain(..) {
            self.alloc.free_gpu(buf);
        }
    }
}
