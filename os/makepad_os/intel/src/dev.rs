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
    CmdBuf, EngineId, EngineRing, GucCtbChannel, SubmissionMode, DEFAULT_RING_DWORDS,
};
use crate::disp::IntelDisplay;
use crate::eng3d::{
    emit_blit_copy, emit_clear_pass, emit_compute_dispatch, emit_draw, emit_state_base_address,
    BindingTable, IntelComputeDispatch, IntelDrawCall, RenderSurfaceState, RenderTarget,
    SamplerState, Viewport,
};
use crate::forcewake::{ForcewakeGuard, ForcewakeMask};
use crate::gtt::{Ggtt, PpgttSpace, PteFlags, PAGE_SIZE};
use crate::pci::{fallback_profile, lookup_profile, GmdId, IntelGpuGen, IntelGpuProfile};
use crate::regs::id;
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
        let mut ggtt = Ggtt::new(ggtt_pte_bytes, 16 << 20)?;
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

        // 3. Optional GuC CTB H2G/G2H channel when GuC is ready.
        let mut guc_ctb = if submission_mode == SubmissionMode::GucCtb {
            Some(GucCtbChannel::new(&ggtt_mmio, &mut ggtt, &mut alloc)?)
        } else {
            None
        };

        // 4. Initialize `RCS0`, `BCS0`, and (on Xe-HPG / Xe-LPG / Xe2) `CCS0` rings.
        let mut rcs = match EngineRing::init(
            EngineId::Rcs0,
            &mmio,
            &ggtt_mmio,
            clock,
            &mut ggtt,
            &mut ppgtt,
            &mut alloc,
            DEFAULT_RING_DWORDS,
            1,
            submission_mode,
        ) {
            Ok(r) => r,
            Err(e) => {
                if let Some(c) = guc_ctb {
                    c.free(&mut alloc);
                }
                alloc.free_gpu(state_heap);
                ppgtt.free_tables(&mut alloc);
                return Err(e);
            }
        };

        let mut bcs = match EngineRing::init(
            EngineId::Bcs0,
            &mmio,
            &ggtt_mmio,
            clock,
            &mut ggtt,
            &mut ppgtt,
            &mut alloc,
            DEFAULT_RING_DWORDS,
            2,
            submission_mode,
        ) {
            Ok(b) => b,
            Err(e) => {
                rcs.free(&mut alloc);
                if let Some(c) = guc_ctb {
                    c.free(&mut alloc);
                }
                alloc.free_gpu(state_heap);
                ppgtt.free_tables(&mut alloc);
                return Err(e);
            }
        };

        let mut ccs = if profile.gen.has_ccs() {
            match EngineRing::init(
                EngineId::Ccs0,
                &mmio,
                &ggtt_mmio,
                clock,
                &mut ggtt,
                &mut ppgtt,
                &mut alloc,
                DEFAULT_RING_DWORDS,
                3,
                submission_mode,
            ) {
                Ok(c) => Some(c),
                Err(e) => {
                    bcs.free(&mut alloc);
                    rcs.free(&mut alloc);
                    if let Some(ctb) = guc_ctb {
                        ctb.free(&mut alloc);
                    }
                    alloc.free_gpu(state_heap);
                    ppgtt.free_tables(&mut alloc);
                    return Err(e);
                }
            }
        } else {
            None
        };

        // 5. Flush GGTT and PPGTT TLBs so all engines see the ring, fence, and state heap tables.
        ggtt.flush(&mmio);
        ppgtt.flush_tlb(&mmio, clock, profile.gen)?;

        // 6. Hardware liveness fence probes on RCS0, BCS0, and CCS0 (when present).
        rcs.probe_fence(&mmio, clock, &mut alloc, guc_ctb.as_mut())?;
        bcs.probe_fence(&mmio, clock, &mut alloc, guc_ctb.as_mut())?;
        if let Some(ccs_ring) = ccs.as_mut() {
            ccs_ring.probe_fence(&mmio, clock, &mut alloc, guc_ctb.as_mut())?;
        }

        // 7. Probe UEFI-initialized active Intel Display Pipe (non-fatal on headless).
        let display = IntelDisplay::probe_active(&mmio);

        Ok(Self {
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
            guc_ctb,
            display,
            domain_ppgtts: Vec::new(),
            state_heap,
            state_cursor: 0,
        })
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

    /// Allocate `bytes` aligned to `align` inside `state_heap` and write `data`, returning byte offset.
    fn alloc_state_bytes(&mut self, data: &[u8], align: usize) -> Result<u32, IntelError> {
        let align = align.max(32);
        let mut off = self.state_cursor.next_multiple_of(align);
        if off + data.len() > self.state_heap.len {
            off = 0;
            if data.len() > self.state_heap.len {
                return Err(IntelError::OutOfMemory);
            }
        }
        self.alloc.write_buf(&self.state_heap, off, data);
        self.state_cursor = off + data.len();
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
        if let Some(clear) = clear_rgba {
            self.submit_clear(clock, rt, clear)?;
        }
        if draws.is_empty() {
            return self.probe_rcs_fence(clock);
        }

        let mut cb = CmdBuf::with_capacity(64 + draws.len() * 96);
        let heap_base = self.state_heap.pa;
        emit_state_base_address(&mut cb, heap_base, heap_base, 0);

        for draw in draws {
            let (bt_off, samp_off, vp_off, sc_off) = self.upload_draw_states(rt, draw)?;
            emit_draw(&mut cb, self.profile.gen, draw, bt_off, samp_off, vp_off, sc_off);
            cb.pipe_control_flush();
        }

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

    /// Submit a compute kernel dispatch (`COMPUTE_WALKER`) on `CCS0` (if available, else `RCS0`).
    pub fn submit_compute(
        &mut self,
        clock: &impl Clock,
        dispatch: &IntelComputeDispatch<'_>,
    ) -> Result<u64, IntelError> {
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
        let ppgtt = PpgttSpace::new(domain_id, &mut self.alloc)?;
        ppgtt.flush_tlb(&self.mmio, clock, self.profile.gen)?;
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
        let Some(vm) = self.domain_ppgtts.iter_mut().find(|v| v.domain_id == domain_id) else {
            return Err(IntelError::InvalidArg("unknown domain PPGTT id"));
        };
        vm.map_range(&mut self.alloc, gpu_va, phys_pa, len, flags)?;
        vm.flush_tlb(&self.mmio, clock, self.profile.gen)
    }

    /// Look up an isolated domain's [`PpgttSpace`] by `domain_id`.
    pub fn domain_ppgtt(&self, domain_id: u16) -> Option<&PpgttSpace> {
        self.domain_ppgtts.iter().find(|v| v.domain_id == domain_id)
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
        let mut vm = self.domain_ppgtts.remove(pos);
        let _ = vm.flush_tlb(&self.mmio, clock, self.profile.gen);
        vm.free_tables(&mut self.alloc);
        Ok(())
    }
}
