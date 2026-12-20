//! Render-pipeline cache builder, GL enum -> GpuTypes mappers, and topology/index conversion.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use makepad_web_types::{
    GpuBlendComponent, GpuBlendFactor, GpuBlendState, GpuBufferId,
    GpuColorTargetState, GpuColorWrite, GpuCompareFunction, GpuCullMode, GpuDepthStencilState,
    GpuError, GpuFrontFace, GpuIndexFormat, GpuPrimitiveTopology, GpuRenderPassCmd, GpuRenderPipelineDesc, GpuRenderPipelineId,
    GpuShaderId, GpuStencilFaceState, GpuTextureFormat,
    GpuVertexAttribute, GpuVertexBufferLayout, GpuVertexFormat, GpuVertexStepMode, WebGlActiveAttrib,
};

use crate::constants as gl;
use crate::pipeline_pass::ResolvedTargetInfo;
use crate::scalar::{shader_kind, shape, ScalarKind};
use crate::state::{
    PipelineCacheKey, VertexAttribState, WebGlContext, MAX_COLOR_ATTACHMENTS, MAX_VERTEX_ATTRIBS,
};

#[derive(Clone, Copy)]
enum VertexSource {
    Buffer { buffer: GpuBufferId, offset: u64, stride: u64, step: GpuVertexStepMode, format: GpuVertexFormat },
    Constant { values: [f32; 4], format: GpuVertexFormat },
}

pub(crate) struct VertexInput {
    sources: [Option<VertexSource>; MAX_VERTEX_ATTRIBS],
    pub buffer_slots: u32,
    pub const_slots: u32,
    layout_hash: u64,
}

pub(crate) enum PipelineTarget<'a> {
    Draw(&'a ResolvedTargetInfo),
    Capture(GpuTextureFormat),
}

impl VertexInput {
    pub fn len(&self) -> usize { (self.buffer_slots | self.const_slots).count_ones() as usize }

    pub fn append_commands(&self, out: &mut Vec<GpuRenderPassCmd>) {
        let mut slot = 0;
        for (location, &source) in self.sources.iter().enumerate() {
            let Some(source) = source else { continue };
            out.push(match source {
                VertexSource::Buffer { buffer, offset, .. } => GpuRenderPassCmd::SetVertexBuffer { slot, buffer, offset, size: None },
                VertexSource::Constant { values, .. } => GpuRenderPassCmd::SetConstantVertexAttrib { location: location as u32, values },
            });
            slot += 1;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum PipelineProbe { FloatBlend, DepthClamp, RenderSnorm, Wireframe, SharedExponent }

impl WebGlContext {
    pub(crate) fn supports_pipeline(&mut self, probe: PipelineProbe) -> bool {
        if let Some(&answer) = self.pipeline_support.get(&probe) { return answer; }
        let Some(answer) = self.probe_pipeline(probe) else { return false; };
        self.pipeline_support.insert(probe, answer);
        answer
    }

    /// Whether the device makes a pipeline with this optional state; `None` when it had no room to try.
    fn probe_pipeline(&mut self, probe: PipelineProbe) -> Option<bool> {
        use makepad_web_types::WebGlProgramCompileReq;
        let wireframe = matches!(probe, PipelineProbe::Wireframe);
        let req = WebGlProgramCompileReq {
            vertex_source: "#version 300 es
void main() { gl_Position = vec4(gl_VertexID == 1 ? 1.0 : -1.0, gl_VertexID == 2 ? 1.0 : -1.0, 0.0, 1.0); }".into(),
            fragment_source: if matches!(probe, PipelineProbe::Wireframe | PipelineProbe::SharedExponent) { "#version 300 es
precision highp float; out vec4 color; void main() { color = vec4(1.0); }" } else { "#version 300 es
precision highp float; layout(location=0) out float r;
                layout(location=1) out vec2 rg; layout(location=2) out vec4 rgba;
                void main() { r=1.0; rg=vec2(1.0); rgba=vec4(1.0); }" }.into(),
            is_webgl2: true, explicit_attrib_locations: Vec::new(),
        };
        let Ok((shader, reflection)) = self.device.compile_webgl_program(req) else { return None };
        let blend = GpuBlendComponent { dst_factor: GpuBlendFactor::One, ..Default::default() };
        let formats: &[GpuTextureFormat] = match probe {
            PipelineProbe::Wireframe => &[GpuTextureFormat::Rgba8Unorm],
            PipelineProbe::SharedExponent => &[GpuTextureFormat::Rgb9e5Ufloat],
            PipelineProbe::RenderSnorm => &[GpuTextureFormat::R8Snorm, GpuTextureFormat::Rg8Snorm, GpuTextureFormat::Rgba8Snorm],
            _ => &[GpuTextureFormat::R32Float, GpuTextureFormat::Rg32Float, GpuTextureFormat::Rgba32Float],
        };
        let blending = matches!(probe, PipelineProbe::FloatBlend | PipelineProbe::RenderSnorm | PipelineProbe::SharedExponent);
        let unclipped_depth = matches!(probe, PipelineProbe::DepthClamp);
        let result = self.device.create_render_pipeline(GpuRenderPipelineDesc {
            shader, fragment_shader: None, vertex_entry: "vertex_main".into(), fragment_entry: Some("fragment_main".into()),
            vertex_constants: Vec::new(), fragment_constants: Vec::new(), vertex_buffers: Vec::new(),
            topology: GpuPrimitiveTopology::TriangleList, strip_index_format: None, front_face: GpuFrontFace::Ccw,
            cull_mode: GpuCullMode::None, unclipped_depth, depth_stencil: None,
            color_targets: formats.iter().map(|&format| Some(GpuColorTargetState {
                format, blend: blending.then_some(GpuBlendState { color: blend, alpha: blend }), write_mask: GpuColorWrite(15),
            })).collect(),
            sample_count: 1, sample_mask: !0, alpha_to_coverage: false, is_webgl: true, depth_slots: 0, label: None,
        });
        let result = result.and_then(|pipeline| {
            let supported = if wireframe { self.probe_triangle_edges(pipeline, &reflection) } else { Ok(true) };
            self.device.destroy_render_pipeline(pipeline);
            supported
        });
        self.device.destroy_shader(shader);
        match result {
            Ok(supported) => Some(supported),
            Err(makepad_web_types::GpuError::OutOfMemory(_) | makepad_web_types::GpuError::QuotaExceeded(_)) => None,
            Err(_) => Some(false),
        }
    }

    /// Some drivers accept the draw flag but fill the triangle. Check a diagonal
    /// edge and the interior on an isolated single-sample target once per context.
    fn probe_triangle_edges(&mut self, pipeline: GpuRenderPipelineId, reflection: &makepad_web_types::WebGlProgramReflection)
        -> Result<bool, makepad_web_types::GpuError> {
        use makepad_web_types::{GpuColorAttachment, GpuCommand, GpuLoadOp, GpuRenderPassCmd as Cmd, GpuRenderTarget,
            GpuResourceBinding, GpuStoreOp, GpuTextureDesc, GpuTextureDimension, GpuTextureUsage, ReadbackTarget};
        let Some(rt) = reflection.rt_uniform_offset else { return Ok(false) };
        let mut bytes = vec![0; reflection.default_uniform_block_bytes as usize];
        bytes[rt as usize..rt as usize+4].copy_from_slice(&1.0f32.to_le_bytes());
        let texture = self.device.create_texture(GpuTextureDesc {
            width: 8, height: 8, depth_or_array_layers: 1, mip_level_count: 1, sample_count: 1,
            dimension: GpuTextureDimension::D2, format: GpuTextureFormat::Rgba8Unorm, is_array: false, is_cubemap: false,
            usage: GpuTextureUsage::RENDER_ATTACHMENT.union(GpuTextureUsage::COPY_SRC), label: None,
        })?;
        let pass = GpuCommand::RenderPass {
            color_attachments: vec![GpuColorAttachment {
                view_format: None, target: GpuRenderTarget::Texture { texture, mip_level: 0, array_layer: 0 },
                resolve_target: None, load_op: GpuLoadOp::Clear([0.0;4]), store_op: GpuStoreOp::Store,
            }],
            depth_stencil_attachment: None, label: None,
            commands: vec![Cmd::SetPipeline(pipeline), Cmd::SetWireframe(true),
                Cmd::SetBindings(vec![GpuResourceBinding::InlineUniforms { slot: 0, bytes }]),
                Cmd::Draw { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 }],
        };
        let row = self.device.submit(&[pass]).and_then(|_| self.device.readback_texture(
            ReadbackTarget::Texture { id: texture, mip_level: 0, array_layer: 0 }, [1, 4, 6, 1]));
        self.device.destroy_texture(texture);
        let row = row?;
        Ok(row.len() == 24 && row[0] == 0 && row[20] == 0 && (row[8] == 255 || row[12] == 255))
    }

    /// The samples of a pixel that `sampleCoverage` lets through on a target of `samples`.
    pub(crate) fn coverage_mask(&self, samples: u32) -> u32 {
        if !self.sample_coverage || samples <= 1 { return !0; }
        let covered = (self.sample_coverage_value * samples as f32).round() as u32;
        let mask = (1 << covered) - 1;
        (if self.sample_coverage_invert { !mask } else { mask }) & ((1 << samples) - 1)
    }

    /// The state at `raster_uniform_offset`: the sample coverage, the sample count, the standard
    /// sample positions in eighths of a pixel (four bits each, x in the low half), the clip planes.
    pub(crate) fn raster_uniforms(&self, samples: u32) -> [u32; 4] {
        let positions = match samples { 4 => 0x7531_5173, 2 => 0x0026_0026, _ => 0x0004_0004 };
        [self.coverage_mask(samples), samples.max(1), positions, self.clip_planes]
    }

    pub(crate) fn valid_draw_inputs(&self, last_vertex: u32, instances: u32) -> bool {
        let Some(p) = self.current_program.and_then(|id| self.programs.get(&id)) else { return false };
        let active = active_attrib_kinds(&p.reflection.attributes);
        for (attr, kind) in self.current_vao().attribs.iter().zip(active) {
            if !attr.enabled { continue; }
            let Some(id) = attr.buffer else { return false };
            if kind.is_none() { continue; }
            let Some(buffer) = self.buffers.get(&id) else { return false };
            let size = u64::from(gl_attrib_to_gpu_format(*attr).byte_size());
            let stride = if attr.stride == 0 { size } else { u64::from(attr.stride) };
            let last = if attr.divisor == 0 { last_vertex } else { (instances - 1) / attr.divisor };
            let end = u64::from(last) * stride + size;
            if end > buffer.size.saturating_sub(attr.offset) { return false; }
        }
        true
    }

    pub(crate) fn has_per_vertex_input(&self) -> bool {
        self.current_program.and_then(|id| self.programs.get(&id)).is_some_and(|p| {
            active_attrib_kinds(&p.reflection.attributes).iter().zip(&self.current_vao().attribs)
                .any(|(kind, attr)| kind.is_some() && attr.enabled && attr.divisor == 0)
        })
    }

    /// Disabled active attributes still take a slot, fed from the generic value. A buffer
    /// an earlier draw bound there must not feed it, so resolve the slots before pass splits.
    pub(crate) fn vertex_input(&self, active_kinds: [Option<ScalarKind>; MAX_VERTEX_ATTRIBS]) -> Result<VertexInput, u32> {
        let vao = self.current_vao();
        // Allocate the pipeline's stream and attribute vectors only on a cache miss.
        let mut sources = [None; MAX_VERTEX_ATTRIBS];
        let mut buffer_slots = 0u32;
        let mut const_slots = 0u32;
        let mut slot = 0;
        let mut hasher = DefaultHasher::new();

        for loc in 0..MAX_VERTEX_ATTRIBS {
            let a = vao.attribs[loc];
            if a.enabled && a.buffer.is_none() { return Err(gl::INVALID_OPERATION); }
            let Some(exp) = active_kinds[loc] else { continue; };
            if a.enabled {
                let Some(buf_id) = a.buffer else { return Err(gl::INVALID_OPERATION); };
                let Some(buf) = self.buffers.get(&buf_id).and_then(|b| b.gpu_id) else {
                    return Err(gl::INVALID_OPERATION);
                };
                if self.is_webgl2 {
                    let buf_kind = match a.ty {
                        _ if !a.integer => ScalarKind::Float,
                        gl::BYTE | gl::SHORT | gl::INT => ScalarKind::Int,
                        _ => ScalarKind::Uint,
                    };
                    if buf_kind != exp { return Err(gl::INVALID_OPERATION); }
                }
                let fmt = gl_attrib_to_gpu_format(a);
                let stride = if a.stride == 0 { fmt.byte_size() as u64 } else { a.stride as u64 };
                let step = if a.divisor == 0 {
                    GpuVertexStepMode::Vertex
                } else {
                    GpuVertexStepMode::Instance { divisor: a.divisor }
                };
                (loc as u32, fmt, stride, step).hash(&mut hasher);
                buffer_slots |= 1 << slot;
                sources[loc] = Some(VertexSource::Buffer { buffer: buf, offset: a.offset, stride, step, format: fmt });
            } else {
                let gkind = self.generic_attrib_kinds[loc];
                if self.is_webgl2 && gkind != exp { return Err(gl::INVALID_OPERATION); }
                let const_fmt = match gkind {
                    ScalarKind::Int => GpuVertexFormat::Sint32x4,
                    ScalarKind::Uint => GpuVertexFormat::Uint32x4,
                    ScalarKind::Float => GpuVertexFormat::Float32x4,
                };
                // A layout with no buffer bound: every vertex reads the constant.
                (loc as u32, u8::MAX, gkind as u8).hash(&mut hasher);
                const_slots |= 1 << slot;
                sources[loc] = Some(VertexSource::Constant { values: self.generic_attribs[loc], format: const_fmt });
            }
            slot += 1;
        }
        Ok(VertexInput { sources, buffer_slots, const_slots, layout_hash: hasher.finish() })
    }

    /// `depth_slots`: the colour samplers that read depth textures.
    pub(crate) fn resolve_pipeline(
        &mut self,
        shader: GpuShaderId,
        input: &VertexInput,
        topology: GpuPrimitiveTopology,
        strip_index_format: Option<GpuIndexFormat>,
        target: PipelineTarget<'_>,
        depth_slots: u32,
    ) -> Result<GpuRenderPipelineId, u32> {
        let (draw, color_formats) = match target {
            PipelineTarget::Draw(info) => (Some(info), info.color_formats),
            PipelineTarget::Capture(format) => {
                let mut formats = [None; MAX_COLOR_ATTACHMENTS];
                formats[0] = Some(format);
                (None, formats)
            }
        };
        let capture = draw.is_none();
        let color_rgb_no_alpha = draw.map_or([false; MAX_COLOR_ATTACHMENTS], |t| t.color_rgb_no_alpha);
        let depth_stencil_format = draw.and_then(|t| t.depth_stencil_format);
        let has_depth = draw.is_some_and(|t| t.has_depth);
        let has_stencil = draw.is_some_and(|t| t.has_stencil);
        let sample_count = draw.map_or(1, |t| t.sample_count);
        let cull_mode = if !self.cull_face {
            GpuCullMode::None
        } else {
            match self.cull_face_mode {
                gl::FRONT => GpuCullMode::Front,
                gl::BACK => GpuCullMode::Back,
                _ => GpuCullMode::None,
            }
        };
        let color_targets = std::array::from_fn(|i| {
            let format = color_formats[i]?;
            let buffer = &self.draw_buffers[i];
            let opaque = color_rgb_no_alpha[i];
            let blend = (buffer.blend && !capture && format_is_blendable(format)).then(|| {
                let component = |channel: usize| GpuBlendComponent {
                    src_factor: map_blend_factor(buffer.factors[2 * channel]).unwrap_or_default(),
                    dst_factor: map_blend_factor(buffer.factors[2 * channel + 1]).unwrap_or_default(),
                    operation: buffer.equations[channel],
                };
                let mut color = component(0);
                if opaque {
                    for factor in [&mut color.src_factor, &mut color.dst_factor] {
                        *factor = match *factor {
                            GpuBlendFactor::DstAlpha => GpuBlendFactor::One,
                            GpuBlendFactor::OneMinusDstAlpha | GpuBlendFactor::SrcAlphaSaturated => GpuBlendFactor::Zero,
                            other => other,
                        };
                    }
                }
                GpuBlendState { color, alpha: component(1) }
            });
            let mask = if capture { 15 } else { crate::blit_clear::mask_bits(buffer.mask) };
            Some(GpuColorTargetState { format, blend, write_mask: GpuColorWrite(if opaque { mask & 7 } else { mask }) })
        });
        // A vertex-stage Y flip reverses winding. Swap the front face to keep GL's.
        let y_flipped = draw.is_some_and(|t| t.is_2d_fbo != (self.clip_origin == gl::UPPER_LEFT_EXT));
        let front_face_cw = (self.front_face == gl::CW) != y_flipped;
        let offset = has_depth && matches!(topology, GpuPrimitiveTopology::TriangleList | GpuPrimitiveTopology::TriangleStrip)
            && if self.polygon_mode == gl::LINE_WEBGL { self.polygon_offset_line } else { self.polygon_offset_fill };
        let sample_mask = if capture { !0 } else { self.coverage_mask(sample_count) };
        // Cache the state the native pipeline will receive. Settings for a
        // disabled test must take effect only when the test becomes active.
        let depth = has_depth && self.depth_test;
        let stencil = has_stencil && self.stencil_test;
        let key = PipelineCacheKey {
            shader,
            topology,
            strip_index_format,
            front_face_cw,
            cull_mode,
            depth_write: depth && self.depth_mask,
            depth_func: if depth { self.depth_func } else { GpuCompareFunction::Always },
            depth_bias_factor_bits: if offset { self.polygon_offset_factor.to_bits() } else { 0 },
            depth_bias: if offset { self.polygon_offset_units as i32 } else { 0 },
            depth_bias_clamp_bits: if offset { self.polygon_offset_clamp.to_bits() } else { 0 },
            depth_clamp: self.depth_clamp,
            stencil_front: if stencil { self.stencil_front.ops } else { GpuStencilFaceState::default() },
            stencil_back: if stencil { self.stencil_back.ops } else { GpuStencilFaceState::default() },
            stencil_read_mask: if stencil { self.stencil_front.value_mask & 0xff } else { 0 },
            stencil_write_mask: if stencil { self.stencil_front.write_mask & 0xff } else { 0 },
            color_targets,
            depth_stencil_format,
            sample_count,
            sample_mask,
            alpha_to_coverage: !capture && self.sample_alpha_to_coverage,
            depth_slots,
            attrib_layout_hash: input.layout_hash,
        };

        match self.pipeline_cache.get(&key) {
            Some(Some(pipe)) => return Ok(*pipe),
            Some(None) => return Err(gl::INVALID_OPERATION),
            None => {}
        }

        let color_targets = sparse_color_targets(&key.color_targets);
        let depth_stencil = depth_stencil_format.map(|format| GpuDepthStencilState {
            format,
            depth_write_enabled: key.depth_write,
            depth_compare: key.depth_func,
            stencil_front: key.stencil_front,
            stencil_back: key.stencil_back,
            stencil_read_mask: key.stencil_read_mask,
            stencil_write_mask: key.stencil_write_mask,
            depth_bias: key.depth_bias,
            depth_bias_slope_scale: f32::from_bits(key.depth_bias_factor_bits),
            depth_bias_clamp: f32::from_bits(key.depth_bias_clamp_bits),
        });

        let desc = GpuRenderPipelineDesc {
            shader,
            fragment_shader: None,
            vertex_entry: "vertex_main".to_string(),
            fragment_entry: Some("fragment_main".to_string()),
            vertex_constants: Vec::new(),
            fragment_constants: Vec::new(),
            vertex_buffers: input.sources.iter().enumerate().filter_map(|(loc, &source)| {
                let (array_stride, step_mode, format) = match source? {
                    VertexSource::Buffer { stride, step, format, .. } => (stride, step, format),
                    VertexSource::Constant { format, .. } => (16, GpuVertexStepMode::Vertex, format),
                };
                Some(GpuVertexBufferLayout {
                    array_stride, step_mode,
                    attributes: vec![GpuVertexAttribute { format, offset: 0, shader_location: loc as u32 }],
                })
            }).collect(),
            topology,
            strip_index_format,
            front_face: if front_face_cw { GpuFrontFace::Cw } else { GpuFrontFace::Ccw },
            cull_mode,
            unclipped_depth: key.depth_clamp,
            depth_stencil,
            color_targets,
            sample_count,
            sample_mask,
            alpha_to_coverage: key.alpha_to_coverage,
            is_webgl: true,
            depth_slots,
            label: None,
        };
        // Capture submits its own pass immediately. Regular draws can overlap native
        // compilation with recording the rest of the pass, including other cache misses.
        let result = if capture { self.device.create_render_pipeline(desc) }
            else { self.device.begin_render_pipeline(desc) };
        match result {
            Ok(pipe) => {
                self.pipeline_cache.insert(key, Some(pipe));
                if !capture { self.compiling_pipelines.push((key, pipe)); }
                Ok(pipe)
            }
            Err(e) => Err(self.pipeline_error(key, e)),
        }
    }

    fn pipeline_error(&mut self, key: PipelineCacheKey, error: GpuError) -> u32 {
        if matches!(error, GpuError::Validation(_) | GpuError::ShaderCompile(_) | GpuError::Unsupported(_)) {
            self.pipeline_cache.insert(key, None);
        } else {
            self.pipeline_cache.remove(&key);
        }
        self.map_gpu_error(error)
    }

    pub(crate) fn finish_draw_pipelines(&mut self) {
        if self.compiling_pipelines.is_empty() { return; }
        let mut pending = std::mem::take(&mut self.compiling_pipelines);
        let mut failed = std::collections::HashSet::new();
        for (key, pipe) in pending.drain(..) {
            if let Err(e) = self.device.finish_render_pipeline(pipe) {
                let code = self.pipeline_error(key, e);
                if self.context_lost { return; }
                self.record_error(code);
                failed.insert(pipe);
            }
        }
        self.compiling_pipelines = pending;
        if failed.is_empty() { return; }
        if let Some(pass) = &mut self.pending_pass {
            // Each recorded draw starts with its own pipeline and complete bindings.
            // Keep clears, query boundaries and draws with independent pipelines.
            use makepad_web_types::GpuRenderPassCmd as Cmd;
            let mut skip = false;
            pass.commands.retain(|cmd| {
                match cmd {
                    Cmd::SetPipeline(id) => skip = failed.contains(id),
                    Cmd::Draw { .. } | Cmd::DrawIndexed { .. } => return !std::mem::take(&mut skip),
                    _ => {}
                }
                !skip
            });
            pass.reads = Default::default();
        }
    }
}

/// Color target states indexed by attachment slot up to the last populated draw buffer.
fn sparse_color_targets(targets: &[Option<GpuColorTargetState>; MAX_COLOR_ATTACHMENTS]) -> Vec<Option<GpuColorTargetState>> {
    let len = targets.iter().rposition(Option::is_some).map_or(0, |i| i + 1);
    targets[..len].to_vec()
}

pub(crate) fn unblended_color_targets(
    formats: &[Option<GpuTextureFormat>; MAX_COLOR_ATTACHMENTS],
    write_masks: [u8; MAX_COLOR_ATTACHMENTS],
) -> Vec<Option<GpuColorTargetState>> {
    sparse_color_targets(&std::array::from_fn(|i| Some(GpuColorTargetState {
        format: formats[i]?, blend: None, write_mask: GpuColorWrite(write_masks[i]),
    })))
}

/// Whether a colour target of `fmt` can blend: not integer, depth or stencil formats.
pub(crate) fn format_is_blendable(fmt: GpuTextureFormat) -> bool {
    use GpuTextureFormat::*;
    !fmt.is_depth_stencil()
        && !matches!(
            fmt,
            R8Uint | R8Sint | Rg8Uint | Rg8Sint | R16Uint | R16Sint | Rg16Uint | Rg16Sint | R32Uint | R32Sint
                | Rg32Uint | Rg32Sint | Rgba8Uint | Rgba8Sint | Rgba16Uint | Rgba16Sint | Rgba32Uint | Rgba32Sint | Rgb10a2Uint
        )
}

/// Base numeric kind expected at each active attribute location.
pub(crate) fn active_attrib_kinds(attributes: &[WebGlActiveAttrib]) -> [Option<ScalarKind>; MAX_VERTEX_ATTRIBS] {
    let mut kinds = [None; MAX_VERTEX_ATTRIBS];
    for a in attributes {
        if a.name.starts_with("gl_") { continue; }
        let kind = shader_kind(a.var_type).unwrap_or(ScalarKind::Float);
        let cols = shape(a.var_type).map_or(1, |(cols, _)| cols as u32) * a.size.max(1);
        for i in 0..cols {
            if let Some(l) = a.location.checked_add(i).filter(|&l| (l as usize) < MAX_VERTEX_ATTRIBS) {
                kinds[l as usize] = Some(kind);
            }
        }
    }
    kinds
}

pub(crate) fn map_topology(mode: u32) -> Option<GpuPrimitiveTopology> {
    match mode {
        gl::POINTS => Some(GpuPrimitiveTopology::PointList),
        gl::LINES | gl::LINE_LOOP => Some(GpuPrimitiveTopology::LineList),
        gl::LINE_STRIP => Some(GpuPrimitiveTopology::LineStrip),
        gl::TRIANGLES | gl::TRIANGLE_FAN => Some(GpuPrimitiveTopology::TriangleList),
        gl::TRIANGLE_STRIP => Some(GpuPrimitiveTopology::TriangleStrip),
        _ => None,
    }
}

/// Convert a GL stream to independent primitives, preserving vertex IDs and winding.
/// A first-vertex rasterizer needs a cyclic rotation for flat shading in GL's default
/// last-vertex convention. A fan's first provoking vertex is the rim, never the center.
pub(crate) fn primitive_indices(
    mode: u32, indices: impl Iterator<Item = u32>, restart: Option<u32>,
    provoking: Option<u32>, max_bytes: u64,
) -> Result<Vec<u8>, u32> {
    let last = provoking == Some(gl::LAST_VERTEX_CONVENTION_WEBGL);
    let mut bytes = Vec::new();
    let mut emit = |vertices: &[u32]| -> Result<(), u32> {
        let size = vertices.len() * 4;
        if bytes.len() as u64 + size as u64 > max_bytes { return Err(gl::OUT_OF_MEMORY); }
        bytes.try_reserve(size).map_err(|_| gl::OUT_OF_MEMORY)?;
        for v in vertices { bytes.extend_from_slice(&v.to_le_bytes()); }
        Ok(())
    };
    let (mut first, mut a, mut b, mut n) = (0, 0, 0, 0usize);
    for v in indices {
        if Some(v) == restart {
            if mode == gl::LINE_LOOP && n >= 2 { emit(&if last { [first, b] } else { [b, first] })?; }
            n = 0;
            continue;
        }
        if n == 0 { first = v; }
        match mode {
            gl::POINTS => emit(&[v])?,
            gl::LINES if n % 2 == 1 => emit(&if last { [v, b] } else { [b, v] })?,
            gl::LINE_STRIP | gl::LINE_LOOP if n >= 1 => emit(&if last { [v, b] } else { [b, v] })?,
            gl::TRIANGLES if n % 3 == 2 => emit(&if last { [v, a, b] } else { [a, b, v] })?,
            gl::TRIANGLE_STRIP if n >= 2 => {
                let mut tri = if n % 2 == 0 { [a, b, v] } else { [a, v, b] };
                if last { tri.rotate_left(if n % 2 == 0 { 2 } else { 1 }); }
                emit(&tri)?;
            }
            gl::TRIANGLE_FAN if n >= 2 => {
                let tri = match provoking {
                    Some(gl::FIRST_VERTEX_CONVENTION_WEBGL) => [b, v, first],
                    Some(gl::LAST_VERTEX_CONVENTION_WEBGL) => [v, first, b],
                    _ => [first, b, v],
                };
                emit(&tri)?;
            }
            _ => {}
        }
        (a, b) = (b, v);
        n += 1;
    }
    if mode == gl::LINE_LOOP && n >= 2 { emit(&if last { [first, b] } else { [b, first] })?; }
    Ok(bytes)
}

fn gl_attrib_to_gpu_format(a: VertexAttribState) -> GpuVertexFormat {
    use GpuVertexFormat::*;
    match (a.ty, a.size, a.normalized) {
        (gl::BYTE, 1, false) => Sint8, (gl::BYTE, 2, false) => Sint8x2,
        (gl::BYTE, 3, false) => Sint8x3, (gl::BYTE, _, false) => Sint8x4,
        (gl::BYTE, 1, true) => Snorm8, (gl::BYTE, 2, true) => Snorm8x2,
        (gl::BYTE, 3, true) => Snorm8x3, (gl::BYTE, _, true) => Snorm8x4,
        (gl::UNSIGNED_BYTE, 1, false) => Uint8, (gl::UNSIGNED_BYTE, 2, false) => Uint8x2,
        (gl::UNSIGNED_BYTE, 3, false) => Uint8x3, (gl::UNSIGNED_BYTE, _, false) => Uint8x4,
        (gl::UNSIGNED_BYTE, 1, true) => Unorm8, (gl::UNSIGNED_BYTE, 2, true) => Unorm8x2,
        (gl::UNSIGNED_BYTE, 3, true) => Unorm8x3, (gl::UNSIGNED_BYTE, _, true) => Unorm8x4,
        (gl::SHORT, 1, false) => Sint16, (gl::SHORT, 2, false) => Sint16x2,
        (gl::SHORT, 3, false) => Sint16x3, (gl::SHORT, _, false) => Sint16x4,
        (gl::SHORT, 1, true) => Snorm16, (gl::SHORT, 2, true) => Snorm16x2,
        (gl::SHORT, 3, true) => Snorm16x3, (gl::SHORT, _, true) => Snorm16x4,
        (gl::UNSIGNED_SHORT, 1, false) => Uint16, (gl::UNSIGNED_SHORT, 2, false) => Uint16x2,
        (gl::UNSIGNED_SHORT, 3, false) => Uint16x3, (gl::UNSIGNED_SHORT, _, false) => Uint16x4,
        (gl::UNSIGNED_SHORT, 1, true) => Unorm16, (gl::UNSIGNED_SHORT, 2, true) => Unorm16x2,
        (gl::UNSIGNED_SHORT, 3, true) => Unorm16x3, (gl::UNSIGNED_SHORT, _, true) => Unorm16x4,
        (gl::HALF_FLOAT | gl::HALF_FLOAT_OES, 1, _) => Float16,
        (gl::HALF_FLOAT | gl::HALF_FLOAT_OES, 2, _) => Float16x2,
        (gl::HALF_FLOAT | gl::HALF_FLOAT_OES, 3, _) => Float16x3,
        (gl::HALF_FLOAT | gl::HALF_FLOAT_OES, _, _) => Float16x4,
        (gl::INT, 1, _) => Sint32, (gl::INT, 2, _) => Sint32x2,
        (gl::INT, 3, _) => Sint32x3, (gl::INT, _, _) => Sint32x4,
        (gl::UNSIGNED_INT, 1, _) => Uint32, (gl::UNSIGNED_INT, 2, _) => Uint32x2,
        (gl::UNSIGNED_INT, 3, _) => Uint32x3, (gl::UNSIGNED_INT, _, _) => Uint32x4,
        (gl::UNSIGNED_INT_2_10_10_10_REV | gl::INT_2_10_10_10_REV, _, _) => Unorm10_10_10_2,
        (_, 1, _) => Float32, (_, 2, _) => Float32x2, (_, 3, _) => Float32x3, _ => Float32x4,
    }
}

pub(crate) fn map_blend_factor(f: u32) -> Option<GpuBlendFactor> {
    Some(match f {
        gl::ZERO => GpuBlendFactor::Zero,
        gl::ONE => GpuBlendFactor::One,
        gl::SRC_COLOR => GpuBlendFactor::Src,
        gl::ONE_MINUS_SRC_COLOR => GpuBlendFactor::OneMinusSrc,
        gl::SRC_ALPHA => GpuBlendFactor::SrcAlpha,
        gl::ONE_MINUS_SRC_ALPHA => GpuBlendFactor::OneMinusSrcAlpha,
        gl::DST_COLOR => GpuBlendFactor::Dst,
        gl::ONE_MINUS_DST_COLOR => GpuBlendFactor::OneMinusDst,
        gl::DST_ALPHA => GpuBlendFactor::DstAlpha,
        gl::ONE_MINUS_DST_ALPHA => GpuBlendFactor::OneMinusDstAlpha,
        gl::SRC_ALPHA_SATURATE => GpuBlendFactor::SrcAlphaSaturated,
        gl::CONSTANT_COLOR | gl::CONSTANT_ALPHA => GpuBlendFactor::Constant,
        gl::ONE_MINUS_CONSTANT_COLOR | gl::ONE_MINUS_CONSTANT_ALPHA => GpuBlendFactor::OneMinusConstant,
        _ => return None,
    })
}
