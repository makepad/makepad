#![forbid(unsafe_code)]

//! Shader entries, `GpuRenderPipelineDesc -> RenderStateDesc` conversion,
//! `GpuSamplerDesc -> HalSamplerDesc` mapping, and HAL render/compute pipeline blob assembly.

use makepad_hal::buffers::CmdWriter;
use makepad_hal::types::{
    dialect as hal_dialect, draw_ext_flags, pipeline_binding, pipeline_blend, render_state_flags,
    ComputeDesc, ComputeSamplerDesc, Draw, DrawExt, HalSamplerDesc, Id as HalId, PipelineDesc,
    Range, RenderStateDesc, SampledImageBinding, StorageBinding, StorageImageBinding,
};
use makepad_web_gpu_shader::{
    CompiledShaderBlob, CompiledWebGlProgram, CompiledWgslModule, ShaderTargetDialect,
};
use makepad_web_types::{
    GpuAddressMode, GpuBlendFactor, GpuBlendOperation, GpuCompareFunction, GpuComputePipelineDesc,
    GpuCullMode, GpuError, GpuFilterMode, GpuFrontFace, GpuPrimitiveTopology,
    GpuRenderPipelineDesc, GpuSamplerDesc, GpuStencilFaceState, GpuStencilOperation,
    GpuVertexBufferLayout, GpuVertexStepMode,
};

use crate::texture::map_texture_format;
use crate::vertex_repack::{unpacked_word_count, words_to_le_bytes};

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

/// Compiled shader held inside `HalGpuDevice`.
pub enum ShaderEntry {
    WebGl(CompiledWebGlProgram),
    Wgsl(CompiledWgslModule),
    PrecompiledRender(PrecompiledRenderShader),
    PrecompiledCompute(PrecompiledComputeShader),
}

/// Live render pipeline metadata held inside `HalGpuDevice`.
pub struct RenderPipelineEntry {
    pub hal_id: HalId,
    pub desc: GpuRenderPipelineDesc,
    pub render_state: RenderStateDesc,
    pub vertex_sig: u64,
    pub vertex_stride_words: u32,
    pub instance_stride_words: u32,
    pub texture_slots: u32,
    pub storage_slots: u32,
    pub custom_ubo_count: u32,
}

/// Live compute pipeline metadata held inside `HalGpuDevice`.
pub struct ComputePipelineEntry {
    pub hal_id: HalId,
    pub desc: GpuComputePipelineDesc,
    pub compute_desc: ComputeDesc,
    pub buffer_count: usize,
    pub texture_count: usize,
    pub sampled_count: usize,
}

pub fn hal_dialect_to_shader_target(hal_d: u32) -> ShaderTargetDialect {
    match hal_d {
        hal_dialect::MSL => ShaderTargetDialect::Msl,
        hal_dialect::HLSL => ShaderTargetDialect::Hlsl,
        hal_dialect::GLSL => ShaderTargetDialect::GlslEs300,
        _ => ShaderTargetDialect::SpirV,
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

/// Converts a full WebGL/WebGPU render pipeline descriptor into HAL's 72-byte `RenderStateDesc`.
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

    rs.color_write_mask = [0; 4];
    rs.blend_enable = [0; 4];
    for (i, target) in desc.color_targets.iter().take(4).enumerate() {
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

pub struct BuiltRenderPipeline {
    pub dialect: u32,
    pub blob: Vec<u8>,
    pub render_state: RenderStateDesc,
    pub vertex_stride_words: u32,
    pub instance_stride_words: u32,
    pub texture_slots: u32,
    pub storage_slots: u32,
    pub custom_ubo_count: u32,
}

pub fn build_hal_render_pipeline(
    shader: &ShaderEntry,
    desc: &GpuRenderPipelineDesc,
    target_dialect: u32,
) -> Result<BuiltRenderPipeline, GpuError> {
    if desc.color_targets.len() > 4 {
        return Err(GpuError::Validation(
            "render pipeline exceeds max_color_attachments (4)".into(),
        ));
    }
    let render_state = build_render_state_desc(desc);
    let mut color_formats = [0u32; 4];
    let mut outputs = 0u32;
    for (i, t) in desc.color_targets.iter().enumerate() {
        color_formats[i] = map_texture_format(t.format)?;
        outputs |= 1 << i;
    }
    if outputs == 0 {
        outputs = 1;
    }

    match shader {
        ShaderEntry::PrecompiledRender(pre) => {
            let (vb_w, inst_w, _) = unpacked_layout_metrics(&desc.vertex_buffers);
            let pdesc = PipelineDesc {
                outputs,
                color_formats,
                instance_stride: pre.instance_stride_words.max(inst_w),
                storage_push_size: pre.storage_push_size,
                blend: pipeline_blend::RAW,
                ..Default::default()
            };
            let blob = CmdWriter::pipeline_blob_with_state(
                pdesc,
                &pre.code,
                &pre.bindings,
                &pre.vertex_layout,
                &render_state,
            );
            let custom_ubos = pre.bindings.len().saturating_sub(pipeline_binding::BUFFERS) as u32;
            Ok(BuiltRenderPipeline {
                dialect: pre.dialect,
                blob,
                render_state,
                vertex_stride_words: vb_w,
                instance_stride_words: pre.instance_stride_words.max(inst_w),
                texture_slots: pre.texture_count,
                storage_slots: pre.storage.len() as u32,
                custom_ubo_count: custom_ubos,
            })
        }
        ShaderEntry::WebGl(prog) => {
            let (vb_w, inst_w, vlayout) = unpacked_layout_metrics(&desc.vertex_buffers);
            let code = match &prog.blob {
                CompiledShaderBlob::Text(s) => s.as_bytes().to_vec(),
                CompiledShaderBlob::SpirV(w) => words_to_le_bytes(w),
            };
            let tex_slots = prog
                .reflection
                .uniforms
                .iter()
                .filter_map(|u| u.sampler_slot)
                .map(|s| s + 1)
                .max()
                .unwrap_or(0);
            let ubo_count = prog.reflection.uniform_blocks.len().min(8);
            let mut bindings = vec![
                pipeline_binding::NONE,
                pipeline_binding::NONE,
                pipeline_binding::NONE,
                pipeline_binding::NONE,
                pipeline_binding::NONE,
                tex_slots,
            ];
            for i in 0..ubo_count {
                bindings.push(2 + i as u32);
            }
            let pdesc = PipelineDesc {
                outputs,
                color_formats,
                instance_stride: inst_w,
                blend: pipeline_blend::RAW,
                ..Default::default()
            };
            let blob = CmdWriter::pipeline_blob_with_state(
                pdesc,
                &code,
                &bindings,
                &vlayout,
                &render_state,
            );
            Ok(BuiltRenderPipeline {
                dialect: target_dialect,
                blob,
                render_state,
                vertex_stride_words: vb_w,
                instance_stride_words: inst_w,
                texture_slots: tex_slots,
                storage_slots: 0,
                custom_ubo_count: ubo_count as u32,
            })
        }
        ShaderEntry::Wgsl(module) => {
            let (vb_w, inst_w, vlayout) = unpacked_layout_metrics(&desc.vertex_buffers);
            let code = match &module.blob {
                CompiledShaderBlob::Text(s) => s.as_bytes().to_vec(),
                CompiledShaderBlob::SpirV(w) => words_to_le_bytes(w),
            };
            let bindings = vec![
                pipeline_binding::NONE,
                pipeline_binding::NONE,
                pipeline_binding::NONE,
                pipeline_binding::NONE,
                pipeline_binding::NONE,
                0,
            ];
            let pdesc = PipelineDesc {
                outputs,
                color_formats,
                instance_stride: inst_w,
                blend: pipeline_blend::RAW,
                ..Default::default()
            };
            let blob = CmdWriter::pipeline_blob_with_state(
                pdesc,
                &code,
                &bindings,
                &vlayout,
                &render_state,
            );
            Ok(BuiltRenderPipeline {
                dialect: target_dialect,
                blob,
                render_state,
                vertex_stride_words: vb_w,
                instance_stride_words: inst_w,
                texture_slots: 0,
                storage_slots: 0,
                custom_ubo_count: 0,
            })
        }
        ShaderEntry::PrecompiledCompute(_) => Err(GpuError::Validation(
            "cannot create render pipeline from compute-only shader".into(),
        )),
    }
}

pub struct BuiltComputePipeline {
    pub dialect: u32,
    pub blob: Vec<u8>,
    pub compute_desc: ComputeDesc,
    pub buffer_count: usize,
    pub texture_count: usize,
    pub sampled_count: usize,
}

pub fn build_hal_compute_pipeline(
    shader: &ShaderEntry,
    _desc: &GpuComputePipelineDesc,
    target_dialect: u32,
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
                buffer_count: pre.buffers.len(),
                texture_count: pre.textures.len(),
                sampled_count: pre.sampled.len(),
            })
        }
        ShaderEntry::Wgsl(module) => {
            let code = match &module.blob {
                CompiledShaderBlob::Text(s) => s.as_bytes().to_vec(),
                CompiledShaderBlob::SpirV(w) => words_to_le_bytes(w),
            };
            let wg = module
                .reflection
                .entry_points
                .first()
                .map(|ep| ep.workgroup_size)
                .unwrap_or([1, 1, 1]);
            let compute_desc = ComputeDesc {
                workgroup: [wg[0].max(1), wg[1].max(1), wg[2].max(1)],
                param_binding: u32::MAX,
                group_count_offset: u32::MAX,
                ..Default::default()
            };
            let blob = CmdWriter::compute_pipeline_blob(
                PipelineDesc::default(),
                &code,
                compute_desc,
                &[],
                &[],
            );
            Ok(BuiltComputePipeline {
                dialect: target_dialect,
                blob,
                compute_desc,
                buffer_count: 0,
                texture_count: 0,
                sampled_count: 0,
            })
        }
        ShaderEntry::WebGl(_) | ShaderEntry::PrecompiledRender(_) => Err(GpuError::Validation(
            "cannot create compute pipeline from render shader".into(),
        )),
    }
}

/// Validated draw prepared during render-pass Phase 1, ready for HAL command encoding.
pub struct PreparedDraw {
    pub draw: Draw,
    pub ext: Option<DrawExt>,
    pub ubufs_extra: [HalId; 4],
    pub textures: Vec<HalId>,
    pub storage: Vec<HalId>,
    pub samplers: Vec<HalSamplerDesc>,
    pub inline_uniforms: Vec<(u32, Vec<u8>)>,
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
    ubufs: &[HalId; 8],
    samplers: &[HalSamplerDesc],
    blend_color: Option<[f32; 4]>,
    stencil_ref: Option<u32>,
    vp_override: Option<[f32; 4]>,
    depth_range: Option<[f32; 2]>,
    base_vertex: i32,
) -> Option<DrawExt> {
    let has_extra_ubufs = ubufs[4..8].iter().any(|u| !u.is_none());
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
    if flags == 0 && !has_extra_ubufs && samplers.is_empty() {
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
    })
}
