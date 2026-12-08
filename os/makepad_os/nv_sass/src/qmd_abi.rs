//! The seam to bare-metal dispatch (Slice 3B): what a QMD needs from a `CompiledSass`, and the
//! constant bank 0 a launch fills.
//!
//! The constant-bank layout is the one the live sm_120 driver gives a kernel (calibrated by
//! `examples/sm120_probe.rs` and proven by `tests/blackwell_live.rs`): `ntid.{x,y,z}` at
//! `c[0x0][0x360..0x36c]`, `nctaid.{x,y,z}` at `c[0x0][0x370..0x37c]`, the stack pointer at
//! `0x37c`, the global memory descriptor at `0x358`, and the parameter block (the
//! `ComputeLayout` slots, verbatim) from `param_cbank_offset`.

use crate::isa::{isa_for, SassIsa};
use crate::CompiledSass;
use makepad_os_core::gpu_types::{GpuPtr, RootData};
use makepad_shader::makepad_live_id::LiveId;
use makepad_shader::shader_ir_compute::{ComputeLayout, ComputeSlotKind};

/// Everything a QMD and its launch need about one kernel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QmdKernelDesc {
    pub code_bytes_len: u32,
    /// `CompiledSass::reg_count`: already includes `SassIsa::reserved_top_regs()` and the
    /// granularity rounding, so Slice 3B writes `QMDV05_00.REGISTER_COUNT_V = reg_count`
    /// verbatim, without adding the reserved registers again.
    pub reg_count: u8,
    pub barrier_count: u8,
    pub conv_barrier_count: u8,
    /// Shared memory the CTA needs: the reserved window plus the kernel's own bytes.
    pub shared_bytes_total: u32,
    pub reserved_shared_bytes: u32,
    pub static_shared_bytes: u32,
    pub dynamic_shared_bytes: u32,
    pub local_mem_bytes: u32,
    pub workgroup: [u32; 3],
    pub param_cbank_offset: u16,
    pub param_size: u32,
    /// Bytes of constant bank 0 the launch binds.
    pub cbuf0_size: u32,
    pub ntid_offsets: [u16; 3],
    pub nctaid_offsets: [u16; 3],
    pub exit_offsets: Vec<u32>,
}

impl CompiledSass {
    /// The code as the GPU fetches it (16 bytes per instruction, little-endian).
    pub fn code_bytes(&self) -> Vec<u8> {
        self.words.iter().flat_map(|w| w.to_bytes()).collect()
    }

    pub fn to_qmd_desc(&self) -> Result<QmdKernelDesc, String> {
        let isa: &dyn SassIsa = isa_for(self.arch)?;
        let reserved = isa.shared_base();
        Ok(QmdKernelDesc {
            code_bytes_len: self.code_bytes_len,
            reg_count: self.reg_count,
            barrier_count: self.barrier_count,
            conv_barrier_count: self.conv_barrier_count,
            shared_bytes_total: reserved + self.static_shared_bytes + self.dynamic_shared_bytes,
            reserved_shared_bytes: reserved,
            static_shared_bytes: self.static_shared_bytes,
            dynamic_shared_bytes: self.dynamic_shared_bytes,
            local_mem_bytes: self.local_mem_bytes,
            workgroup: self.workgroup,
            param_cbank_offset: self.param_cbank_offset,
            param_size: self.param_size,
            cbuf0_size: (self.param_cbank_offset as u32 + self.param_size).next_multiple_of(256),
            ntid_offsets: [0, 1, 2].map(|a| isa.ntid_cbank_offset(a)),
            nctaid_offsets: [0, 1, 2].map(|a| isa.nctaid_cbank_offset(a)),
            exit_offsets: self.exit_offsets.clone(),
        })
    }
}

/// Constant bank 0 of one launch.
#[derive(Clone, Debug)]
pub struct Cbuf0Writer {
    bytes: Vec<u8>,
    desc: QmdKernelDesc,
}

impl Cbuf0Writer {
    pub fn new(desc: &QmdKernelDesc) -> Cbuf0Writer {
        Cbuf0Writer { bytes: vec![0; desc.cbuf0_size as usize], desc: desc.clone() }
    }

    fn put(&mut self, at: usize, v: &[u8]) -> Result<(), String> {
        let dst = self.bytes.get_mut(at..at + v.len()).ok_or_else(|| format!("cbuf0 write of {} bytes at {at:#x} past {:#x}", v.len(), self.desc.cbuf0_size))?;
        dst.copy_from_slice(v);
        Ok(())
    }

    /// `ntid` (the workgroup) and `nctaid` (the grid).
    pub fn write_grid_meta(&mut self, grid: [u32; 3]) -> Result<(), String> {
        for a in 0..3 {
            let (t, c) = (self.desc.ntid_offsets[a] as usize, self.desc.nctaid_offsets[a] as usize);
            self.put(t, &self.desc.workgroup[a].to_le_bytes())?;
            self.put(c, &grid[a].to_le_bytes())?;
        }
        Ok(())
    }

    /// Raw parameter-block bytes at `offset` in the block.
    pub fn write_param_bytes(&mut self, offset: u32, bytes: &[u8]) -> Result<(), String> {
        if offset as usize + bytes.len() > self.desc.param_size as usize {
            return Err(format!("param write [{offset:#x}, +{}) past the {}-byte block", bytes.len(), self.desc.param_size));
        }
        self.put(self.desc.param_cbank_offset as usize + offset as usize, bytes)
    }

    /// One slot by name: a buffer's device address or a param's bits.
    pub fn write_slot(&mut self, layout: &ComputeLayout, name: LiveId, value: u64) -> Result<(), String> {
        let slot = layout.slot(name).ok_or_else(|| format!("no slot {name}"))?;
        match (slot.kind, slot.size) {
            (ComputeSlotKind::Buffer { .. }, 8) => self.write_param_bytes(slot.offset, &value.to_le_bytes()),
            (ComputeSlotKind::Param { .. }, 4) => self.write_param_bytes(slot.offset, &(value as u32).to_le_bytes()),
            (ComputeSlotKind::Param { .. }, 8) => self.write_param_bytes(slot.offset, &value.to_le_bytes()),
            (_, n) => Err(format!("slot {name} of {n} bytes")),
        }
    }

    pub fn write_buffer(&mut self, layout: &ComputeLayout, name: LiveId, ptr: GpuPtr) -> Result<(), String> {
        self.write_slot(layout, name, ptr.0)
    }

    /// Every slot of `layout` from `values` (by slot name; missing slots stay zero).
    pub fn write_params(&mut self, layout: &ComputeLayout, values: &[(LiveId, u64)]) -> Result<(), String> {
        for &(name, v) in values {
            self.write_slot(layout, name, v)?;
        }
        Ok(())
    }

    /// A HAL `RootData` block, verbatim, at `offset` in the parameter block.
    pub fn write_root_data(&mut self, offset: u32, root: &RootData) -> Result<(), String> {
        self.write_param_bytes(offset, &root.bytes[..root.len as usize])
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The parameter block alone (what `cuLaunchKernel` copies into the bank).
    pub fn param_block(&self) -> &[u8] {
        let at = self.desc.param_cbank_offset as usize;
        &self.bytes[at..at + self.desc.param_size as usize]
    }
}
