//! Translate source descriptor numbers and push offsets once, at pipeline creation.

use super::*;
use makepad_shader::shader_backend::ShaderBackend;
use makepad_shader::shader_ir::{ir_layout, ir_uniform_layout, IrGlobalKind, IrIo, IrStage, IrTy, TyId};
use makepad_shader::shader_ir_compute::{ComputeSlotKind, MAX_BLOCK_PARAMS};
use makepad_shader::shader_ir_draw::{MergedDrawIr, SassUniform};
use makepad_shader::shader_output::TextureType;
use makepad_shader::spirv_read::{spirv_to_ir, SpirvModule};
use slab::Slab;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DescriptorType {
    StorageBuffer,
    UniformBuffer,
    StorageBufferDynamic,
    UniformBufferDynamic,
    CombinedImageSampler,
    SampledImage,
    Sampler,
}

impl DescriptorType {
    pub(super) fn dynamic(self) -> bool {
        matches!(self, Self::StorageBufferDynamic | Self::UniformBufferDynamic)
    }

    pub(super) fn buffer_usage(self) -> Result<BufferUsage, GpuError> {
        match self {
            Self::StorageBuffer | Self::StorageBufferDynamic => Ok(BufferUsage::STORAGE),
            Self::UniformBuffer | Self::UniformBufferDynamic => Ok(BufferUsage::UNIFORM),
            Self::CombinedImageSampler | Self::SampledImage | Self::Sampler => Err(GpuError::Unsupported),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DescriptorBinding {
    pub binding: u32,
    pub ty: DescriptorType,
}

/// Dense in binding order, even for sparse guest binding numbers.
pub(super) struct DescriptorSetLayout {
    pub bindings: Vec<DescriptorBinding>,
}

impl DescriptorSetLayout {
    pub fn index(&self, binding: u32) -> Result<usize, GpuError> {
        self.bindings.binary_search_by_key(&binding, |b| b.binding).map_err(|_| GpuError::InvalidHandle)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PushRange {
    pub offset: u32,
    pub size: u32,
}

impl PushRange {
    pub(super) fn check(&self, off: u32, len: u32) -> Result<(), GpuError> {
        let start = off.checked_sub(self.offset).ok_or(GpuError::OutOfBounds)?;
        check_range(start.into(), len.into(), self.size.into())
    }
}

pub(super) struct PipelineLayout {
    pub sets: Vec<Handle>,
    pub push: Option<PushRange>,
}

impl PipelineLayout {
    fn binding(&self, sets: &Slab<DescriptorSetLayout>, set: usize, binding: u32)
        -> Result<(usize, DescriptorType), GpuError> {
        let layout = sets.get(*self.sets.get(set).ok_or(GpuError::InvalidHandle)?)?;
        let index = layout.index(binding)?;
        Ok((index, layout.bindings[index].ty))
    }
}

pub(super) struct ShaderModule {
    pub words: Arc<[u32]>,
    pub parsed: Arc<SpirvModule>,
}

/// The map hashes the contents and compares the full key on collisions. The
/// last module handle releases the cache entry, including the guest words.
#[derive(Default)]
pub(super) struct ShaderCache {
    modules: HashMap<Arc<[u32]>, Arc<SpirvModule>>,
    pub pool: Option<ShaderPool>,
}

impl ShaderCache {
    /// Only pure compiler inputs cross this boundary. The worker starts a
    /// compile with an idle timeline, so no deadline depends on the pool.
    pub fn compile<T: Send + 'static>(&self, work: impl FnOnce() -> Result<T, String> + Send + 'static)
        -> Result<T, GpuError> {
        let Some(pool) = &self.pool else { return work().map_err(GpuError::ShaderError) };
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        let job = Box::new(move || { let _ = send.try_send(work()); });
        if let Err(job) = pool(job) { job(); }
        receive.recv().map_err(|_| GpuError::ShaderError("shader job disconnected".into()))?
            .map_err(GpuError::ShaderError)
    }

    pub fn parse(&mut self, words: &[u32]) -> Result<ShaderModule, GpuError> {
        if let Some((key, module)) = self.modules.get_key_value(words) {
            return Ok(ShaderModule { words: key.clone(), parsed: module.clone() })
        }
        let words: Arc<[u32]> = Arc::from(words);
        let input = words.clone();
        let parsed = Arc::new(self.compile(move || spirv_to_ir(&input).map_err(|e| e.to_string()))?);
        let mut names = HashSet::new();
        for entry in &parsed.entries {
            if entry.name.is_empty() || !names.insert((entry.stage as u8, &entry.name)) {
                return Err(GpuError::ShaderError("empty or duplicate entry name".into()))
            }
        }
        self.modules.insert(words.clone(), parsed.clone());
        Ok(ShaderModule { words, parsed })
    }

    pub fn release(&mut self, module: ShaderModule) {
        if Arc::strong_count(&module.words) == 2 {
            self.modules.remove(&module.words);
        }
    }
}

impl ShaderModule {
    pub fn entry(&self, stage: IrStage, name: &str) -> Result<FuncId, GpuError> {
        self.parsed.entries.iter().find(|e| e.stage == stage && e.name == name).map(|e| e.func)
            .ok_or_else(|| GpuError::ShaderError(format!("missing {stage:?} entry").to_ascii_lowercase()))
    }

    pub fn compute_entry(&self, name: &str, caps: &GpuCaps) -> Result<FuncId, GpuError> {
        let entry = self.entry(IrStage::Compute, name)?;
        let ir = &self.parsed.ir;
        let threads = ir.workgroup.into_iter().try_fold(1u32, u32::checked_mul).ok_or(GpuError::OutOfBounds)?;
        if threads == 0 || threads > caps.max_invocations
            || ir.workgroup.iter().zip(caps.max_workgroup).any(|(&n, max)| n > max) {
            return Err(GpuError::OutOfBounds)
        }

        // Check shared sizes before invoking native layout and code generation.
        // The reader has checked each individual array, but their aligned sum can overflow.
        let mut shared = 0u32;
        for g in &ir.globals {
            if g.kind != IrGlobalKind::Io(IrIo::Workgroup) { continue }
            let elem = match *ir.get(g.ty) {
                IrTy::Array(_, 0) => return Err(GpuError::Unsupported),
                IrTy::Array(elem, _) => elem,
                _ => g.ty,
            };
            if !matches!(ir.get(elem), IrTy::Scalar(_) | IrTy::Vec(..) | IrTy::Mat(..)) {
                return Err(GpuError::Unsupported)
            }
            let (size, align) = ir_layout(ir, g.ty);
            shared = shared.checked_next_multiple_of(align).and_then(|off| off.checked_add(size))
                .ok_or(GpuError::OutOfBounds)?;
            if shared > caps.max_shared_bytes { return Err(GpuError::OutOfBounds) }
        }
        Ok(entry)
    }
}

#[derive(Debug)]
pub(super) struct BufferSlot {
    pub set: usize,
    pub binding: u32,
    pub index: usize,
    pub param_off: usize,
    pub alignment: u64,
    pub writable: bool,
    pub length: Option<LengthSlot>,
}

#[derive(Debug)]
pub(super) struct LengthSlot {
    pub param_off: usize,
    pub array_byte_offset: u32,
    pub elem_stride: u32,
}

#[derive(Debug)]
pub(super) struct ParamCopy {
    pub vk_off: usize,
    pub len: usize,
    pub param_off: usize,
}

pub(super) struct UniformSlot {
    pub set: usize,
    pub index: usize,
    pub copies: Vec<ParamCopy>,
}

#[derive(Clone, Copy)]
pub(super) enum DrawSampler {
    Combined,
    Separate { set: usize, index: usize },
    SizeOnly,
}

pub(super) struct TextureSlot {
    pub set: usize,
    pub index: usize,
    pub sampler: DrawSampler,
    pub handle_cbuf_off: u32,
    pub size_cbuf_off: Option<u32>,
}

/// Draw uniforms are inline values. Each stage has its own global IDs and
/// bank offsets, even for a descriptor or push block used by both stages.
pub(super) struct DrawBindPlan {
    pub slots: Vec<UniformSlot>,
    pub textures: Vec<TextureSlot>,
    pub push: Vec<ParamCopy>,
    pub param_size: usize,
    pub record_bytes: [u32; 2],
}

impl DrawBindPlan {
    pub fn build(link: &MergedDrawIr, info: &SassDrawInfo, vs: &SpirvModule, fs: &SpirvModule,
        pipeline: &PipelineLayout, sets: &Slab<DescriptorSetLayout>, caps: &GpuCaps) -> Result<Self, GpuError> {
        if info.fs_out.iter().any(|lane| lane.addr >= 16) {
            return Err(GpuError::Unsupported)
        }
        if info.cbuf0_bytes > caps.max_draw_bytes { return Err(GpuError::OutOfBounds) }
        // An array of empty records could take unbounded work to lay out
        // while contributing zero words to the bank size checked above.
        if link.ir.structs.iter().any(|s| s.fields.is_empty()) {
            let mut seen = HashSet::new();
            let mut pending: Vec<_> = info.uniforms.iter().map(|u| link.ir.globals[u.global as usize].ty).collect();
            while let Some(ty) = pending.pop() {
                if !seen.insert(ty) { continue }
                match *link.ir.get(ty) {
                    IrTy::Array(elem, _) => pending.push(elem),
                    IrTy::Struct(s) => {
                        let fields = &link.ir.structs[s as usize].fields;
                        if fields.is_empty() { return Err(GpuError::Unsupported) }
                        pending.extend(fields.iter().map(|f| f.ty));
                    }
                    _ => {}
                }
            }
        }
        let mut plan = Self {
            slots: Vec::new(), textures: Vec::with_capacity(info.textures.len()),
            push: Vec::new(), param_size: info.cbuf0_bytes as usize,
            record_bytes: [info.geometry_words as u32 * 4, info.instance_words as u32 * 4],
        };
        let mut uniforms = vec![None; link.ir.globals.len()];
        for u in &info.uniforms { uniforms[u.global as usize] = Some(u); }
        // SPIR-V keeps original descriptor numbers, but linking remaps both
        // global IDs and sampler slots. An OpSampledImage can combine inputs
        // from different sets, independently in the two shader stages.
        let mut images = HashMap::new();
        let mut samplers = HashMap::new();
        for (module, globals) in [(vs, &link.vs_globals), (fs, &link.fs_globals)] {
            let mut take = |g: u32| uniforms[globals[g as usize] as usize].take();
            for resource in &module.reflection.resources {
                let id = globals[resource.global as usize];
                let global = &link.ir.globals[id as usize];
                let key = (resource.set as usize, resource.binding, resource.combined);
                match global.kind {
                    IrGlobalKind::Io(IrIo::Texture(TextureType::Texture2d)) if !resource.integer_texels => {
                        images.insert(id, key);
                        continue
                    }
                    IrGlobalKind::Sampler(slot) if matches!(link.ir.get(global.ty), IrTy::Sampler(false)) => {
                        if samplers.insert(slot, key).is_some() { return Err(GpuError::Unsupported) }
                        continue
                    }
                    _ => {}
                }
                let Some(u) = take(resource.global) else { continue };
                let global = &module.ir.globals[resource.global as usize];
                if global.kind != IrGlobalKind::Io(IrIo::UniformBuffer) { return Err(GpuError::Unsupported) }
                let set = resource.set as usize;
                let (index, ty) = pipeline.binding(sets, set, resource.binding)?;
                if ty.buffer_usage()? != BufferUsage::UNIFORM { return Err(GpuError::Unsupported) }
                let copies = uniform_copies(&module.ir, global.ty, u, 0)?;
                plan.slots.push(UniformSlot { set, index, copies });
            }
            // A retained block includes any explicit leading padding. Its
            // range must start at zero. Split globals carry individual offsets.
            let block = module.reflection.push_constant.map(|(g, size)| (g, 0, size));
            let members = module.reflection.push_members.iter().map(|m| (m.global, m.vk_offset, m.size));
            for (g, base, size) in block.into_iter().chain(members) {
                let Some(u) = take(g) else { continue };
                let global = &module.ir.globals[g as usize];
                if !matches!(global.kind, IrGlobalKind::Io(IrIo::UniformBuffer | IrIo::Uniform)) {
                    return Err(GpuError::Unsupported)
                }
                let push = pipeline.push.ok_or(GpuError::OutOfBounds)?;
                let copies = uniform_copies(&module.ir, global.ty, u, base)?;
                for copy in &copies {
                    check_range((copy.vk_off - base as usize) as u64, copy.len as u64, size.into())?;
                    push.check(copy.vk_off as u32, copy.len as u32)?;
                }
                plan.push.extend(copies);
            }
        }
        if uniforms.iter().any(Option::is_some) { return Err(GpuError::Unsupported) }
        for texture in &info.textures {
            let &(set, binding, combined) = images.get(&texture.global).ok_or(GpuError::Unsupported)?;
            let (index, ty) = pipeline.binding(sets, set, binding)?;
            let sampler = match (combined, ty, texture.sampler) {
                (true, DescriptorType::CombinedImageSampler, slot) => {
                    if slot.is_some_and(|s| samplers.get(&s) != Some(&(set, binding, true))) {
                        return Err(GpuError::Unsupported)
                    }
                    DrawSampler::Combined
                }
                (false, DescriptorType::SampledImage, Some(slot)) => {
                    let &(set, binding, false) = samplers.get(&slot).ok_or(GpuError::Unsupported)?
                        else { return Err(GpuError::Unsupported) };
                    let (index, ty) = pipeline.binding(sets, set, binding)?;
                    if ty != DescriptorType::Sampler { return Err(GpuError::Unsupported) }
                    DrawSampler::Separate { set, index }
                }
                (false, DescriptorType::SampledImage, None) => DrawSampler::SizeOnly,
                _ => return Err(GpuError::Unsupported),
            };
            plan.textures.push(TextureSlot { set, index, sampler, handle_cbuf_off: texture.offset, size_cbuf_off: None });
        }
        for &(index, offset) in &info.tex_sizes {
            let slot = plan.textures.get_mut(index as usize).ok_or(GpuError::OutOfBounds)?;
            slot.size_cbuf_off = Some(offset);
        }
        Ok(plan)
    }
}

/// The reader validates the host-shareable layout. The stage bridge only
/// admits fixed-size 32-bit uniforms. Group consecutive lanes so tightly
/// packed vectors and arrays require just one copy.
fn uniform_copies(ir: &IrModule, ty: TyId, uniform: &SassUniform, base: u32) -> Result<Vec<ParamCopy>, GpuError> {
    let layout = ir_uniform_layout(ir, ty, ShaderBackend::Wgsl);
    if layout.lanes.len() != uniform.words as usize { return Err(GpuError::Unsupported) }
    let mut copies: Vec<ParamCopy> = Vec::new();
    for (i, lane) in layout.lanes.into_iter().enumerate() {
        let vk_off = (base as usize).checked_add(lane * 4).ok_or(GpuError::OutOfBounds)?;
        if let Some(copy) = copies.last_mut().filter(|c| c.vk_off + c.len == vk_off) {
            copy.len += 4;
        } else {
            copies.push(ParamCopy { vk_off, param_off: uniform.offset as usize + i * 4, len: 4 });
        }
    }
    Ok(copies)
}

/// The native parameter ABI for one pipeline. Dispatch only indexes dense arrays.
#[derive(Debug)]
pub struct BindPlan {
    pub(super) slots: Vec<BufferSlot>,
    pub(super) push: Vec<ParamCopy>,
    pub param_size: usize,
}

impl BindPlan {
    pub fn buffer_offset(&self, set: u32, binding: u32) -> Option<usize> {
        self.slots.iter().find(|s| s.set == set as usize && s.binding == binding).map(|s| s.param_off)
    }

    pub(super) fn build(module: &SpirvModule, layout: &ComputeLayout, pipeline: &PipelineLayout,
        sets: &Slab<DescriptorSetLayout>, caps: &GpuCaps) -> Result<Self, GpuError> {
        let ir = &module.ir;
        if layout.workgroup != ir.workgroup
            || layout.shared_bytes.max(layout.dynamic_shared_bytes) > caps.max_shared_bytes
            || layout.push_size > MAX_BLOCK_PARAMS {
            return Err(GpuError::OutOfBounds)
        }
        if !layout.textures.is_empty() || !layout.storage_textures.is_empty() || !layout.samplers.is_empty()
            || module.reflection.push_constant.is_some() {
            return Err(GpuError::Unsupported)
        }
        let mut plan = Self { slots: Vec::new(), push: Vec::new(), param_size: layout.push_size as usize };
        let mut by_global = vec![None; ir.globals.len()];
        let mut alignments = vec![1u64; ir.globals.len()];
        for buffer in &layout.buffers {
            let align = alignments.get_mut(buffer.global as usize).ok_or(GpuError::InvalidHandle)?;
            *align = buffer.alignment.into();
        }
        let mut occupied = vec![false; plan.param_size];
        let mut reserve = |offset: u32, size: u32| {
            check_range(offset.into(), size.into(), layout.push_size.into())?;
            let bytes = &mut occupied[offset as usize..(offset + size) as usize];
            if bytes.contains(&true) { return Err(GpuError::Unsupported) }
            bytes.fill(true);
            Ok(())
        };
        for slot in &layout.slots {
            let at = by_global.get_mut(slot.global as usize).ok_or(GpuError::InvalidHandle)?;
            if at.replace(slot).is_some() { return Err(GpuError::Unsupported) }
            reserve(slot.offset, slot.size)?;
            if let Some(offset) = slot.length_offset {
                if !matches!(slot.kind, ComputeSlotKind::Buffer { .. }) { return Err(GpuError::Unsupported) }
                check_alignment(offset.into(), 4)?;
                reserve(offset, 4)?;
            }
        }

        // IR binding numbers may have been renumbered across sets. Only GlobalId
        // identifies the same resource in both reflection and the compiled ABI.
        for resource in &module.reflection.resources {
            let global = resource.global as usize;
            let slot = by_global.get_mut(global).and_then(Option::take).ok_or(GpuError::Unsupported)?;
            if !matches!(slot.kind, ComputeSlotKind::Buffer { writable } if writable == resource.writable) || slot.size != 8 {
                return Err(GpuError::Unsupported)
            }
            check_alignment(slot.offset.into(), 8)?;
            let set = resource.set as usize;
            let (index, ty) = pipeline.binding(sets, set, resource.binding)?;
            let expected = match ir.globals[global].kind {
                IrGlobalKind::Io(IrIo::Storage(_)) => BufferUsage::STORAGE,
                IrGlobalKind::Io(IrIo::UniformBuffer) => BufferUsage::UNIFORM,
                _ => return Err(GpuError::Unsupported),
            };
            if ty.buffer_usage()? != expected { return Err(GpuError::Unsupported) }
            let length = if let Some(offset) = slot.length_offset {
                let (array_byte_offset, elem_stride) = slot.runtime_array_layout(ir)
                    .filter(|&(_, stride)| stride != 0).ok_or(GpuError::Unsupported)?;
                Some(LengthSlot { param_off: offset as usize, array_byte_offset, elem_stride })
            } else { None };
            plan.slots.push(BufferSlot {
                set, binding: resource.binding, index, param_off: slot.offset as usize,
                alignment: alignments[global], writable: resource.writable, length,
            });
        }

        // Vulkan member offsets can have gaps independent of native alignment.
        // Guest push bytes may only supply values, never device addresses.
        for member in &module.reflection.push_members {
            let global = member.global as usize;
            let slot = by_global.get_mut(global).and_then(Option::take).ok_or(GpuError::Unsupported)?;
            if ir.globals[global].kind != IrGlobalKind::Io(IrIo::Uniform)
                || !matches!(slot.kind, ComputeSlotKind::Param { .. }) || slot.size != member.size {
                return Err(GpuError::Unsupported)
            }
            pipeline.push.ok_or(GpuError::OutOfBounds)?.check(member.vk_offset, member.size)?;
            plan.push.push(ParamCopy {
                vk_off: member.vk_offset as usize, len: member.size as usize, param_off: slot.offset as usize,
            });
        }
        if by_global.iter().any(Option::is_some) { return Err(GpuError::Unsupported) }
        Ok(plan)
    }
}
