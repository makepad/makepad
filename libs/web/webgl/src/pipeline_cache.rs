//! Render-pipeline cache builder, GL enum -> GpuTypes mappers, and topology/index conversion.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use makepad_web_types::{
    GpuBlendComponent, GpuBlendFactor, GpuBlendOperation, GpuBlendState, GpuBufferId,
    GpuColorTargetState, GpuColorWrite, GpuCompareFunction, GpuCullMode, GpuDepthStencilState,
    GpuFrontFace, GpuIndexFormat, GpuPrimitiveTopology, GpuRenderPipelineDesc, GpuRenderPipelineId,
    GpuShaderId, GpuStencilFaceState, GpuStencilOperation, GpuTextureFormat, GpuVertexAttribute,
    GpuVertexBufferLayout, GpuVertexFormat, GpuVertexStepMode,
};

use crate::constants as gl;
use crate::state::{
    PipelineCacheKey, VertexAttribState, WebGlContext, MAX_COLOR_ATTACHMENTS, MAX_VERTEX_ATTRIBS,
};

impl WebGlContext {
    pub(crate) fn resolve_pipeline_and_vbs(
        &mut self,
        shader: GpuShaderId,
        topology: GpuPrimitiveTopology,
        strip_index_format: Option<GpuIndexFormat>,
        color_formats: [Option<GpuTextureFormat>; MAX_COLOR_ATTACHMENTS],
        depth_stencil_format: Option<GpuTextureFormat>,
        sample_count: u32,
    ) -> Result<(GpuRenderPipelineId, Vec<(u32, GpuBufferId, u64)>, Vec<(u32, [f32; 4])>), u32> {
        let vao = self.current_vao().clone();
        let mut vb_layouts = Vec::new();
        let mut vb_binds = Vec::new();
        let mut const_attribs = Vec::new();
        let mut hasher = DefaultHasher::new();

        for loc in 0..MAX_VERTEX_ATTRIBS {
            let a = vao.attribs[loc];
            if a.enabled {
                let Some(buf_id) = a.buffer else { return Err(gl::INVALID_OPERATION); };
                let Some(buf) = self.buffers.get(&buf_id).and_then(|b| b.gpu_id) else {
                    return Err(gl::INVALID_OPERATION);
                };
                let fmt = gl_attrib_to_gpu_format(a);
                let stride = if a.stride == 0 { fmt.byte_size() as u64 } else { a.stride as u64 };
                let step = if a.divisor == 0 {
                    GpuVertexStepMode::Vertex
                } else {
                    GpuVertexStepMode::Instance { divisor: a.divisor }
                };
                let slot = vb_layouts.len() as u32;
                (loc as u32, fmt, stride, step).hash(&mut hasher);
                vb_layouts.push(GpuVertexBufferLayout {
                    array_stride: stride,
                    step_mode: step,
                    attributes: vec![GpuVertexAttribute { format: fmt, offset: 0, shader_location: loc as u32 }],
                });
                vb_binds.push((slot, buf, a.offset));
            } else {
                const_attribs.push((loc as u32, self.generic_attribs[loc]));
            }
        }

        let cull_mode = if !self.cull_face {
            GpuCullMode::None
        } else {
            match self.cull_face_mode {
                gl::FRONT => GpuCullMode::Front,
                gl::BACK | gl::FRONT_AND_BACK => GpuCullMode::Back,
                _ => GpuCullMode::None,
            }
        };
        let color_mask_bits = (self.color_mask[0] as u8)
            | ((self.color_mask[1] as u8) << 1)
            | ((self.color_mask[2] as u8) << 2)
            | ((self.color_mask[3] as u8) << 3);

        let key = PipelineCacheKey {
            shader,
            topology: topology as u8,
            front_face_cw: self.front_face == gl::CW,
            cull_mode: cull_mode as u8,
            depth_test: self.depth_test,
            depth_write: self.depth_mask,
            depth_func: self.depth_func,
            depth_bias_factor_bits: if self.polygon_offset_fill { self.polygon_offset_factor.to_bits() } else { 0 },
            depth_bias_units_bits: if self.polygon_offset_fill { self.polygon_offset_units.to_bits() } else { 0 },
            stencil_test: self.stencil_test,
            stencil_front: [
                self.stencil_front.func,
                self.stencil_front.fail,
                self.stencil_front.zfail,
                self.stencil_front.zpass,
            ],
            stencil_back: [
                self.stencil_back.func,
                self.stencil_back.fail,
                self.stencil_back.zfail,
                self.stencil_back.zpass,
            ],
            stencil_read_mask: self.stencil_front.value_mask,
            stencil_write_mask: self.stencil_front.write_mask,
            blend: self.blend,
            blend_src_rgb: self.blend_src_rgb,
            blend_dst_rgb: self.blend_dst_rgb,
            blend_src_alpha: self.blend_src_alpha,
            blend_dst_alpha: self.blend_dst_alpha,
            blend_eq_rgb: self.blend_eq_rgb,
            blend_eq_alpha: self.blend_eq_alpha,
            color_mask: color_mask_bits,
            color_formats,
            depth_stencil_format,
            sample_count,
            alpha_to_coverage: self.sample_alpha_to_coverage,
            attrib_layout_hash: hasher.finish(),
        };

        if let Some(&pipe) = self.pipeline_cache.get(&key) {
            return Ok((pipe, vb_binds, const_attribs));
        }

        let blend_state = self.blend.then(|| GpuBlendState {
            color: GpuBlendComponent {
                src_factor: map_blend_factor(self.blend_src_rgb),
                dst_factor: map_blend_factor(self.blend_dst_rgb),
                operation: map_blend_op(self.blend_eq_rgb),
            },
            alpha: GpuBlendComponent {
                src_factor: map_blend_factor(self.blend_src_alpha),
                dst_factor: map_blend_factor(self.blend_dst_alpha),
                operation: map_blend_op(self.blend_eq_alpha),
            },
        });
        let color_targets: Vec<GpuColorTargetState> = color_formats
            .iter()
            .filter_map(|opt| {
                opt.map(|format| GpuColorTargetState {
                    format,
                    blend: blend_state,
                    write_mask: GpuColorWrite(color_mask_bits),
                })
            })
            .collect();
        let depth_stencil = depth_stencil_format.map(|format| GpuDepthStencilState {
            format,
            depth_write_enabled: self.depth_test && self.depth_mask,
            depth_compare: if self.depth_test { map_compare_func(self.depth_func) } else { GpuCompareFunction::Always },
            stencil_front: GpuStencilFaceState {
                compare: if self.stencil_test { map_compare_func(self.stencil_front.func) } else { GpuCompareFunction::Always },
                fail_op: map_stencil_op(self.stencil_front.fail),
                depth_fail_op: map_stencil_op(self.stencil_front.zfail),
                pass_op: map_stencil_op(self.stencil_front.zpass),
            },
            stencil_back: GpuStencilFaceState {
                compare: if self.stencil_test { map_compare_func(self.stencil_back.func) } else { GpuCompareFunction::Always },
                fail_op: map_stencil_op(self.stencil_back.fail),
                depth_fail_op: map_stencil_op(self.stencil_back.zfail),
                pass_op: map_stencil_op(self.stencil_back.zpass),
            },
            stencil_read_mask: self.stencil_front.value_mask,
            stencil_write_mask: self.stencil_front.write_mask,
            depth_bias: if self.polygon_offset_fill { self.polygon_offset_units as i32 } else { 0 },
            depth_bias_slope_scale: if self.polygon_offset_fill { self.polygon_offset_factor } else { 0.0 },
            depth_bias_clamp: 0.0,
        });

        let desc = GpuRenderPipelineDesc {
            shader,
            fragment_shader: None,
            vertex_entry: "vertex_main".to_string(),
            fragment_entry: Some("fragment_main".to_string()),
            vertex_constants: Vec::new(),
            fragment_constants: Vec::new(),
            vertex_buffers: vb_layouts,
            topology,
            strip_index_format,
            front_face: if self.front_face == gl::CW { GpuFrontFace::Cw } else { GpuFrontFace::Ccw },
            cull_mode,
            unclipped_depth: false,
            depth_stencil,
            color_targets,
            sample_count,
            sample_mask: !0,
            alpha_to_coverage: self.sample_alpha_to_coverage,
            is_webgl: true,
            label: None,
        };
        match self.device.create_render_pipeline(desc) {
            Ok(pipe) => {
                self.pipeline_cache.insert(key, pipe);
                Ok((pipe, vb_binds, const_attribs))
            }
            Err(e) => {
                self.record_gpu_error(e);
                Err(gl::INVALID_OPERATION)
            }
        }
    }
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

pub(crate) fn convert_non_indexed_topology(mode: u32, first: u32, count: u32) -> Vec<u32> {
    match mode {
        gl::LINE_LOOP if count >= 2 => {
            let mut out = Vec::with_capacity(count as usize * 2);
            for i in 0..count {
                out.push(first + i);
                out.push(first + ((i + 1) % count));
            }
            out
        }
        gl::TRIANGLE_FAN if count >= 3 => {
            let mut out = Vec::with_capacity((count as usize - 2) * 3);
            for i in 1..(count - 1) {
                out.push(first);
                out.push(first + i);
                out.push(first + i + 1);
            }
            out
        }
        _ => Vec::new(),
    }
}

pub(crate) fn convert_indexed_topology(mode: u32, src: &[u32]) -> Vec<u32> {
    match mode {
        gl::LINE_LOOP if src.len() >= 2 => {
            let mut out = Vec::with_capacity(src.len() * 2);
            for i in 0..src.len() {
                out.push(src[i]);
                out.push(src[(i + 1) % src.len()]);
            }
            out
        }
        gl::TRIANGLE_FAN if src.len() >= 3 => {
            let mut out = Vec::with_capacity((src.len() - 2) * 3);
            for i in 1..(src.len() - 1) {
                out.push(src[0]);
                out.push(src[i]);
                out.push(src[i + 1]);
            }
            out
        }
        _ => Vec::new(),
    }
}

pub(crate) fn decode_indices(raw: &[u8], offset: usize, count: usize, ty: u32) -> Vec<u32> {
    let mut out = Vec::with_capacity(count);
    match ty {
        gl::UNSIGNED_BYTE => {
            for i in 0..count {
                if let Some(&b) = raw.get(offset + i) { out.push(u32::from(b)); }
            }
        }
        gl::UNSIGNED_SHORT => {
            for i in 0..count {
                let p = offset + i * 2;
                if p + 2 <= raw.len() { out.push(u32::from(u16::from_le_bytes([raw[p], raw[p + 1]]))); }
            }
        }
        gl::UNSIGNED_INT => {
            for i in 0..count {
                let p = offset + i * 4;
                if p + 4 <= raw.len() {
                    out.push(u32::from_le_bytes([raw[p], raw[p + 1], raw[p + 2], raw[p + 3]]));
                }
            }
        }
        _ => {}
    }
    out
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

fn map_blend_factor(f: u32) -> GpuBlendFactor {
    match f {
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
        _ => GpuBlendFactor::One,
    }
}

fn map_blend_op(op: u32) -> GpuBlendOperation {
    match op {
        gl::FUNC_SUBTRACT => GpuBlendOperation::Subtract,
        gl::FUNC_REVERSE_SUBTRACT => GpuBlendOperation::ReverseSubtract,
        gl::MIN => GpuBlendOperation::Min,
        gl::MAX => GpuBlendOperation::Max,
        _ => GpuBlendOperation::Add,
    }
}

fn map_compare_func(func: u32) -> GpuCompareFunction {
    match func {
        gl::NEVER => GpuCompareFunction::Never,
        gl::LESS => GpuCompareFunction::Less,
        gl::EQUAL => GpuCompareFunction::Equal,
        gl::LEQUAL => GpuCompareFunction::LessEqual,
        gl::GREATER => GpuCompareFunction::Greater,
        gl::NOTEQUAL => GpuCompareFunction::NotEqual,
        gl::GEQUAL => GpuCompareFunction::GreaterEqual,
        _ => GpuCompareFunction::Always,
    }
}

fn map_stencil_op(op: u32) -> GpuStencilOperation {
    match op {
        gl::ZERO => GpuStencilOperation::Zero,
        gl::REPLACE => GpuStencilOperation::Replace,
        gl::INVERT => GpuStencilOperation::Invert,
        gl::INCR => GpuStencilOperation::IncrementClamp,
        gl::DECR => GpuStencilOperation::DecrementClamp,
        gl::INCR_WRAP => GpuStencilOperation::IncrementWrap,
        gl::DECR_WRAP => GpuStencilOperation::DecrementWrap,
        _ => GpuStencilOperation::Keep,
    }
}
