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
use makepad_shader::shader_ir::{live_exprs, Builtin, ExprKind, GlobalId, IrBuiltinIo, IrField, IrGlobalKind, IrIo, IrIoBinding, IrModule, IrScalar, IrStage, IrTy, TY_U32};
use makepad_shader::shader_ir_compute::{ComputeSlotKind, ComputeTarget};
use makepad_shader::shader_output::TextureType;
use makepad_web_gpu_shader::emit::{depth_as_red, emit_program, kernel_layout, ShaderInterface};
pub use makepad_web_gpu_shader::wgsl_link::MAX_INTER_STAGE_SHADER_VARIABLES;
use makepad_web_gpu_shader::{
    link_wgsl_compute_program, link_wgsl_render_program, render_slots, shader_ident_id, CompiledShaderBlob,
    CompiledWebGlProgram, ShaderCompileLimits, ShaderTargetDialect, WgslResourceKind,
    WgslResourceLayout, WgslStageSource,
};
use makepad_web_types::{GpuBlendFactor, GpuColorWrite, GpuComputePipelineDesc, GpuError, GpuRenderPipelineDesc, GpuTextureFormat};

use crate::vertex_repack::{vertex_scalar, words_to_le_bytes};

/// A resource's `(group, binding)`. WebGL bindings use group 0 with the uniform block's
/// `ubo_slot` or the sampler unit's slot as the binding.
pub type BindKey = (u32, u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ViewCount { Levels, Layers }

/// HAL uniform buffers a draw binds (`Draw.ubufs` then `DrawExt.ubufs_extra`).
pub const MAX_DRAW_UBOS: usize = makepad_hal::pipeline_binding::MAX_CUSTOM_BUFFERS;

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
    /// Texture `i` of a draw, sampled or storage.
    pub textures: Vec<BindKey>,
    /// Whether there are storage textures among them.
    pub storage_images: bool,
    /// Sampler slot `i` of a draw; `None` for a slot no sampler uses.
    pub samplers: Vec<Option<BindKey>>,
    /// Words of the hidden `MpWgpuBounds` block sent as the draw's inline uniforms (slot 0).
    pub bounds_words: u32,
    /// Texture view counts in the hidden block, by word.
    pub(crate) view_counts: Vec<(BindKey, ViewCount, u32)>,
    /// The first of its two words holding the viewport's depth range, set per draw.
    pub depth_range_word: Option<u32>,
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
    /// Sampled texture slot and byte offset of its volume tile geometry.
    pub volume_params: Vec<(usize, u32)>,
    /// Texture view counts in the dispatch parameters, by byte offset.
    pub(crate) view_counts: Vec<(BindKey, ViewCount, u32)>,
    pub samplers: Vec<BindKey>,
}

/// A render program's code, binding table, storage records and layout, and the linked IR of
/// a WGSL program (a WebGL program's is its `CompiledWebGlProgram`'s).
pub struct ProgramBinds {
    pub code: Vec<u8>,
    pub bindings: Vec<u32>,
    pub storage: Vec<StorageBinding>,
    pub layout: RenderBindLayout,
    pub ir: Option<IrModule>,
    pub interface: ShaderInterface,
}

/// A compute program's pipeline blob, descriptor, layout and workgroup storage bytes.
pub struct ComputeProgram {
    pub blob: Vec<u8>,
    pub compute_desc: ComputeDesc,
    pub layout: ComputeBindLayout,
    pub workgroup_storage_size: u32,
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
/// sampler per sampler unit slot. `sample_mask` is the pipeline's, as for [`emit_program`], and
/// so is `depth_slots`: Metal alone repeats a sampled depth in every colour component.
pub fn webgl_program_binds(
    prog: &CompiledWebGlProgram,
    target: ShaderTargetDialect,
    sample_mask: u32,
    depth_slots: u32,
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
    let code = if target == ShaderTargetDialect::Msl && (sample_mask != u32::MAX || depth_slots != 0) {
        let red = (depth_slots != 0).then(|| depth_as_red(&prog.ir, depth_slots));
        blob_code(&emit_program(red.as_ref().unwrap_or(&prog.ir), target, &prog.interface, sample_mask)?)
    } else {
        blob_code(&prog.blob)
    };
    Ok(ProgramBinds { code, bindings, storage: Vec::new(), layout, ir: None, interface: prog.interface.clone() })
}

fn key_of(layout: &WgslResourceLayout, global: u32) -> Result<BindKey, GpuError> {
    layout
        .binding_of(global)
        .map(|r| (r.group, r.binding))
        .ok_or_else(|| GpuError::ShaderCompile(format!("WGSL resource global {global} has no binding")))
}

/// Dispatches bind whole images. Draws can restrict mip levels on Metal and
/// Vulkan but cannot restrict layers. For counts absent from the native view,
/// pass one word per queried property alongside the existing buffer bounds.
fn lower_view_counts(
    m: &mut IrModule,
    layout: &mut WgslResourceLayout,
    target: ShaderTargetDialect,
    volumes: Option<&mut [(GlobalId, GlobalId)]>,
) -> Result<Vec<(BindKey, ViewCount, u32)>, GpuError> {
    let mut slots = std::collections::HashMap::new();
    let mut counts = Vec::new();
    let mut sites = Vec::new();
    let compute = volumes.is_some();
    for (fi, f) in m.functions.iter().enumerate() {
        for (i, e) in f.exprs.iter().enumerate() {
            let ExprKind::Builtin(op @ (Builtin::TextureNumLayers | Builtin::TextureNumLevels), args) = &e.kind else { continue };
            let &[tex] = args.as_slice() else { return Err(GpuError::ShaderCompile("expected a single view".into())) };
            let ExprKind::Global(g) = f.exprs[tex as usize].kind else {
                return Err(GpuError::Unsupported("indirect texture view query".into()));
            };
            let count = if *op == Builtin::TextureNumLayers { ViewCount::Layers } else { ViewCount::Levels };
            if count == ViewCount::Levels && !compute && matches!(target, ShaderTargetDialect::Msl | ShaderTargetDialect::SpirV)
                && matches!(m.get(f.ty_of(tex)), IrTy::Texture(TextureType::Texture2d | TextureType::TextureDepth
                    | TextureType::Texture2dArray | TextureType::TextureDepthArray))
            {
                continue;
            }
            let slot = slots.entry((g, count)).or_insert_with(|| {
                counts.push((g, count));
                counts.len() - 1
            });
            sites.push((fi, i, *slot));
        }
    }
    if sites.is_empty() { return Ok(Vec::new()); }
    let mut bindings = Vec::with_capacity(counts.len());
    let mut removable = vec![false; m.globals.len()];
    for (i, (g, count)) in counts.into_iter().enumerate() {
        removable[g as usize] = true;
        let name = shader_ident_id(&format!("wgpu_view_count_{i}"));
        let slot = if compute {
            m.global(IrGlobalKind::Io(IrIo::Uniform), name, TY_U32)
        } else {
            let block = *layout.bounds_global.get_or_insert_with(|| {
                let ty = m.synthetic_struct("MpWgpuBounds", Vec::new());
                m.global(IrGlobalKind::Io(IrIo::UniformBuffer), shader_ident_id("mp_wgpu_bounds"), ty)
            });
            let IrTy::Struct(s) = *m.get(m.globals[block as usize].ty) else { unreachable!() };
            let fields = &mut m.structs[s as usize].fields;
            fields.push(IrField { name, ty: TY_U32 });
            (fields.len() - 1) as u32
        };
        bindings.push((key_of(layout, g)?, count, slot));
    }
    for (fi, i, index) in sites {
        let f = &mut m.functions[fi];
        let slot = bindings[index].2;
        f.exprs[i].kind = if let Some(block) = layout.bounds_global {
            let base = f.expr(ExprKind::Global(block), m.globals[block as usize].ty);
            ExprKind::Field(base, slot)
        } else { ExprKind::Global(slot) };
    }
    // A view used only for its range needs no GPU descriptor, notably a
    // volume backed by separate slices. Preserve any actual texel accesses.
    removable.resize(m.globals.len(), false);
    for f in &m.functions {
        for (e, live) in f.exprs.iter().zip(live_exprs(f)) {
            if let ExprKind::Global(g) = e.kind {
                if live { removable[g as usize] = false; }
            }
        }
    }
    let remap = m.retain_globals(|g, _| !removable[g as usize]);
    layout.resources.retain_mut(|r| {
        let Some(g) = remap[r.global as usize] else { return false };
        r.global = g;
        r.words_global = r.words_global.and_then(|id| remap[id as usize]);
        true
    });
    layout.bounds_global = layout.bounds_global.and_then(|id| remap[id as usize]);
    if let Some(volumes) = volumes {
        let kept = |g: GlobalId| remap[g as usize].ok_or_else(|| GpuError::ShaderCompile("missing dispatch resource".into()));
        for (tex, param) in volumes { *tex = kept(*tex)?; *param = kept(*param)?; }
        for (_, _, slot) in &mut bindings { *slot = kept(*slot)?; }
    }
    Ok(bindings)
}

#[test]
fn draw_texture_counts_share_the_buffer_bounds_block() {
    let src = "@group(0) @binding(1) var tex: texture_2d_array<u32>;
        @group(0) @binding(2) var<storage, read> data: array<u32>;
        @vertex fn vs() -> @builtin(position) vec4f {
            return vec4f(f32(textureNumLayers(tex) + textureNumLevels(tex) + arrayLength(&data)));
        }";
    for dialect in [ShaderTargetDialect::SpirV, ShaderTargetDialect::Msl, ShaderTargetDialect::Hlsl] {
        let mut prog = link_wgsl_render_program(stage(src, "vs", &[]), None, 0, dialect, &ShaderCompileLimits::DEFAULT).unwrap();
        let counts = lower_view_counts(&mut prog.ir, &mut prog.layout, dialect, None).unwrap();
        let slots = render_slots(&prog.ir, dialect);
        assert_eq!(slots.ubos.len(), 1);
        assert_eq!(prog.layout.bounds_global, Some(slots.ubos[0].0));
        assert_eq!(prog.layout.binding_of(slots.storage[0].0).unwrap().words_field, Some(0));
        assert!(counts.contains(&((0, 1), ViewCount::Layers, 1)));
        if dialect == ShaderTargetDialect::Hlsl {
            assert!(slots.textures.is_empty());
            assert!(counts.contains(&((0, 1), ViewCount::Levels, 2)));
        } else {
            assert_eq!(slots.textures.len(), 1);
            assert_eq!(counts.len(), 1);
        }
        emit_program(&prog.ir, dialect, &ShaderInterface::default(), u32::MAX).unwrap();
    }
}

fn stage<'a>(source: &'a str, entry: &'a str, overrides: &'a [(String, f64)]) -> WgslStageSource<'a> {
    WgslStageSource { source, entry: Some(entry).filter(|e| !e.is_empty()), overrides }
}

/// Match the selected WGSL entry points against the pipeline's input and
/// output formats. The linker has already packed sparse color targets into dense locations.
fn check_render_io(ir: &IrModule, desc: &GpuRenderPipelineDesc) -> Result<(), GpuError> {
    let mut entries = ir.functions.iter().filter_map(|f| f.entry.as_ref());
    let vertex = entries.clone().find(|e| e.stage == IrStage::Vertex)
        .ok_or_else(|| GpuError::Validation("Missing vertex stage".into()))?;
    // Point size consumes one additional inter-stage variable.
    if desc.topology == makepad_web_types::GpuPrimitiveTopology::PointList
        && vertex.outputs.iter().filter(|o| matches!(o.binding, IrIoBinding::Location(_))).count() >= MAX_INTER_STAGE_SHADER_VARIABLES as usize
    {
        return Err(GpuError::Validation("point-list outputs exceed maxInterStageShaderVariables".into()));
    }
    for input in &vertex.inputs {
        let IrIoBinding::Location(loc) = input.binding else { continue };
        let attr = desc.vertex_buffers.iter().flat_map(|b| &b.attributes).find(|a| a.shader_location == loc)
            .ok_or_else(|| GpuError::Validation(format!("vertex input @location({loc}) has no vertex attribute")))?;
        // A vertex fetch fills missing components, but never changes their scalar type.
        if ir.scalar_of(input.ty) != Some(vertex_scalar(attr.format)) {
            return Err(GpuError::Validation(format!("vertex input @location({loc}) does not match {:?}", attr.format)));
        }
    }

    let Some(fragment) = entries.find(|e| e.stage == IrStage::Fragment) else { return Ok(()) };
    if fragment.outputs.iter().any(|out| matches!(out.binding,
        IrIoBinding::Builtin(IrBuiltinIo::FragDepth | IrBuiltinIo::FragDepthGreater | IrBuiltinIo::FragDepthLess)))
        && !desc.depth_stencil.is_some_and(|ds| ds.format.has_depth())
    {
        return Err(GpuError::Validation("frag_depth requires a depth aspect".into()));
    }
    for (index, target) in desc.color_targets.iter().flatten().enumerate() {
        let Some(out) = fragment.outputs.iter().find(|o| o.binding == IrIoBinding::Location(index as u32)) else {
            if target.write_mask != GpuColorWrite::NONE {
                return Err(GpuError::Validation(format!("color target {index} has a write mask but no shader output")));
            }
            continue;
        };
        let format = crate::texture::map_texture_format(target.format)?;
        let scalar = if hal_fmt::is_sint(format) { IrScalar::I32 } else if hal_fmt::is_integer(format) { IrScalar::U32 } else { IrScalar::F32 };
        use GpuTextureFormat::*;
        let channels = match target.format {
            R8Unorm | R8Uint | R8Sint | R16Uint | R16Sint | R16Float | R32Uint | R32Sint | R32Float => 1,
            Rg8Unorm | Rg8Uint | Rg8Sint | Rg16Uint | Rg16Sint | Rg16Float | Rg32Uint | Rg32Sint | Rg32Float => 2,
            Rg11b10Ufloat => 3,
            _ => 4,
        };
        let reads_alpha = target.blend.is_some_and(|b| [b.color.src_factor, b.color.dst_factor].iter()
            .any(|factor| matches!(factor, GpuBlendFactor::SrcAlpha | GpuBlendFactor::OneMinusSrcAlpha | GpuBlendFactor::SrcAlphaSaturated)));
        if ir.scalar_of(out.ty) != Some(scalar) || ir.lanes(out.ty) < (if reads_alpha { 4 } else { channels }) {
            return Err(GpuError::Validation(format!("fragment output for target {index} does not match {:?} or its blend state", target.format)));
        }
    }
    Ok(())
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
    let targets = desc.color_targets.iter().enumerate().filter(|(_, t)| t.is_some()).fold(0u32, |m, (l, _)| m | 1 << l);
    let mut prog = link_wgsl_render_program(vs, fs, targets, target, limits)?;
    if desc.alpha_to_coverage && prog.writes_sample_mask {
        return Err(GpuError::Validation("Alpha-to-coverage cannot be combined with a sample_mask output".into()));
    }
    check_render_io(&prog.ir, desc)?;
    let view_counts = lower_view_counts(&mut prog.ir, &mut prog.layout, target, None)?;
    let slots = render_slots(&prog.ir, target);
    let mut bindings = base_bindings();
    let (vertex_index, instance_index) = vertex_builtins(&prog.ir);
    let mut layout = RenderBindLayout { strict: true, vertex_index, instance_index, view_counts, ..Default::default() };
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
        let offset = if target == ShaderTargetDialect::SpirV { storage.len() as u32 * 8 } else { 0 };
        storage.push(StorageBinding { index: *index, offset, writable: writable as u32 });
    }
    layout.depth_range_word = prog.layout.depth_range_field;
    if let Some(g) = prog.layout.bounds_global {
        let IrTy::Struct(s) = *prog.ir.get(prog.ir.globals[g as usize].ty) else { unreachable!() };
        layout.bounds_words = prog.ir.structs[s as usize].fields.len() as u32;
    }
    for g in &slots.textures {
        layout.textures.push(key_of(&prog.layout, *g)?);
    }
    bindings[pipeline_binding::TEXTURES] = layout.textures.len() as u32;
    layout.samplers = vec![None; slots.sampler_count() as usize];
    for (g, s) in &slots.samplers {
        layout.samplers[*s as usize] = Some(key_of(&prog.layout, *g)?);
    }
    // Vulkan emits once, after assigning the HAL vertex fetch and descriptor slots.
    let interface = prog.layout.shader_interface()?;
    if target == ShaderTargetDialect::SpirV && interface.storage_formats.keys().any(|g|
        !matches!(prog.ir.get(prog.ir.globals[*g as usize].ty), IrTy::Texture(TextureType::Texture2d))) {
        return Err(GpuError::Unsupported("Vulkan draw storage views must be 2D".into()));
    }
    layout.storage_images = !interface.storage_formats.is_empty();
    let code = if target == ShaderTargetDialect::SpirV {
        Vec::new()
    } else {
        blob_code(&emit_program(&prog.ir, target, &interface, desc.sample_mask)?)
    };
    Ok(ProgramBinds { code, bindings, storage, layout, ir: Some(prog.ir), interface })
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
    let mut prog = link_wgsl_compute_program(stage(source, &desc.entry_point, &desc.constants), target, limits)?;
    let counts = lower_view_counts(&mut prog.ir, &mut prog.layout, target, Some(&mut prog.volume_params))?;
    // The Vulkan dispatch ABI has a single 2D view per image. Keep the
    // pipeline from binding it to an array or cube descriptor.
    if target == ShaderTargetDialect::SpirV && prog.ir.globals.iter().any(|g| {
        matches!(g.kind, IrGlobalKind::StorageTexture(_) | IrGlobalKind::Io(IrIo::Texture(_)))
            && !matches!(prog.ir.get(g.ty), IrTy::Texture(TextureType::Texture2d | TextureType::TextureDepth))
    }) {
        return Err(GpuError::Unsupported("Vulkan dispatch image views must be 2D".into()));
    }
    let l = kernel_layout(&prog.ir, ct)?;
    let mut layout = ComputeBindLayout::default();
    for (key, count, param) in counts {
        let slot = l.slots.iter().find(|s| s.global == param)
            .ok_or_else(|| GpuError::ShaderCompile("missing texture view count".into()))?;
        layout.view_counts.push((key, count, slot.offset));
    }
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
    let mut textures = Vec::with_capacity(l.storage_textures.len());
    for t in &l.storage_textures {
        layout.storage_textures.push(key_of(&prog.layout, t.global)?);
        let Some(WgslResourceKind::StorageTexture { format }) = prog.layout.binding_of(t.global).map(|r| r.kind) else {
            return Err(GpuError::ShaderCompile("a storage texture without its resource".into()));
        };
        textures.push(StorageImageBinding { index: t.index, format: crate::texture::map_texture_format(format)? });
    }
    for t in &l.textures {
        if let Some(&(_, param)) = prog.volume_params.iter().find(|(g, _)| *g == t.global) {
            let slot = l.slots.iter().find(|s| s.global == param)
                .ok_or_else(|| GpuError::ShaderCompile("missing volume geometry parameter".into()))?;
            layout.volume_params.push((layout.sampled.len(), slot.offset));
        }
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
        &blob_code(&emit_program(&prog.ir, target, &prog.layout.shader_interface()?, u32::MAX)?),
        compute_desc,
        &buffers,
        &textures,
        &sampled,
        &samplers,
    );
    Ok(ComputeProgram { blob, compute_desc, layout, workgroup_storage_size: prog.workgroup_storage_size })
}
