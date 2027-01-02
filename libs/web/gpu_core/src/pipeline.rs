#![forbid(unsafe_code)]

//! Shader entries, `GpuRenderPipelineDesc -> RenderStateDesc` conversion,
//! `GpuSamplerDesc -> HalSamplerDesc` mapping, and HAL render/compute pipeline blob assembly.

use makepad_hal::buffers::CmdWriter;
use makepad_hal::types::{
    dialect as hal_dialect, draw_ext_flags, pipeline_binding, pipeline_blend, render_state_flags,
    ComputeDesc, ComputeSamplerDesc, Draw, DrawExt, HalSamplerDesc, Id as HalId, PipelineDesc,
    Range, RenderStateDesc, SampledImageBinding, StorageBinding, StorageImageBinding,
    MAX_COLOR_ATTACHMENTS,
};
use makepad_web_gpu_shader::{
    CompiledWebGlProgram, ShaderCompileLimits, ShaderTargetDialect,
};
use makepad_web_types::{
    GpuAddressMode, GpuBlendFactor, GpuBlendOperation, GpuCompareFunction, GpuComputePipelineDesc,
    GpuCullMode, GpuError, GpuFilterMode, GpuFrontFace, GpuLimits, GpuPrimitiveTopology,
    GpuRenderPipelineDesc, GpuSamplerDesc, GpuStencilFaceState, GpuStencilOperation,
    GpuVertexBufferLayout, GpuVertexStepMode,
};

use crate::bind_layout::{
    webgl_program_binds, wgsl_compute_program, wgsl_render_binds, with_storage, ComputeBindLayout,
    ProgramBinds, RenderBindLayout,
};
use crate::bind_state::{DrawBinds, PassBindings};
use crate::spirv::spirv_render_payload;
use crate::texture::map_texture_format;
use crate::vertex_repack::unpacked_word_count;

/// EXT_draw_buffers broadcasts the final value of gl_FragColor, including on an early
/// return from user main. The generated entry point receives that value after the call.
pub(crate) fn apply_draw_buffer_outputs(program: &mut CompiledWebGlProgram, source: &str,
    extensions: u32, target: ShaderTargetDialect, limits: &ShaderCompileLimits) -> Result<(), GpuError> {
    use makepad_shader::shader_ir::{ExprKind, IrEntryIo, IrIoBinding, IrStage, Stmt};
    use makepad_web_gpu_shader::{emit::emit_program, MAX_DRAW_BUFFERS, glsl_lex::{lex_glsl, GlslTokKind}, glsl_pp::preprocess_glsl_with_exts};
    let pp = preprocess_glsl_with_exts(source, false, extensions, limits, std::time::Instant::now())?;
    if program.reflection.frag_output_mask != 1 { return Ok(()); }
    let writes_color = lex_glsl(&pp.source, false)?.into_iter().any(|t| matches!(t.kind, GlslTokKind::Ident(s) if s == "gl_FragColor"));
    if !writes_color {
        program.reflection.frag_output_mask = 0;
        program.reflection.frag_output_kinds = 0;
        return Ok(());
    }
    if !pp.extensions.iter().any(|s| s == "GL_EXT_draw_buffers") { return Ok(()); }
    let Some(f) = program.ir.functions.iter_mut().find(|f| f.entry.as_ref().is_some_and(|e| e.stage == IrStage::Fragment))
        else { return Ok(()) };
    let entry = f.entry.as_ref().unwrap();
    let Some(slot) = entry.outputs.iter().position(|o| o.binding == IrIoBinding::Location(0)) else { return Ok(()) };
    let ty = entry.outputs[slot].ty;
    let Some((pos, value)) = f.body.iter().enumerate().find_map(|(i, s)| match *s {
        Stmt::Assign(dst, src) if matches!(f.exprs[dst as usize].kind, ExprKind::EntryOut(n) if n as usize == slot) => Some((i, src)),
        _ => None,
    }) else { return Ok(()) };
    for location in 1..MAX_DRAW_BUFFERS {
        let outputs = &mut f.entry.as_mut().unwrap().outputs;
        let index = outputs.len() as u32;
        outputs.push(IrEntryIo { name: format!("broadcast_{location}"), ty, binding: IrIoBinding::Location(location) });
        let dst = f.expr(ExprKind::EntryOut(index), ty);
        f.body.insert(pos + location as usize, Stmt::Assign(dst, value));
        program.reflection.frag_output_mask |= 1 << location;
        program.reflection.frag_output_kinds |= 1 << (2 * location);
    }
    program.blob = emit_program(&program.ir, target, &program.interface, u32::MAX)?;
    Ok(())
}

/// Precompiled render shader payload for direct HAL execution (tests & internal utility passes).
#[derive(Clone, Debug)]
pub struct PrecompiledRenderShader {
    pub dialect: u32,
    pub code: Vec<u8>,
    pub bindings: Vec<u32>,
    pub vertex_layout: Vec<u32>,
    pub storage: Vec<StorageBinding>,
    pub storage_push_size: u32,
    pub instance_stride_words: u32,
    pub texture_count: u32,
}

/// Precompiled compute kernel payload for direct HAL execution.
#[derive(Clone, Debug)]
pub struct PrecompiledComputeShader {
    pub dialect: u32,
    pub code: Vec<u8>,
    pub desc: ComputeDesc,
    pub buffers: Vec<StorageBinding>,
    pub textures: Vec<StorageImageBinding>,
    pub sampled: Vec<SampledImageBinding>,
    pub samplers: Vec<ComputeSamplerDesc>,
}

/// Each pipeline links its own stages and overrides from the validated source.
pub struct WgslShader {
    pub source: String,
}

/// Compiled shader held inside `HalGpuDevice`.
pub enum ShaderEntry {
    WebGl(CompiledWebGlProgram),
    Wgsl(WgslShader),
    PrecompiledRender(PrecompiledRenderShader),
    PrecompiledCompute(PrecompiledComputeShader),
}

/// Live render pipeline metadata held inside `HalGpuDevice`.
pub struct RenderPipelineEntry {
    pub hal_id: HalId,
    pub desc: GpuRenderPipelineDesc,
    pub render_state: RenderStateDesc,
    pub vertex_sig: u64,
    pub float_inputs: u32,
    pub vertex_stride_words: u32,
    pub instance_stride_words: u32,
    pub texture_slots: u32,
    pub storage_slots: u32,
    pub custom_ubo_count: u32,
    /// Where draws bind each resource; `None` for precompiled shaders (bound in order).
    pub layout: Option<RenderBindLayout>,
}

/// Live compute pipeline metadata held inside `HalGpuDevice`.
pub struct ComputePipelineEntry {
    pub hal_id: HalId,
    pub desc: GpuComputePipelineDesc,
    pub compute_desc: ComputeDesc,
    pub buffer_count: usize,
    pub texture_count: usize,
    pub sampled_count: usize,
    /// Where dispatches bind each resource; `None` for precompiled kernels (bound in order).
    pub layout: Option<ComputeBindLayout>,
}

/// The language web shaders are compiled to for a HAL dialect. A headless session validates
/// through SPIR-V, and the AGX driver compiles it to machine code (see [`crate::agx`]). The other
/// machine code dialects (Mali, AMD, Intel, NVIDIA) have no compiler for web shaders: nothing is
/// sent that their driver would have to refuse.
pub fn hal_dialect_to_shader_target(hal_d: u32) -> Result<ShaderTargetDialect, GpuError> {
    match hal_d {
        hal_dialect::MSL => Ok(ShaderTargetDialect::Msl),
        hal_dialect::HLSL => Ok(ShaderTargetDialect::Hlsl),
        hal_dialect::GLSL => Ok(ShaderTargetDialect::GlslEs300),
        hal_dialect::SPIRV | hal_dialect::AGX | hal_dialect::NONE => Ok(ShaderTargetDialect::SpirV),
        _ => Err(GpuError::Unsupported("this GPU has no compiler for web shaders".into())),
    }
}

pub fn map_compare(c: GpuCompareFunction) -> u8 {
    match c {
        GpuCompareFunction::Never => 0,
        GpuCompareFunction::Less => 1,
        GpuCompareFunction::Equal => 2,
        GpuCompareFunction::LessEqual => 3,
        GpuCompareFunction::Greater => 4,
        GpuCompareFunction::NotEqual => 5,
        GpuCompareFunction::GreaterEqual => 6,
        GpuCompareFunction::Always => 7,
    }
}

pub fn map_stencil_op(op: GpuStencilOperation) -> u8 {
    match op {
        GpuStencilOperation::Keep => 0,
        GpuStencilOperation::Zero => 1,
        GpuStencilOperation::Replace => 2,
        GpuStencilOperation::Invert => 3,
        GpuStencilOperation::IncrementClamp => 4,
        GpuStencilOperation::DecrementClamp => 5,
        GpuStencilOperation::IncrementWrap => 6,
        GpuStencilOperation::DecrementWrap => 7,
    }
}

pub fn map_blend_factor(f: GpuBlendFactor) -> u8 {
    match f {
        GpuBlendFactor::Zero => 0,
        GpuBlendFactor::One => 1,
        GpuBlendFactor::Src => 2,
        GpuBlendFactor::OneMinusSrc => 3,
        GpuBlendFactor::SrcAlpha => 4,
        GpuBlendFactor::OneMinusSrcAlpha => 5,
        GpuBlendFactor::Dst => 6,
        GpuBlendFactor::OneMinusDst => 7,
        GpuBlendFactor::DstAlpha => 8,
        GpuBlendFactor::OneMinusDstAlpha => 9,
        GpuBlendFactor::SrcAlphaSaturated => 10,
        GpuBlendFactor::Constant => 11,
        GpuBlendFactor::OneMinusConstant => 12,
    }
}

pub fn map_blend_op(op: GpuBlendOperation) -> u8 {
    match op {
        GpuBlendOperation::Add => 0,
        GpuBlendOperation::Subtract => 1,
        GpuBlendOperation::ReverseSubtract => 2,
        GpuBlendOperation::Min => 3,
        GpuBlendOperation::Max => 4,
    }
}

fn is_stencil_face_active(f: GpuStencilFaceState) -> bool {
    f.compare != GpuCompareFunction::Always
        || f.fail_op != GpuStencilOperation::Keep
        || f.depth_fail_op != GpuStencilOperation::Keep
        || f.pass_op != GpuStencilOperation::Keep
}

/// Converts a full WebGL/WebGPU render pipeline descriptor into HAL's `RenderStateDesc`, its
/// colour targets dense (a pass renders a null target's slot not at all).
pub fn build_render_state_desc(desc: &GpuRenderPipelineDesc) -> RenderStateDesc {
    let mut rs = RenderStateDesc::default();
    rs.topology = match desc.topology {
        GpuPrimitiveTopology::PointList => 0,
        GpuPrimitiveTopology::LineList => 1,
        GpuPrimitiveTopology::LineStrip => 2,
        GpuPrimitiveTopology::TriangleList => 3,
        GpuPrimitiveTopology::TriangleStrip => 4,
    };
    rs.front_face = match desc.front_face {
        GpuFrontFace::Ccw => 0,
        GpuFrontFace::Cw => 1,
    };
    rs.cull = match desc.cull_mode {
        GpuCullMode::None => 0,
        GpuCullMode::Front => 1,
        GpuCullMode::Back => 2,
    };
    if desc.alpha_to_coverage {
        rs.state_flags |= render_state_flags::ALPHA_TO_COVERAGE;
    }
    if desc.unclipped_depth {
        rs.state_flags |= render_state_flags::UNCLIPPED_DEPTH;
    }
    rs.sample_mask = desc.sample_mask;

    if let Some(ds) = &desc.depth_stencil {
        if ds.depth_write_enabled || ds.depth_compare != GpuCompareFunction::Always {
            rs.state_flags |= render_state_flags::DEPTH_TEST;
        }
        if ds.depth_write_enabled {
            rs.state_flags |= render_state_flags::DEPTH_WRITE;
        }
        rs.depth_compare = map_compare(ds.depth_compare);
        if ds.format.has_stencil()
            && (is_stencil_face_active(ds.stencil_front) || is_stencil_face_active(ds.stencil_back))
        {
            rs.state_flags |= render_state_flags::STENCIL_TEST;
        }
        rs.stencil_read_mask = (ds.stencil_read_mask & 0xff) as u8;
        rs.stencil_write_mask = (ds.stencil_write_mask & 0xff) as u8;
        rs.stencil_front = [
            map_compare(ds.stencil_front.compare),
            map_stencil_op(ds.stencil_front.fail_op),
            map_stencil_op(ds.stencil_front.depth_fail_op),
            map_stencil_op(ds.stencil_front.pass_op),
        ];
        rs.stencil_back = [
            map_compare(ds.stencil_back.compare),
            map_stencil_op(ds.stencil_back.fail_op),
            map_stencil_op(ds.stencil_back.depth_fail_op),
            map_stencil_op(ds.stencil_back.pass_op),
        ];
        rs.depth_bias = ds.depth_bias;
        rs.depth_bias_slope_bits = ds.depth_bias_slope_scale.to_bits();
        rs.depth_bias_clamp_bits = ds.depth_bias_clamp.to_bits();
    }

    rs.color_write_mask = [0; MAX_COLOR_ATTACHMENTS];
    rs.blend_enable = [0; MAX_COLOR_ATTACHMENTS];
    let mut dense = 0usize;
    for (idx, opt_target) in desc.color_targets.iter().take(MAX_COLOR_ATTACHMENTS).enumerate() {
        let Some(target) = opt_target else { continue };
        let i = if desc.is_webgl { idx } else { let d = dense; dense += 1; d };
        rs.color_write_mask[i] = target.write_mask.0 & 0x0f;
        if let Some(b) = &target.blend {
            rs.blend_enable[i] = 1;
            rs.blend_params[i] = [
                map_blend_factor(b.color.src_factor),
                map_blend_factor(b.color.dst_factor),
                map_blend_op(b.color.operation),
                map_blend_factor(b.alpha.src_factor),
                map_blend_factor(b.alpha.dst_factor),
                map_blend_op(b.alpha.operation),
            ];
        }
    }
    rs
}

pub fn map_sampler_desc(s: &GpuSamplerDesc) -> HalSamplerDesc {
    let addr = |m: GpuAddressMode| match m {
        GpuAddressMode::ClampToEdge => 0,
        GpuAddressMode::Repeat => 1,
        GpuAddressMode::MirrorRepeat => 2,
    };
    let mut filter_flags = 0u8;
    if s.mag_filter == GpuFilterMode::Linear {
        filter_flags |= 1 << 0;
    }
    if s.min_filter == GpuFilterMode::Linear {
        filter_flags |= 1 << 1;
    }
    if s.mipmap_filter == GpuFilterMode::Linear {
        filter_flags |= 1 << 2;
    }
    let compare = match s.compare {
        Some(c) => {
            filter_flags |= 1 << 3;
            map_compare(c)
        }
        None => 7,
    };
    let lod_min_q4 = (s.lod_min_clamp.clamp(0.0, 15.9375) * 16.0).round() as u8;
    let lod_max_q2 = if s.lod_max_clamp >= 63.5 {
        255
    } else {
        (s.lod_max_clamp.max(0.0) * 4.0).round() as u8
    };
    HalSamplerDesc {
        address_u: addr(s.address_mode_u),
        address_v: addr(s.address_mode_v),
        address_w: addr(s.address_mode_w),
        filter_flags,
        compare,
        max_anisotropy: s.max_anisotropy.clamp(1, 16) as u8,
        lod_min_q4,
        lod_max_q2,
    }
}

/// Computes a deterministic signature over a render pipeline's vertex buffer layouts.
pub fn vertex_layout_signature(layouts: &[GpuVertexBufferLayout]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for l in layouts {
        l.array_stride.hash(&mut h);
        l.step_mode.hash(&mut h);
        for a in &l.attributes {
            a.shader_location.hash(&mut h);
            a.offset.hash(&mut h);
            a.format.hash(&mut h);
        }
    }
    h.finish()
}

/// Computes unpacked vertex & instance word strides and HAL vertex layout words for `layouts`.
pub fn unpacked_layout_metrics(layouts: &[GpuVertexBufferLayout]) -> (u32, u32, Vec<u32>) {
    let mut vert_attrs: Vec<(u32, u32)> = Vec::new();
    let mut inst_words = 0u32;
    for l in layouts {
        for a in &l.attributes {
            let w = unpacked_word_count(a.format);
            match l.step_mode {
                GpuVertexStepMode::Vertex => vert_attrs.push((a.shader_location, w)),
                GpuVertexStepMode::Instance { .. } => inst_words += w,
            }
        }
    }
    vert_attrs.sort_by_key(|(loc, _)| *loc);
    let vert_words: u32 = vert_attrs.iter().map(|(_, w)| *w).sum();
    let mut hal_layout = Vec::new();
    if vert_words > 0 {
        hal_layout.push(vert_words * 4);
        let mut byte_off = 0u32;
        for (_, w) in vert_attrs {
            // HAL vertex attr format: 0..3 = F32x1..4
            let fmt = w.saturating_sub(1).min(3);
            hal_layout.extend_from_slice(&[byte_off, fmt, w]);
            byte_off += w * 4;
        }
    }
    (vert_words, inst_words, hal_layout)
}

/// Where a vertex input location reads in the streams `vertex_repack` builds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexFetch {
    pub location: u32,
    /// Read from the instance stream (else the vertex stream).
    pub instance: bool,
    /// The word offset in the stream's element.
    pub offset: u32,
    /// The words its format provides.
    pub words: u32,
}

/// The attributes of a pipeline's vertex buffer layouts in the repacked streams: per-vertex
/// and per-instance attributes each packed in location order, `unpacked_word_count` words
/// apiece, and the element strides in words (`[vertex, instance]`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VertexFetchLayout {
    pub attrs: Vec<VertexFetch>,
    pub strides: [u32; 2],
}

impl VertexFetchLayout {
    pub fn of(layouts: &[GpuVertexBufferLayout]) -> Self {
        let mut attrs: Vec<VertexFetch> = layouts.iter().flat_map(|l| {
            let instance = matches!(l.step_mode, GpuVertexStepMode::Instance { .. });
            l.attributes.iter().map(move |a| VertexFetch { location: a.shader_location, instance, offset: 0, words: unpacked_word_count(a.format) })
        }).collect();
        attrs.sort_by_key(|a| (a.instance, a.location));
        let mut strides = [0u32; 2];
        for a in &mut attrs {
            let stride = &mut strides[a.instance as usize];
            a.offset = *stride;
            *stride += a.words;
        }
        Self { attrs, strides }
    }

    pub fn at(&self, location: u32) -> Option<&VertexFetch> {
        self.attrs.iter().find(|a| a.location == location)
    }
}

/// MSL `#define`s placing each attribute of `layouts` in the streams `vertex_repack` builds
/// (see `emit::metal_vertex_fetch_defaults` in `makepad-web-gpu-shader`).
pub fn msl_vertex_fetch_defines(layouts: &[GpuVertexBufferLayout]) -> String {
    use std::fmt::Write;
    let fetch = VertexFetchLayout::of(layouts);
    let mut out = String::new();
    for a in &fetch.attrs {
        writeln!(out, "#define _MP_VA{}_I {}\n#define _MP_VA{}_O {}\n#define _MP_VA{}_N {}", a.location, a.instance as u32, a.location, a.offset, a.location, a.words).ok();
    }
    writeln!(out, "#define _MP_VSTRIDE {}\n#define _MP_ISTRIDE {}", fetch.strides[0], fetch.strides[1].max(1)).ok();
    out
}

pub struct BuiltRenderPipeline {
    pub dialect: u32,
    pub blob: Vec<u8>,
    pub render_state: RenderStateDesc,
    pub vertex_stride_words: u32,
    pub instance_stride_words: u32,
    pub texture_slots: u32,
    pub storage_slots: u32,
    pub custom_ubo_count: u32,
    pub layout: Option<RenderBindLayout>,
}

/// Builds a render pipeline from its vertex shader entry and, for WebGPU pipelines whose
/// fragment stage is a separate module, the fragment one.
pub fn build_hal_render_pipeline(
    shader: &ShaderEntry,
    fragment: Option<&ShaderEntry>,
    desc: &GpuRenderPipelineDesc,
    target_dialect: u32,
    limits: &ShaderCompileLimits,
) -> Result<BuiltRenderPipeline, GpuError> {
    if desc.color_targets.len() > MAX_COLOR_ATTACHMENTS {
        return Err(GpuError::Validation(format!(
            "render pipeline exceeds max_color_attachments ({MAX_COLOR_ATTACHMENTS})"
        )));
    }
    let mut render_state = build_render_state_desc(desc);
    let mut formats = [0u32; MAX_COLOR_ATTACHMENTS];
    let mut outputs = 0u32;
    let mut dense = 0usize;
    for (idx, opt_t) in desc.color_targets.iter().enumerate() {
        let Some(t) = opt_t else { continue };
        // Metal validates RGB9E5 attachment support when creating the pipeline.
        // The other backends expose no render-target capability for this format.
        if t.format == makepad_web_types::GpuTextureFormat::Rgb9e5Ufloat && target_dialect != hal_dialect::MSL {
            return Err(GpuError::Unsupported("shared-exponent render target".into()));
        }
        let i = if desc.is_webgl { idx } else { let d = dense; dense += 1; d };
        formats[i] = map_texture_format(t.format)?;
        outputs |= 1 << i;
    }
    let (color_formats, extra) = formats.split_at(4);
    let color_formats: [u32; 4] = color_formats.try_into().expect("four colour formats");
    render_state.color_formats_extra = extra.try_into().expect("the other colour formats");
    // Metal derives its colour attachment span from this mask and retains fragment
    // effects on depth-only passes. A dummy bit would declare an RGBA8 target
    // against which Metal would type-check an otherwise unused fragment output.
    let keep_empty = matches!(shader, ShaderEntry::Wgsl(_))
        && (desc.fragment_entry.is_none() || target_dialect == hal_dialect::MSL);
    if outputs == 0 && !keep_empty && !desc.is_webgl {
        outputs = 1;
    }
    let (vb_w, inst_w, vlayout) = unpacked_layout_metrics(&desc.vertex_buffers);
    let mut pdesc = PipelineDesc {
        outputs,
        color_formats,
        instance_stride: inst_w,
        blend: pipeline_blend::RAW,
        flags: if desc.is_webgl { makepad_hal::types::pipeline_flags::PRECISE } else { 0 },
        ..Default::default()
    };
    let target = hal_dialect_to_shader_target(target_dialect);
    let program = match (shader, fragment) {
        (ShaderEntry::PrecompiledRender(pre), None) => {
            let pdesc = PipelineDesc {
                instance_stride: pre.instance_stride_words.max(inst_w),
                storage_push_size: pre.storage_push_size,
                ..pdesc
            };
            let blob = CmdWriter::pipeline_blob_with_state(
                pdesc,
                &pre.code,
                &pre.bindings,
                &pre.vertex_layout,
                &render_state,
            );
            let custom_ubos = pre.bindings.len().saturating_sub(pipeline_binding::BUFFERS) as u32;
            return Ok(BuiltRenderPipeline {
                dialect: pre.dialect,
                blob: with_storage(blob, &pre.storage),
                render_state,
                vertex_stride_words: vb_w,
                instance_stride_words: pre.instance_stride_words.max(inst_w),
                texture_slots: pre.texture_count,
                storage_slots: pre.storage.len() as u32,
                custom_ubo_count: custom_ubos,
                layout: None,
            });
        }
        (ShaderEntry::WebGl(prog), None) => webgl_program_binds(prog, target?, desc.sample_mask, desc.depth_slots)?,
        (ShaderEntry::Wgsl(vs), None) => wgsl_render_binds(&vs.source, None, desc, target?, limits)?,
        (ShaderEntry::Wgsl(vs), Some(ShaderEntry::Wgsl(fs))) => {
            wgsl_render_binds(&vs.source, Some(&fs.source), desc, target?, limits)?
        }
        (ShaderEntry::PrecompiledCompute(_), _) => {
            return Err(GpuError::Validation(
                "cannot create render pipeline from compute-only shader".into(),
            ))
        }
        (_, Some(_)) => {
            return Err(GpuError::Validation(
                "a separate fragment module must be a WGSL module of a WGSL pipeline".into(),
            ))
        }
    };
    let ProgramBinds { mut code, bindings, storage, layout, ir, interface } = program;
    if matches!(target_dialect, hal_dialect::SPIRV | hal_dialect::AGX) {
        let ir = match (shader, &ir) {
            (ShaderEntry::WebGl(prog), _) => &prog.ir,
            (_, Some(ir)) => ir,
            _ => return Err(GpuError::ShaderCompile("a render program without its IR".into())),
        };
        pdesc.storage_push_size = storage.len() as u32 * 8;
        let fetch = VertexFetchLayout::of(&desc.vertex_buffers);
        code = if target_dialect == hal_dialect::AGX {
            crate::agx::check_pipeline(outputs, color_formats[0], desc.sample_count, desc.sample_mask, desc.topology, &render_state)?;
            crate::agx::render_program(ir, &interface, &fetch, &bindings, desc.topology)?
        } else {
            spirv_render_payload(ir, &interface, &fetch, desc.topology)?
        }.encode();
    } else if target_dialect == hal_dialect::MSL {
        // The emitted MSL fetches vertex inputs from the repacked streams this layout makes.
        let mut src = msl_vertex_fetch_defines(&desc.vertex_buffers).into_bytes();
        src.append(&mut code);
        code = src;
    }
    let blob = CmdWriter::pipeline_blob_with_state(pdesc, &code, &bindings, &vlayout, &render_state);
    Ok(BuiltRenderPipeline {
        dialect: target_dialect,
        blob: with_storage(blob, &storage),
        render_state,
        vertex_stride_words: vb_w,
        instance_stride_words: inst_w,
        texture_slots: layout.textures.len() as u32,
        storage_slots: storage.len() as u32,
        custom_ubo_count: layout.ubos.len() as u32,
        layout: Some(layout),
    })
}

/// WebGPU `createComputePipeline` validation of the entry point's `@workgroup_size` and
/// workgroup storage bytes (after overrides): each dimension at least 1 and within
/// `maxComputeWorkgroupSizeX/Y/Z`, the invocation count within
/// `maxComputeInvocationsPerWorkgroup`, the storage within `maxComputeWorkgroupStorageSize`.
pub fn check_workgroup_limits(wg: [u32; 3], storage: u32, limits: &GpuLimits) -> Result<(), GpuError> {
    if storage > limits.max_compute_workgroup_storage_size {
        return Err(GpuError::Validation(format!(
            "the entry point uses {storage} bytes of workgroup storage, over maxComputeWorkgroupStorageSize ({})",
            limits.max_compute_workgroup_storage_size
        )));
    }
    let max = limits.max_compute_workgroup_size;
    for (axis, (&n, &m)) in ["x", "y", "z"].iter().zip(wg.iter().zip(max.iter())) {
        if n == 0 {
            return Err(GpuError::Validation(format!("workgroup size {axis} is 0")));
        }
        if n > m {
            return Err(GpuError::Validation(format!(
                "workgroup size {axis} = {n} exceeds maxComputeWorkgroupSize{} ({m})",
                axis.to_ascii_uppercase()
            )));
        }
    }
    let invocations = u64::from(wg[0]) * u64::from(wg[1]) * u64::from(wg[2]);
    if invocations > u64::from(limits.max_compute_invocations) {
        return Err(GpuError::Validation(format!(
            "workgroup size {wg:?} has {invocations} invocations, over maxComputeInvocationsPerWorkgroup ({})",
            limits.max_compute_invocations
        )));
    }
    Ok(())
}

pub struct BuiltComputePipeline {
    pub dialect: u32,
    pub blob: Vec<u8>,
    pub compute_desc: ComputeDesc,
    /// The entry point's workgroup storage bytes (0 for a precompiled kernel).
    pub workgroup_storage_size: u32,
    pub buffer_count: usize,
    pub texture_count: usize,
    pub sampled_count: usize,
    pub layout: Option<ComputeBindLayout>,
}

pub fn build_hal_compute_pipeline(
    shader: &ShaderEntry,
    desc: &GpuComputePipelineDesc,
    target_dialect: u32,
    limits: &ShaderCompileLimits,
) -> Result<BuiltComputePipeline, GpuError> {
    match shader {
        ShaderEntry::PrecompiledCompute(pre) => {
            let blob = CmdWriter::compute_pipeline_blob_sampled(
                PipelineDesc::default(),
                &pre.code,
                pre.desc,
                &pre.buffers,
                &pre.textures,
                &pre.sampled,
                &pre.samplers,
            );
            Ok(BuiltComputePipeline {
                dialect: pre.dialect,
                blob,
                compute_desc: pre.desc,
                workgroup_storage_size: 0,
                buffer_count: pre.buffers.len(),
                texture_count: pre.textures.len(),
                sampled_count: pre.sampled.len(),
                layout: None,
            })
        }
        ShaderEntry::Wgsl(module) => {
            if target_dialect == hal_dialect::AGX {
                return Err(GpuError::Unsupported("this GPU has no compute pipelines for web shaders".into()));
            }
            let target = hal_dialect_to_shader_target(target_dialect)?;
            let prog = wgsl_compute_program(&module.source, desc, target, limits)?;
            Ok(BuiltComputePipeline {
                dialect: target_dialect,
                blob: prog.blob,
                compute_desc: prog.compute_desc,
                workgroup_storage_size: prog.workgroup_storage_size,
                buffer_count: prog.layout.buffers.len(),
                texture_count: prog.layout.storage_textures.len(),
                sampled_count: prog.layout.sampled.len(),
                layout: Some(prog.layout),
            })
        }
        ShaderEntry::WebGl(_) | ShaderEntry::PrecompiledRender(_) => Err(GpuError::Validation(
            "cannot create compute pipeline from render shader".into(),
        )),
    }
}

#[test]
fn machine_code_dialects_refuse_web_shaders_before_any_blob() {
    use makepad_web_types::{GpuColorTargetState, GpuColorWrite, GpuShaderId, GpuTextureFormat};
    let limits = ShaderCompileLimits::DEFAULT;
    let render = ShaderEntry::Wgsl(WgslShader { source: "@vertex fn vs() -> @builtin(position) vec4f { return vec4f(); }
        @fragment fn fs() -> @location(0) vec4f { return vec4f(1.0); }".into() });
    let desc = GpuRenderPipelineDesc {
        shader: GpuShaderId(1), fragment_shader: None, vertex_entry: "vs".into(), fragment_entry: Some("fs".into()),
        vertex_constants: Vec::new(), fragment_constants: Vec::new(), vertex_buffers: Vec::new(),
        topology: GpuPrimitiveTopology::TriangleList, strip_index_format: None, front_face: GpuFrontFace::Ccw,
        cull_mode: GpuCullMode::None, unclipped_depth: false, depth_stencil: None,
        color_targets: vec![Some(GpuColorTargetState { format: GpuTextureFormat::Rgba8Unorm, blend: None, write_mask: GpuColorWrite::ALL })],
        sample_count: 1, sample_mask: u32::MAX, alpha_to_coverage: false, is_webgl: false, depth_slots: 0, label: None,
    };
    let compute = ShaderEntry::Wgsl(WgslShader { source: "@compute @workgroup_size(1) fn main() {}".into() });
    let kernel = GpuComputePipelineDesc { shader: GpuShaderId(2), entry_point: "main".into(), constants: Vec::new(), label: None };
    for dialect in [hal_dialect::SASS, hal_dialect::MIDGARD, hal_dialect::AMDGPU, hal_dialect::INTEL_XE] {
        assert!(matches!(build_hal_render_pipeline(&render, None, &desc, dialect, &limits), Err(GpuError::Unsupported(_))));
        assert!(matches!(build_hal_compute_pipeline(&compute, &kernel, dialect, &limits), Err(GpuError::Unsupported(_))));
    }
    // The AGX driver takes SPIR-V for draws alone.
    assert!(matches!(build_hal_compute_pipeline(&compute, &kernel, hal_dialect::AGX, &limits), Err(GpuError::Unsupported(_))));
    for dialect in [hal_dialect::SPIRV, hal_dialect::AGX] {
        assert_eq!(build_hal_render_pipeline(&render, None, &desc, dialect, &limits).unwrap().dialect, dialect);
    }
    assert_eq!(hal_dialect_to_shader_target(hal_dialect::NONE).unwrap(), ShaderTargetDialect::SpirV, "headless validates");
    // A kernel the host compiled for the GPU itself still goes through in its own dialect.
    let native = ShaderEntry::PrecompiledRender(PrecompiledRenderShader {
        dialect: hal_dialect::AGX, code: b"MKPAGX1".to_vec(), bindings: Vec::new(), vertex_layout: Vec::new(),
        storage: Vec::new(), storage_push_size: 0, instance_stride_words: 0, texture_count: 0,
    });
    assert_eq!(build_hal_render_pipeline(&native, None, &desc, hal_dialect::AGX, &limits).unwrap().dialect, hal_dialect::AGX);
}

#[derive(Default)]
pub struct PreparedPass<'cmd> {
    pub draws: Vec<PreparedDraw>,
    pub bindings: PassBindings<'cmd>,
}

/// Validated draw prepared during render-pass Phase 1, ready for HAL command encoding.
pub struct PreparedDraw {
    pub draw: Draw,
    pub ext: Option<DrawExt>,
    /// `(first, count)`: the instances drawn from a base instance (`Draw::inst_ranges`).
    pub inst_range: Option<[u32; 2]>,
    pub binds: DrawBinds,
    pub depth_range_word: Option<u32>,
}

impl PreparedDraw {
    /// Several draws may share one WGSL bounds block but have different
    /// viewports. Apply the draw's range immediately before copying its bytes.
    pub fn inline_uniforms<'a, 'cmd>(&self, data: &'a mut PassBindings<'cmd>) -> &'a [(u32, std::borrow::Cow<'cmd, [u8]>)] {
        let blocks = &mut data.inline_uniforms[self.binds.inline_uniforms.clone()];
        if let Some(word) = self.depth_range_word {
            let range = self.ext.as_ref().map_or([0.0, 1.0], |e| e.depth_range);
            if let Some((_, block)) = blocks.iter_mut().find(|(slot, _)| *slot == 0) {
                for (bytes, depth) in block.to_mut().chunks_exact_mut(4).skip(word as usize).zip(range) {
                    bytes.copy_from_slice(&depth.to_le_bytes());
                }
            }
        }
        blocks
    }
}

#[test]
fn shared_bounds_use_each_draws_depth_range() {
    use std::borrow::Cow;
    let original = [0x55; 16];
    let mut pass = PassBindings { inline_uniforms: vec![(0, Cow::Borrowed(&original))], ..Default::default() };
    let draw = |range| {
        let binds = DrawBinds { inline_uniforms: 0..1, ..Default::default() };
        let ext = build_draw_ext(&binds, None, None, None, range, 0);
        PreparedDraw { draw: Draw::default(), ext, inst_range: None, binds, depth_range_word: Some(1) }
    };
    let custom = [0.25f32, 0.75];
    let first = draw(Some(custom));
    let second = draw(None);
    for (d, [lo, hi]) in [(&first, custom), (&second, [0.0, 1.0]), (&first, custom)] {
        let bytes = &d.inline_uniforms(&mut pass)[0].1;
        assert_eq!(&bytes[4..8], &lo.to_le_bytes());
        assert_eq!(&bytes[8..12], &hi.to_le_bytes());
        assert_eq!(bytes[..4], original[..4]);
        assert_eq!(bytes[12..], original[12..]);
    }
    assert_eq!(original, [0x55; 16]);
}

/// Validated compute dispatch prepared during compute-pass Phase 1.
pub struct PendingDispatch {
    pub pipeline: HalId,
    pub groups: [u32; 3],
    pub indirect: HalId,
    pub indirect_offset: u64,
    pub params: Vec<u8>,
    pub buffers: Vec<HalId>,
    pub textures: Vec<HalId>,
    pub sampled: Vec<HalId>,
}

/// Builds an optional `DrawExt` when extended per-draw 3D state is active.
pub fn build_draw_ext(
    binds: &DrawBinds,
    blend_color: Option<[f32; 4]>,
    stencil_ref: Option<u32>,
    vp_override: Option<[f32; 4]>,
    depth_range: Option<[f32; 2]>,
    base_vertex: i32,
) -> Option<DrawExt> {
    let has_extra_ubufs = binds.ubufs[4..].iter().any(|u| !u.is_none());
    let mut flags = 0u32;
    if blend_color.is_some() {
        flags |= draw_ext_flags::HAS_BLEND_COLOR;
    }
    if stencil_ref.is_some() {
        flags |= draw_ext_flags::HAS_STENCIL_REF;
    }
    if vp_override.is_some() {
        flags |= draw_ext_flags::HAS_VIEWPORT;
    }
    if depth_range.is_some() {
        flags |= draw_ext_flags::HAS_DEPTH_RANGE;
    }
    if base_vertex != 0 {
        flags |= draw_ext_flags::HAS_BASE_VERTEX;
    }
    if flags == 0 && !has_extra_ubufs && binds.samplers.is_empty() {
        return None;
    }
    Some(DrawExt {
        draw_index: 0,
        flags,
        ubufs_extra: Range::default(),
        samplers: Range::default(),
        blend_color: blend_color.unwrap_or([0.0; 4]),
        stencil_ref: stencil_ref.unwrap_or(0),
        viewport_override: vp_override.unwrap_or([0.0; 4]),
        depth_range: depth_range.unwrap_or([0.0, 1.0]),
        base_vertex,
        occlusion_set: HalId::NONE,
        occlusion_query: 0,
    })
}
