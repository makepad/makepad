//! Clean-room register-level, VRAM IP Discovery, 4-level AMD GPU VM page-table-walking,
//! SDMA ring, PM4 Type-3 packet-executing, and DCN scanout Mock AMD GPU simulator.
//!
//! Supports `GFX9` (Vega APU), `GFX10.3` (RDNA2), `GFX11` (RDNA3), `GFX11.5` (RDNA3.5),
//! and `GFX12` (RDNA4) with `#![forbid(unsafe_code)]`.

use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;

use makepad_os_core::drv::{Clock, Mmio};

use crate::discovery::{
    hwid, GcInfo, HarvestInfo, IpBlockInfo, IpDiscoveryMap, IpVersion,
    DISCOVERY_TMR_OFFSET_FROM_TOP,
};
use crate::mmu::{pte, MAX_VMIDS, PAGE_SIZE};
use crate::pci::{lookup_profile, AmdGpuFamily};
use crate::pm4::{event_type, pkt3};
use crate::regs::{
    cp, dcn, pm4_reg, sdma0, vm, HDP_MEM_COHERENCY_FLUSH_CNTL_DW, RCC_CONFIG_MEMSIZE_BYTES,
    RegBases,
};
use crate::sdma::op as sdma_op;
use crate::{GpuAlloc, GpuBuf};

/// Deterministic fake clock for host unit and integration tests.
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

/// Recorded 3D draw executed by `MockAmdHw` on CP GFX RB0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutedDraw {
    pub indexed: bool,
    pub vertex_count: u32,
    pub instance_count: u32,
    pub primitive_type: u32,
    pub vs_code_va: u64,
    pub ps_code_va: u64,
    pub cb0_base: u64,
    pub blend0_cntl: u32,
}

/// Recorded compute dispatch executed by `MockAmdHw` on CP GFX RB0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutedDispatch {
    pub grid: [u32; 3],
    pub workgroup: [u32; 3],
    pub cs_code_va: u64,
    pub param_va: u64,
}

/// Recorded hardware render-target clear executed by `MockAmdHw`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutedClear {
    pub cb0_base: u64,
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub packed_pixel: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmAccessKind {
    Read,
    Write,
    Execute,
}

struct MockInner {
    family: AmdGpuFamily,
    device_id: u16,
    bases: RegBases,
    regs: BTreeMap<u32, u32>,
    vram: Vec<u8>,
    /// Simulated host coherent physical RAM (`0x0010_0000 ..`).
    ram_base: u64,
    ram: Vec<u8>,
    next_alloc: usize,
    /// Per-VMID page-table roots (written via `VM_CONTEXTx_*` registers).
    vm_root_pa: [u64; MAX_VMIDS as usize],
    vm_enabled: [bool; MAX_VMIDS as usize],
    /// Software SDMA and GFX RPTRs.
    sdma_rptr_bytes: u64,
    gfx_rptr_dwords: u64,
    /// PM4 latched register state.
    ctx_regs: BTreeMap<u32, u32>,
    sh_regs: BTreeMap<u32, u32>,
    uconfig_regs: BTreeMap<u32, u32>,
    num_instances: u32,
    index_u32: bool,
    /// Execution telemetry for test assertions.
    pub hdp_flushes: u64,
    pub tlb_flushes: u64,
    pub sdma_copies: u64,
    pub sdma_fills: u64,
    pub sdma_fences: u64,
    pub gfx_fences: u64,
    pub dcn_flips: u64,
    pub draws: Vec<ExecutedDraw>,
    pub dispatches: Vec<ExecutedDispatch>,
    pub clears: Vec<ExecutedClear>,
    pub vm_faults: Vec<(u8, u64, VmAccessKind)>,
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

    fn read_phys_u64(&self, pa: u64) -> Option<u64> {
        let mut b = [0u8; 8];
        self.read_phys(pa, &mut b).then(|| u64::from_le_bytes(b))
    }

    /// Real 4-level AMD GPU VM page-table walk (`PDB2 -> PDB1 -> PDB0 -> PTB`) enforcing
    /// `VALID`, `READABLE`, `WRITEABLE`, and `EXECUTABLE` (GPU W^X)!
    fn walk_vm(&mut self, vmid: u8, gpu_va: u64, kind: VmAccessKind) -> Option<u64> {
        let v = usize::from(vmid);
        if v >= MAX_VMIDS as usize || !self.vm_enabled[v] {
            self.record_vm_fault(vmid, gpu_va, kind);
            return None;
        }
        let root = self.vm_root_pa[v] & pte::ADDR_MASK;
        let i2 = ((gpu_va >> 39) & 0x1FF) * 8;
        let i1 = ((gpu_va >> 30) & 0x1FF) * 8;
        let i0 = ((gpu_va >> 21) & 0x1FF) * 8;
        let it = ((gpu_va >> 12) & 0x1FF) * 8;

        let e2 = self.read_phys_u64(root + i2)?;
        if (e2 & pte::VALID) == 0 {
            self.record_vm_fault(vmid, gpu_va, kind);
            return None;
        }
        let e1 = self.read_phys_u64((e2 & pte::ADDR_MASK) + i1)?;
        if (e1 & pte::VALID) == 0 {
            self.record_vm_fault(vmid, gpu_va, kind);
            return None;
        }
        let e0 = self.read_phys_u64((e1 & pte::ADDR_MASK) + i0)?;
        if (e0 & pte::VALID) == 0 {
            self.record_vm_fault(vmid, gpu_va, kind);
            return None;
        }
        let leaf = self.read_phys_u64((e0 & pte::ADDR_MASK) + it)?;
        if (leaf & pte::VALID) == 0 {
            self.record_vm_fault(vmid, gpu_va, kind);
            return None;
        }
        let perm_ok = match kind {
            VmAccessKind::Read => (leaf & pte::READABLE) != 0,
            VmAccessKind::Write => (leaf & pte::WRITEABLE) != 0,
            VmAccessKind::Execute => (leaf & pte::EXECUTABLE) != 0,
        };
        if !perm_ok {
            self.record_vm_fault(vmid, gpu_va, kind);
            return None;
        }
        Some((leaf & pte::ADDR_MASK) | (gpu_va & 0xFFF))
    }

    fn record_vm_fault(&mut self, vmid: u8, gpu_va: u64, kind: VmAccessKind) {
        self.vm_faults.push((vmid, gpu_va, kind));
        let status = (u32::from(vmid) << 20)
            | match kind {
                VmAccessKind::Read => 1 << 7,
                VmAccessKind::Write => 1 << 8,
                VmAccessKind::Execute => 1 << 9,
            };
        let hub = self.bases.mmhub_seg0;
        self.regs
            .insert(RegBases::reg(hub, vm::VM_L2_PROTECTION_FAULT_STATUS_DW), status);
        self.regs.insert(
            RegBases::reg(hub, vm::VM_L2_PROTECTION_FAULT_ADDR_LO_DW),
            (gpu_va >> 12) as u32,
        );
        self.regs.insert(
            RegBases::reg(hub, vm::VM_L2_PROTECTION_FAULT_ADDR_HI_DW),
            (gpu_va >> 44) as u32,
        );
    }

    fn vm_read(&mut self, vmid: u8, gpu_va: u64, dst: &mut [u8]) -> bool {
        let mut off = 0usize;
        while off < dst.len() {
            let va = gpu_va + off as u64;
            let chunk = (PAGE_SIZE - (va as usize & 0xFFF)).min(dst.len() - off);
            let Some(pa) = self.walk_vm(vmid, va, VmAccessKind::Read) else {
                return false;
            };
            if !self.read_phys(pa, &mut dst[off..off + chunk]) {
                return false;
            }
            off += chunk;
        }
        true
    }

    fn vm_write(&mut self, vmid: u8, gpu_va: u64, src: &[u8]) -> bool {
        let mut off = 0usize;
        while off < src.len() {
            let va = gpu_va + off as u64;
            let chunk = (PAGE_SIZE - (va as usize & 0xFFF)).min(src.len() - off);
            let Some(pa) = self.walk_vm(vmid, va, VmAccessKind::Write) else {
                return false;
            };
            if !self.write_phys(pa, &src[off..off + chunk]) {
                return false;
            }
            off += chunk;
        }
        true
    }

    fn vm_read_u32(&mut self, vmid: u8, gpu_va: u64) -> Option<u32> {
        let mut b = [0u8; 4];
        self.vm_read(vmid, gpu_va, &mut b).then(|| u32::from_le_bytes(b))
    }

    /// Execute queued SDMA0 ring packets up to `wptr_bytes`.
    fn run_sdma(&mut self, wptr_bytes: u64) {
        let base = self.bases.sdma0_seg0;
        let cntl = self.regs.get(&RegBases::reg(base, sdma0::GFX_RB_CNTL_DW)).copied().unwrap_or(0);
        if (cntl & sdma0::RB_ENABLE) == 0 {
            return;
        }
        let rb_log2 = ((cntl >> sdma0::RB_SIZE_SHIFT) & 0x3F).min(20);
        let ring_bytes = 4u64 << rb_log2;
        let ring_mask = ring_bytes - 1;
        let ring_lo = self.regs.get(&RegBases::reg(base, sdma0::GFX_RB_BASE_DW)).copied().unwrap_or(0);
        let ring_hi = self.regs.get(&RegBases::reg(base, sdma0::GFX_RB_BASE_HI_DW)).copied().unwrap_or(0);
        let ring_va = (u64::from(ring_lo) << 8) | (u64::from(ring_hi) << 40);

        let fetch = |this: &mut Self| -> Option<u32> {
            let off = this.sdma_rptr_bytes & ring_mask;
            let w = this.vm_read_u32(0, ring_va + off)?;
            this.sdma_rptr_bytes = this.sdma_rptr_bytes.wrapping_add(4);
            Some(w)
        };

        while self.sdma_rptr_bytes != wptr_bytes {
            let Some(hdr) = fetch(self) else { break };
            let op = hdr & 0xFF;
            match op {
                sdma_op::NOP => {
                    let extra = (hdr >> 16) & 0x3FFF;
                    for _ in 0..extra {
                        let _ = fetch(self);
                    }
                }
                sdma_op::COPY => {
                    let Some(cnt_m1) = fetch(self) else { break };
                    let Some(_dw2) = fetch(self) else { break };
                    let Some(src_lo) = fetch(self) else { break };
                    let Some(src_hi) = fetch(self) else { break };
                    let Some(dst_lo) = fetch(self) else { break };
                    let Some(dst_hi) = fetch(self) else { break };
                    let len = (cnt_m1 as usize) + 1;
                    let src_va = u64::from(src_lo) | (u64::from(src_hi) << 32);
                    let dst_va = u64::from(dst_lo) | (u64::from(dst_hi) << 32);
                    let mut tmp = vec![0u8; len];
                    if self.vm_read(0, src_va, &mut tmp) && self.vm_write(0, dst_va, &tmp) {
                        self.sdma_copies += 1;
                    }
                }
                sdma_op::CONST_FILL => {
                    let Some(dst_lo) = fetch(self) else { break };
                    let Some(dst_hi) = fetch(self) else { break };
                    let Some(val) = fetch(self) else { break };
                    let Some(cnt_m1) = fetch(self) else { break };
                    let len = (cnt_m1 as usize) + 1;
                    let dst_va = u64::from(dst_lo) | (u64::from(dst_hi) << 32);
                    let pat = val.to_le_bytes();
                    let mut tmp = vec![0u8; len];
                    for chunk in tmp.chunks_exact_mut(4) {
                        chunk.copy_from_slice(&pat);
                    }
                    if self.vm_write(0, dst_va, &tmp) {
                        self.sdma_fills += 1;
                    }
                }
                sdma_op::FENCE => {
                    let Some(va_lo) = fetch(self) else { break };
                    let Some(va_hi) = fetch(self) else { break };
                    let Some(seq) = fetch(self) else { break };
                    let va = u64::from(va_lo) | (u64::from(va_hi) << 32);
                    if self.vm_write(0, va, &seq.to_le_bytes()) {
                        self.sdma_fences += 1;
                    }
                }
                sdma_op::TRAP => {
                    let _ = fetch(self);
                }
                _ => break,
            }
        }

        // Write back RPTR.
        let wb_lo = self.regs.get(&RegBases::reg(base, sdma0::GFX_RB_RPTR_ADDR_LO_DW)).copied().unwrap_or(0);
        let wb_hi = self.regs.get(&RegBases::reg(base, sdma0::GFX_RB_RPTR_ADDR_HI_DW)).copied().unwrap_or(0);
        let wb_va = u64::from(wb_lo) | (u64::from(wb_hi) << 32);
        if wb_va != 0 {
            let rptr = self.sdma_rptr_bytes;
            let _ = self.vm_write(0, wb_va, &rptr.to_le_bytes());
        }
    }

    /// Execute queued CP GFX RB0 PM4 Type-3 packets up to `wptr_dwords`.
    fn run_gfx(&mut self, wptr_dwords: u64) {
        let base = self.bases.gc_seg0;
        let cntl = self.regs.get(&RegBases::reg(base, cp::CP_RB0_CNTL_DW)).copied().unwrap_or(0);
        let rb_bufsz = (cntl & 0x3F).min(20);
        let ring_dwords = 1u64 << (rb_bufsz + 1);
        let ring_mask = ring_dwords - 1;
        let ring_lo = self.regs.get(&RegBases::reg(base, cp::CP_RB0_BASE_DW)).copied().unwrap_or(0);
        let ring_hi = self.regs.get(&RegBases::reg(base, cp::CP_RB0_BASE_HI_DW)).copied().unwrap_or(0);
        let ring_va = (u64::from(ring_lo) << 8) | (u64::from(ring_hi) << 40);
        let vmid = (self.regs.get(&RegBases::reg(base, cp::CP_RB_VMID_DW)).copied().unwrap_or(0) & 0xF) as u8;

        let mut words = Vec::new();
        while self.gfx_rptr_dwords != wptr_dwords {
            let slot = self.gfx_rptr_dwords & ring_mask;
            let Some(w) = self.vm_read_u32(vmid, ring_va + slot * 4) else { break };
            words.push(w);
            self.gfx_rptr_dwords = self.gfx_rptr_dwords.wrapping_add(1);
        }
        self.exec_pm4_slice(vmid, &words);

        let wb_lo = self.regs.get(&RegBases::reg(base, cp::CP_RB0_RPTR_ADDR_DW)).copied().unwrap_or(0);
        let wb_hi = self.regs.get(&RegBases::reg(base, cp::CP_RB0_RPTR_ADDR_HI_DW)).copied().unwrap_or(0);
        let wb_va = u64::from(wb_lo) | (u64::from(wb_hi) << 32);
        if wb_va != 0 {
            let rptr = self.gfx_rptr_dwords as u32;
            let _ = self.vm_write(vmid, wb_va, &rptr.to_le_bytes());
        }
    }

    fn exec_pm4_slice(&mut self, vmid: u8, words: &[u32]) {
        let mut i = 0usize;
        while i < words.len() {
            let hdr = words[i];
            i += 1;
            if (hdr >> 30) != 3 {
                continue;
            }
            let body_len = (((hdr >> 16) & 0x3FFF) as usize) + 1;
            let opcode = ((hdr >> 8) & 0xFF) as u8;
            if i + body_len > words.len() {
                break;
            }
            let body = &words[i..i + body_len];
            i += body_len;

            match opcode {
                pkt3::NOP | pkt3::CONTEXT_CONTROL | pkt3::ACQUIRE_MEM => {}
                pkt3::SET_CONTEXT_REG => {
                    let start = pm4_reg::CONTEXT_REG_BASE + body[0];
                    for (k, &v) in body[1..].iter().enumerate() {
                        self.ctx_regs.insert(start + k as u32, v);
                    }
                }
                pkt3::SET_SH_REG => {
                    let start = pm4_reg::SH_REG_BASE + body[0];
                    for (k, &v) in body[1..].iter().enumerate() {
                        self.sh_regs.insert(start + k as u32, v);
                    }
                }
                pkt3::SET_UCONFIG_REG => {
                    let start = pm4_reg::UCONFIG_REG_BASE + body[0];
                    for (k, &v) in body[1..].iter().enumerate() {
                        self.uconfig_regs.insert(start + k as u32, v);
                    }
                }
                pkt3::NUM_INSTANCES => {
                    self.num_instances = body[0].max(1);
                }
                pkt3::INDEX_TYPE => {
                    self.index_u32 = (body[0] & 1) != 0;
                }
                pkt3::EVENT_WRITE => {
                    let ev = body[0] & 0x3F;
                    if ev == event_type::CB_FAST_CLEAR {
                        self.exec_cb0_clear(vmid);
                    }
                }
                pkt3::DRAW_INDEX_AUTO => {
                    let vcount = body[0];
                    self.exec_draw(vmid, false, vcount);
                }
                pkt3::DRAW_INDEX_2 => {
                    let idx_count = body[3];
                    self.exec_draw(vmid, true, idx_count);
                }
                pkt3::DISPATCH_DIRECT => {
                    let grid = [body[0], body[1], body[2]];
                    let wg = [
                        self.sh_regs.get(&pm4_reg::COMPUTE_NUM_THREAD_X).copied().unwrap_or(1),
                        self.sh_regs.get(&pm4_reg::COMPUTE_NUM_THREAD_Y).copied().unwrap_or(1),
                        self.sh_regs.get(&pm4_reg::COMPUTE_NUM_THREAD_Z).copied().unwrap_or(1),
                    ];
                    let cs_lo = self.sh_regs.get(&pm4_reg::COMPUTE_PGM_LO).copied().unwrap_or(0);
                    let cs_hi = self.sh_regs.get(&pm4_reg::COMPUTE_PGM_HI).copied().unwrap_or(0);
                    let cs_code_va = (u64::from(cs_lo) << 8) | (u64::from(cs_hi) << 40);
                    let ud0 = self.sh_regs.get(&pm4_reg::COMPUTE_USER_DATA_0).copied().unwrap_or(0);
                    let ud1 = self.sh_regs.get(&(pm4_reg::COMPUTE_USER_DATA_0 + 1)).copied().unwrap_or(0);
                    let param_va = u64::from(ud0) | (u64::from(ud1) << 32);

                    // Verify executable permission on compute shader code via 4-level VM!
                    if cs_code_va != 0 && self.walk_vm(vmid, cs_code_va, VmAccessKind::Execute).is_some() {
                        self.dispatches.push(ExecutedDispatch {
                            grid,
                            workgroup: wg,
                            cs_code_va,
                            param_va,
                        });
                    }
                }
                pkt3::INDIRECT_BUFFER => {
                    let ib_va = u64::from(body[0] & !3) | (u64::from(body[1]) << 32);
                    let ib_len = (body[2] & 0x000F_FFFF) as usize;
                    let ib_vmid = ((body[2] >> 24) & 0xF) as u8;
                    let mut sub = Vec::with_capacity(ib_len);
                    for k in 0..ib_len {
                        let Some(w) = self.vm_read_u32(ib_vmid, ib_va + (k as u64) * 4) else {
                            break;
                        };
                        sub.push(w);
                    }
                    self.exec_pm4_slice(ib_vmid, &sub);
                }
                pkt3::RELEASE_MEM if body.len() >= 6 => {
                    let data_sel = (body[1] >> 29) & 0x7;
                    let va = u64::from(body[2]) | (u64::from(body[3]) << 32);
                    let val = u64::from(body[4]) | (u64::from(body[5]) << 32);
                    if data_sel == 2 && self.vm_write(vmid, va, &val.to_le_bytes()) {
                        self.gfx_fences += 1;
                    }
                }
                _ => {}
            }
        }
    }

    fn cb0_base(&self) -> u64 {
        let lo = self.ctx_regs.get(&pm4_reg::CB_COLOR0_BASE).copied().unwrap_or(0);
        let hi = self.ctx_regs.get(&pm4_reg::CB_COLOR0_BASE_EXT).copied().unwrap_or(0);
        (u64::from(lo) << 8) | (u64::from(hi) << 40)
    }

    fn exec_cb0_clear(&mut self, vmid: u8) {
        let cb0 = self.cb0_base();
        let attrib = self.ctx_regs.get(&pm4_reg::CB_COLOR0_ATTRIB).copied().unwrap_or(0);
        let w = attrib & 0xFFFF;
        let h = (attrib >> 16) & 0xFFFF;
        let packed = self.ctx_regs.get(&pm4_reg::CB_COLOR0_CLEAR_WORD0).copied().unwrap_or(0);
        let stride = self.ctx_regs.get(&pm4_reg::CB_COLOR0_CLEAR_WORD1).copied().unwrap_or(w * 4);
        if cb0 == 0 || w == 0 || h == 0 {
            return;
        }
        let pat = packed.to_le_bytes();
        let mut row = vec![0u8; (w as usize) * 4];
        for px in row.chunks_exact_mut(4) {
            px.copy_from_slice(&pat);
        }
        for y in 0..h as u64 {
            if !self.vm_write(vmid, cb0 + y * u64::from(stride), &row) {
                return;
            }
        }
        self.clears.push(ExecutedClear {
            cb0_base: cb0,
            width: w,
            height: h,
            stride_bytes: stride,
            packed_pixel: packed,
        });
    }

    fn exec_draw(&mut self, vmid: u8, indexed: bool, vcount: u32) {
        let vs_lo = self.sh_regs.get(&pm4_reg::SPI_SHADER_PGM_LO_VS).copied().unwrap_or(0);
        let vs_hi = self.sh_regs.get(&pm4_reg::SPI_SHADER_PGM_HI_VS).copied().unwrap_or(0);
        let ps_lo = self.sh_regs.get(&pm4_reg::SPI_SHADER_PGM_LO_PS).copied().unwrap_or(0);
        let ps_hi = self.sh_regs.get(&pm4_reg::SPI_SHADER_PGM_HI_PS).copied().unwrap_or(0);
        let vs_va = (u64::from(vs_lo) << 8) | (u64::from(vs_hi) << 40);
        let ps_va = (u64::from(ps_lo) << 8) | (u64::from(ps_hi) << 40);

        // Enforce GPU W^X Execute permission on both VS and PS code pages via 4-level VM!
        if vs_va != 0 && self.walk_vm(vmid, vs_va, VmAccessKind::Execute).is_none() {
            return;
        }
        if ps_va != 0 && self.walk_vm(vmid, ps_va, VmAccessKind::Execute).is_none() {
            return;
        }

        let cb0 = self.cb0_base();
        let prim = self.uconfig_regs.get(&pm4_reg::VGT_PRIMITIVE_TYPE).copied().unwrap_or(4);
        let blend0 = self.ctx_regs.get(&pm4_reg::CB_BLEND0_CONTROL).copied().unwrap_or(0);
        self.draws.push(ExecutedDraw {
            indexed,
            vertex_count: vcount,
            instance_count: self.num_instances.max(1),
            primitive_type: prim,
            vs_code_va: vs_va,
            ps_code_va: ps_va,
            cb0_base: cb0,
            blend0_cntl: blend0,
        });
    }
}

/// BAR5 MMIO handle to [`MockAmdHw`].
#[derive(Clone)]
pub struct MockAmdHw {
    inner: Rc<RefCell<MockInner>>,
}

/// BAR2 Doorbell MMIO handle sharing the same [`MockAmdHw`] simulation state.
#[derive(Clone)]
pub struct MockAmdDoorbell {
    inner: Rc<RefCell<MockInner>>,
}

/// Coherent DMA + BAR0 VRAM handle sharing the same [`MockAmdHw`] simulation state.
#[derive(Clone)]
pub struct MockGpuAlloc {
    inner: Rc<RefCell<MockInner>>,
}

impl MockAmdHw {
    /// Construct a simulated AMD GPU of `family` (e.g. `Gfx9Vega`, `Gfx10_3Rdna2`, `Gfx11Rdna3`)
    /// with `vram_bytes` of simulated VRAM (including a genuine VRAM-top IP Discovery table for
    /// RDNA2/3/3.5/4!) and `ram_bytes` of simulated host coherent DMA RAM, plus an active
    /// UEFI-initialized DCN pipe at `(disp_w, disp_h)`.
    pub fn new(
        family: AmdGpuFamily,
        ram_bytes: usize,
        disp_w: u32,
        disp_h: u32,
    ) -> (Self, MockAmdDoorbell, MockGpuAlloc, u16) {
        let device_id = match family {
            AmdGpuFamily::Gfx9Vega => 0x1636,     // Renoir V2000 APU
            AmdGpuFamily::Gfx10_3Rdna2 => 0x1681, // Rembrandt V3000/6000 APU
            AmdGpuFamily::Gfx11Rdna3 => 0x15BF,   // Phoenix / Hawk Point APU
            AmdGpuFamily::Gfx11_5Rdna3_5 => 0x150E, // Strix Point APU
            AmdGpuFamily::Gfx12Rdna4 => 0x7550,   // Navi 48
        };
        let profile = lookup_profile(device_id).expect("known mock device_id");
        let vram_bytes = 2 * 1024 * 1024usize; // 2 MiB simulated VRAM (plenty for 64 KiB IP Discovery at top)
        let mut vram = vec![0u8; vram_bytes];

        let fallback = IpDiscoveryMap::static_fallback(family);
        let bases = RegBases::from_discovery(&fallback);

        // Populate VRAM-top IP Discovery binary table for RDNA2/3/3.5/4 (pre-discovery GFX9 leaves VRAM zeroed).
        if profile.uses_ip_discovery {
            let ip_fmt = match family {
                AmdGpuFamily::Gfx10_3Rdna2 => 2, // ip_v3
                _ => 3,                          // ip_v4
            };
            let blocks = vec![
                IpBlockInfo {
                    die_id: 0,
                    hw_id: hwid::GC,
                    instance: 0,
                    version: IpVersion::new(
                        profile.expected_gc_ver.0,
                        profile.expected_gc_ver.1,
                        profile.expected_gc_ver.2,
                    ),
                    harvest: 0,
                    base_dwords: vec![0x0000_2000, 0x0000_A000],
                },
                IpBlockInfo {
                    die_id: 0,
                    hw_id: hwid::SDMA0,
                    instance: 0,
                    version: IpVersion::new(
                        profile.expected_sdma_ver.0,
                        profile.expected_sdma_ver.1,
                        profile.expected_sdma_ver.2,
                    ),
                    harvest: 0,
                    base_dwords: vec![0x0000_1260],
                },
                IpBlockInfo {
                    die_id: 0,
                    hw_id: hwid::HDP,
                    instance: 0,
                    version: IpVersion::new(5, 0, 0),
                    harvest: 0,
                    base_dwords: vec![0x0000_0F20],
                },
                IpBlockInfo {
                    die_id: 0,
                    hw_id: hwid::NBIF,
                    instance: 0,
                    version: IpVersion::new(7, 7, 0),
                    harvest: 0,
                    base_dwords: vec![0x0000_0000],
                },
                IpBlockInfo {
                    die_id: 0,
                    hw_id: hwid::MMHUB,
                    instance: 0,
                    version: IpVersion::new(3, 0, 1),
                    harvest: 0,
                    base_dwords: vec![0x0001_A000],
                },
                IpBlockInfo {
                    die_id: 0,
                    hw_id: hwid::MP0,
                    instance: 0,
                    version: IpVersion::new(13, 0, 4),
                    harvest: 0,
                    base_dwords: vec![0x0001_6000],
                },
                IpBlockInfo {
                    die_id: 0,
                    hw_id: hwid::MP1,
                    instance: 0,
                    version: IpVersion::new(13, 0, 4),
                    harvest: 0,
                    base_dwords: vec![0x0001_6800],
                },
                IpBlockInfo {
                    die_id: 0,
                    hw_id: hwid::DCE_DCN,
                    instance: 0,
                    version: IpVersion::new(
                        profile.expected_dcn_ver.0,
                        profile.expected_dcn_ver.1,
                        profile.expected_dcn_ver.2,
                    ),
                    harvest: 0,
                    base_dwords: vec![0x0000_00C0],
                },
                IpBlockInfo {
                    die_id: 0,
                    hw_id: hwid::OSSSYS,
                    instance: 0,
                    version: IpVersion::new(6, 0, 0),
                    harvest: 0,
                    base_dwords: vec![0x0000_10A0],
                },
            ];
            let gc = GcInfo {
                num_se: 1,
                num_sa_per_se: 1,
                num_cu_per_sh: 12,
                max_waves_per_simd: 16,
                wave_size: u32::from(profile.wave_size),
            };
            let harvested = [HarvestInfo { hw_id: hwid::VCN, instance: 1 }];
            let blob = IpDiscoveryMap::build_synthetic_binary(
                u32::from(device_id),
                ip_fmt,
                &blocks,
                Some(gc),
                &harvested,
            );
            let off = vram_bytes - (DISCOVERY_TMR_OFFSET_FROM_TOP as usize);
            vram[off..off + blob.len()].copy_from_slice(&blob);
        }

        let mut regs = BTreeMap::new();
        regs.insert(RCC_CONFIG_MEMSIZE_BYTES, (vram_bytes >> 20) as u32);

        // Pre-populate UEFI-initialized active DCN pipe 0 if `disp_w > 0 && disp_h > 0`.
        if disp_w > 0 && disp_h > 0 {
            let db = bases.dcn_seg0;
            regs.insert(RegBases::reg(db, dcn::OTG0_CONTROL_DW), dcn::OTG_MASTER_EN);
            regs.insert(RegBases::reg(db, dcn::OTG0_H_TOTAL_DW), disp_w + 160);
            regs.insert(RegBases::reg(db, dcn::OTG0_V_TOTAL_DW), disp_h + 45);
            regs.insert(
                RegBases::reg(db, dcn::OTG0_H_BLANK_START_END_DW),
                (disp_w + 80) | (80 << 16),
            );
            regs.insert(
                RegBases::reg(db, dcn::OTG0_V_BLANK_START_END_DW),
                (disp_h + 20) | (20 << 16),
            );
            regs.insert(RegBases::reg(db, dcn::OTG0_STATUS_FRAME_COUNT_DW), 1);
            regs.insert(RegBases::reg(db, dcn::HUBP0_DCSURF_SURFACE_PITCH_DW), disp_w);
            regs.insert(RegBases::reg(db, dcn::HUBP0_DCSURF_PRIMARY_SURFACE_ADDRESS_DW), 0x0010_0000);
            regs.insert(RegBases::reg(db, dcn::HUBP0_DCSURF_PRIMARY_SURFACE_ADDRESS_HIGH_DW), 0);
            regs.insert(RegBases::reg(db, dcn::HUBP0_DCSURF_SURFACE_FLIP_PENDING_DW), 0);
        }

        let inner = Rc::new(RefCell::new(MockInner {
            family,
            device_id,
            bases,
            regs,
            vram,
            ram_base: 0x0010_0000,
            ram: vec![0u8; ram_bytes.max(1024 * 1024)],
            next_alloc: 0,
            vm_root_pa: [0; MAX_VMIDS as usize],
            vm_enabled: [false; MAX_VMIDS as usize],
            sdma_rptr_bytes: 0,
            gfx_rptr_dwords: 0,
            ctx_regs: BTreeMap::new(),
            sh_regs: BTreeMap::new(),
            uconfig_regs: BTreeMap::new(),
            num_instances: 1,
            index_u32: false,
            hdp_flushes: 0,
            tlb_flushes: 0,
            sdma_copies: 0,
            sdma_fills: 0,
            sdma_fences: 0,
            gfx_fences: 0,
            dcn_flips: 0,
            draws: Vec::new(),
            dispatches: Vec::new(),
            clears: Vec::new(),
            vm_faults: Vec::new(),
        }));

        (
            MockAmdHw { inner: inner.clone() },
            MockAmdDoorbell { inner: inner.clone() },
            MockGpuAlloc { inner },
            device_id,
        )
    }

    pub fn family(&self) -> AmdGpuFamily {
        self.inner.borrow().family
    }

    pub fn device_id(&self) -> u16 {
        self.inner.borrow().device_id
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

    pub fn vm_faults(&self) -> Vec<(u8, u64, VmAccessKind)> {
        self.inner.borrow().vm_faults.clone()
    }

    pub fn stats(&self) -> (u64, u64, u64, u64, u64, u64) {
        let s = self.inner.borrow();
        (s.hdp_flushes, s.tlb_flushes, s.sdma_copies, s.sdma_fills, s.gfx_fences, s.dcn_flips)
    }

    /// Directly exercise the mock hardware's 4-level GPU VM walk on `vmid` (for W^X & isolation tests).
    pub fn probe_vm_access(&self, vmid: u8, gpu_va: u64, kind: VmAccessKind) -> Option<u64> {
        self.inner.borrow_mut().walk_vm(vmid, gpu_va, kind)
    }
}

impl Mmio for MockAmdHw {
    fn r8(&self, off: u32) -> u8 {
        (self.r32(off & !3) >> ((off & 3) * 8)) as u8
    }
    fn r16(&self, off: u32) -> u16 {
        (self.r32(off & !3) >> ((off & 2) * 8)) as u16
    }
    fn r32(&self, off: u32) -> u32 {
        self.inner.borrow().regs.get(&off).copied().unwrap_or(0)
    }
    fn w8(&self, off: u32, v: u8) {
        let shift = (off & 3) * 8;
        let cur = self.r32(off & !3);
        self.w32(off & !3, (cur & !(0xFF << shift)) | (u32::from(v) << shift));
    }
    fn w16(&self, off: u32, v: u16) {
        let shift = (off & 2) * 8;
        let cur = self.r32(off & !3);
        self.w32(off & !3, (cur & !(0xFFFF << shift)) | (u32::from(v) << shift));
    }
    fn w32(&self, off: u32, v: u32) {
        let mut s = self.inner.borrow_mut();
        s.regs.insert(off, v);

        // HDP flush tracking.
        if off == RegBases::reg(s.bases.hdp_seg0, HDP_MEM_COHERENCY_FLUSH_CNTL_DW) {
            s.hdp_flushes += 1;
            return;
        }

        // VM context programming & TLB invalidation on MMHUB or GCVM.
        for hub in [s.bases.mmhub_seg0, s.bases.gc_seg0 + 0x2000] {
            let base_lo0 = RegBases::reg(hub, vm::VM_CONTEXT0_PAGE_TABLE_BASE_LO_DW);
            let base_hi0 = RegBases::reg(hub, vm::VM_CONTEXT0_PAGE_TABLE_BASE_HI_DW);
            let cntl0 = RegBases::reg(hub, vm::VM_CONTEXT0_CNTL_DW);
            let inv_req = RegBases::reg(hub, vm::VM_INVALIDATE_ENG0_REQ_DW);

            if off >= base_lo0 && off < base_lo0 + u32::from(MAX_VMIDS) * 4 {
                let vmid = ((off - base_lo0) / 4) as usize;
                s.vm_root_pa[vmid] = (s.vm_root_pa[vmid] & 0xFFFF_FFFF_0000_0000) | u64::from(v);
            } else if off >= base_hi0 && off < base_hi0 + u32::from(MAX_VMIDS) * 4 {
                let vmid = ((off - base_hi0) / 4) as usize;
                s.vm_root_pa[vmid] = (s.vm_root_pa[vmid] & 0x0000_0000_FFFF_FFFF) | (u64::from(v) << 32);
            } else if off >= cntl0 && off < cntl0 + u32::from(MAX_VMIDS) * 4 {
                let vmid = ((off - cntl0) / 4) as usize;
                s.vm_enabled[vmid] = (v & vm::CNTL_ENABLE_CONTEXT) != 0;
            } else if off == inv_req {
                let ack_off = RegBases::reg(hub, vm::VM_INVALIDATE_ENG0_ACK_DW);
                s.regs.insert(ack_off, v & 0xFFFF);
                s.tlb_flushes += 1;
            }
        }

        // DCN surface update unlock commits flip and advances frame counter.
        let db = s.bases.dcn_seg0;
        for pipe in 0..dcn::MAX_PIPES as u8 {
            let lock_off = RegBases::reg(db, dcn::pipe_dw(pipe, dcn::HUBP0_DCSURF_SURFACE_UPDATE_LOCK_DW));
            if off == lock_off && v == 0 {
                let pend_off = RegBases::reg(db, dcn::pipe_dw(pipe, dcn::HUBP0_DCSURF_SURFACE_FLIP_PENDING_DW));
                let fc_off = RegBases::reg(db, dcn::pipe_dw(pipe, dcn::OTG0_STATUS_FRAME_COUNT_DW));
                s.regs.insert(pend_off, 0);
                let next_fc = s.regs.get(&fc_off).copied().unwrap_or(0).wrapping_add(1);
                s.regs.insert(fc_off, next_fc);
                s.dcn_flips += 1;
            }
        }
    }
}

impl Mmio for MockAmdDoorbell {
    fn r8(&self, _off: u32) -> u8 {
        0
    }
    fn r16(&self, _off: u32) -> u16 {
        0
    }
    fn r32(&self, _off: u32) -> u32 {
        0
    }
    fn w8(&self, _off: u32, _v: u8) {}
    fn w16(&self, _off: u32, _v: u16) {}
    fn w32(&self, _off: u32, _v: u32) {}
    fn w64(&self, off: u32, v: u64) {
        let mut s = self.inner.borrow_mut();
        let sdma_db = s
            .regs
            .get(&RegBases::reg(s.bases.sdma0_seg0, sdma0::GFX_DOORBELL_OFFSET_DW))
            .copied()
            .unwrap_or(u32::MAX);
        let gfx_db_cntl = s
            .regs
            .get(&RegBases::reg(s.bases.gc_seg0, cp::CP_RB_DOORBELL_CONTROL_DW))
            .copied()
            .unwrap_or(0);
        let gfx_db = if (gfx_db_cntl & cp::DOORBELL_EN) != 0 {
            (gfx_db_cntl >> cp::DOORBELL_OFFSET_SHIFT) * 4
        } else {
            u32::MAX
        };

        if off == sdma_db {
            s.run_sdma(v);
        } else if off == gfx_db {
            s.run_gfx(v);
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
        Some(GpuBuf { va: start as u64, pa, len })
    }

    fn read_buf(&self, buf: &GpuBuf, offset: usize, dst: &mut [u8]) {
        assert!(offset.checked_add(dst.len()).is_some_and(|e| e <= buf.len));
        let s = self.inner.borrow();
        let start = buf.va as usize + offset;
        dst.copy_from_slice(&s.ram[start..start + dst.len()]);
    }

    fn write_buf(&mut self, buf: &GpuBuf, offset: usize, src: &[u8]) {
        assert!(offset.checked_add(src.len()).is_some_and(|e| e <= buf.len));
        let mut s = self.inner.borrow_mut();
        let start = buf.va as usize + offset;
        s.ram[start..start + src.len()].copy_from_slice(src);
    }

    fn vram_size(&self) -> u64 {
        self.inner.borrow().vram.len() as u64
    }

    fn read_vram(&self, offset: u64, dst: &mut [u8]) -> bool {
        let s = self.inner.borrow();
        let off = offset as usize;
        if let Some(src) = s.vram.get(off..off + dst.len()) {
            dst.copy_from_slice(src);
            true
        } else {
            false
        }
    }

    fn write_vram(&mut self, offset: u64, src: &[u8]) -> bool {
        let mut s = self.inner.borrow_mut();
        let off = offset as usize;
        if let Some(dst) = s.vram.get_mut(off..off + src.len()) {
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
    use crate::dev::AmdDevice;
    use crate::eng3d::{
        AmdComputeDispatch, AmdDrawCall, AmdStageCode, BlendMode, ColorTargetFormat, DrawMode,
        FilterMode, IndexType, RenderTarget, SqBufRsrc, SqImgRsrc, SqImgSamp, TexFormat, Viewport,
        WrapMode,
    };
    use crate::mmu::VmFlags;
    use crate::pci::{AmdPciBars, PCI_VENDOR_AMD};
    use makepad_os_core::pci::{
        PciAddr, PciBar, PciDeviceDesc, PCI_BAR_64BIT, PCI_BAR_PREFETCH, PCI_CLASS_DISPLAY,
    };

    #[test]
    fn pci_registry_covers_embedded_apus_and_discrete_navi() {
        for (dev_id, want_fam, want_apu, want_wave) in [
            (0x15DD, AmdGpuFamily::Gfx9Vega, true, 64),     // Raven V1000
            (0x15D8, AmdGpuFamily::Gfx9Vega, true, 64),     // Picasso R1000
            (0x1636, AmdGpuFamily::Gfx9Vega, true, 64),     // Renoir V2000
            (0x1638, AmdGpuFamily::Gfx9Vega, true, 64),     // Cezanne R2000
            (0x163F, AmdGpuFamily::Gfx10_3Rdna2, true, 32), // Van Gogh
            (0x1681, AmdGpuFamily::Gfx10_3Rdna2, true, 32), // Rembrandt V3000/6000
            (0x73BF, AmdGpuFamily::Gfx10_3Rdna2, false, 32),// Navi 21
            (0x15BF, AmdGpuFamily::Gfx11Rdna3, true, 32),   // Phoenix / Hawk Point
            (0x744C, AmdGpuFamily::Gfx11Rdna3, false, 32),  // Navi 31
            (0x150E, AmdGpuFamily::Gfx11_5Rdna3_5, true, 32), // Strix Point
            (0x1586, AmdGpuFamily::Gfx11_5Rdna3_5, true, 32), // Strix Halo
            (0x7550, AmdGpuFamily::Gfx12Rdna4, false, 32),  // Navi 48
        ] {
            let p = lookup_profile(dev_id).expect("known AMD PCI ID");
            assert_eq!(p.family, want_fam, "device {dev_id:#06x}");
            assert_eq!(p.is_apu, want_apu, "device {dev_id:#06x}");
            assert_eq!(p.wave_size, want_wave, "device {dev_id:#06x}");
        }

        // Verify BAR0/BAR2/BAR5 decoding from `PciDeviceDesc`.
        let mut desc = PciDeviceDesc {
            addr: PciAddr::new(0, 3, 0, 0),
            vendor_id: PCI_VENDOR_AMD,
            device_id: 0x15BF,
            class: PCI_CLASS_DISPLAY,
            ..Default::default()
        };
        desc.bars[0] = PciBar {
            phys: 0xFC00_0000_00,
            size: 512 << 20,
            flags: PCI_BAR_64BIT | PCI_BAR_PREFETCH,
            _pad: 0,
        };
        desc.bars[2] = PciBar {
            phys: 0xFE00_0000_00,
            size: 2 << 20,
            flags: PCI_BAR_64BIT | PCI_BAR_PREFETCH,
            _pad: 0,
        };
        desc.bars[5] = PciBar { phys: 0xD000_0000, size: 512 << 10, flags: 0, _pad: 0 };
        let bars = AmdPciBars::from_pci_desc(&desc).expect("valid AMD BARs");
        assert_eq!(bars.profile.codename, "Phoenix");
        assert_eq!(bars.vram_bar0.size, 512 << 20);
        assert_eq!(bars.doorbell_bar2.size, 2 << 20);
        assert_eq!(bars.mmio_bar5.size, 512 << 10);
    }

    #[test]
    fn ip_discovery_binary_roundtrips_and_rejects_corruption() {
        let blocks = vec![
            IpBlockInfo {
                die_id: 0,
                hw_id: hwid::GC,
                instance: 0,
                version: IpVersion::new(11, 0, 1),
                harvest: 0,
                base_dwords: vec![0x2000, 0xA000],
            },
            IpBlockInfo {
                die_id: 0,
                hw_id: hwid::DCE_DCN,
                instance: 0,
                version: IpVersion::new(3, 1, 4),
                harvest: 0,
                base_dwords: vec![0x00C0],
            },
        ];
        let gc = GcInfo {
            num_se: 1,
            num_sa_per_se: 1,
            num_cu_per_sh: 12,
            max_waves_per_simd: 16,
            wave_size: 32,
        };
        let blob = IpDiscoveryMap::build_synthetic_binary(0x15BF, 3, &blocks, Some(gc), &[]);
        let parsed = IpDiscoveryMap::parse_binary(&blob).expect("valid v4 binary");
        assert!(parsed.from_vram_table);
        assert_eq!(parsed.ip_version(hwid::GC, 0), Some(IpVersion::new(11, 0, 1)));
        assert_eq!(parsed.segment_base_bytes(hwid::GC, 0, 0), Some(0x8000));
        assert_eq!(parsed.segment_base_bytes(hwid::DCE_DCN, 0, 0), Some(0x0300));
        assert_eq!(parsed.gc_info, Some(gc));

        // Flip a byte -> checksum failure.
        let mut corrupt = blob.clone();
        corrupt[blob.len() - 1] ^= 0x80;
        assert!(IpDiscoveryMap::parse_binary(&corrupt).is_err());
    }

    #[test]
    fn full_driver_lifecycle_across_gfx9_rdna2_and_rdna3() {
        for family in [
            AmdGpuFamily::Gfx9Vega,
            AmdGpuFamily::Gfx10_3Rdna2,
            AmdGpuFamily::Gfx11Rdna3,
        ] {
            let (hw, db, alloc, dev_id) = MockAmdHw::new(family, 8 * 1024 * 1024, 1920, 1080);
            let clock = FakeClock::default();
            let mut dev = AmdDevice::init(hw.clone(), db, &clock, alloc, dev_id)
                .expect("AmdDevice::init");

            assert_eq!(dev.profile.family, family);
            assert_eq!(dev.discovery.from_vram_table, family.is_rdna());
            assert!(dev.dcn.is_some(), "UEFI active DCN pipe detected");
            assert_eq!(dev.dcn.unwrap().state.width, 1920);
            assert_eq!(dev.dcn.unwrap().state.height, 1080);

            // 1. SDMA fence, const_fill, and linear copy through 4-level GPU VM.
            dev.probe_sdma_fence(&clock).expect("SDMA fence probe");
            let src = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
            let dst = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
            dev.map_identity_and_flush(&clock, src.pa, src.len, VmFlags::DMA_RW).unwrap();
            dev.map_identity_and_flush(&clock, dst.pa, dst.len, VmFlags::DMA_RW).unwrap();
            dev.sdma_fill(&clock, src.pa, 0xCAFE_BABE, 256).unwrap();
            dev.sdma_copy(&clock, dst.pa, src.pa, 256).unwrap();
            assert_eq!(dev.alloc.read_u32(&dst, 0), 0xCAFE_BABE);
            assert_eq!(dev.alloc.read_u32(&dst, 252), 0xCAFE_BABE);

            // 2. Render target fast clear + multi-draw 3D frame on CP GFX RB0.
            let rt_buf = dev.alloc.alloc_gpu(128 * 64 * 4, PAGE_SIZE).unwrap();
            let vs_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
            let ps_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
            let vb_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
            let ib_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
            let tex_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
            dev.map_identity_and_flush(&clock, rt_buf.pa, rt_buf.len, VmFlags::DMA_RW).unwrap();
            dev.map_identity_and_flush(&clock, vs_buf.pa, vs_buf.len, VmFlags::SHADER_RX).unwrap();
            dev.map_identity_and_flush(&clock, ps_buf.pa, ps_buf.len, VmFlags::SHADER_RX).unwrap();
            dev.map_identity_and_flush(&clock, vb_buf.pa, vb_buf.len, VmFlags::DMA_RO).unwrap();
            dev.map_identity_and_flush(&clock, ib_buf.pa, ib_buf.len, VmFlags::DMA_RO).unwrap();
            dev.map_identity_and_flush(&clock, tex_buf.pa, tex_buf.len, VmFlags::DMA_RO).unwrap();

            let rt = RenderTarget {
                gpu_va: rt_buf.pa,
                width: 128,
                height: 64,
                stride_bytes: 128 * 4,
                format: ColorTargetFormat::Bgra8888Linear,
            };
            let vbs = [SqBufRsrc::raw(family, vb_buf.pa, 256, 8)];
            let texs = [SqImgRsrc::linear_2d(family, tex_buf.pa, 16, 16, 16, TexFormat::Rgba8Unorm)];
            let samps = [SqImgSamp::new(FilterMode::Linear, WrapMode::ClampToEdge, WrapMode::ClampToEdge)];
            let draw = AmdDrawCall {
                vertex_shader: AmdStageCode { code_va: vs_buf.pa, rsrc1: 1, rsrc2: 2, ..Default::default() },
                fragment_shader: AmdStageCode { code_va: ps_buf.pa, rsrc1: 1, rsrc2: 2, ..Default::default() },
                draw_mode: DrawMode::Triangles,
                vertex_count: 4,
                instance_count: 2,
                draw_start: 0,
                index_buf: Some((ib_buf.pa, IndexType::Uint16, 6)),
                vertex_bufs: &vbs,
                uniform_buf: None,
                textures: &texs,
                samplers: &samps,
                varying_count: 2,
                varying_flat_mask: 0b10,
                blend: BlendMode::PremultipliedAlpha,
                depth_test: false,
                viewport: Viewport::full(128, 64),
            };
            dev.submit_frame(&clock, rt, Some([0.2, 0.5, 0.8, 1.0]), &[draw])
                .expect("submit_frame");

            assert_eq!(hw.executed_clears().len(), 1);
            assert_eq!(hw.executed_draws().len(), 1);
            assert_eq!(hw.executed_draws()[0].instance_count, 2);
            // Verify clear pixel bytes written through 4-level GPU VM into BGRA8 framebuffer!
            let px0 = dev.alloc.read_u32(&rt_buf, 0).to_le_bytes();
            assert_eq!(px0, [204, 128, 51, 255]);

            // 3. Compute dispatch.
            let cs_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
            let param_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
            dev.map_identity_and_flush(&clock, cs_buf.pa, cs_buf.len, VmFlags::SHADER_RX).unwrap();
            dev.map_identity_and_flush(&clock, param_buf.pa, param_buf.len, VmFlags::DMA_RO).unwrap();
            let disp = AmdComputeDispatch {
                shader: AmdStageCode { code_va: cs_buf.pa, rsrc1: 2, rsrc2: 4, ..Default::default() },
                grid: [16, 1, 1],
                workgroup: [64, 1, 1],
                user_data: &[],
                param_va: param_buf.pa,
            };
            dev.submit_compute(&clock, &disp).expect("submit_compute");
            assert_eq!(hw.executed_dispatches().len(), 1);
            assert_eq!(hw.executed_dispatches()[0].grid, [16, 1, 1]);

            // 4. DCN tear-free VSync page flip.
            let fc = dev.flip_scanout(&clock, rt_buf.pa, true).expect("flip_scanout");
            assert!(fc >= 2);

            // 5. Per-domain isolated VMID (`VM_CONTEXT1`) + GPU W^X enforcement!
            let vmid = dev.create_domain_vm(&clock).expect("create_domain_vm");
            assert_eq!(vmid, 1);
            let dom_code = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
            let dom_data = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
            // Reject W+X mapping at API level.
            let bad_wx = VmFlags(VmFlags::DMA_RW.0 | pte::EXECUTABLE);
            assert!(dev.map_domain_range(&clock, vmid, 0x1000_0000, dom_code.pa, PAGE_SIZE, bad_wx).is_err());
            // Map code RX and data RW cleanly.
            dev.map_domain_range(&clock, vmid, 0x1000_0000, dom_code.pa, PAGE_SIZE, VmFlags::SHADER_RX).unwrap();
            dev.map_domain_range(&clock, vmid, 0x2000_0000, dom_data.pa, PAGE_SIZE, VmFlags::DMA_RW).unwrap();
            // Hardware VM walk allows Execute on code, forbids Write on code, forbids Execute on data,
            // and isolates domain 1 from VMID 0's `rt_buf.pa`!
            assert_eq!(hw.probe_vm_access(vmid, 0x1000_0000, VmAccessKind::Execute), Some(dom_code.pa));
            assert_eq!(hw.probe_vm_access(vmid, 0x1000_0000, VmAccessKind::Write), None);
            assert_eq!(hw.probe_vm_access(vmid, 0x2000_0000, VmAccessKind::Write), Some(dom_data.pa));
            assert_eq!(hw.probe_vm_access(vmid, 0x2000_0000, VmAccessKind::Execute), None);
            assert_eq!(hw.probe_vm_access(vmid, rt_buf.pa, VmAccessKind::Read), None);
            assert!(!hw.vm_faults().is_empty(), "W^X and cross-domain probes raised hardware VM faults");

            dev.destroy_domain_vm(&clock, vmid).expect("destroy_domain_vm");
            assert_eq!(hw.probe_vm_access(vmid, 0x1000_0000, VmAccessKind::Read), None);
        }
    }

    #[test]
    fn vm_48bit_high_address_unmap_and_gfx11_5_gfx12_init() {
        for family in [AmdGpuFamily::Gfx11_5Rdna3_5, AmdGpuFamily::Gfx12Rdna4] {
            let (hw, db, alloc, dev_id) = MockAmdHw::new(family, 4 * 1024 * 1024, 0, 0);
            let clock = FakeClock::default();
            let mut dev = AmdDevice::init(hw.clone(), db, &clock, alloc, dev_id)
                .expect("RDNA3.5 / RDNA4 headless init");
            assert!(dev.discovery.from_vram_table);
            assert!(dev.dcn.is_none(), "headless mock has no active DCN pipe");
            assert!(matches!(dev.flip_scanout(&clock, 0x10_0000, false), Err(crate::AmdError::NoActiveDisplay)));

            let high_va = 0x0000_BEEF_1234_0000u64;
            let buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
            dev.gart.map_4k(&mut dev.alloc, high_va, buf.pa, VmFlags::DMA_RW).unwrap();
            assert_eq!(dev.gart.translate(&dev.alloc, high_va + 0x123), Some((buf.pa + 0x123, VmFlags::DMA_RW)));
            dev.gart.unmap_4k(&mut dev.alloc, high_va).unwrap();
            assert_eq!(dev.gart.translate(&dev.alloc, high_va), None);
        }
    }

    #[test]
    fn pm4_indirect_buffer_and_sdma_ring_wraparound() {
        let (hw, db, alloc, dev_id) = MockAmdHw::new(AmdGpuFamily::Gfx11Rdna3, 8 * 1024 * 1024, 640, 480);
        let clock = FakeClock::default();
        let mut dev = AmdDevice::init(hw.clone(), db, &clock, alloc, dev_id).unwrap();

        // Exercise SDMA wraparound across >1024 dwords.
        for _ in 0..300 {
            dev.probe_sdma_fence(&clock).unwrap();
        }
        assert!(dev.sdma.wptr_bytes > (dev.sdma.ring_dwords as u64) * 4);

        // Exercise PM4 `INDIRECT_BUFFER` executing a clear inside a secondary buffer!
        let rt_buf = dev.alloc.alloc_gpu(64 * 64 * 4, PAGE_SIZE).unwrap();
        let ib_buf = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        dev.map_identity_and_flush(&clock, rt_buf.pa, rt_buf.len, VmFlags::DMA_RW).unwrap();
        dev.map_identity_and_flush(&clock, ib_buf.pa, ib_buf.len, VmFlags::DMA_RO).unwrap();

        let rt = RenderTarget {
            gpu_va: rt_buf.pa,
            width: 64,
            height: 64,
            stride_bytes: 64 * 4,
            format: ColorTargetFormat::Rgba8888Linear,
        };
        let mut sub = crate::pm4::Pm4Buf::new();
        crate::eng3d::emit_clear_pass(&mut sub, AmdGpuFamily::Gfx11Rdna3, rt, [1.0, 0.0, 0.5, 1.0]);
        for (i, &w) in sub.as_slice().iter().enumerate() {
            dev.alloc.write_u32(&ib_buf, i * 4, w);
        }
        let mut outer = crate::pm4::Pm4Buf::new();
        outer.indirect_buffer(ib_buf.pa, sub.len() as u32, 0);
        let seq = dev.gfx.submit(&dev.mmio, &dev.doorbell, &dev.bases, &mut dev.alloc, outer.as_slice()).unwrap();
        dev.gfx.wait_fence(&clock, &dev.alloc, seq, 50_000_000).unwrap();

        assert_eq!(hw.executed_clears().len(), 1);
        assert_eq!(dev.alloc.read_u32(&rt_buf, 0).to_le_bytes(), [255, 0, 128, 255]);
    }
}
