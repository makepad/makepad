// SPDX-License-Identifier: MIT OR Apache-2.0
use crate::{device::global, AgxComputeDevice};
use apple_agx::apple9::{isa::Apple9Program, validate_apple9_compute_stage};
use makepad_ai_accel::{AccelError, AccelResult, BufferHandle, KernelArg, KernelHandle, Launch,
    ResourcePool, UnsupportedReason};
use makepad_os_agx_isa::{binary::{COMPILER_ABI_VERSION, G16G}, shader_cache::compute_shader_cache_key,
    AgxIsaBackend, DrawOptions};
use makepad_os_gpu_exec::{IsaBackend, KernelMeta};
use makepad_script::{heap::ScriptHeap, LiveId};
use makepad_shader::{shader_ir::{ir_layout, FuncId, IrModule, IrScalar},
    shader_ir_compute::{ComputeLayout, ComputeSlotKind}, shader_output::ShaderOutput};
use std::{collections::HashMap, rc::Rc, sync::Arc};

// The canonical AGX writer covers types, globals (including binding order),
// functions, literals and precision. Compute also selects an entry and geometry.
// No draw IO or VM type references survive in the standalone compute IR.
#[derive(Eq, Hash, PartialEq)]
struct Key {
    digest: [u8; 32],
    entry: FuncId,
    workgroup: [u32; 3],
    min_blocks: u32,
}

struct Span {
    min_bytes: usize,
    array: Option<(u32, u32)>,
}

pub(crate) struct Kernel<K> {
    pub native: Rc<K>,
    layout: ComputeLayout,
    spans: Vec<Span>,
}

pub(crate) struct Kernels<K> {
    handles: HashMap<Key, KernelHandle>,
    compiled: HashMap<u64, Kernel<K>>,
}

impl<K> Kernels<K> {
    pub fn new() -> Self {
        Self { handles: HashMap::new(), compiled: HashMap::new() }
    }

    pub fn compile<D: AgxComputeDevice<Kernel = K>>(&mut self, ir: &IrModule, entry: FuncId,
        pool: &mut ResourcePool<D::Pages, ()>) -> Result<KernelHandle, String> {
        let digest = compute_shader_cache_key(COMPILER_ABI_VERSION, G16G.into(),
            DrawOptions::default(), &ShaderOutput::default(), ir, &ScriptHeap::default());
        let key = Key { digest, entry, workgroup: ir.workgroup, min_blocks: ir.min_blocks_per_sm };
        if let Some(handle) = self.handles.get(&key) { return Ok(handle.clone()) }

        let (native, layout) = AgxIsaBackend.compile_compute(ir, entry)?;
        let KernelMeta::AgxLaunch { resource_count, uniform_bytes, workgroup,
            shared_bytes: 0, scratch_bytes: 0, .. } = native.meta else {
            return Err("unsupported Apple9 launch metadata".into())
        };
        let count = usize::from(resource_count);
        if count != layout.buffers.len() + usize::from(uniform_bytes != 0)
            || layout.param_binding_size != uniform_bytes || workgroup != layout.workgroup
            || layout.param_binding != (uniform_bytes != 0).then_some(count as u32) {
            return Err("inconsistent Apple9 root layout".into())
        }
        validate_apple9_compute_stage(&native.code, count)?;
        let program = Apple9Program { bytes: native.code.to_vec(), publication_count: 0 };
        let native = Rc::new(D::kernel(program, count)?);
        let mut spans = Vec::with_capacity(layout.buffers.len());
        for buffer in &layout.buffers {
            let slot = layout.slot(buffer.name).ok_or("missing Apple9 buffer slot")?;
            let ty = ir.globals[buffer.global as usize].ty;
            spans.push(Span { min_bytes: ir_layout(ir, ty).0 as usize, array: slot.runtime_array_layout(ir) });
        }
        let handle = pool.issue_kernel().map_err(|e| format!("kernel handle: {e:?}"))?;
        self.compiled.insert(handle.id(), Kernel { native, layout, spans });
        self.handles.insert(key, handle.clone());
        Ok(handle)
    }

    pub fn get(&self, handle: &KernelHandle) -> AccelResult<&Kernel<K>> {
        self.compiled.get(&handle.id()).ok_or(AccelError::InvalidResource)
    }
}

pub(crate) struct Bindings<'a> {
    pub buffers: Vec<(&'a BufferHandle, bool)>,
    pub params: Vec<u8>,
}

impl<K> Kernel<K> {
    /// Check declared spans. As with the ISA backend, the kernel author must
    /// bound data-dependent indices and keep synthesized byte indices in u32.
    pub fn bind<'a>(&self, launch: Launch, args: &'a [(Arc<str>, KernelArg)]) -> AccelResult<Bindings<'a>> {
        if launch.block != self.layout.workgroup || launch.shared_mem != 0 {
            return Err(AccelError::Unsupported(UnsupportedReason::Launch))
        }
        global(launch)?;
        let slots = &self.layout.slots;
        if args.len() != slots.len() { return Err(AccelError::InvalidLayout) }
        let mut ordered = vec![None; slots.len()];
        for (name, arg) in args {
            let id = LiveId::from_str(name);
            let i = slots.iter().position(|s| s.name == id).ok_or(AccelError::InvalidLayout)?;
            if ordered[i].replace(arg).is_some() { return Err(AccelError::InvalidLayout) }
        }
        let mut params = vec![0; self.layout.param_binding_size as usize];
        let mut buffers = Vec::with_capacity(self.spans.len());
        for (slot, arg) in slots.iter().zip(ordered) {
            let arg = arg.ok_or(AccelError::InvalidLayout)?;
            let at = slot.offset as usize;
            match slot.kind {
                ComputeSlotKind::Buffer { writable } => {
                    let KernelArg::Buffer(handle, offset) = arg else { return Err(AccelError::InvalidLayout) };
                    // The HAL embeds a lease base in the launch stub. A byte
                    // offset in the parameter block cannot rebase that root.
                    if *offset != 0 { return Err(AccelError::Unsupported(UnsupportedReason::Layout)) }
                    let index = buffers.len();
                    let b = &self.layout.buffers[index];
                    let span = &self.spans[index];
                    let info = handle.info();
                    if b.index as usize != index || b.name != slot.name || info.bytes < span.min_bytes
                        || info.alignment < b.alignment as usize || !info.bytes.is_multiple_of(b.alignment as usize) {
                        return Err(AccelError::InvalidLayout)
                    }
                    if let Some(off) = slot.length_offset {
                        let (start, stride) = span.array.ok_or(AccelError::InvalidLayout)?;
                        let length = (info.bytes - start as usize) / stride as usize;
                        let n = u32::try_from(length).map_err(|_| AccelError::Overflow)?;
                        params[off as usize..off as usize + 4].copy_from_slice(&n.to_le_bytes());
                    }
                    buffers.push((handle, writable));
                }
                ComputeSlotKind::Param { scalar, lanes: 1 } => {
                    let dst = &mut params[at..at + slot.size as usize];
                    match (scalar, arg) {
                        (IrScalar::U32, KernelArg::U32(x)) => dst.copy_from_slice(&x.to_le_bytes()),
                        (IrScalar::I32, KernelArg::I32(x)) => dst.copy_from_slice(&x.to_le_bytes()),
                        (IrScalar::F32, KernelArg::F32(x)) => dst.copy_from_slice(&x.to_le_bytes()),
                        (IrScalar::U64, KernelArg::U64(x)) => dst.copy_from_slice(&x.to_le_bytes()),
                        (IrScalar::I64, KernelArg::I64(x)) => dst.copy_from_slice(&x.to_le_bytes()),
                        _ => return Err(AccelError::InvalidLayout),
                    }
                }
                _ => return Err(AccelError::Unsupported(UnsupportedReason::Layout)),
            }
        }
        Ok(Bindings { buffers, params })
    }

    pub fn addresses(&self, params: &mut [u8], addresses: impl Iterator<Item = u64>) {
        if params.is_empty() { return }
        for (binding, va) in self.layout.buffers.iter().zip(addresses) {
            let start = binding.offset as usize;
            params[start..start + 8].copy_from_slice(&va.to_le_bytes());
        }
    }
}
