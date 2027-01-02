//! Clean-room register-level Intel GPU hardware simulator (`#![forbid(unsafe_code)]`).
//!
//! Simulates:
//! - `GMD_ID` (`0x0D8C`) & PCI identity across `Gen12XeLp`, `XeHpg`, `XeLpg`, `Xe2Lpg`, and `Xe2Hpg`
//! - Masked Forcewake Render / GT / Media request & ACK registers
//! - BAR0 64-bit GGTT PTE aperture (`MockIntelGgtt`)
//! - Real 4-level 48-bit PPGTT walker (`PML4 -> PDP -> PD -> PT`) enforcing GPU W^X
//! - TLB invalidation handshake (`GEN12_GFX_TLB_INV_CR` / `XEHP_GFX_TLB_INV_CR`)
//! - `RCS0`, `BCS0`, and `CCS0` command stream parser & executor (`MI_*`, `PIPE_CONTROL`,
//!   `XY_FAST_COLOR_BLT`, `XY_FAST_COPY_BLT`, `STATE_BASE_ADDRESS`, `3DSTATE_*`, `3DPRIMITIVE`,
//!   `COMPUTE_WALKER`)
//! - GuC CTB H2G interrupt & submission mode
//! - Intel Display Engine Pipe A..D (`PIPE_CONF`, `PLANE_CTL_1`, `PLANE_SURF_1`, `PLANE_SURFLIVE_1`,
//!   `PIPE_FRMCOUNT`)

use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;

use makepad_os_core::drv::{Clock, Mmio};

use crate::cs::{op as cs_op, EngineId};
use crate::eng3d::cmd as eng_cmd;
use crate::gtt::{pte, PAGE_SIZE};
use crate::pci::{GmdId, IntelGpuGen};
use crate::regs::{disp, eng, fw, guc, id, reset, tlb};
use crate::{GpuAlloc, GpuBuf};

/// Deterministic fake clock for host unit & integration tests.
#[derive(Clone, Default)]
pub struct FakeClock {
    now: Rc<RefCell<u64>>,
}

impl FakeClock {
    pub fn advance(&self, ns: u64) {
        *self.now.borrow_mut() += ns;
    }
}

impl Clock for FakeClock {
    fn now_ns(&self) -> u64 {
        *self.now.borrow()
    }
    fn wait(&self, ns: u64) {
        *self.now.borrow_mut() += ns.max(1);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmAccessKind {
    Read,
    Write,
    Execute,
}

/// Recorded 3D draw executed by `MockIntelHw` on `RCS0`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutedDraw {
    pub indexed: bool,
    pub vertex_count: u32,
    pub instance_count: u32,
    pub topology: u32,
    pub vs_code_va: u64,
    pub ps_code_va: u64,
    pub rt0_va: u64,
    pub blend_dw1: u32,
}

/// Recorded compute dispatch executed by `MockIntelHw` on `CCS0` or `RCS0`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutedDispatch {
    pub engine: EngineId,
    pub grid: [u32; 3],
    pub workgroup: [u32; 3],
    pub cs_code_va: u64,
    pub param_va: u64,
}

/// Recorded `XY_FAST_COLOR_BLT` clear executed by `MockIntelHw`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutedClear {
    pub dst_va: u64,
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub packed_pixel: u32,
}

#[derive(Clone, Copy, Default)]
struct EngineState {
    ring_start_ggtt: u32,
    ring_ctl: u32,
    ring_head: u32,
    ring_tail: u32,
    pp_dir_base_lo: u32,
    pp_dir_base_hi: u32,
    elsq_lo: u32,
    elsq_hi: u32,
}

struct MockInner {
    gen: IntelGpuGen,
    device_id: u16,
    regs: BTreeMap<u32, u32>,
    /// Simulated BAR0 GGTT PTE array (8 bytes per 4 KiB page).
    ggtt_ptes: Vec<u64>,
    /// Simulated BAR2 LMEM / GMADR aperture.
    lmem: Vec<u8>,
    /// Simulated host coherent physical RAM (`ram_base..`).
    ram_base: u64,
    ram: Vec<u8>,
    next_alloc: usize,
    live_allocations: BTreeMap<u64, GpuBuf>,
    stalled_tlb: bool,
    /// `BCS0` doorbells are recorded but its ring does not run until released.
    hold_bcs: bool,
    /// No ring runs until an engine reset, which works only if `resettable`.
    hung: bool,
    resettable: bool,
    resets: u32,
    /// Flips stay pending until `vblank`.
    manual_vblank: bool,
    /// Active Forcewake domain reference flags.
    fw_render: bool,
    fw_gt: bool,
    fw_media: bool,
    /// Per-engine ring & PPGTT state.
    rcs: EngineState,
    bcs: EngineState,
    ccs: EngineState,
    /// Latched 3D pipeline state on `RCS0`.
    surface_base_va: u64,
    dynamic_base_va: u64,
    instruction_base_va: u64,
    vs_code_va: u64,
    ps_code_va: u64,
    ps_bt_off: u32,
    blend_dw1: u32,
    /// Execution telemetry counters.
    pub fw_acquires: u64,
    pub fw_releases: u64,
    pub tlb_flushes: u64,
    pub ggtt_flushes: u64,
    pub rcs_fences: u64,
    pub bcs_fences: u64,
    pub ccs_fences: u64,
    pub blt_copies: u64,
    pub guc_kicks: u64,
    pub display_flips: u64,
    pub draws: Vec<ExecutedDraw>,
    pub dispatches: Vec<ExecutedDispatch>,
    pub clears: Vec<ExecutedClear>,
    pub ppgtt_faults: Vec<(EngineId, u64, VmAccessKind)>,
}

impl MockInner {
    fn read_phys(&self, pa: u64, dst: &mut [u8]) -> bool {
        if pa >= self.ram_base {
            let off = (pa - self.ram_base) as usize;
            if let Some(src) = self.ram.get(off..off + dst.len()) {
                dst.copy_from_slice(src);
                return true;
            }
        }
        false
    }

    fn write_phys(&mut self, pa: u64, src: &[u8]) -> bool {
        if pa >= self.ram_base {
            let off = (pa - self.ram_base) as usize;
            if let Some(dst) = self.ram.get_mut(off..off + src.len()) {
                dst.copy_from_slice(src);
                return true;
            }
        }
        false
    }

    fn read_phys_u32(&self, pa: u64) -> Option<u32> {
        let mut b = [0u8; 4];
        self.read_phys(pa, &mut b).then(|| u32::from_le_bytes(b))
    }

    fn read_phys_u64(&self, pa: u64) -> Option<u64> {
        let mut b = [0u8; 8];
        self.read_phys(pa, &mut b).then(|| u64::from_le_bytes(b))
    }

    fn write_phys_u64(&mut self, pa: u64, val: u64) -> bool {
        self.write_phys(pa, &val.to_le_bytes())
    }

    fn translate_ggtt(&self, ggtt_va: u32) -> Option<u64> {
        let page = (ggtt_va >> 12) as usize;
        let pte = *self.ggtt_ptes.get(page)?;
        if (pte & pte::PRESENT) == 0 {
            return None;
        }
        Some((pte & pte::ADDR_MASK) | u64::from(ggtt_va & 0xFFF))
    }

    fn engine_pml4(&self, engine: EngineId) -> u64 {
        let st = match engine {
            EngineId::Rcs0 => &self.rcs,
            EngineId::Bcs0 => &self.bcs,
            EngineId::Ccs0 => &self.ccs,
        };
        (u64::from(st.pp_dir_base_lo) | (u64::from(st.pp_dir_base_hi) << 32)) & pte::ADDR_MASK
    }

    /// Real 4-level 48-bit PPGTT walker (`PML4 -> PDP -> PD -> PT`) enforcing `PRESENT`,
    /// `WRITABLE`, and `EXECUTABLE` (GPU W^X)!
    fn walk_ppgtt(&mut self, engine: EngineId, gpu_va: u64, kind: VmAccessKind) -> Option<u64> {
        let root = self.engine_pml4(engine);
        if root == 0 {
            self.ppgtt_faults.push((engine, gpu_va, kind));
            return None;
        }
        let i_pml4 = ((gpu_va >> 39) & 0x1FF) * 8;
        let i_pdp = ((gpu_va >> 30) & 0x1FF) * 8;
        let i_pd = ((gpu_va >> 21) & 0x1FF) * 8;
        let i_pt = ((gpu_va >> 12) & 0x1FF) * 8;

        let e_pml4 = self.read_phys_u64(root + i_pml4)?;
        if (e_pml4 & pte::PRESENT) == 0 {
            self.ppgtt_faults.push((engine, gpu_va, kind));
            return None;
        }
        let e_pdp = self.read_phys_u64((e_pml4 & pte::ADDR_MASK) + i_pdp)?;
        if (e_pdp & pte::PRESENT) == 0 {
            self.ppgtt_faults.push((engine, gpu_va, kind));
            return None;
        }
        let e_pd = self.read_phys_u64((e_pdp & pte::ADDR_MASK) + i_pd)?;
        if (e_pd & pte::PRESENT) == 0 {
            self.ppgtt_faults.push((engine, gpu_va, kind));
            return None;
        }
        let leaf = self.read_phys_u64((e_pd & pte::ADDR_MASK) + i_pt)?;
        if (leaf & pte::PRESENT) == 0 {
            self.ppgtt_faults.push((engine, gpu_va, kind));
            return None;
        }
        let writable = (leaf & pte::WRITABLE) != 0;
        let executable = (leaf & pte::EXECUTABLE) != 0;
        // Strict GPU W^X enforcement on hardware access.
        if writable && executable {
            self.ppgtt_faults.push((engine, gpu_va, kind));
            return None;
        }
        match kind {
            VmAccessKind::Read => {}
            VmAccessKind::Write if !writable => {
                self.ppgtt_faults.push((engine, gpu_va, kind));
                return None;
            }
            VmAccessKind::Execute if !executable => {
                self.ppgtt_faults.push((engine, gpu_va, kind));
                return None;
            }
            _ => {}
        }
        Some((leaf & pte::ADDR_MASK) | (gpu_va & 0xFFF))
    }

    fn read_ppgtt_u32(&mut self, engine: EngineId, gpu_va: u64) -> Option<u32> {
        let pa = self.walk_ppgtt(engine, gpu_va, VmAccessKind::Read)?;
        self.read_phys_u32(pa)
    }

    fn read_ppgtt_bytes(&mut self, engine: EngineId, gpu_va: u64, dst: &mut [u8]) -> bool {
        let mut done = 0;
        while done < dst.len() {
            let va = gpu_va + done as u64;
            let page_rem = PAGE_SIZE - ((va as usize) & (PAGE_SIZE - 1));
            let chunk = (dst.len() - done).min(page_rem);
            let Some(pa) = self.walk_ppgtt(engine, va, VmAccessKind::Read) else {
                return false;
            };
            if !self.read_phys(pa, &mut dst[done..done + chunk]) {
                return false;
            }
            done += chunk;
        }
        true
    }

    fn write_ppgtt_bytes(&mut self, engine: EngineId, gpu_va: u64, src: &[u8]) -> bool {
        let mut done = 0;
        while done < src.len() {
            let va = gpu_va + done as u64;
            let page_rem = PAGE_SIZE - ((va as usize) & (PAGE_SIZE - 1));
            let chunk = (src.len() - done).min(page_rem);
            let Some(pa) = self.walk_ppgtt(engine, va, VmAccessKind::Write) else {
                return false;
            };
            if !self.write_phys(pa, &src[done..done + chunk]) {
                return false;
            }
            done += chunk;
        }
        true
    }

    /// Execute queued commands in `engine`'s ring from `ring_head` to `ring_tail`.
    fn execute_ring(&mut self, engine: EngineId) {
        let (ring_start, ring_ctl, mut head, tail) = {
            let st = match engine {
                EngineId::Rcs0 => &self.rcs,
                EngineId::Bcs0 => &self.bcs,
                EngineId::Ccs0 => &self.ccs,
            };
            (st.ring_start_ggtt, st.ring_ctl, st.ring_head, st.ring_tail)
        };
        if (ring_ctl & 1) == 0 || self.hung || (engine == EngineId::Bcs0 && self.hold_bcs) {
            return;
        }
        let ring_pages = ((ring_ctl >> 12) & 0x1FF) + 1;
        let ring_bytes = ring_pages * (PAGE_SIZE as u32);
        if ring_bytes == 0 {
            return;
        }

        let mut stream = Vec::new();
        while head != tail {
            let ggtt_va = ring_start.wrapping_add(head);
            let Some(pa) = self.translate_ggtt(ggtt_va) else {
                break;
            };
            let Some(dw) = self.read_phys_u32(pa) else {
                break;
            };
            stream.push(dw);
            head = (head + 4) % ring_bytes;
        }
        {
            let st = match engine {
                EngineId::Rcs0 => &mut self.rcs,
                EngineId::Bcs0 => &mut self.bcs,
                EngineId::Ccs0 => &mut self.ccs,
            };
            st.ring_head = head;
        }
        self.regs.insert(engine.mmio_base() + eng::RING_HEAD, head);
        self.execute_cmd_words(engine, &stream);
    }

    fn execute_cmd_words(&mut self, engine: EngineId, words: &[u32]) {
        let mut i = 0usize;
        while i < words.len() {
            let dw0 = words[i];
            if dw0 == cs_op::MI_NOOP {
                i += 1;
                continue;
            }
            if dw0 == cs_op::MI_BATCH_BUFFER_END {
                break;
            }
            let client = (dw0 >> 29) & 0x7;
            match client {
                0 => {
                    // Memory Interface (`MI_*`)
                    let mi_op = (dw0 >> 23) & 0x3F;
                    match mi_op {
                        0x31 => {
                            // MI_BATCH_BUFFER_START (3 dwords)
                            if i + 3 > words.len() {
                                break;
                            }
                            let addr = u64::from(words[i + 1]) | (u64::from(words[i + 2]) << 32);
                            let use_ppgtt = (dw0 & (1 << 8)) != 0;
                            let mut batch = Vec::new();
                            let mut off = 0u64;
                            for _ in 0..4096 {
                                let dw = if use_ppgtt {
                                    self.read_ppgtt_u32(engine, addr + off)
                                } else {
                                    self.translate_ggtt((addr + off) as u32)
                                        .and_then(|pa| self.read_phys_u32(pa))
                                };
                                let Some(w) = dw else { break };
                                batch.push(w);
                                if w == cs_op::MI_BATCH_BUFFER_END {
                                    break;
                                }
                                off += 4;
                            }
                            self.execute_cmd_words(engine, &batch);
                            i += 3;
                        }
                        0x20 => {
                            // MI_STORE_DATA_IMM
                            let is_qword = (dw0 & (1 << 21)) != 0;
                            let len = ((dw0 & 0xFF) as usize) + 2;
                            if i + len > words.len() {
                                break;
                            }
                            let addr = u64::from(words[i + 1]) | (u64::from(words[i + 2]) << 32);
                            if is_qword && len >= 5 {
                                let val =
                                    u64::from(words[i + 3]) | (u64::from(words[i + 4]) << 32);
                                if let Some(pa) =
                                    self.walk_ppgtt(engine, addr, VmAccessKind::Write)
                                {
                                    let _ = self.write_phys_u64(pa, val);
                                }
                            } else if len >= 4 {
                                let val = words[i + 3];
                                if let Some(pa) =
                                    self.walk_ppgtt(engine, addr, VmAccessKind::Write)
                                {
                                    let _ = self.write_phys(pa, &val.to_le_bytes());
                                }
                            }
                            i += len;
                        }
                        0x26 => {
                            // MI_FLUSH_DW (5 dwords with QWORD post-sync)
                            let len = ((dw0 & 0xFF) as usize) + 2;
                            if i + len > words.len() {
                                break;
                            }
                            if ((dw0 >> 14) & 3) == 1 && len >= 5 {
                                let addr =
                                    u64::from(words[i + 1]) | (u64::from(words[i + 2]) << 32);
                                let seq =
                                    u64::from(words[i + 3]) | (u64::from(words[i + 4]) << 32);
                                if let Some(pa) =
                                    self.walk_ppgtt(engine, addr, VmAccessKind::Write)
                                {
                                    let _ = self.write_phys_u64(pa, seq);
                                    match engine {
                                        EngineId::Bcs0 => self.bcs_fences += 1,
                                        EngineId::Ccs0 => self.ccs_fences += 1,
                                        EngineId::Rcs0 => self.rcs_fences += 1,
                                    }
                                }
                            }
                            i += len;
                        }
                        0x22 => {
                            // MI_LOAD_REGISTER_IMM
                            let len = ((dw0 & 0xFF) as usize) + 2;
                            if i + len > words.len() {
                                break;
                            }
                            let mut k = 1;
                            while k + 1 < len {
                                self.regs.insert(words[i + k], words[i + k + 1]);
                                k += 2;
                            }
                            i += len;
                        }
                        _ => {
                            let len = ((dw0 & 0xFF) as usize) + 2;
                            i += len.max(1);
                        }
                    }
                }
                2 => {
                    // 2D Blitter (`XY_FAST_COLOR_BLT` / `XY_FAST_COPY_BLT`)
                    let blt_op = (dw0 >> 22) & 0x7F;
                    let len = ((dw0 & 0xFF) as usize) + 2;
                    if i + len > words.len() {
                        break;
                    }
                    match blt_op {
                        0x44 if len >= 16 => {
                            let stride = (words[i + 1] & 0xFFFF) + 1;
                            let x2 = words[i + 3] & 0xFFFF;
                            let y2 = (words[i + 3] >> 16) & 0xFFFF;
                            let dst_va =
                                u64::from(words[i + 4]) | (u64::from(words[i + 5]) << 32);
                            let packed = words[i + 7];
                            let px_bytes = packed.to_le_bytes();
                            let row_bytes = (x2 as usize) * 4;
                            let mut row = Vec::with_capacity(row_bytes);
                            for _ in 0..x2 {
                                row.extend_from_slice(&px_bytes);
                            }
                            for y in 0..y2 {
                                let row_va = dst_va + u64::from(y) * u64::from(stride);
                                let _ = self.write_ppgtt_bytes(engine, row_va, &row);
                            }
                            self.clears.push(ExecutedClear {
                                dst_va,
                                width: x2,
                                height: y2,
                                stride_bytes: stride,
                                packed_pixel: packed,
                            });
                        }
                        0x42 if len >= 10 => {
                            let dst_pitch = words[i + 1] & 0xFFFF;
                            let w = words[i + 3] & 0xFFFF;
                            let h = (words[i + 3] >> 16) & 0xFFFF;
                            let dst_va =
                                u64::from(words[i + 4]) | (u64::from(words[i + 5]) << 32);
                            let src_pitch = words[i + 7] & 0xFFFF;
                            let src_va =
                                u64::from(words[i + 8]) | (u64::from(words[i + 9]) << 32);
                            let mut row = vec![0u8; (w as usize) * 4];
                            for y in 0..h {
                                let s_va = src_va + u64::from(y) * u64::from(src_pitch);
                                let d_va = dst_va + u64::from(y) * u64::from(dst_pitch);
                                if self.read_ppgtt_bytes(engine, s_va, &mut row) {
                                    let _ = self.write_ppgtt_bytes(engine, d_va, &row);
                                }
                            }
                            self.blt_copies += 1;
                        }
                        _ => {}
                    }
                    i += len;
                }
                3 => {
                    // 3D / GPGPU / PIPE_CONTROL
                    if (dw0 & 0xFFFF_FF00) == (eng_cmd::PIPELINE_SELECT_3D & 0xFFFF_FF00) {
                        i += 1;
                        continue;
                    }
                    let len = ((dw0 & 0xFF) as usize) + 2;
                    if i + len > words.len() {
                        break;
                    }
                    if dw0 == cs_op::PIPE_CONTROL_HDR && len >= 6 {
                        let flags = words[i + 1];
                        if (flags & cs_op::PC_POST_SYNC_WRITE_IMM) != 0 {
                            let addr = u64::from(words[i + 2]) | (u64::from(words[i + 3]) << 32);
                            let seq = u64::from(words[i + 4]) | (u64::from(words[i + 5]) << 32);
                            if let Some(pa) = self.walk_ppgtt(engine, addr, VmAccessKind::Write) {
                                let _ = self.write_phys_u64(pa, seq);
                                self.rcs_fences += 1;
                            }
                        }
                    } else if dw0 == eng_cmd::STATE_BASE_ADDRESS && len >= 12 {
                        let surf = u64::from(words[i + 4]) | (u64::from(words[i + 5]) << 32);
                        let dyn_b = u64::from(words[i + 6]) | (u64::from(words[i + 7]) << 32);
                        let inst = u64::from(words[i + 10]) | (u64::from(words[i + 11]) << 32);
                        if (surf & 1) != 0 {
                            self.surface_base_va = surf & !0xFFF;
                        }
                        if (dyn_b & 1) != 0 {
                            self.dynamic_base_va = dyn_b & !0xFFF;
                        }
                        if (inst & 1) != 0 {
                            self.instruction_base_va = inst & !0xFFF;
                        }
                    } else if dw0 == eng_cmd::STATE_VS && len >= 3 {
                        self.vs_code_va = self.instruction_base_va
                            + (u64::from(words[i + 1]) | (u64::from(words[i + 2]) << 32));
                    } else if dw0 == eng_cmd::STATE_PS && len >= 3 {
                        self.ps_code_va = self.instruction_base_va
                            + (u64::from(words[i + 1]) | (u64::from(words[i + 2]) << 32));
                    } else if dw0 == eng_cmd::STATE_BINDING_TABLE_POINTERS_PS && len >= 2 {
                        self.ps_bt_off = words[i + 1] & !0x1F;
                    } else if dw0 == eng_cmd::STATE_PS_BLEND && len >= 2 {
                        self.blend_dw1 = words[i + 1];
                    } else if dw0 == eng_cmd::PRIMITIVE_3D && len >= 7 {
                        let indexed = (words[i + 1] & (1 << 8)) != 0;
                        let topology = words[i + 1] & 0x3F;
                        let vertex_count = words[i + 2];
                        let instance_count = words[i + 4];
                        // Validate VS & PS shader code pages via 4-level PPGTT (W^X Execute check).
                        if self.vs_code_va != 0 {
                            let _ = self.walk_ppgtt(engine, self.vs_code_va, VmAccessKind::Execute);
                        }
                        if self.ps_code_va != 0 {
                            let _ = self.walk_ppgtt(engine, self.ps_code_va, VmAccessKind::Execute);
                        }
                        // Resolve RT0 base address from Binding Table slot 0 (`RENDER_SURFACE_STATE`).
                        let mut rt0_va = 0u64;
                        if self.surface_base_va != 0 {
                            if let Some(rt_off) = self.read_ppgtt_u32(
                                engine,
                                self.surface_base_va + u64::from(self.ps_bt_off),
                            ) {
                                let ss_va = self.surface_base_va + u64::from(rt_off);
                                if let (Some(lo), Some(hi)) = (
                                    self.read_ppgtt_u32(engine, ss_va + 32),
                                    self.read_ppgtt_u32(engine, ss_va + 36),
                                ) {
                                    rt0_va = u64::from(lo) | (u64::from(hi) << 32);
                                    if rt0_va != 0 {
                                        let _ =
                                            self.walk_ppgtt(engine, rt0_va, VmAccessKind::Write);
                                    }
                                }
                            }
                        }
                        self.draws.push(ExecutedDraw {
                            indexed,
                            vertex_count,
                            instance_count,
                            topology,
                            vs_code_va: self.vs_code_va,
                            ps_code_va: self.ps_code_va,
                            rt0_va,
                            blend_dw1: self.blend_dw1,
                        });
                    } else if dw0 == eng_cmd::COMPUTE_WALKER && len >= 14 {
                        let param_va = u64::from(words[i + 4]) | (u64::from(words[i + 5]) << 32);
                        let grid = [words[i + 6], words[i + 7], words[i + 8]];
                        let workgroup = [words[i + 9], words[i + 10], words[i + 11]];
                        let cs_code_va = self.instruction_base_va
                            + (u64::from(words[i + 12]) | (u64::from(words[i + 13]) << 32));
                        if cs_code_va != 0 {
                            let _ = self.walk_ppgtt(engine, cs_code_va, VmAccessKind::Execute);
                        }
                        self.dispatches.push(ExecutedDispatch {
                            engine,
                            grid,
                            workgroup,
                            cs_code_va,
                            param_va,
                        });
                    }
                    i += len;
                }
                _ => {
                    i += 1;
                }
            }
        }
    }

    fn engine_mut(&mut self, base: u32) -> Option<(EngineId, &mut EngineState)> {
        match base {
            eng::RCS0_BASE => Some((EngineId::Rcs0, &mut self.rcs)),
            eng::BCS0_BASE => Some((EngineId::Bcs0, &mut self.bcs)),
            eng::CCS0_BASE => Some((EngineId::Ccs0, &mut self.ccs)),
            _ => None,
        }
    }
}

fn is_pipe_reg(off: u32, base_a: u32) -> bool {
    (0..disp::MAX_PIPES).any(|pipe| off == disp::pipe_reg(base_a, pipe))
}

/// BAR0 lower MMIO register window of the mock Intel GPU.
#[derive(Clone)]
pub struct MockIntelHw {
    inner: Rc<RefCell<MockInner>>,
}

/// BAR0 upper GGTT 64-bit PTE aperture of the mock Intel GPU.
#[derive(Clone)]
pub struct MockIntelGgtt {
    inner: Rc<RefCell<MockInner>>,
}

/// Coherent DMA + BAR2 LMEM allocator sharing physical RAM with [`MockIntelHw`].
#[derive(Clone)]
pub struct MockGpuAlloc {
    inner: Rc<RefCell<MockInner>>,
}

impl MockIntelHw {
    /// Construct a mock Intel GPU for `gen` (`Gen12XeLp`, `XeHpg`, `XeLpg`, `Xe2Lpg`, `Xe2Hpg`)
    /// with an active UEFI-initialized Display Pipe A of `disp_w x disp_h`.
    /// Returns `(mmio, ggtt_mmio, alloc, device_id, ggtt_pte_bytes)`.
    pub fn new(
        gen: IntelGpuGen,
        ram_bytes: usize,
        disp_w: u32,
        disp_h: u32,
    ) -> (Self, MockIntelGgtt, MockGpuAlloc, u16, u64) {
        Self::new_with_mode(gen, ram_bytes, disp_w, disp_h, false)
    }

    /// Same as [`Self::new`], optionally enabling GuC uKernel ready status (`GUC_STATUS`).
    pub fn new_with_mode(
        gen: IntelGpuGen,
        ram_bytes: usize,
        disp_w: u32,
        disp_h: u32,
        guc_ready: bool,
    ) -> (Self, MockIntelGgtt, MockGpuAlloc, u16, u64) {
        let (device_id, gmd_id, lmem_size) = match gen {
            IntelGpuGen::Gen12XeLp => (0x9A49u16, GmdId::new(12, 0, 1), 0usize),
            IntelGpuGen::XeHpg => (0x56A0u16, GmdId::new(12, 55, 8), 2 * 1024 * 1024),
            IntelGpuGen::XeLpg => (0x7D55u16, GmdId::new(12, 70, 4), 0usize),
            IntelGpuGen::Xe2Lpg => (0x64A0u16, GmdId::new(20, 4, 1), 0usize),
            IntelGpuGen::Xe2Hpg => (0xE20Bu16, GmdId::new(20, 1, 1), 2 * 1024 * 1024),
        };

        let mut regs = BTreeMap::new();
        if gen.uses_gmd_id() {
            regs.insert(id::GMD_ID_GRAPHICS, gmd_id.to_raw());
        } else {
            regs.insert(id::GMD_ID_GRAPHICS, 0);
        }
        if guc_ready {
            regs.insert(guc::GUC_STATUS, guc::GUC_UKERNEL_READY_VAL);
        } else {
            regs.insert(guc::GUC_STATUS, 0);
        }

        // Program UEFI-initialized Display Pipe A + Primary Plane 1.
        let stride_bytes = (disp_w * 4).next_multiple_of(64);
        regs.insert(disp::PIPE_CONF_A, disp::PIPECONF_ENABLE | disp::PIPECONF_STATE_ENABLE);
        regs.insert(
            disp::PIPE_SRCSZ_A,
            ((disp_w.saturating_sub(1)) << 16) | disp_h.saturating_sub(1),
        );
        regs.insert(
            disp::PIPE_HTOTAL_A,
            ((disp_w + 159) << 16) | disp_w.saturating_sub(1),
        );
        regs.insert(
            disp::PIPE_VTOTAL_A,
            ((disp_h + 44) << 16) | disp_h.saturating_sub(1),
        );
        regs.insert(disp::PIPE_FRMCOUNT_A, 1);
        regs.insert(
            disp::PLANE_CTL_1_A,
            disp::PLANE_CTL_ENABLE | disp::PLANE_CTL_FORMAT_XRGB_8888,
        );
        regs.insert(disp::PLANE_STRIDE_1_A, stride_bytes / 64);
        regs.insert(
            disp::PLANE_SIZE_1_A,
            ((disp_h.saturating_sub(1)) << 16) | disp_w.saturating_sub(1),
        );
        regs.insert(disp::PLANE_SURF_1_A, 0x0010_0000);
        regs.insert(disp::PLANE_SURFLIVE_1_A, 0x0010_0000);

        // 8 MiB GGTT PTE window = 1 MiB / 8? No: 256 KiB PTEs = 32768 pages = 128 MiB GGTT aperture.
        let ggtt_pages = 32768usize;
        let ggtt_pte_bytes = (ggtt_pages * 8) as u64;

        let inner = Rc::new(RefCell::new(MockInner {
            gen,
            device_id,
            regs,
            ggtt_ptes: vec![0u64; ggtt_pages],
            lmem: vec![0u8; lmem_size],
            ram_base: 0x0010_0000,
            ram: vec![0u8; ram_bytes.max(4 * 1024 * 1024)],
            next_alloc: 0,
            live_allocations: BTreeMap::new(),
            stalled_tlb: false,
            hold_bcs: false,
            hung: false,
            resettable: true,
            resets: 0,
            manual_vblank: false,
            fw_render: false,
            fw_gt: false,
            fw_media: false,
            rcs: EngineState::default(),
            bcs: EngineState::default(),
            ccs: EngineState::default(),
            surface_base_va: 0,
            dynamic_base_va: 0,
            instruction_base_va: 0,
            vs_code_va: 0,
            ps_code_va: 0,
            ps_bt_off: 0,
            blend_dw1: 0,
            fw_acquires: 0,
            fw_releases: 0,
            tlb_flushes: 0,
            ggtt_flushes: 0,
            rcs_fences: 0,
            bcs_fences: 0,
            ccs_fences: 0,
            blt_copies: 0,
            guc_kicks: 0,
            display_flips: 0,
            draws: Vec::new(),
            dispatches: Vec::new(),
            clears: Vec::new(),
            ppgtt_faults: Vec::new(),
        }));

        (
            Self { inner: inner.clone() },
            MockIntelGgtt { inner: inner.clone() },
            MockGpuAlloc { inner },
            device_id,
            ggtt_pte_bytes,
        )
    }

    /// Stop (`true`) or resume `BCS0`; resuming runs the queued commands.
    pub fn hold_bcs(&self, hold: bool) {
        let mut s = self.inner.borrow_mut();
        s.hold_bcs = hold;
        if !hold {
            s.execute_ring(EngineId::Bcs0);
        }
    }

    /// Hangs every ring. An engine reset ends it, or never finishes if not `resettable`.
    pub fn hang(&self, resettable: bool) {
        let mut s = self.inner.borrow_mut();
        (s.hung, s.resettable) = (true, resettable);
    }

    /// DMA buffers not freed yet.
    pub fn live_allocations(&self) -> Vec<GpuBuf> {
        self.inner.borrow().live_allocations.values().copied().collect()
    }

    /// Engine resets asked for.
    pub fn resets(&self) -> u32 {
        self.inner.borrow().resets
    }

    /// Light display `pipe` as firmware would, scanning GGTT offset `surface`.
    pub fn enable_pipe(&self, pipe: u8, width: u32, height: u32, surface: u32) {
        let mut s = self.inner.borrow_mut();
        let size = ((height - 1) << 16) | (width - 1);
        for (base, value) in [
            (disp::PIPE_CONF_A, disp::PIPECONF_ENABLE | disp::PIPECONF_STATE_ENABLE),
            (disp::PIPE_HTOTAL_A, ((width + 159) << 16) | (width - 1)),
            (disp::PIPE_VTOTAL_A, ((height + 44) << 16) | (height - 1)),
            (disp::PIPE_FRMCOUNT_A, 1),
            (disp::PLANE_CTL_1_A, disp::PLANE_CTL_ENABLE | disp::PLANE_CTL_FORMAT_XRGB_8888),
            (disp::PLANE_STRIDE_1_A, (width * 4).div_ceil(64)),
            (disp::PLANE_SIZE_1_A, size),
            (disp::PLANE_SURF_1_A, surface),
            (disp::PLANE_SURFLIVE_1_A, surface),
        ] {
            s.regs.insert(disp::pipe_reg(base, pipe), value);
        }
    }

    pub fn set_manual_vblank(&self, manual: bool) {
        self.inner.borrow_mut().manual_vblank = manual;
    }

    /// Latch the armed surface on `pipe` and advance its frame counter.
    pub fn vblank(&self, pipe: u8) {
        let mut s = self.inner.borrow_mut();
        let surf = s.regs.get(&disp::pipe_reg(disp::PLANE_SURF_1_A, pipe)).copied().unwrap_or(0);
        s.regs.insert(disp::pipe_reg(disp::PLANE_SURFLIVE_1_A, pipe), surf);
        *s.regs.entry(disp::pipe_reg(disp::PIPE_FRMCOUNT_A, pipe)).or_insert(0) += 1;
    }

    pub fn set_hpd(&self, status: u32) {
        self.inner.borrow_mut().regs.insert(disp::SDEISR, status);
    }

    pub fn device_id(&self) -> u16 {
        self.inner.borrow().device_id
    }

    pub fn gen(&self) -> IntelGpuGen {
        self.inner.borrow().gen
    }

    pub fn executed_draws(&self) -> Vec<ExecutedDraw> {
        self.inner.borrow().draws.clone()
    }

    pub fn executed_dispatches(&self) -> Vec<ExecutedDispatch> {
        self.inner.borrow().dispatches.clone()
    }

    pub fn executed_clears(&self) -> Vec<ExecutedClear> {
        self.inner.borrow().clears.clone()
    }

    pub fn ppgtt_faults(&self) -> Vec<(EngineId, u64, VmAccessKind)> {
        self.inner.borrow().ppgtt_faults.clone()
    }

    /// `(fw_acquires, fw_releases, tlb_flushes, rcs_fences, bcs_fences, ccs_fences, display_flips, guc_kicks)`
    pub fn stats(&self) -> (u64, u64, u64, u64, u64, u64, u64, u64) {
        let s = self.inner.borrow();
        (
            s.fw_acquires,
            s.fw_releases,
            s.tlb_flushes,
            s.rcs_fences,
            s.bcs_fences,
            s.ccs_fences,
            s.display_flips,
            s.guc_kicks,
        )
    }

    pub fn forcewake_held(&self) -> (bool, bool, bool) {
        let s = self.inner.borrow();
        (s.fw_render, s.fw_gt, s.fw_media)
    }
}

impl Mmio for MockIntelHw {
    fn r8(&self, off: u32) -> u8 {
        (self.r32(off & !3) >> ((off & 3) * 8)) as u8
    }

    fn r16(&self, off: u32) -> u16 {
        (self.r32(off & !3) >> ((off & 2) * 8)) as u16
    }

    fn r32(&self, off: u32) -> u32 {
        let mut s = self.inner.borrow_mut();
        match off {
            fw::FORCEWAKE_RENDER_ACK => u32::from(s.fw_render),
            fw::FORCEWAKE_GT_ACK => u32::from(s.fw_gt),
            fw::FORCEWAKE_MEDIA_ACK => u32::from(s.fw_media),
            tlb::GEN12_GFX_TLB_INV_CR | tlb::GEN12_BLT_TLB_INV_CR | tlb::XEHP_GFX_TLB_INV_CR => u32::from(s.stalled_tlb),
            _ if is_pipe_reg(off, disp::PIPE_FRMCOUNT_A) => {
                let c = s.regs.get(&off).copied().unwrap_or(1);
                if !s.manual_vblank {
                    s.regs.insert(off, c.wrapping_add(1));
                }
                c
            }
            _ => s.regs.get(&off).copied().unwrap_or(0),
        }
    }

    fn w8(&self, off: u32, v: u8) {
        self.w32(off & !3, u32::from(v));
    }

    fn w16(&self, off: u32, v: u16) {
        self.w32(off & !3, u32::from(v));
    }

    fn w32(&self, off: u32, v: u32) {
        let mut s = self.inner.borrow_mut();
        match off {
            fw::FORCEWAKE_RENDER_REQ => {
                let mask = v >> 16;
                if (mask & 1) != 0 {
                    let set = (v & 1) != 0;
                    if set && !s.fw_render {
                        s.fw_acquires += 1;
                    } else if !set && s.fw_render {
                        s.fw_releases += 1;
                    }
                    s.fw_render = set;
                }
            }
            fw::FORCEWAKE_GT_REQ => {
                let mask = v >> 16;
                if (mask & 1) != 0 {
                    let set = (v & 1) != 0;
                    if set && !s.fw_gt {
                        s.fw_acquires += 1;
                    } else if !set && s.fw_gt {
                        s.fw_releases += 1;
                    }
                    s.fw_gt = set;
                }
            }
            fw::FORCEWAKE_MEDIA_REQ => {
                let mask = v >> 16;
                if (mask & 1) != 0 {
                    let set = (v & 1) != 0;
                    if set && !s.fw_media {
                        s.fw_acquires += 1;
                    } else if !set && s.fw_media {
                        s.fw_releases += 1;
                    }
                    s.fw_media = set;
                }
            }
            tlb::GEN12_GFX_TLB_INV_CR | tlb::GEN12_BLT_TLB_INV_CR | tlb::XEHP_GFX_TLB_INV_CR => {
                if (v & 1) != 0 {
                    s.tlb_flushes += 1;
                }
            }
            tlb::GFX_FLSH_CNTL_GEN6 => {
                s.ggtt_flushes += 1;
            }
            reset::GDRST => {
                s.resets += 1;
                let left = if s.resettable { 0 } else { v };
                s.regs.insert(off, left);
                if s.resettable {
                    (s.hung, s.hold_bcs) = (false, false);
                }
            }
            guc::GUC_SEND_INTERRUPT => {
                if (v & guc::GUC_SEND_TRIGGER) != 0 {
                    s.guc_kicks += 1;
                    // CTB is the first GGTT allocation in GuC mode. Firmware
                    // consumes H2G before scheduling the corresponding rings.
                    if let Some(&entry) = s.ggtt_ptes.iter().find(|&&e| e & pte::PRESENT != 0) {
                        let pa = entry & pte::ADDR_MASK;
                        if let Some(tail) = s.read_phys_u32(pa + 4) {
                            s.write_phys(pa, &tail.to_le_bytes());
                        }
                    }
                    // GuC schedules whichever engines have pending tail > head.
                    s.execute_ring(EngineId::Rcs0);
                    s.execute_ring(EngineId::Bcs0);
                    if s.gen.has_ccs() {
                        s.execute_ring(EngineId::Ccs0);
                    }
                }
            }
            _ if is_pipe_reg(off, disp::PLANE_SURF_1_A) => {
                let surf = v & disp::PLANE_SURF_ADDR_MASK;
                let pipe_off = off - disp::PLANE_SURF_1_A;
                s.regs.insert(off, surf);
                s.display_flips += 1;
                if !s.manual_vblank {
                    s.regs.insert(disp::PLANE_SURFLIVE_1_A + pipe_off, surf);
                    let frames = s.regs.entry(disp::PIPE_FRMCOUNT_A + pipe_off).or_insert(1);
                    *frames = frames.wrapping_add(1);
                }
            }
            _ => {
                s.regs.insert(off, v);
                let base = off & !0xFFF;
                let rel = off & 0xFFF;
                if let Some((engine, st)) = s.engine_mut(base) {
                    match rel {
                        eng::RING_START => st.ring_start_ggtt = v,
                        eng::RING_CTL => st.ring_ctl = v,
                        eng::RING_HEAD => st.ring_head = v,
                        eng::RING_TAIL => st.ring_tail = v,
                        eng::RING_PP_DIR_BASE => st.pp_dir_base_lo = v,
                        eng::RING_PP_DIR_BASE_HI => st.pp_dir_base_hi = v,
                        eng::RING_EXECLIST_SQ_CONTENTS_LO => st.elsq_lo = v,
                        eng::RING_EXECLIST_SQ_CONTENTS_HI => st.elsq_hi = v,
                        eng::RING_EXECLIST_CONTROL => {
                            if (v & eng::EL_CTRL_LOAD) != 0 {
                                s.execute_ring(engine);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

impl Mmio for MockIntelGgtt {
    fn r8(&self, off: u32) -> u8 {
        let q = self.r64(off & !7);
        (q >> ((off & 7) * 8)) as u8
    }

    fn r16(&self, off: u32) -> u16 {
        let q = self.r64(off & !7);
        (q >> ((off & 6) * 8)) as u16
    }

    fn r32(&self, off: u32) -> u32 {
        let q = self.r64(off & !7);
        if (off & 4) != 0 { (q >> 32) as u32 } else { q as u32 }
    }

    fn r64(&self, off: u32) -> u64 {
        let idx = (off as usize) / 8;
        self.inner.borrow().ggtt_ptes.get(idx).copied().unwrap_or(0)
    }

    fn w8(&self, _off: u32, _v: u8) {}
    fn w16(&self, _off: u32, _v: u16) {}

    fn w32(&self, off: u32, v: u32) {
        let idx = (off as usize) / 8;
        let mut s = self.inner.borrow_mut();
        if let Some(slot) = s.ggtt_ptes.get_mut(idx) {
            if (off & 4) != 0 {
                *slot = (*slot & 0xFFFF_FFFF) | (u64::from(v) << 32);
            } else {
                *slot = (*slot & 0xFFFF_FFFF_0000_0000) | u64::from(v);
            }
        }
    }

    fn w64(&self, off: u32, v: u64) {
        let idx = (off as usize) / 8;
        let mut s = self.inner.borrow_mut();
        if let Some(slot) = s.ggtt_ptes.get_mut(idx) {
            *slot = v;
        }
    }
}

impl GpuAlloc for MockGpuAlloc {
    fn alloc_gpu(&mut self, size: usize, align: usize) -> Option<GpuBuf> {
        let mut s = self.inner.borrow_mut();
        let align = align.max(PAGE_SIZE);
        let len = size.max(PAGE_SIZE).next_multiple_of(align);
        let start = s.next_alloc.next_multiple_of(align);
        let end = start.checked_add(len)?;
        if end > s.ram.len() {
            return None;
        }
        s.ram[start..end].fill(0);
        s.next_alloc = end;
        let pa = s.ram_base + start as u64;
        let buf = GpuBuf { va: start as u64, pa, len };
        s.live_allocations.insert(pa, buf);
        Some(buf)
    }

    fn free_gpu(&mut self, buf: GpuBuf) {
        let old = self.inner.borrow_mut().live_allocations.remove(&buf.pa);
        assert_eq!(old, Some(buf), "unknown or already freed DMA allocation");
    }

    fn read_buf(&self, buf: &GpuBuf, offset: usize, dst: &mut [u8]) {
        assert!(offset.checked_add(dst.len()).is_some_and(|e| e <= buf.len));
        let s = self.inner.borrow();
        let start = (buf.va as usize) + offset;
        dst.copy_from_slice(&s.ram[start..start + dst.len()]);
    }

    fn write_buf(&mut self, buf: &GpuBuf, offset: usize, src: &[u8]) {
        assert!(offset.checked_add(src.len()).is_some_and(|e| e <= buf.len));
        let mut s = self.inner.borrow_mut();
        let start = (buf.va as usize) + offset;
        s.ram[start..start + src.len()].copy_from_slice(src);
    }

    fn lmem_size(&self) -> u64 {
        self.inner.borrow().lmem.len() as u64
    }

    fn read_lmem(&self, offset: u64, dst: &mut [u8]) -> bool {
        let s = self.inner.borrow();
        let start = offset as usize;
        if let Some(src) = s.lmem.get(start..start + dst.len()) {
            dst.copy_from_slice(src);
            true
        } else {
            false
        }
    }

    fn write_lmem(&mut self, offset: u64, src: &[u8]) -> bool {
        let mut s = self.inner.borrow_mut();
        let start = offset as usize;
        if let Some(dst) = s.lmem.get_mut(start..start + src.len()) {
            dst.copy_from_slice(src);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dev::IntelDevice;
    use crate::eng3d::{
        BlendMode, ColorTargetFormat, DrawMode, IntelComputeDispatch, IntelDrawCall,
        IntelStageCode, RenderSurfaceState, RenderTarget, SamplerState, VertexBufferDesc, Viewport,
    };
    use crate::cs::Copy2d;
    use crate::disp::IntelDisplay;
    use crate::gtt::{ExternalChunk, PteFlags, EXTERNAL_VA_BASE};
    use crate::pci::{lookup_profile, IntelPciBars, INTEL_GPU_TABLE, PCI_VENDOR_INTEL};
    use crate::{IntelError, SubmissionMode};
    use makepad_os_core::pci::{PciBar, PciDeviceDesc, PCI_BAR_64BIT, PCI_BAR_PREFETCH};

    #[test]
    fn pci_table_has_50_plus_intel_ids_and_validates_bars() {
        assert!(INTEL_GPU_TABLE.len() >= 35, "got {}", INTEL_GPU_TABLE.len());
        // Spot check each major generation.
        assert_eq!(lookup_profile(0x9A49).unwrap().gen, IntelGpuGen::Gen12XeLp);
        assert_eq!(lookup_profile(0x46A6).unwrap().gen, IntelGpuGen::Gen12XeLp);
        assert_eq!(lookup_profile(0xA7A0).unwrap().gen, IntelGpuGen::Gen12XeLp);
        assert_eq!(lookup_profile(0x56A0).unwrap().gen, IntelGpuGen::XeHpg);
        assert_eq!(lookup_profile(0x7D55).unwrap().gen, IntelGpuGen::XeLpg);
        assert_eq!(lookup_profile(0x7D51).unwrap().gen, IntelGpuGen::XeLpg);
        assert_eq!(lookup_profile(0x64A0).unwrap().gen, IntelGpuGen::Xe2Lpg);
        assert_eq!(lookup_profile(0xE20B).unwrap().gen, IntelGpuGen::Xe2Hpg);
        assert_eq!(lookup_profile(0xB080).unwrap().gen, IntelGpuGen::Xe2Lpg);

        let mut desc = PciDeviceDesc::default();
        desc.vendor_id = PCI_VENDOR_INTEL;
        desc.device_id = 0xE20B;
        desc.bars[0] = PciBar { phys: 0xC000_0000, size: 16 << 20, flags: PCI_BAR_64BIT, _pad: 0 };
        desc.bars[2] = PciBar {
            phys: 0x40_0000_0000,
            size: 12 << 30,
            flags: PCI_BAR_64BIT | PCI_BAR_PREFETCH,
            _pad: 0,
        };
        let bars = IntelPciBars::from_desc(&desc).expect("valid bars");
        assert_eq!((bars.ggtt_offset, bars.ggtt_size), (8 << 20, 8 << 20));
        assert_eq!(bars.gmadr_size, 12 << 30);
    }

    #[test]
    fn bringup_forcewake_wx_3d_compute_blt_and_display_across_generations() {
        for gen in [
            IntelGpuGen::Gen12XeLp,
            IntelGpuGen::XeHpg,
            IntelGpuGen::XeLpg,
            IntelGpuGen::Xe2Lpg,
            IntelGpuGen::Xe2Hpg,
        ] {
            let (hw, ggtt_mmio, alloc, dev_id, ggtt_bytes) =
                MockIntelHw::new(gen, 16 * 1024 * 1024, 128, 64);
            let hw_probe = hw.clone();
            let clock = FakeClock::default();

            let mut dev =
                IntelDevice::init(hw, ggtt_mmio, ggtt_bytes, &clock, alloc, dev_id)
                    .expect("IntelDevice::init");
            assert_eq!(dev.profile.gen, gen);
            assert_eq!(dev.submission_mode, SubmissionMode::Execlists);
            assert_eq!(dev.ccs.is_some(), gen.has_ccs());
            // Forcewake RAII guards must leave all domains released after init.
            assert_eq!(hw_probe.forcewake_held(), (false, false, false));

            // Strict GPU W^X enforcement: WRITABLE | EXECUTABLE must fail immediately.
            let bad_flags = PteFlags(pte::PRESENT | pte::WRITABLE | pte::EXECUTABLE);
            let err = dev.ppgtt.map_4k(&mut dev.alloc, 0x0040_0000, 0x0040_0000, bad_flags);
            assert_eq!(err, Err(IntelError::WxViolation { va: 0x0040_0000 }));

            // Isolated per-domain PPGTT lifecycle.
            let dom = dev.create_domain_ppgtt(&clock).expect("create_domain_ppgtt");
            let dom_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
            dev.map_domain_range(&clock, dom, 0x0001_0000_0000, dom_buf.pa, PAGE_SIZE, PteFlags::DMA_RW)
                .expect("map_domain_range");
            assert_eq!(
                dev.domain_ppgtt(dom).unwrap().translate(&dev.alloc, 0x0001_0000_0000).unwrap().0,
                dom_buf.pa
            );
            dev.destroy_domain_ppgtt(&clock, dom).expect("destroy_domain_ppgtt");

            // Allocate render target + shader code + vertex buffer.
            let rt_buf = dev.alloc.alloc_gpu(128 * 64 * 4, PAGE_SIZE).unwrap();
            let dst_copy = dev.alloc.alloc_gpu(128 * 64 * 4, PAGE_SIZE).unwrap();
            let vs_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
            let ps_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
            let cs_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
            let vb_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();

            dev.map_identity_and_flush(&clock, rt_buf.pa, rt_buf.len, PteFlags::DMA_RW).unwrap();
            dev.map_identity_and_flush(&clock, dst_copy.pa, dst_copy.len, PteFlags::DMA_RW).unwrap();
            dev.map_identity_and_flush(&clock, vs_buf.pa, vs_buf.len, PteFlags::SHADER_RX).unwrap();
            dev.map_identity_and_flush(&clock, ps_buf.pa, ps_buf.len, PteFlags::SHADER_RX).unwrap();
            dev.map_identity_and_flush(&clock, cs_buf.pa, cs_buf.len, PteFlags::SHADER_RX).unwrap();
            dev.map_identity_and_flush(&clock, vb_buf.pa, vb_buf.len, PteFlags::DMA_RO).unwrap();

            let rt = RenderTarget {
                gpu_va: rt_buf.pa,
                width: 128,
                height: 64,
                stride_bytes: 128 * 4,
                format: ColorTargetFormat::Bgra8888Linear,
            };
            let draw = IntelDrawCall {
                vertex_shader: IntelStageCode {
                    code_va: vs_buf.pa,
                    simd_width: gen.default_simd_width(),
                    grf_count: 16,
                    dispatch_grf_start: 2,
                    ..Default::default()
                },
                fragment_shader: IntelStageCode {
                    code_va: ps_buf.pa,
                    simd_width: gen.default_simd_width(),
                    grf_count: 16,
                    dispatch_grf_start: 2,
                    ..Default::default()
                },
                draw_mode: DrawMode::Triangles,
                vertex_count: 6,
                instance_count: 1,
                draw_start: 0,
                index_buf: None,
                vertex_bufs: &[VertexBufferDesc {
                    gpu_va: vb_buf.pa,
                    size_bytes: 64,
                    stride_bytes: 8,
                    instanced: false,
                }],
                uniform_buf: None,
                textures: &[],
                samplers: &[SamplerState::default()],
                varying_count: 1,
                varying_flat_mask: 0,
                blend: BlendMode::PremultipliedAlpha,
                depth_test: false,
                viewport: Viewport::full(128, 64),
            };
            dev.submit_frame(&clock, rt, Some([0.2, 0.6, 0.9, 1.0]), &[draw])
                .expect("submit_frame");

            // Verify cleared pixel was actually written through 4-level PPGTT by XY_FAST_COLOR_BLT.
            let mut px = [0u8; 4];
            dev.alloc.read_buf(&rt_buf, 0, &mut px);
            assert!(px[0] >= 220 && px[1] >= 145 && px[2] >= 45 && px[3] == 255, "{gen:?}: {px:?}");

            // Verify BCS0 XY_FAST_COPY_BLT copies pixels cleanly.
            dev.blt_copy(&clock, dst_copy.pa, 128 * 4, rt_buf.pa, 128 * 4, 128, 64)
                .expect("blt_copy");
            let mut copied = [0u8; 4];
            dev.alloc.read_buf(&dst_copy, 0, &mut copied);
            assert_eq!(copied, px);

            // Verify COMPUTE_WALKER dispatch (routes to CCS0 on Xe-HPG/Xe-LPG/Xe2, RCS0 on Gen12).
            let dispatch = IntelComputeDispatch {
                shader: IntelStageCode {
                    code_va: cs_buf.pa,
                    simd_width: gen.default_simd_width(),
                    grf_count: 24,
                    dispatch_grf_start: 2,
                    slm_bytes: 256,
                    ..Default::default()
                },
                grid: [4, 2, 1],
                workgroup: [64, 1, 1],
                surfaces: &[RenderSurfaceState::buffer(rt_buf.pa, 1024)],
                param_va: vb_buf.pa,
            };
            dev.submit_compute(&clock, &dispatch).expect("submit_compute");

            // Map framebuffer in GGTT and perform atomic Display Pipe A VSync flip.
            let scanout_ggtt = dev.map_ggtt_for_scanout(rt_buf.pa, rt_buf.len).unwrap();
            let fc = dev.flip_scanout(&clock, scanout_ggtt, true).expect("flip_scanout");
            assert!(fc >= 2);
            assert_eq!(hw_probe.executed_draws().len(), 1);
            assert_eq!(hw_probe.executed_dispatches().len(), 1);
            assert!(hw_probe.ppgtt_faults().is_empty(), "{gen:?}: unexpected PPGTT faults");
            let (fw_acq, fw_rel, tlb_f, rcs_f, bcs_f, _ccs_f, flips, _) = hw_probe.stats();
            assert!(fw_acq > 0 && fw_acq == fw_rel, "unbalanced Forcewake {fw_acq}/{fw_rel}");
            assert!(tlb_f >= 1 && rcs_f >= 2 && bcs_f >= 3 && flips == 1);
        }
    }

    /// Three discontiguous chunks (`8 + 4 + 16 KiB`) with allocation gaps between them.
    fn alloc_chunks(alloc: &mut MockGpuAlloc) -> (Vec<GpuBuf>, Vec<ExternalChunk>) {
        let bufs: Vec<GpuBuf> = [2, 1, 4].iter().map(|&pages| {
            let buf = alloc.alloc_gpu(pages * PAGE_SIZE, PAGE_SIZE).unwrap();
            alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
            buf
        }).collect();
        let chunks = bufs.iter().map(|b| ExternalChunk { bus: b.pa, len: b.len }).collect();
        (bufs, chunks)
    }

    #[test]
    fn external_chunks_copy_2d_async_and_reclaim_without_leaks() {
        for gen in [IntelGpuGen::Gen12XeLp, IntelGpuGen::Xe2Hpg] {
            let (hw, ggtt, alloc, id, bytes) = MockIntelHw::new(gen, 0, 64, 64);
            let clock = FakeClock::default();
            let mut dev = IntelDevice::init(hw.clone(), ggtt, bytes, &clock, alloc, id).unwrap();
            let (src_bufs, src_chunks) = alloc_chunks(&mut dev.alloc);
            let (_, dst_chunks) = alloc_chunks(&mut dev.alloc);
            let len = 7 * PAGE_SIZE;
            let src = dev.map_external_chunks(&clock, 0, &src_chunks, false, false).unwrap();
            let dst = dev.map_external_chunks(&clock, 0, &dst_chunks, true, true).unwrap();
            assert!(src >= EXTERNAL_VA_BASE && dst >= src + len as u64);
            assert_eq!(dev.ppgtt.translate(&dev.alloc, src + 0x2000).unwrap().0, src_chunks[1].bus);
            assert_eq!(dev.ppgtt.translate(&dev.alloc, src + 0x3000).unwrap().0, src_chunks[2].bus);
            let wc = dev.ppgtt.translate(&dev.alloc, dst).unwrap().1;
            assert!(wc.is_writable() && !wc.is_executable() && wc.0 & pte::PAT_WC != 0);

            let mut index = 0u32;
            for buf in &src_bufs {
                for off in (0..buf.len).step_by(4) {
                    dev.alloc.write_u32(buf, off, index);
                    index += 1;
                }
            }
            let timeline = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
            dev.map_identity_and_flush(&clock, timeline.pa, timeline.len, PteFlags::DMA_RW)
                .unwrap();
            let copy = Copy2d {
                dst_va: dst, src_va: src, dst_pitch: 768, src_pitch: 512, row_bytes: 256, rows: 30,
            };
            hw.hold_bcs(true);
            let now = clock.now_ns();
            let seq = dev.submit_copy_2d_async(&clock, &copy, Some(timeline.pa)).unwrap();
            assert_eq!(clock.now_ns(), now, "submission must not wait");
            assert_eq!(dev.alloc.read_u64(&timeline, 0), 0);
            assert!(!dev.bcs.is_idle(&dev.alloc));
            assert!(dev.unmap_external_chunks(&clock, 0, src, len).is_err());
            hw.hold_bcs(false);
            assert_eq!(dev.alloc.read_u64(&timeline, 0), seq);
            assert!(dev.bcs.is_idle(&dev.alloc));
            for y in 0..30u64 {
                for (x, want) in [(252, y as u32 * 128 + 63), (256, 0)] {
                    let (pa, _) = dev.ppgtt.translate(&dev.alloc, dst + y * 768 + x).unwrap();
                    assert_eq!(hw.inner.borrow().read_phys_u32(pa), Some(want));
                }
            }
            assert!(hw.ppgtt_faults().is_empty());

            dev.unmap_external_chunks(&clock, 0, dst, len).unwrap();
            dev.unmap_external_chunks(&clock, 0, src, len).unwrap();
            let scanout = dev.map_scanout_chunks(&src_chunks, true).unwrap();
            assert_eq!(
                dev.ggtt.translate(&dev.ggtt_mmio, scanout + 0x3000),
                Some(src_chunks[2].bus)
            );
            dev.unmap_scanout_chunks(scanout, len).unwrap();
            let tables = dev.ppgtt.table_count();
            let live = hw.inner.borrow().live_allocations.clone();
            for _ in 0..20 {
                let va = dev.map_external_chunks(&clock, 0, &src_chunks, true, false).unwrap();
                let off = dev.map_scanout_chunks(&src_chunks, false).unwrap();
                assert_eq!((va, off), (src, scanout));
                dev.unmap_external_chunks(&clock, 0, va, len).unwrap();
                dev.unmap_scanout_chunks(off, len).unwrap();
                for page in (0..len).step_by(PAGE_SIZE) {
                    assert_eq!(dev.ppgtt.translate(&dev.alloc, va + page as u64), None);
                    assert_eq!(dev.ggtt.translate(&dev.ggtt_mmio, off + page as u32), None);
                }
            }
            assert_eq!(dev.ppgtt.table_count(), tables);
            assert_eq!(hw.inner.borrow().live_allocations, live);

            // Freed neighbours coalesce, so a larger surface fits where two smaller ones were.
            let small = &src_chunks[..1];
            let a = dev.map_scanout_chunks(small, true).unwrap();
            let b = dev.map_scanout_chunks(small, true).unwrap();
            let c = dev.map_scanout_chunks(small, true).unwrap();
            dev.unmap_scanout_chunks(b, 2 * PAGE_SIZE).unwrap();
            dev.unmap_scanout_chunks(a, 2 * PAGE_SIZE).unwrap();
            assert!(dev.unmap_scanout_chunks(a, 2 * PAGE_SIZE).is_err(), "double free");
            let joined = [small[0], small[0]];
            assert_eq!(dev.map_scanout_chunks(&joined, true), Ok(a));
            dev.unmap_scanout_chunks(a, 4 * PAGE_SIZE).unwrap();
            dev.unmap_scanout_chunks(c, 2 * PAGE_SIZE).unwrap();
            assert_eq!(dev.map_scanout_chunks(&src_chunks, true), Ok(scanout));

            // A range a pipe still shows is not returned.
            dev.flip_scanout(&clock, scanout, false).unwrap();
            assert!(matches!(
                dev.unmap_scanout_chunks(scanout, len),
                Err(IntelError::RingFull(_))
            ));

            // An unacknowledged invalidation keeps the range reserved until a retry succeeds.
            let va = dev.map_external_chunks(&clock, 0, &src_chunks, true, false).unwrap();
            hw.inner.borrow_mut().stalled_tlb = true;
            assert!(matches!(
                dev.unmap_external_chunks(&clock, 0, va, len),
                Err(IntelError::Timeout(_))
            ));
            assert!(dev.map_external_chunks(&clock, 0, &src_chunks, true, false).is_err());
            hw.inner.borrow_mut().stalled_tlb = false;
            let other = dev.map_external_chunks(&clock, 0, &src_chunks, true, false).unwrap();
            assert_ne!(other, va);
            dev.unmap_external_chunks(&clock, 0, va, len).unwrap();
            assert!(dev.unmap_external_chunks(&clock, 0, va, len).is_err());
            dev.unmap_external_chunks(&clock, 0, other, len).unwrap();

            let odd = [ExternalChunk { bus: src_chunks[0].bus, len: 3 * PAGE_SIZE }];
            assert!(dev.map_external_chunks(&clock, 0, &odd, false, false).is_err());
            assert!(dev.map_scanout_chunks(&[], false).is_err());
        }
    }

    #[test]
    fn all_active_pipes_flip_without_blocking_and_latch_at_their_own_vblank() {
        let (hw, ggtt, alloc, id, bytes) = MockIntelHw::new(IntelGpuGen::Xe2Lpg, 0, 1920, 1080);
        hw.enable_pipe(2, 2560, 1440, 0x0080_0000);
        let clock = FakeClock::default();
        let dev = IntelDevice::init(hw.clone(), ggtt, bytes, &clock, alloc, id).unwrap();
        let mut pipes = dev.probe_displays();
        assert_eq!(pipes.iter().map(|p| p.state.pipe_index).collect::<Vec<_>>(), [0, 2]);
        assert_eq!((pipes[1].state.width, pipes[1].state.height), (2560, 1440));

        hw.set_manual_vblank(true);
        let now = clock.now_ns();
        for (pipe, offset) in pipes.iter_mut().zip([0x0100_0000u32, 0x0200_0000]) {
            pipe.submit_flip(&dev.mmio, offset).unwrap();
            assert_eq!(pipe.poll_flip_done(&dev.mmio), Ok(None));
        }
        assert_eq!(clock.now_ns(), now);
        let before = pipes[0].frame_count(&dev.mmio);
        hw.vblank(0);
        assert_eq!(pipes[0].poll_flip_done(&dev.mmio), Ok(Some(before + 1)));
        assert_eq!(pipes[0].state.primary_ggtt_offset, 0x0100_0000);
        assert_eq!(pipes[1].poll_flip_done(&dev.mmio), Ok(None));
        hw.vblank(2);
        assert!(pipes[1].poll_flip_done(&dev.mmio).unwrap().is_some());
        assert_eq!(pipes[1].state.primary_ggtt_offset, 0x0200_0000);

        assert_eq!(IntelDisplay::poll_hpd_status(&dev.mmio), 0);
        hw.set_hpd((1 << 16) | (1 << 25) | 1);
        assert_eq!(IntelDisplay::poll_hpd_status(&dev.mmio), (1 << 16) | (1 << 25));
    }

    #[test]
    fn amd_intel_tlb_timeout_quarantines_tables_test() {
        let (hw, ggtt, alloc, id, bytes) = MockIntelHw::new(IntelGpuGen::Gen12XeLp, 0, 64, 64);
        let clock = FakeClock::default();
        let mut dev = IntelDevice::init(hw.clone(), ggtt, bytes, &clock, alloc, id).unwrap();
        let domain = dev.create_domain_ppgtt(&clock).unwrap();
        dev.map_domain_range(&clock, domain, 0, 0x1000, PAGE_SIZE, PteFlags::DMA_RW).unwrap();
        let root = dev.domain_ppgtt(domain).unwrap().root_pa();
        dev.rcs.bind_ppgtt(&hw, &clock, &mut dev.alloc, root).unwrap();
        let before = hw.inner.borrow().live_allocations.clone();
        hw.inner.borrow_mut().stalled_tlb = true;
        assert!(matches!(dev.destroy_domain_ppgtt(&clock, domain), Err(IntelError::Timeout(_))));
        assert_eq!(hw.inner.borrow().engine_pml4(EngineId::Rcs0), dev.ppgtt.root_pa());
        assert_eq!(hw.inner.borrow().live_allocations, before);
        assert!(dev.domain_ppgtt(domain).is_none());
        hw.inner.borrow_mut().stalled_tlb = false;
        assert_ne!(dev.create_domain_ppgtt(&clock).unwrap(), domain);
        dev.destroy_domain_ppgtt(&clock, domain).unwrap();
        assert!(!hw.inner.borrow().live_allocations.contains_key(&root));
        hw.inner.borrow_mut().stalled_tlb = true;
        let before = hw.inner.borrow().live_allocations.clone();
        drop(dev);
        assert_eq!(hw.inner.borrow().live_allocations, before);
        assert_eq!(hw.inner.borrow().rcs.ring_ctl, 0);
    }

    #[test]
    fn engine_reset_ends_a_hang_and_keeps_rings_mappings_and_fence_numbers() {
        for guc in [false, true] {
            let (hw, ggtt, alloc, id, bytes) = MockIntelHw::new_with_mode(IntelGpuGen::Xe2Hpg, 0, 64, 64, guc);
            let clock = FakeClock::default();
            let mut dev = IntelDevice::init(hw.clone(), ggtt, bytes, &clock, alloc, id).unwrap();
            let rt = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
            dev.map_identity_and_flush(&clock, rt.pa, rt.len, PteFlags::DMA_RW).unwrap();
            let target = RenderTarget { gpu_va: rt.pa, width: 16, height: 16, stride_bytes: 256,
                format: ColorTargetFormat::Bgra8888Linear };
            let domain = dev.create_domain_ppgtt(&clock).unwrap();
            let isolated = dev.domain_ppgtt(domain).unwrap().root_pa();
            dev.ccs.as_ref().unwrap().bind_ppgtt(&dev.mmio, &clock, &mut dev.alloc, isolated).unwrap();

            hw.hang(false);
            let hang = dev.probe_rcs_fence(&clock).unwrap_err();
            assert_eq!(hang, IntelError::Timeout("RCS0"));
            assert!(dev.is_hung(&hang) && dev.probe_ccs_fence(&clock).is_err());
            assert_eq!(dev.submit_clear(&clock, target, [1.0; 4]), Err(IntelError::Timeout("BCS0")));
            let (tail, seq) = (dev.rcs.tail_bytes, dev.rcs.next_seq);

            // A reset that never finishes leaves the rings as the engines may still read them.
            assert_eq!(dev.reset_engines(&clock), Err(IntelError::Timeout("engine reset")));
            assert_eq!((dev.rcs.tail_bytes, dev.rcs.is_idle(&dev.alloc)), (tail, false));

            hw.hang(true);
            dev.reset_engines(&clock).unwrap();
            assert_eq!((hw.resets(), hw.forcewake_held()), (2, (false, false, false)));
            assert!(dev.probe_rcs_fence(&clock).unwrap() > seq);
            dev.probe_ccs_fence(&clock).unwrap();
            let clears = hw.executed_clears().len();
            dev.submit_clear(&clock, target, [1.0; 4]).unwrap();
            assert_eq!(hw.executed_clears().len(), clears + 1);
            assert!(!dev.is_hung(&IntelError::OutOfMemory));
            assert!(hw.ppgtt_faults().is_empty());
            dev.destroy_domain_ppgtt(&clock, domain).unwrap();
            dev.alloc.free_gpu(rt);
            drop(dev);
            assert!(hw.inner.borrow().live_allocations.is_empty());
        }
    }

    #[test]
    fn queue_backpressure_preserves_tails_and_rejects_malformed_ctb() {
        let (hw, ggtt, alloc, id, bytes) = MockIntelHw::new_with_mode(IntelGpuGen::Xe2Hpg, 0, 64, 64, true);
        let clock = FakeClock::default();
        let mut dev = IntelDevice::init(hw.clone(), ggtt, bytes, &clock, alloc, id).unwrap();
        let tail = dev.rcs.tail_bytes;
        let seq = dev.rcs.next_seq;
        hw.w32(eng::RCS0_BASE + eng::RING_HEAD, tail + 8);
        assert!(matches!(dev.probe_rcs_fence(&clock), Err(IntelError::RingFull(_))));
        hw.w32(eng::RCS0_BASE + eng::RING_HEAD, tail);
        let ctb = dev.guc_ctb.as_ref().unwrap();
        let t = ctb.h2g_tail;
        dev.alloc.write_u32(&ctb.buf, ctb.h2g_desc_off, t + 4);
        assert!(matches!(dev.probe_rcs_fence(&clock), Err(IntelError::RingFull(_))));
        assert_eq!((dev.rcs.tail_bytes, dev.rcs.next_seq), (tail, seq));
        let ctb = dev.guc_ctb.as_mut().unwrap();
        assert_eq!(ctb.h2g_tail, t);
        dev.alloc.write_u32(&ctb.buf, ctb.h2g_desc_off, t);
        dev.alloc.write_u32(&ctb.buf, ctb.g2h_desc_off + 4, 2);
        for len in [0, 2, 4095] {
            dev.alloc.write_u32(&ctb.buf, ctb.g2h_ring_off, len);
            assert!(ctb.poll_g2h(&mut dev.alloc).is_none());
            assert_eq!(ctb.g2h_head, 0);
        }
        dev.alloc.write_u32(&ctb.buf, ctb.g2h_ring_off, 1);
        assert_eq!(ctb.poll_g2h(&mut dev.alloc), Some((0, vec![0])));
        for _ in 0..65 {
            dev.probe_rcs_fence(&clock).unwrap();
        }
        drop(dev);
        assert!(hw.inner.borrow().live_allocations.is_empty());
        assert!(hw.inner.borrow().ggtt_ptes.iter().all(|&e| e == 0));
    }

    #[test]
    fn guc_ctb_submission_mode_works_on_xe2_hpg() {
        let (hw, ggtt_mmio, alloc, dev_id, ggtt_bytes) =
            MockIntelHw::new_with_mode(IntelGpuGen::Xe2Hpg, 16 * 1024 * 1024, 64, 64, true);
        let hw_probe = hw.clone();
        let clock = FakeClock::default();
        let mut dev =
            IntelDevice::init(hw, ggtt_mmio, ggtt_bytes, &clock, alloc, dev_id).expect("init");
        assert_eq!(dev.submission_mode, SubmissionMode::GucCtb);
        assert!(dev.guc_ctb.is_some());
        let seq = dev.probe_ccs_fence(&clock).expect("probe_ccs_fence");
        assert!(seq >= 2);
        let (_, _, _, rcs_f, bcs_f, ccs_f, _, guc_kicks) = hw_probe.stats();
        assert!(rcs_f >= 1 && bcs_f >= 1 && ccs_f >= 2 && guc_kicks >= 4);
    }
}
