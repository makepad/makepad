//! High-level clean-room Intel GPU device controller (`IntelDevice<M, G, A>`).
//!
//! Orchestrates:
//! 1. PCI `0x8086` profile lookup + Forcewake GT/Render acquire + live `GMD_ID` (`0x0D8C`) probe
//! 2. BAR0 GGTT 64-bit PTE manager + primary 4-level 48-bit PPGTT (`PML4 -> PDP -> PD -> PT`) with GPU W^X
//! 3. `RCS0`, `BCS0`, and (on Xe-HPG/Xe-LPG/Xe2) `CCS0` command rings + GuC CTB detection/framing
//! 4. Liveness fence probes (`probe_fence`) across active command streamers
//! 5. 3D clears (`XY_FAST_COLOR_BLT`), blits (`XY_FAST_COPY_BLT`), 3D draws (`3DSTATE_*` + `3DPRIMITIVE`),
//!    and compute dispatches (`COMPUTE_WALKER`)
//! 6. Per-domain isolated PPGTT contexts with GPU W^X and TLB invalidation
//! 7. Intel Display Engine Pipes A..D UEFI GOP handoff + atomic `PLANE_SURF` VSync flips

use alloc::vec::Vec;
use makepad_os_core::drv::{Clock, Mmio};

use crate::cs::{
    CmdBuf, Copy2d, EngineId, EngineRing, GucCtbChannel, SubmissionMode, DEFAULT_RING_DWORDS,
};
use crate::disp::IntelDisplay;
use crate::eng3d::{
    emit_blit_copy, emit_clear_pass, emit_compute_dispatch, emit_draw, emit_state_base_address,
    BindingTable, IntelComputeDispatch, IntelDrawCall, RenderSurfaceState, RenderTarget,
    SamplerState, Viewport,
};
use crate::forcewake::{ForcewakeGuard, ForcewakeMask};
use crate::gtt::{ExternalChunk, Ggtt, PpgttSpace, PteFlags, PAGE_SIZE};
use crate::pci::{fallback_profile, lookup_profile, GmdId, IntelGpuGen, IntelGpuProfile};
use crate::regs::{disp, id};
use crate::{GpuAlloc, GpuBuf, IntelError};

/// Size of the reusable per-frame GPU Surface/Dynamic/BindingTable state heap (256 KiB).
const STATE_HEAP_BYTES: usize = 256 * 1024;
/// Maximum number of concurrent isolated domain PPGTT contexts (`1..=MAX_DOMAINS`).
const MAX_DOMAINS: u16 = 64;

/// High-level bare-metal Intel GPU driver over safe `Mmio` (BAR0 lower MMIO),
/// `Mmio` (BAR0 upper GGTT PTE window), and `GpuAlloc` (coherent DMA + optional BAR2 `GMADR`/`LMEM`).
pub struct IntelDevice<M: Mmio, G: Mmio, A: GpuAlloc> {
    pub mmio: M,
    pub ggtt_mmio: G,
    pub alloc: A,
    pub profile: IntelGpuProfile,
    pub gmd_id: GmdId,
    pub lmem_size: u64,
    pub submission_mode: SubmissionMode,
    pub ggtt: Ggtt,
    /// Primary 4-level 48-bit PPGTT (domain 0).
    pub ppgtt: PpgttSpace,
    pub rcs: EngineRing,
    pub bcs: EngineRing,
    /// Dedicated Compute Command Streamer (`CCS0`, present on Xe-HPG / Xe-LPG / Xe2).
    pub ccs: Option<EngineRing>,
    /// Optional GuC CTB H2G/G2H channel when GuC firmware is active.
    pub guc_ctb: Option<GucCtbChannel>,
    /// Active UEFI-initialized Intel Display Pipe (non-fatal `None` on headless systems).
    pub display: Option<IntelDisplay>,
    /// Per-domain isolated 4-level PPGTT address spaces (`domain_id >= 1`).
    domain_ppgtts: Vec<PpgttSpace>,
    /// GPU-mapped state heap holding `RENDER_SURFACE_STATE`, `SAMPLER_STATE`, `BindingTable`,
    /// viewport, and scissor state records.
    state_heap: GpuBuf,
    state_cursor: usize,
    rings_enabled: bool,
}

impl<M: Mmio, G: Mmio, A: GpuAlloc> IntelDevice<M, G, A> {
    /// Initialize an Intel GPU from BAR0 MMIO (`mmio`), BAR0 GGTT PTE window (`ggtt_mmio`,
    /// `ggtt_pte_bytes`), `clock`, `alloc`, and PCI `device_id`.
    pub fn init(
        mmio: M,
        ggtt_mmio: G,
        ggtt_pte_bytes: u64,
        clock: &impl Clock,
        mut alloc: A,
        device_id: u16,
    ) -> Result<Self, IntelError> {
        let mut profile = lookup_profile(device_id).unwrap_or_else(|| fallback_profile(device_id));

        // 1. Acquire GT + Render Forcewake to probe `GMD_ID` and GuC status safely.
        let (gmd_id, submission_mode) = {
            let _fw = ForcewakeGuard::acquire(&mmio, clock, ForcewakeMask::RENDER_AND_GT)?;
            let raw_gmd = mmio.r32(id::GMD_ID_GRAPHICS);
            let detected_gmd = GmdId::from_raw(raw_gmd).unwrap_or(profile.default_gmd_id);
            if let Some(live_gen) = IntelGpuGen::from_gmd_id(
                detected_gmd.arch,
                detected_gmd.release,
                !profile.is_integrated,
            ) {
                profile.gen = live_gen;
            }
            // HARDWARE VERIFY: detect whether firmware left GuC uKernel ready for CTB traffic.
            let mode = if GucCtbChannel::is_guc_ready(&mmio) {
                SubmissionMode::GucCtb
            } else {
                SubmissionMode::Execlists
            };
            (detected_gmd, mode)
        };

        let lmem_size = alloc.lmem_size();

        // 2. Initialize GGTT (reserving low 16 MiB for UEFI GOP) and primary 4-level 48-bit PPGTT.
        let ggtt = Ggtt::new(ggtt_pte_bytes, 16 << 20)?;
        let mut ppgtt = PpgttSpace::new(0, &mut alloc)?;

        let state_heap = match alloc.alloc_gpu(STATE_HEAP_BYTES, PAGE_SIZE) {
            Some(b) => b,
            None => {
                ppgtt.free_tables(&mut alloc);
                return Err(IntelError::OutOfMemory);
            }
        };
        if let Err(e) = ppgtt.map_buf_identity(&mut alloc, &state_heap, PteFlags::DMA_RO) {
            alloc.free_gpu(state_heap);
            ppgtt.free_tables(&mut alloc);
            return Err(e);
        }

        let mut prepare = |engine, id| {
            EngineRing::prepare(engine, &mut alloc, DEFAULT_RING_DWORDS, id, submission_mode)
        };
        let rcs = match prepare(EngineId::Rcs0, 1) {
            Ok(ring) => ring,
            Err(e) => {
                alloc.free_gpu(state_heap);
                ppgtt.free_tables(&mut alloc);
                return Err(e);
            }
        };
        let bcs = match prepare(EngineId::Bcs0, 2) {
            Ok(ring) => ring,
            Err(e) => {
                rcs.free(&mut alloc);
                alloc.free_gpu(state_heap);
                ppgtt.free_tables(&mut alloc);
                return Err(e);
            }
        };
        let ccs = if profile.gen.has_ccs() {
            match prepare(EngineId::Ccs0, 3) {
                Ok(ring) => Some(ring),
                Err(e) => {
                    bcs.free(&mut alloc);
                    rcs.free(&mut alloc);
                    alloc.free_gpu(state_heap);
                    ppgtt.free_tables(&mut alloc);
                    return Err(e);
                }
            }
        } else {
            None
        };

        // Own all DMA before the first GGTT write. Errors from here on
        // use the same disable, unmap and invalidate path as normal teardown.
        let mut dev = Self {
            mmio,
            ggtt_mmio,
            alloc,
            profile,
            gmd_id,
            lmem_size,
            submission_mode,
            ggtt,
            ppgtt,
            rcs,
            bcs,
            ccs,
            guc_ctb: None,
            display: None,
            domain_ppgtts: Vec::new(),
            state_heap,
            state_cursor: 0,
            rings_enabled: false,
        };
        if submission_mode == SubmissionMode::GucCtb {
            dev.guc_ctb = Some(GucCtbChannel::new(&dev.ggtt_mmio, &mut dev.ggtt, &mut dev.alloc)?);
        }
        for ring in [&mut dev.rcs, &mut dev.bcs].into_iter().chain(dev.ccs.iter_mut()) {
            ring.map(&dev.ggtt_mmio, &mut dev.ggtt, &mut dev.ppgtt, &mut dev.alloc)?;
        }
        dev.ggtt.flush(&dev.mmio);
        dev.ppgtt.flush_tlb(&dev.mmio, clock, dev.profile.gen)?;
        {
            let _fw = ForcewakeGuard::acquire(&dev.mmio, clock, ForcewakeMask::RENDER_AND_GT)?;
            dev.rings_enabled = true;
            for ring in [&dev.rcs, &dev.bcs].into_iter().chain(dev.ccs.iter()) {
                ring.enable(&dev.mmio, dev.ppgtt.root_pa());
            }
        }
        dev.probe_rcs_fence(clock)?;
        dev.probe_bcs_fence(clock)?;
        if dev.ccs.is_some() {
            dev.probe_ccs_fence(clock)?;
        }
        dev.display = IntelDisplay::probe_active(&dev.mmio);
        Ok(dev)
    }

    /// Identity-map `[pa, pa + len)` in primary PPGTT with `flags` (W^X enforced) and flush TLB.
    pub fn map_identity_and_flush(
        &mut self,
        clock: &impl Clock,
        pa: u64,
        len: usize,
        flags: PteFlags,
    ) -> Result<(), IntelError> {
        self.ppgtt.map_range_identity(&mut self.alloc, pa, len, flags)?;
        self.ppgtt.flush_tlb(&self.mmio, clock, self.profile.gen)
    }

    /// Map a physical framebuffer into GGTT for Intel Display `PLANE_SURF` scanout and flush GGTT.
    pub fn map_ggtt_for_scanout(&mut self, phys_pa: u64, len: usize) -> Result<u32, IntelError> {
        let ggtt_off = self.ggtt.alloc_and_map(&self.ggtt_mmio, phys_pa, len, false)?;
        self.ggtt.flush(&self.mmio);
        Ok(ggtt_off)
    }

    /// Map caller-owned `chunks` into the GGTT for scanout.
    /// See [`Ggtt::alloc_and_map_chunks`].
    pub fn map_scanout_chunks(
        &mut self,
        chunks: &[ExternalChunk],
        wc: bool,
    ) -> Result<u32, IntelError> {
        let offset = self.ggtt.alloc_and_map_chunks(&self.ggtt_mmio, chunks, wc)?;
        self.ggtt.flush(&self.mmio);
        Ok(offset)
    }

    /// Unmap a scanout range once no pipe shows or has armed a surface inside it.
    pub fn unmap_scanout_chunks(
        &mut self,
        ggtt_offset: u32,
        total_len: usize,
    ) -> Result<(), IntelError> {
        let end = u64::from(ggtt_offset) + total_len as u64;
        for pipe in 0..disp::MAX_PIPES {
            for base in [disp::PLANE_SURF_1_A, disp::PLANE_SURFLIVE_1_A] {
                let surf = u64::from(
                    self.mmio.r32(disp::pipe_reg(base, pipe)) & disp::PLANE_SURF_ADDR_MASK,
                );
                if surf >= u64::from(ggtt_offset) && surf < end {
                    return Err(IntelError::RingFull("GGTT range still scanned out"));
                }
            }
        }
        self.ggtt.unmap_and_free(&self.ggtt_mmio, &self.mmio, ggtt_offset, total_len)
    }

    /// Map caller-owned `chunks` into PPGTT `domain_id` (`0` = primary, used by `BCS0`) as one
    /// range and flush the TLBs. See [`PpgttSpace::map_external_chunks`].
    pub fn map_external_chunks(
        &mut self,
        clock: &impl Clock,
        domain_id: u16,
        chunks: &[ExternalChunk],
        writable: bool,
        wc: bool,
    ) -> Result<u64, IntelError> {
        let vm = if domain_id == 0 {
            &mut self.ppgtt
        } else {
            self.domain_ppgtts.iter_mut().find(|v| v.domain_id == domain_id && !v.retiring)
                .ok_or(IntelError::InvalidArg("unknown domain PPGTT id"))?
        };
        let va = vm.map_external_chunks(&mut self.alloc, chunks, writable, wc)?;
        if let Err(e) = vm.flush_tlb(&self.mmio, clock, self.profile.gen) {
            // The VA was never returned. Retire it; a second timeout keeps it reserved.
            let len = chunks.iter().map(|c| c.len).sum();
            let _ = vm.unmap_external_chunks(
                &mut self.alloc, &self.mmio, clock, self.profile.gen, va, len,
            );
            return Err(e);
        }
        Ok(va)
    }

    /// Unmap an external range once the engines are idle. On error keep the chunks allocated
    /// and call again.
    pub fn unmap_external_chunks(
        &mut self,
        clock: &impl Clock,
        domain_id: u16,
        va: u64,
        total_len: usize,
    ) -> Result<(), IntelError> {
        for ring in [&self.rcs, &self.bcs].into_iter().chain(self.ccs.iter()) {
            if !ring.is_idle(&self.alloc) {
                return Err(IntelError::RingFull(ring.engine.name()));
            }
        }
        let vm = if domain_id == 0 {
            &mut self.ppgtt
        } else {
            self.domain_ppgtts.iter_mut().find(|v| v.domain_id == domain_id && !v.retiring)
                .ok_or(IntelError::InvalidArg("unknown domain PPGTT id"))?
        };
        vm.unmap_external_chunks(
            &mut self.alloc, &self.mmio, clock, self.profile.gen, va, total_len,
        )
    }

    /// Non-blocking `BCS0` 2D copy between primary PPGTT addresses.
    /// See [`EngineRing::submit_copy_2d_async`].
    pub fn submit_copy_2d_async(
        &mut self,
        clock: &impl Clock,
        copy: &Copy2d,
        timeline_va: Option<u64>,
    ) -> Result<u64, IntelError> {
        self.bcs.submit_copy_2d_async(
            &self.mmio,
            clock,
            &mut self.alloc,
            copy,
            timeline_va,
            self.guc_ctb.as_mut(),
        )
    }

    /// Every enabled display pipe, for multi-head scanout.
    pub fn probe_displays(&self) -> Vec<IntelDisplay> {
        IntelDisplay::probe_all_active(&self.mmio)
    }

    /// Run a liveness fence probe on `RCS0`.
    pub fn probe_rcs_fence(&mut self, clock: &impl Clock) -> Result<u64, IntelError> {
        self.rcs
            .probe_fence(&self.mmio, clock, &mut self.alloc, self.guc_ctb.as_mut())
    }

    /// Run a liveness fence probe on `BCS0`.
    pub fn probe_bcs_fence(&mut self, clock: &impl Clock) -> Result<u64, IntelError> {
        self.bcs
            .probe_fence(&self.mmio, clock, &mut self.alloc, self.guc_ctb.as_mut())
    }

    /// Run a liveness fence probe on `CCS0` (Xe-HPG / Xe-LPG / Xe2).
    pub fn probe_ccs_fence(&mut self, clock: &impl Clock) -> Result<u64, IntelError> {
        let Some(ccs) = self.ccs.as_mut() else {
            return Err(IntelError::NoComputeEngine);
        };
        ccs.probe_fence(&self.mmio, clock, &mut self.alloc, self.guc_ctb.as_mut())
    }

    /// Perform a linear 2D GPU-to-GPU copy via `BCS0` (`XY_FAST_COPY_BLT`) and await completion.
    pub fn blt_copy(
        &mut self,
        clock: &impl Clock,
        dst_va: u64,
        dst_pitch: u32,
        src_va: u64,
        src_pitch: u32,
        width_px: u32,
        height_px: u32,
    ) -> Result<u64, IntelError> {
        let mut cb = CmdBuf::with_capacity(16);
        emit_blit_copy(&mut cb, dst_va, dst_pitch, src_va, src_pitch, width_px, height_px);
        let seq = self.bcs.submit(
            &self.mmio,
            clock,
            &mut self.alloc,
            cb.as_slice(),
            self.guc_ctb.as_mut(),
        )?;
        self.bcs.wait_fence(clock, &self.alloc, seq, 100_000_000)?;
        Ok(seq)
    }

    /// RCS and CCS share this heap. A timed-out batch still owns its state.
    fn begin_state_batch(&mut self) -> Result<(), IntelError> {
        if !self.rcs.is_idle(&self.alloc)
            || self.ccs.as_ref().is_some_and(|ring| !ring.is_idle(&self.alloc))
        {
            return Err(IntelError::RingFull("state heap still in use"));
        }
        self.state_cursor = 0;
        Ok(())
    }

    fn alloc_state_bytes(&mut self, data: &[u8], align: usize) -> Result<u32, IntelError> {
        let off = self.state_cursor.checked_next_multiple_of(align.max(32))
            .ok_or(IntelError::OutOfMemory)?;
        let end = off.checked_add(data.len()).ok_or(IntelError::OutOfMemory)?;
        if end > self.state_heap.len {
            return Err(IntelError::OutOfMemory);
        }
        self.alloc.write_buf(&self.state_heap, off, data);
        self.state_cursor = end;
        Ok(off as u32)
    }

    fn alloc_state_words(&mut self, words: &[u32], align: usize) -> Result<u32, IntelError> {
        let mut bytes = Vec::with_capacity(words.len() * 4);
        for &w in words {
            bytes.extend_from_slice(&w.to_le_bytes());
        }
        self.alloc_state_bytes(&bytes, align)
    }

    /// Upload Surface States (`[RT0, cbuf0, tex0..]`), Binding Table, Sampler States, Viewport,
    /// and Scissor records into `state_heap`.
    fn upload_draw_states(
        &mut self,
        rt: RenderTarget,
        draw: &IntelDrawCall<'_>,
    ) -> Result<(u32, u32, u32, u32), IntelError> {
        let mut bt = BindingTable::new();

        // BTI 0: Color Render Target 0.
        let rt_surf = RenderSurfaceState::linear_2d(
            rt.gpu_va,
            rt.width,
            rt.height,
            rt.stride_bytes,
            rt.format.surface_format(),
        );
        let rt_off = self.alloc_state_words(&rt_surf.words, RenderSurfaceState::BYTE_SIZE)?;
        bt.push_offset(rt_off);

        // BTI 1: Uniform constant buffer (`cbuf0`, or zero dummy surface).
        let uni_surf = draw.uniform_buf.unwrap_or_default();
        let uni_off = self.alloc_state_words(&uni_surf.words, RenderSurfaceState::BYTE_SIZE)?;
        bt.push_offset(uni_off);

        // BTI 2..: Sampled 2D textures.
        for t in draw.textures {
            let t_off = self.alloc_state_words(&t.words, RenderSurfaceState::BYTE_SIZE)?;
            bt.push_offset(t_off);
        }
        let bt_off = self.alloc_state_words(&bt.surface_offsets, 32)?;

        // Sampler state table.
        let sampler_off = if draw.samplers.is_empty() {
            self.alloc_state_words(&SamplerState::default().words, 32)?
        } else {
            if core::mem::size_of_val(draw.samplers) > self.state_heap.len {
                return Err(IntelError::OutOfMemory);
            }
            let mut words = Vec::with_capacity(draw.samplers.len() * 4);
            for s in draw.samplers {
                words.extend_from_slice(&s.words);
            }
            self.alloc_state_words(&words, 32)?
        };

        // SF_CLIP_VIEWPORT (16 dwords = 64 bytes).
        let vp: Viewport = draw.viewport;
        let vp_words: [u32; 16] = [
            (vp.width * 0.5).to_bits(),
            (-vp.height * 0.5).to_bits(),
            (vp.max_z - vp.min_z).to_bits(),
            (vp.x + vp.width * 0.5).to_bits(),
            (vp.y + vp.height * 0.5).to_bits(),
            vp.min_z.to_bits(),
            0,
            0,
            (-1.0f32).to_bits(),
            1.0f32.to_bits(),
            (-1.0f32).to_bits(),
            1.0f32.to_bits(),
            vp.x.to_bits(),
            (vp.x + vp.width).to_bits(),
            vp.y.to_bits(),
            (vp.y + vp.height).to_bits(),
        ];
        let vp_off = self.alloc_state_words(&vp_words, 64)?;

        // SCISSOR_RECT (2 dwords).
        let sc_words: [u32; 2] = [
            u32::from(vp.scissor_min_x) | (u32::from(vp.scissor_min_y) << 16),
            u32::from(vp.scissor_max_x.saturating_sub(1))
                | (u32::from(vp.scissor_max_y.saturating_sub(1)) << 16),
        ];
        let sc_off = self.alloc_state_words(&sc_words, 32)?;
        Ok((bt_off, sampler_off, vp_off, sc_off))
    }

    /// Submit a hardware render-target fast clear (`XY_FAST_COLOR_BLT`) on `BCS0` and await completion.
    pub fn submit_clear(
        &mut self,
        clock: &impl Clock,
        rt: RenderTarget,
        clear_rgba: [f32; 4],
    ) -> Result<u64, IntelError> {
        let mut cb = CmdBuf::with_capacity(24);
        emit_clear_pass(&mut cb, self.profile.gen, rt, clear_rgba);
        let seq = self.bcs.submit(
            &self.mmio,
            clock,
            &mut self.alloc,
            cb.as_slice(),
            self.guc_ctb.as_mut(),
        )?;
        self.bcs.wait_fence(clock, &self.alloc, seq, 100_000_000)?;
        Ok(seq)
    }

    /// Submit a multi-draw 3D frame (optional fast clear on `BCS0`, then N draws on `RCS0`) and await completion.
    pub fn submit_frame(
        &mut self,
        clock: &impl Clock,
        rt: RenderTarget,
        clear_rgba: Option<[f32; 4]>,
        draws: &[IntelDrawCall<'_>],
    ) -> Result<u64, IntelError> {
        self.begin_state_batch()?;
        if draws.iter().any(|d| d.vertex_bufs.len() > 64) {
            return Err(IntelError::InvalidArg("vertex buffer index exceeds six bits"));
        }
        if let Some(clear) = clear_rgba {
            self.submit_clear(clock, rt, clear)?;
        }
        if draws.is_empty() {
            return self.probe_rcs_fence(clock);
        }

        let mut cb = CmdBuf::with_capacity((64 + draws.len() * 96).min(self.rcs.ring_dwords));
        let heap_base = self.state_heap.pa;
        let mut remaining = draws;
        loop {
            cb.clear();
            emit_state_base_address(&mut cb, heap_base, heap_base, 0);
            let mut count = 0;
            for draw in remaining {
                let (bt, samp, vp, sc) = match self.upload_draw_states(rt, draw) {
                    Ok(offsets) => offsets,
                    Err(IntelError::OutOfMemory) if count > 0 => break,
                    Err(e) => return Err(e),
                };
                let start = cb.len();
                emit_draw(&mut cb, self.profile.gen, draw, bt, samp, vp, sc);
                cb.pipe_control_flush();
                if !self.rcs.fits(cb.len()) {
                    cb.truncate(start);
                    break;
                }
                count += 1;
            }
            if count == 0 {
                return Err(IntelError::RingFull("single draw exceeds RCS ring"));
            }
            let seq = self.rcs.submit(
                &self.mmio, clock, &mut self.alloc, cb.as_slice(), self.guc_ctb.as_mut(),
            )?;
            self.rcs.wait_fence(clock, &self.alloc, seq, 250_000_000)?;
            remaining = &remaining[count..];
            if remaining.is_empty() {
                return Ok(seq);
            }
            self.begin_state_batch()?;
        }
    }

    /// Submit a compute kernel dispatch (`COMPUTE_WALKER`) on `CCS0` (if available, else `RCS0`).
    pub fn submit_compute(
        &mut self,
        clock: &impl Clock,
        dispatch: &IntelComputeDispatch<'_>,
    ) -> Result<u64, IntelError> {
        self.begin_state_batch()?;
        let mut bt = BindingTable::new();
        for surf in dispatch.surfaces {
            let off = self.alloc_state_words(&surf.words, RenderSurfaceState::BYTE_SIZE)?;
            bt.push_offset(off);
        }
        let bt_off = if bt.surface_offsets.is_empty() {
            0
        } else {
            self.alloc_state_words(&bt.surface_offsets, 32)?
        };

        let mut cb = CmdBuf::with_capacity(64);
        let heap_base = self.state_heap.pa;
        emit_state_base_address(&mut cb, heap_base, heap_base, 0);
        emit_compute_dispatch(&mut cb, self.profile.gen, dispatch, bt_off);

        if let Some(ccs) = self.ccs.as_mut() {
            let seq = ccs.submit(
                &self.mmio,
                clock,
                &mut self.alloc,
                cb.as_slice(),
                self.guc_ctb.as_mut(),
            )?;
            ccs.wait_fence(clock, &self.alloc, seq, 250_000_000)?;
            Ok(seq)
        } else {
            let seq = self.rcs.submit(
                &self.mmio,
                clock,
                &mut self.alloc,
                cb.as_slice(),
                self.guc_ctb.as_mut(),
            )?;
            self.rcs.wait_fence(clock, &self.alloc, seq, 250_000_000)?;
            Ok(seq)
        }
    }

    /// Perform an atomic Intel Display Plane primary scanout flip to `new_ggtt_offset`.
    pub fn flip_scanout(
        &mut self,
        clock: &impl Clock,
        new_ggtt_offset: u32,
        wait_vsync: bool,
    ) -> Result<u32, IntelError> {
        let Some(disp) = self.display.as_mut() else {
            return Err(IntelError::NoActiveDisplay);
        };
        disp.flip_primary(&self.mmio, clock, new_ggtt_offset, wait_vsync)
    }

    /// Create an isolated per-domain 4-level 48-bit PPGTT (`domain_id >= 1`) with GPU W^X.
    pub fn create_domain_ppgtt(&mut self, clock: &impl Clock) -> Result<u16, IntelError> {
        let mut chosen = None;
        for id in 1..=MAX_DOMAINS {
            if !self.domain_ppgtts.iter().any(|p| p.domain_id == id) {
                chosen = Some(id);
                break;
            }
        }
        let Some(domain_id) = chosen else {
            return Err(IntelError::NoFreeDomain);
        };
        // The global invalidation does not need a new root. Complete it before
        // allocating so no unowned table is left behind on a Forcewake failure.
        self.ppgtt.flush_tlb(&self.mmio, clock, self.profile.gen)?;
        self.domain_ppgtts.try_reserve(1).map_err(|_| IntelError::OutOfMemory)?;
        let ppgtt = PpgttSpace::new(domain_id, &mut self.alloc)?;
        self.domain_ppgtts.push(ppgtt);
        Ok(domain_id)
    }

    /// Map `[phys_pa, phys_pa + len)` at `gpu_va` inside isolated `domain_id` and flush TLBs.
    pub fn map_domain_range(
        &mut self,
        clock: &impl Clock,
        domain_id: u16,
        gpu_va: u64,
        phys_pa: u64,
        len: usize,
        flags: PteFlags,
    ) -> Result<(), IntelError> {
        let Some(vm) = self.domain_ppgtts.iter_mut().find(|v| v.domain_id == domain_id && !v.retiring) else {
            return Err(IntelError::InvalidArg("unknown domain PPGTT id"));
        };
        vm.map_range(&mut self.alloc, gpu_va, phys_pa, len, flags)?;
        vm.flush_tlb(&self.mmio, clock, self.profile.gen)
    }

    /// Look up an isolated domain's [`PpgttSpace`] by `domain_id`.
    pub fn domain_ppgtt(&self, domain_id: u16) -> Option<&PpgttSpace> {
        self.domain_ppgtts.iter().find(|v| v.domain_id == domain_id && !v.retiring)
    }

    /// Destroy an isolated domain PPGTT, flush TLB, and free all its page-table pages.
    pub fn destroy_domain_ppgtt(
        &mut self,
        clock: &impl Clock,
        domain_id: u16,
    ) -> Result<(), IntelError> {
        let Some(pos) = self.domain_ppgtts.iter().position(|v| v.domain_id == domain_id) else {
            return Err(IntelError::InvalidArg("unknown domain PPGTT id"));
        };
        let vm = &mut self.domain_ppgtts[pos];
        vm.retiring = true;
        {
            let _fw = ForcewakeGuard::acquire(&self.mmio, clock, ForcewakeMask::RENDER_AND_GT)?;
            for ring in [&self.rcs, &self.bcs].into_iter().chain(self.ccs.iter()) {
                ring.detach_root(&self.mmio, &mut self.alloc, vm.root_pa(), self.ppgtt.root_pa())?;
            }
        }
        // Keep the ID and every page pinned on timeout. A retry or a successful
        // device-wide invalidation during shutdown can finish reclamation.
        vm.flush_tlb(&self.mmio, clock, self.profile.gen)?;
        self.domain_ppgtts.swap_remove(pos).free_tables(&mut self.alloc);
        Ok(())
    }
}

impl<M: Mmio, G: Mmio, A: GpuAlloc> Drop for IntelDevice<M, G, A> {
    fn drop(&mut self) {
        let mut safe = true;
        {
            let Ok(_fw) = ForcewakeGuard::acquire(
                &self.mmio, &crate::Teardown, ForcewakeMask::RENDER_AND_GT,
            ) else {
                return;
            };
            if self.rings_enabled {
                for ring in [&self.rcs, &self.bcs].into_iter().chain(self.ccs.iter()) {
                    safe &= ring.disable(&self.mmio, &mut self.alloc);
                }
            }
            if !safe || self.guc_ctb.as_ref().is_some_and(|ctb| !ctb.is_idle(&self.alloc)) {
                return;
            }
            for ring in [&self.rcs, &self.bcs].into_iter().chain(self.ccs.iter()) {
                safe &= ring.detach(&self.ggtt, &self.ggtt_mmio);
            }
            if let Some(ctb) = &self.guc_ctb {
                safe &= self.ggtt.detach(&self.ggtt_mmio, ctb.ggtt_base, &ctb.buf);
            }
            self.ggtt.flush(&self.mmio);
        }
        // Invalidation covers all PPGTT roots. Keep DMA pinned if any
        // hardware owner or invalidation could not be retired.
        if self.ppgtt.flush_tlb(&self.mmio, &crate::Teardown, self.profile.gen).is_err() || !safe {
            return;
        }
        for vm in &mut self.domain_ppgtts {
            vm.free_tables(&mut self.alloc);
        }
        self.ppgtt.free_tables(&mut self.alloc);
        for ring in [&self.rcs, &self.bcs].into_iter().chain(self.ccs.iter()) {
            ring.free(&mut self.alloc);
        }
        if let Some(ctb) = &self.guc_ctb {
            ctb.free(&mut self.alloc);
        }
        self.alloc.free_gpu(self.state_heap);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_hw::{FakeClock, MockIntelHw};

    #[test]
    fn state_heap_does_not_wrap_or_reuse_an_in_flight_batch() {
        let (hw, ggtt, alloc, id, bytes) = MockIntelHw::new(IntelGpuGen::Xe2Lpg, 0, 64, 64);
        let mut dev = IntelDevice::init(hw, ggtt, bytes, &FakeClock::default(), alloc, id).unwrap();
        dev.alloc_state_words(&[1234], 64).unwrap();
        dev.state_cursor = dev.state_heap.len - 4;
        assert_eq!(dev.alloc_state_words(&[5], 64), Err(IntelError::OutOfMemory));
        assert_eq!(dev.alloc.read_u32(&dev.state_heap, 0), 1234);
        let ccs = dev.ccs.as_ref().unwrap();
        let fence = ccs.fence_buf;
        let seq = ccs.next_seq - 1;
        dev.alloc.write_u64(&fence, 0, seq - 1);
        assert!(matches!(dev.begin_state_batch(), Err(IntelError::RingFull(_))));
        dev.alloc.write_u64(&fence, 0, seq);
        dev.begin_state_batch().unwrap();
        assert_eq!(dev.alloc_state_words(&[5], 64), Ok(0));
    }
}
