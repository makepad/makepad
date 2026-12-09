#![forbid(unsafe_code)]

//! Where a pipeline's resources bind. A WebGL program or a linked WGSL program is reflected
//! into the HAL binding table its emitted shader declares (uniform block slots, storage buffer
//! indices, texture and sampler slots) and into a layout naming, for every HAL slot, the
//! `(group, binding)` resource a draw or dispatch binds there.

use makepad_hal::buffers::{CmdWriter, Wire};
use makepad_hal::types::{
    format as hal_fmt, pipeline_binding, ComputeDesc, ComputeSamplerDesc, PipelineDesc, Range,
    SampledImageBinding, StorageBinding, StorageImageBinding,
};
use makepad_shader::shader_ir::{IrBuiltinIo, IrGlobalKind, IrIo, IrIoBinding, IrModule, IrStage};
use makepad_shader::shader_ir_compute::{ComputeSlotKind, ComputeTarget, StorageTextureFormat};
use makepad_web_gpu_shader::emit::kernel_layout;
use makepad_web_gpu_shader::{
    compile_wgsl_compute_program, compile_wgsl_render_program, render_slots, CompiledShaderBlob,
    CompiledWebGlProgram, ShaderCompileLimits, ShaderTargetDialect, WgslResourceKind,
    WgslResourceLayout, WgslStageSource,
};
use makepad_web_types::{GpuComputePipelineDesc, GpuError, GpuRenderPipelineDesc};

use crate::vertex_repack::words_to_le_bytes;

/// A resource's `(group, binding)`. WebGL bindings use group 0 with the uniform block's
/// `ubo_slot` or the sampler unit's slot as the binding.
pub type BindKey = (u32, u32);

/// HAL uniform buffers a draw binds (`Draw.ubufs` then `DrawExt.ubufs_extra`).
pub const MAX_DRAW_UBOS: usize = 8;

/// The resources of a render pipeline in HAL slot order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RenderBindLayout {
    /// Uniform buffer `i` of a draw (`bindings[BUFFERS + i]`).
    pub ubos: Vec<BindKey>,
    /// The bytes uniform buffer `i` must bind at least: its block's size.
    pub ubo_min: Vec<u64>,
    /// Storage buffer `i` of a draw (pipeline `StorageBinding` `i`) and the `MpWgpuBounds`
    /// word its bound size goes in.
    pub storage: Vec<(BindKey, Option<u32>)>,
    /// Whether the shader writes storage buffer `i` (a fragment `read_write` buffer).
    pub storage_writable: Vec<bool>,
    /// Texture `i` of a draw.
    pub textures: Vec<BindKey>,
    /// Sampler slot `i` of a draw; `None` for a slot no sampler uses.
    pub samplers: Vec<Option<BindKey>>,
    /// Words of the hidden `MpWgpuBounds` block sent as the draw's inline uniforms (slot 0).
    pub bounds_words: u32,
    /// WebGPU: every resource the shader declares must be bound. WebGL binds what is bound.
    pub strict: bool,
    /// The vertex stage reads its vertex / instance index: a draw's first vertex / instance
    /// must reach it (see `HalSession::prepare_render_pass_draws`).
    pub vertex_index: bool,
    pub instance_index: bool,
}

/// Whether the vertex entry of `ir` reads `(vertex_index, instance_index)`.
fn vertex_builtins(ir: &IrModule) -> (bool, bool) {
    let inputs = ir.functions.iter().filter_map(|f| f.entry.as_ref()).filter(|e| e.stage == IrStage::Vertex);
    let reads = |b: IrBuiltinIo| inputs.clone().any(|e| e.inputs.iter().any(|io| io.binding == IrIoBinding::Builtin(b)));
    (reads(IrBuiltinIo::VertexIndex), reads(IrBuiltinIo::InstanceIndex))
}

/// One buffer of a compute dispatch: the resource bound there, whether the kernel writes
/// it, and where in the params block its bound word count goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ComputeBufferSlot {
    pub key: BindKey,
    pub writable: bool,
    pub words_offset: Option<u32>,
}

/// The resources of a WGSL compute pipeline in HAL dispatch order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ComputeBindLayout {
    pub buffers: Vec<ComputeBufferSlot>,
    pub storage_textures: Vec<BindKey>,
    pub sampled: Vec<BindKey>,
    pub samplers: Vec<BindKey>,
}

/// A render program's code, binding table, storage records and layout.
pub struct ProgramBinds {
    pub code: Vec<u8>,
    pub bindings: Vec<u32>,
    pub storage: Vec<StorageBinding>,
    pub layout: RenderBindLayout,
}

/// A compute program's pipeline blob, descriptor and layout.
pub struct ComputeProgram {
    pub blob: Vec<u8>,
    pub compute_desc: ComputeDesc,
    pub layout: ComputeBindLayout,
}

pub fn blob_code(blob: &CompiledShaderBlob) -> Vec<u8> {
    match blob {
        CompiledShaderBlob::Text(s) => s.as_bytes().to_vec(),
        CompiledShaderBlob::SpirV(w) => words_to_le_bytes(w),
    }
}

/// Appends draw storage-buffer records to a render pipeline blob (keeping its render state).
pub fn with_storage(mut blob: Vec<u8>, storage: &[StorageBinding]) -> Vec<u8> {
    if storage.is_empty() {
        return blob;
    }
    let mut desc = PipelineDesc::read(&blob);
    let off = blob.len() as u32;
    for s in storage {
        s.write(&mut blob);
    }
    desc.storage_buffers = Range { off, len: blob.len() as u32 - off };
    let mut header = Vec::with_capacity(PipelineDesc::SIZE);
    desc.write(&mut header);
    blob[..header.len()].copy_from_slice(&header);
    blob
}

fn base_bindings() -> Vec<u32> {
    vec![pipeline_binding::NONE; pipeline_binding::BUFFERS]
}

fn too_many_ubos(n: usize, what: &str) -> GpuError {
    GpuError::Validation(format!(
        "{what} uses {n} uniform buffers; a draw binds at most {MAX_DRAW_UBOS}"
    ))
}

/// A WebGL program: `mp_webgl_uniforms` (the loose uniforms, sent inline) on the draw-call
/// slot, its uniform blocks on the buffer slots in reflection order, and one texture and
/// sampler per sampler unit slot.
pub fn webgl_program_binds(
    prog: &CompiledWebGlProgram,
    target: ShaderTargetDialect,
) -> Result<ProgramBinds, GpuError> {
    let slots = render_slots(&prog.ir, target);
    let blocks = &prog.reflection.uniform_blocks;
    if blocks.len() > MAX_DRAW_UBOS {
        return Err(too_many_ubos(blocks.len(), "WebGL program"));
    }
    let mut bindings = base_bindings();
    bindings[pipeline_binding::DRAW_CALL] =
        slots.ubos.first().map_or(pipeline_binding::NONE, |(_, s)| *s);
    bindings[pipeline_binding::TEXTURES] = slots.textures.len() as u32;
    let (vertex_index, instance_index) = vertex_builtins(&prog.ir);
    let mut layout = RenderBindLayout { vertex_index, instance_index, ..Default::default() };
    for (i, block) in blocks.iter().enumerate() {
        let slot = slots.ubos.get(i + 1).map_or(pipeline_binding::NONE, |(_, s)| *s);
        bindings.push(slot);
        layout.ubos.push((0, block.ubo_slot));
        layout.ubo_min.push(u64::from(block.byte_size));
    }
    // Each sampler unit lowers to a texture and a sampler global, made in pairs.
    layout.textures = slots.samplers.iter().map(|(_, s)| (0, *s)).collect();
    layout.samplers = vec![None; slots.sampler_count() as usize];
    for (_, s) in &slots.samplers {
        layout.samplers[*s as usize] = Some((0, *s));
    }
    Ok(ProgramBinds { code: blob_code(&prog.blob), bindings, storage: Vec::new(), layout })
}

fn key_of(layout: &WgslResourceLayout, global: u32) -> Result<BindKey, GpuError> {
    layout
        .binding_of(global)
        .map(|r| (r.group, r.binding))
        .ok_or_else(|| GpuError::ShaderCompile(format!("WGSL resource global {global} has no binding")))
}

fn stage<'a>(source: &'a str, entry: &'a str, overrides: &'a [(String, f64)]) -> WgslStageSource<'a> {
    WgslStageSource { source, entry: Some(entry).filter(|e| !e.is_empty()), overrides }
}

/// A WebGPU render pipeline's WGSL stages, linked from the vertex module and the fragment
/// module (`fragment_source`, the vertex module's when `None`).
pub fn wgsl_render_binds(
    vertex_source: &str,
    fragment_source: Option<&str>,
    desc: &GpuRenderPipelineDesc,
    target: ShaderTargetDialect,
    limits: &ShaderCompileLimits,
) -> Result<ProgramBinds, GpuError> {
    let vs = stage(vertex_source, &desc.vertex_entry, &desc.vertex_constants);
    let fs = desc.fragment_entry.as_deref().map(|entry| {
        stage(fragment_source.unwrap_or(vertex_source), entry, &desc.fragment_constants)
    });
    let prog = compile_wgsl_render_program(vs, fs, target, limits)?;
    // WebGPU: each vertex input needs an attribute at its location (component defaults fill a
    // present attribute's missing components, never a missing attribute).
    let vertex_inputs = prog.ir.functions.iter().filter_map(|f| f.entry.as_ref()).filter(|e| e.stage == IrStage::Vertex);
    for io in vertex_inputs.flat_map(|e| e.inputs.iter()) {
        if let IrIoBinding::Location(loc) = io.binding {
            if !desc.vertex_buffers.iter().any(|b| b.attributes.iter().any(|a| a.shader_location == loc)) {
                return Err(GpuError::Validation(format!("vertex input @location({loc}) has no vertex attribute")));
            }
        }
    }
    let slots = render_slots(&prog.ir, target);
    let mut bindings = base_bindings();
    let (vertex_index, instance_index) = vertex_builtins(&prog.ir);
    let mut layout = RenderBindLayout { strict: true, vertex_index, instance_index, ..Default::default() };
    for (g, slot) in &slots.ubos {
        if Some(*g) == prog.layout.bounds_global {
            bindings[pipeline_binding::DRAW_CALL] = *slot;
            continue;
        }
        bindings.push(*slot);
        let key = key_of(&prog.layout, *g)?;
        let min = prog.layout.resources.iter().filter(|r| (r.group, r.binding) == key).map(|r| r.min_size).max();
        layout.ubos.push(key);
        layout.ubo_min.push(min.unwrap_or(0));
    }
    if layout.ubos.len() > MAX_DRAW_UBOS {
        return Err(too_many_ubos(layout.ubos.len(), "WGSL render pipeline"));
    }
    let mut storage = Vec::with_capacity(slots.storage.len());
    for (g, index) in &slots.storage {
        let res = prog.layout.binding_of(*g);
        let key = key_of(&prog.layout, *g)?;
        let writable = prog.ir.globals[*g as usize].kind == IrGlobalKind::Io(IrIo::Storage(true));
        layout.storage.push((key, res.and_then(|r| r.words_field)));
        layout.storage_writable.push(writable);
        storage.push(StorageBinding { index: *index, offset: 0, writable: writable as u32 });
    }
    layout.bounds_words = layout.storage.iter().filter(|(_, f)| f.is_some()).count() as u32;
    for g in &slots.textures {
        layout.textures.push(key_of(&prog.layout, *g)?);
    }
    bindings[pipeline_binding::TEXTURES] = layout.textures.len() as u32;
    layout.samplers = vec![None; slots.sampler_count() as usize];
    for (g, s) in &slots.samplers {
        layout.samplers[*s as usize] = Some(key_of(&prog.layout, *g)?);
    }
    Ok(ProgramBinds { code: blob_code(&prog.blob), bindings, storage, layout })
}

fn compute_target(target: ShaderTargetDialect) -> Result<ComputeTarget, GpuError> {
    match target {
        ShaderTargetDialect::Msl => Ok(ComputeTarget::Msl),
        ShaderTargetDialect::Hlsl => Ok(ComputeTarget::Hlsl),
        ShaderTargetDialect::SpirV => Ok(ComputeTarget::Spirv),
        ShaderTargetDialect::GlslEs300 => Err(GpuError::Validation(
            "compute pipelines are not supported on GLSL ES 3.00".into(),
        )),
    }
}

fn storage_format(f: StorageTextureFormat) -> u32 {
    use StorageTextureFormat as F;
    match f {
        F::R16f => hal_fmt::R16F,
        F::R8unorm => hal_fmt::R8,
        F::R32f => hal_fmt::R32F,
        F::R32uint => hal_fmt::R32UINT,
        F::R32sint => hal_fmt::R32SINT,
        F::Rg32f => hal_fmt::RG32F,
        F::Rgba8unorm => hal_fmt::RGBA8,
        F::Bgra8unorm => hal_fmt::BGRA8,
        F::Rgba16f => hal_fmt::RGBA16F,
        F::Rgba32f => hal_fmt::RGBA32F,
        F::Rgba32uint => hal_fmt::RGBA32UINT,
        F::Rgba32sint => hal_fmt::RGBA32SINT,
    }
}

/// A WebGPU compute pipeline: its entry point compiled with its overrides, the kernel layout
/// of the target (buffers, storage and sampled textures, samplers, params) and the
/// `(group, binding)` of every slot, with each buffer's word-count param.
pub fn wgsl_compute_program(
    source: &str,
    desc: &GpuComputePipelineDesc,
    target: ShaderTargetDialect,
    limits: &ShaderCompileLimits,
) -> Result<ComputeProgram, GpuError> {
    let ct = compute_target(target)?;
    let prog = compile_wgsl_compute_program(stage(source, &desc.entry_point, &desc.constants), target, limits)?;
    let l = kernel_layout(&prog.ir, ct)?;
    let mut layout = ComputeBindLayout::default();
    for b in &l.buffers {
        let res = prog.layout.binding_of(b.global);
        let words_offset = res.and_then(|r| r.words_global).and_then(|wg| {
            l.slots
                .iter()
                .find(|s| s.global == wg && matches!(s.kind, ComputeSlotKind::Param { .. }))
                .map(|s| s.offset)
        });
        layout.buffers.push(ComputeBufferSlot {
            key: key_of(&prog.layout, b.global)?,
            writable: b.writable,
            words_offset,
        });
    }
    for t in &l.storage_textures {
        layout.storage_textures.push(key_of(&prog.layout, t.global)?);
    }
    for t in &l.textures {
        layout.sampled.push(key_of(&prog.layout, t.global)?);
    }
    layout.samplers = prog
        .layout
        .resources
        .iter()
        .filter(|r| matches!(r.kind, WgslResourceKind::Sampler { .. }))
        .map(|r| (r.group, r.binding))
        .collect();
    let buffers: Vec<StorageBinding> = l
        .buffers
        .iter()
        .map(|b| StorageBinding { index: b.index, offset: b.offset, writable: b.writable as u32 })
        .collect();
    let textures: Vec<StorageImageBinding> = l
        .storage_textures
        .iter()
        .map(|t| StorageImageBinding { index: t.index, format: storage_format(t.format) })
        .collect();
    let sampled: Vec<SampledImageBinding> =
        l.textures.iter().map(|t| SampledImageBinding { index: t.index }).collect();
    let samplers: Vec<ComputeSamplerDesc> = l
        .samplers
        .iter()
        .map(|s| ComputeSamplerDesc { filter: s.filter, address: s.address })
        .collect();
    let compute_desc = ComputeDesc {
        push_size: l.push_size,
        param_binding: l.param_binding.unwrap_or(u32::MAX),
        param_binding_size: l.param_binding_size,
        group_count_offset: l.group_count_offset.unwrap_or(u32::MAX),
        workgroup: [l.workgroup[0].max(1), l.workgroup[1].max(1), l.workgroup[2].max(1)],
        precise_math: l.precise_math as u32,
        ..Default::default()
    };
    let blob = CmdWriter::compute_pipeline_blob_sampled(
        PipelineDesc::default(),
        &blob_code(&prog.blob),
        compute_desc,
        &buffers,
        &textures,
        &sampled,
        &samplers,
    );
    Ok(ComputeProgram { blob, compute_desc, layout })
}
