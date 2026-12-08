//! High-level clean-room AMD GPU device controller (`AmdDevice<M, D, A>`).
//!
//! Orchestrates:
//! 1. PCI profile lookup + VRAM-top IP Discovery table parsing (with GFX9 static fallback)
//! 2. HDP write-combining coherency flush
//! 3. 4-level 48-bit GPU VM (`VM_CONTEXT0` GART + `VM_CONTEXT1..15` per-domain W^X isolation)
//! 4. SDMA0 ring initialization and fence/copy/fill operations
//! 5. CP GFX RB0 ring initialization, PM4 3D clears/draws, and compute dispatches
//! 6. DCN 2.x/3.x/3.5 UEFI-handoff display probe and tear-free VSync page-flips

use alloc::vec;
use alloc::vec::Vec;
use makepad_os_core::drv::{Clock, Mmio};

use crate::discovery::{
    hwid, IpDiscoveryMap, DISCOVERY_TABLE_MAX_BYTES, DISCOVERY_TMR_OFFSET_FROM_TOP,
};
use crate::disp::DcnDisplay;
use crate::eng3d::{
    emit_clear_pass, emit_compute_dispatch, emit_draw, emit_render_target, AmdComputeDispatch,
    AmdDrawCall, RenderTarget,
};
use crate::mmu::{AmdVmSpace, VmFlags, MAX_VMIDS, PAGE_SIZE};
use crate::pci::{fallback_profile, lookup_profile, AmdGpuFamily, AmdGpuProfile};
use crate::pm4::{GfxRing, Pm4Buf, DEFAULT_GFX_RING_DWORDS};
use crate::regs::{
    HDP_MEM_COHERENCY_FLUSH_CNTL_DW, RCC_CONFIG_MEMSIZE_BYTES, RegBases,
};
use crate::sdma::{SdmaRing, DEFAULT_SDMA_RING_DWORDS};
use crate::{AmdError, GpuAlloc, GpuBuf};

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
    pub sdma: SdmaRing,
    pub gfx: GfxRing,
    pub dcn: Option<DcnDisplay>,
    /// Per-domain isolated GPU VM contexts (`VMID 1..15`).
    domain_vms: Vec<AmdVmSpace>,
    desc_ring: GpuBuf,
    desc_cursor: usize,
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
        gart.program_context(&mmio, &bases);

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
        let mut sdma = match SdmaRing::init(
            &mmio,
            &bases,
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

        let mut gfx = match GfxRing::init(
            &mmio,
            &bases,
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

        // Flush `VM_CONTEXT0` TLBs so SDMA and CP see the newly mapped ring and fence pages.
        gart.flush_tlb(&mmio, clock, &bases)?;

        // 6. Hardware liveness fence probes on both SDMA0 and CP GFX RB0.
        sdma.probe_fence(&mmio, &doorbell, clock, &bases, &mut alloc)?;
        gfx.probe_fence(&mmio, &doorbell, clock, &bases, &mut alloc)?;

        // 7. Probe UEFI-initialized active DCN display pipe (non-fatal if headless).
        let dcn = DcnDisplay::probe_active(&mmio, &bases);

        Ok(Self {
            mmio,
            doorbell,
            alloc,
            profile,
            discovery,
            bases,
            vram_size,
            gart,
            sdma,
            gfx,
            dcn,
            domain_vms: Vec::new(),
            desc_ring,
            desc_cursor: 0,
        })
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
        self.gart.flush_tlb(&self.mmio, clock, &self.bases)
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

    /// Upload one draw's SPI resource descriptor table (`[uniform V#, vertex V#..., T#..., S#...]`)
    /// into the mapped descriptor ring and return its 64-byte-aligned GPU VA.
    fn upload_draw_descriptors(&mut self, draw: &AmdDrawCall<'_>) -> Result<u64, AmdError> {
        let mut words: Vec<u32> = Vec::with_capacity(
            4 + draw.vertex_bufs.len() * 4 + draw.textures.len() * 8 + draw.samplers.len() * 4,
        );
        // Slot 0: Uniform buffer `V#` (zeroed if unused).
        if let Some(u) = draw.uniform_buf {
            words.extend_from_slice(&u.words);
        } else {
            words.extend_from_slice(&[0u32; 4]);
        }
        // Vertex & instance `V#` descriptors.
        for vb in draw.vertex_bufs {
            words.extend_from_slice(&vb.words);
        }
        // Sampled 2D texture `T#` descriptors.
        for t in draw.textures {
            words.extend_from_slice(&t.words);
        }
        // Sampler `S#` descriptors.
        for s in draw.samplers {
            words.extend_from_slice(&s.words);
        }
        let byte_len = words.len() * 4;
        let aligned = byte_len.next_multiple_of(64);
        if aligned > self.desc_ring.len {
            return Err(AmdError::OutOfMemory);
        }
        if self.desc_cursor + aligned > self.desc_ring.len {
            self.desc_cursor = 0;
        }
        let off = self.desc_cursor;
        let mut bytes = Vec::with_capacity(byte_len);
        for w in words {
            bytes.extend_from_slice(&w.to_le_bytes());
        }
        self.alloc.write_buf(&self.desc_ring, off, &bytes);
        self.desc_cursor += aligned;
        Ok(self.desc_ring.pa + off as u64)
    }

    /// Submit a hardware render-target fast clear pass on CP GFX RB0 and await fence completion.
    pub fn submit_clear(
        &mut self,
        clock: &impl Clock,
        rt: RenderTarget,
        clear_rgba: [f32; 4],
    ) -> Result<u64, AmdError> {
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
        self.flush_hdp();
        let mut pm4 = Pm4Buf::with_capacity(64 + draws.len() * 96);
        pm4.context_control();
        if let Some(clear) = clear_rgba {
            emit_clear_pass(&mut pm4, self.profile.family, rt, clear);
        } else {
            emit_render_target(&mut pm4, self.profile.family, rt);
        }
        for draw in draws {
            let desc_va = self.upload_draw_descriptors(draw)?;
            emit_draw(&mut pm4, self.profile.family, draw, desc_va);
        }
        let seq = self
            .gfx
            .submit(&self.mmio, &self.doorbell, &self.bases, &mut self.alloc, pm4.as_slice())?;
        self.gfx.wait_fence(clock, &self.alloc, seq, 250_000_000)?;
        Ok(seq)
    }

    /// Submit a compute kernel dispatch (`PKT3_DISPATCH_DIRECT`) on CP GFX RB0 and await completion.
    pub fn submit_compute(
        &mut self,
        clock: &impl Clock,
        dispatch: &AmdComputeDispatch<'_>,
    ) -> Result<u64, AmdError> {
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
        let vm = AmdVmSpace::new(vmid, &mut self.alloc)?;
        vm.program_context(&self.mmio, &self.bases);
        vm.flush_tlb(&self.mmio, clock, &self.bases)?;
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
        let Some(vm) = self.domain_vms.iter_mut().find(|v| v.vmid == vmid) else {
            return Err(AmdError::InvalidArg("unknown domain vmid"));
        };
        vm.map_range(&mut self.alloc, gpu_va, phys_pa, len, flags)?;
        vm.flush_tlb(&self.mmio, clock, &self.bases)
    }

    /// Look up a domain's [`AmdVmSpace`] by `vmid`.
    pub fn domain_vm(&self, vmid: u8) -> Option<&AmdVmSpace> {
        self.domain_vms.iter().find(|v| v.vmid == vmid)
    }

    /// Tear down an isolated domain VM (`VM_CONTEXT{vmid}`), flush TLB, and free its page tables.
    pub fn destroy_domain_vm(&mut self, clock: &impl Clock, vmid: u8) -> Result<(), AmdError> {
        let Some(pos) = self.domain_vms.iter().position(|v| v.vmid == vmid) else {
            return Err(AmdError::InvalidArg("unknown domain vmid"));
        };
        let mut vm = self.domain_vms.remove(pos);
        vm.disable_context(&self.mmio, &self.bases);
        let _ = vm.flush_tlb(&self.mmio, clock, &self.bases);
        vm.free_tables(&mut self.alloc);
        Ok(())
    }
}
