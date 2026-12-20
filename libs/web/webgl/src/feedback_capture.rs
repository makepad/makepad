//! Capture linked vertex outputs using a point raster pass. Each vertex is placed at a distinct
//! texel and its output is stored at full component precision. Rows are streamed into the GL
//! buffer in draw order, including for instanced arrays.

use std::sync::Arc;
use makepad_web_types::{
    GpuBufferId, GpuColorAttachment, GpuCommand, GpuDevice, GpuLoadOp, GpuPrimitiveTopology,
    GpuRenderPassCmd as Cmd, GpuRenderTarget, GpuResourceBinding as Binding, GpuShaderId,
    GpuShaderVarType as T, GpuStoreOp, GpuTextureDesc, GpuTextureDimension, GpuTextureFormat,
    GpuTextureUsage, ReadbackTarget, WebGlProgramCompileReq, WebGlProgramReflection,
};
use crate::constants as gl;
use crate::pipeline_cache::PipelineTarget;
use crate::resources::{MAX_TF_BINDINGS, MAX_TF_INTERLEAVED_COMPONENTS};
use crate::scalar::{shader_kind, shape, ScalarKind};
use crate::state::WebGlContext;

#[derive(Debug)]
pub(crate) struct CaptureOutput {
    pub shader: GpuShaderId,
    reflection: WebGlProgramReflection,
    format: GpuTextureFormat,
    grid_offset: usize,
    binding: usize,
    byte_offset: usize,
    width: usize,
}

pub(crate) fn compile_outputs(
    device: &mut dyn GpuDevice, source: &str, vs_exts: u32, program: &WebGlProgramReflection,
    varyings: &[(String, T, u32)], mode: u32,
) -> Result<Vec<Arc<CaptureOutput>>, String> {
    let mut prefix = "mpCapture".to_string();
    while source.contains(&prefix) { prefix.push('X'); }
    let entry = format!("{prefix}Main");
    let mut original = String::new();
    let mut pos = 0;
    for (i, _) in source.match_indices("main") {
        let ident = |&c: &u8| c.is_ascii_alphanumeric() || c == b'_';
        if source.as_bytes()[..i].last().is_some_and(ident) || source.as_bytes().get(i+4).is_some_and(ident) { continue; }
        original.push_str(&source[pos..i]);
        original.push_str(&entry);
        pos = i + 4;
    }
    original.push_str(&source[pos..]);
    let grid = format!("{prefix}Grid");
    let output = format!("{prefix}Value");
    let mut offsets = [0; MAX_TF_BINDINGS];
    let mut shaders: Vec<Arc<CaptureOutput>> = Vec::new();
    let result = (|| {
        for (index, (name, ty, elements)) in varyings.iter().enumerate() {
            let (cols, rows) = shape(*ty).ok_or("Unsupported transform feedback output")?;
            let binding = if mode == gl::SEPARATE_ATTRIBS { index } else { 0 };
            let limit = if mode == gl::SEPARATE_ATTRIBS { 4 } else { MAX_TF_INTERLEAVED_COMPONENTS };
            let lanes = u64::from(*elements) * (cols * rows) as u64;
            if offsets[binding] as u64 / 4 + lanes > limit { return Err("Too many transform feedback components".into()); }
            let (vec4, zero, format) = match shader_kind(*ty) {
                Some(ScalarKind::Int) => ("ivec4", "0", GpuTextureFormat::Rgba32Sint),
                Some(ScalarKind::Uint) => ("uvec4", "0u", GpuTextureFormat::Rgba32Uint),
                _ => ("vec4", "0.0", GpuTextureFormat::Rgba32Float),
            };
            for elem in 0..*elements {
                let variable = if *elements > 1 { format!("{name}[{elem}]") } else { name.clone() };
                for col in 0..cols {
                    let value = if cols > 1 { format!("{variable}[{col}]") } else { variable.clone() };
                    let padding = format!(", {zero}").repeat(4 - rows);
                    let init = if rows == 1 { zero.to_string() } else {
                        let vector = vec4.replace('4', &rows.to_string());
                        format!("{vector}({zero})")
                    };
                    let vs = format!("{original}\nuniform highp ivec2 {grid};\nflat out highp {vec4} {output};\nvoid main() {{\n\
                        {value} = {init};\n{entry}();\n{output} = {vec4}({value}{padding});\n\
                        float x = (float(gl_VertexID - {grid}.x) + 0.5) / float({grid}.y);\n\
                        gl_Position = vec4(2.0*x-1.0, 0.0, 0.0, 1.0); gl_PointSize = 1.0;\n}}");
                    let fs = format!("#version 300 es\nprecision highp float;\nprecision highp int;\nflat in highp {vec4} {output};\nout {vec4} result;\nvoid main() {{ result = {output}; }}");
                    let (shader, reflection) = device.compile_webgl_program_with_exts(WebGlProgramCompileReq {
                        vertex_source: vs, fragment_source: fs, is_webgl2: true,
                        explicit_attrib_locations: program.attributes.iter().filter(|a| !a.name.starts_with("gl_"))
                            .map(|a| (a.name.clone(), a.location)).collect(),
                    }, vs_exts, 0).map_err(|e| format!("Transform feedback shader: {e:?}"))?;
                    let Some(uniform) = reflection.uniforms.iter().find(|u| u.name == grid) else {
                        device.destroy_shader(shader);
                        return Err("Transform feedback grid uniform missing".into());
                    };
                    shaders.push(Arc::new(CaptureOutput { shader, grid_offset: uniform.byte_offset as usize,
                        reflection, format, binding, byte_offset: offsets[binding], width: rows * 4 }));
                    offsets[binding] += rows * 4;
                }
            }
        }
        Ok(())
    })();
    if let Err(message) = result {
        for output in shaders { device.destroy_shader(output.shader); }
        return Err(message);
    }
    Ok(shaders)
}

impl CaptureOutput {
    fn bindings(
        &self, original: &WebGlProgramReflection, bindings: &[Binding], depth_slots: u32, first: u32, width: u32, draw_id: i32,
    ) -> (Vec<Binding>, u32) {
        let mut depth = 0;
        let mut bytes = vec![0; self.reflection.default_uniform_block_bytes as usize];
        let mut out = Vec::new();
        let data = bindings.iter().find_map(|b| match b { Binding::InlineUniforms { bytes, .. } => Some(bytes.as_slice()), _ => None }).unwrap_or(&[]);
        for dst in &self.reflection.uniforms {
            let Some(src) = original.uniforms.iter().find(|u| u.name == dst.name) else { continue };
            if let (Some(s), Some(d)) = (src.sampler_slot, dst.sampler_slot) {
                // Remap the original program's depth slots to the capture program.
                let count = src.size.min(dst.size).max(1);
                if depth_slots != 0 {
                    for i in 0..count {
                        depth |= (depth_slots >> (s + i) & 1) << (d + i);
                    }
                }
                if let (Some(from), Some(to)) = (original.frag_y_uniform_offset, self.reflection.frag_y_uniform_offset) {
                    // Copy each sampler's extents and addressing along with its binding.
                    let start = (from + (1 + s) * 16) as usize;
                    let target = (to + (1 + d) * 16) as usize;
                    let len = (count * 16) as usize;
                    if let (Some(view), Some(out)) = (data.get(start..start+len), bytes.get_mut(target..target+len)) {
                        out.copy_from_slice(view);
                    }
                }
                for b in bindings {
                    if matches!(b, Binding::InlineUniforms { .. }) { continue; }
                    let mut b = b.clone();
                    match &mut b {
                        Binding::Texture { binding, .. } | Binding::Sampler { binding, .. }
                            if (s..s + src.size.max(1)).contains(binding) => *binding = d + (*binding - s),
                        _ => continue,
                    }
                    out.push(b);
                }
            } else if src.block_index < 0 && dst.block_index < 0 {
                let Some((cols, rows)) = shape(src.var_type) else { continue };
                for elem in 0..src.size.max(1) {
                    for col in 0..cols as u32 {
                        let from = (src.byte_offset + elem * src.array_stride + col * src.matrix_stride) as usize;
                        let to = (dst.byte_offset + elem * dst.array_stride + col * dst.matrix_stride) as usize;
                        if let (Some(src), Some(dst)) = (data.get(from..from+rows*4), bytes.get_mut(to..to+rows*4)) { dst.copy_from_slice(src); }
                    }
                }
            }
        }
        for dst in &self.reflection.uniform_blocks {
            let Some(src) = original.uniform_blocks.iter().find(|b| b.name == dst.name) else { continue };
            for b in bindings {
                if let Binding::UniformBuffer { group, binding, buffer, offset, size } = *b {
                    if binding == src.ubo_slot { out.push(Binding::UniformBuffer { group, binding: dst.ubo_slot, buffer, offset, size }); }
                }
            }
        }
        if let Some(rt) = self.reflection.rt_uniform_offset {
            for (i, f) in [1.0f32, 1.0, 0.0, 1.0].iter().enumerate() {
                let start = rt as usize + 4*i;
                bytes[start..start+4].copy_from_slice(&f.to_ne_bytes());
            }
        }
        if let Some(off) = self.reflection.frag_y_uniform_offset {
            let pos = off as usize + 12;
            bytes[pos..pos+4].copy_from_slice(&draw_id.to_le_bytes());
        }
        bytes[self.grid_offset..self.grid_offset+4].copy_from_slice(&first.to_ne_bytes());
        bytes[self.grid_offset+4..self.grid_offset+8].copy_from_slice(&width.to_ne_bytes());
        out.push(Binding::InlineUniforms { slot: 0, bytes });
        (out, depth)
    }

    fn raster_row(&self, ctx: &mut WebGlContext, bindings: Vec<Binding>, depth_slots: u32, first: u32, width: u32, instance: u32) -> Result<Vec<u8>, u32> {
        let attrs = crate::pipeline_cache::active_attrib_kinds(&self.reflection.attributes);
        let input = ctx.vertex_input(attrs)?;
        let pipeline = ctx.resolve_pipeline(self.shader, &input,
            GpuPrimitiveTopology::PointList, None, PipelineTarget::Capture(self.format), depth_slots)?;
        let mut commands = vec![Cmd::SetPipeline(pipeline), Cmd::SetBindings(bindings)];
        input.append_commands(&mut commands);
        commands.push(Cmd::SetViewport { x: 0.0, y: 0.0, width: width as f32, height: 1.0, min_depth: 0.0, max_depth: 1.0 });
        commands.push(Cmd::SetScissorRect { x: 0, y: 0, width, height: 1 });
        commands.push(Cmd::Draw { vertex_count: width, instance_count: 1, first_vertex: first, first_instance: instance });
        let texture = ctx.device.create_texture(GpuTextureDesc {
            width, height: 1, depth_or_array_layers: 1, mip_level_count: 1, sample_count: 1,
            dimension: GpuTextureDimension::D2, format: self.format, is_array: false, is_cubemap: false,
            usage: GpuTextureUsage::RENDER_ATTACHMENT.union(GpuTextureUsage::COPY_SRC), label: None,
        }).map_err(|_| gl::OUT_OF_MEMORY)?;
        let target = GpuRenderTarget::Texture { texture, mip_level: 0, array_layer: 0 };
        let pass = GpuCommand::RenderPass { commands, label: None, depth_stencil_attachment: None,
            color_attachments: vec![GpuColorAttachment { view_format: None, target, resolve_target: None, load_op: GpuLoadOp::Clear([0.0;4]), store_op: GpuStoreOp::Store }] };
        let result = ctx.device.submit(&[pass]).and_then(|_| ctx.device.readback_texture(
            ReadbackTarget::Texture { id: texture, mip_level: 0, array_layer: 0 }, [0, 0, width, 1]));
        ctx.device.destroy_texture(texture);
        result.map_err(|_| gl::INVALID_OPERATION)
    }
}

impl WebGlContext {
    pub(crate) fn valid_feedback_bindings(&self, indexed: bool) -> bool {
        if !self.is_webgl2 { return true; }
        let tf = self.current_tf();
        let active = tf.capturing();
        if active && indexed { return false; }
        tf.bindings.iter().filter_map(|b| b.buffer).all(|id| {
            if active { return !self.tf_buffer_conflict(id); }
            !self.current_vao().attribs.iter().any(|a| a.enabled && a.buffer == Some(id))
                && !self.indexed_uniform_buffers.iter().any(|b| b.buffer == Some(id))
        })
    }

    pub(crate) fn capture_vertices(&mut self, mode: u32, first: u32, count: u32, instances: u32, draw_id: i32) -> Result<(), u32> {
        let tf = self.current_tf();
        if mode != tf.primitive { return Err(gl::INVALID_OPERATION); }
        let per_primitive = match mode { gl::POINTS => 1, gl::LINES => 2, gl::TRIANGLES => 3, _ => return Err(gl::INVALID_OPERATION) };
        let vertices = count - count % per_primitive;
        if vertices == 0 { return Ok(()); }
        let prog_id = tf.program.ok_or(gl::INVALID_OPERATION)?;
        let outputs = self.programs[&prog_id].capture_outputs.clone();
        let mut strides = [0; MAX_TF_BINDINGS];
        for out in &outputs { strides[out.binding] = out.byte_offset + out.width; }
        let mut dests: [Option<(GpuBufferId, u64)>; MAX_TF_BINDINGS] = [None; MAX_TF_BINDINGS];
        let total = u64::from(vertices) * u64::from(instances);
        for (i, &stride) in strides.iter().enumerate().filter(|(_, s)| **s != 0) {
            let slot = tf.bindings[i];
            let buf = slot.buffer.and_then(|id| self.buffers.get(&id)).ok_or(gl::INVALID_OPERATION)?;
            let available = buf.size.saturating_sub(slot.offset).min(slot.size.unwrap_or(u64::MAX));
            if tf.vertices_written.checked_add(total).is_none_or(|v| v > available / stride as u64) { return Err(gl::INVALID_OPERATION); }
            dests[i] = Some((buf.gpu_id.ok_or(gl::INVALID_OPERATION)?, slot.offset + tf.vertices_written * stride as u64));
        }
        if self.rasterizer_discard {
            if self.check_fbo_status(self.draw_framebuffer) != gl::FRAMEBUFFER_COMPLETE { return Err(gl::INVALID_FRAMEBUFFER_OPERATION); }
        } else {
            self.raster_draw_target(prog_id)?;
        }
        let (bindings, _, init, depth_slots) = self.build_draw_bindings(prog_id, false, 1, 1, draw_id)?;
        for tid in init { crate::textures_fbo::flush_tex_init(self, tid); }
        self.flush_pending_pass();
        for instance in 0..instances {
            let mut start = 0;
            while start < vertices {
                let width = (vertices - start).min(self.limits.max_texture_dim_2d);
                let mut packed = strides.map(|s| vec![0u8; width as usize * s]);
                for out in &outputs {
                    let original = &self.programs[&prog_id].reflection;
                    let (bound, depth) = out.bindings(original, &bindings, depth_slots, first + start, width, draw_id);
                    let row = out.raster_row(self, bound, depth, first + start, width, instance)?;
                    if row.len() != width as usize * 16 { return Err(gl::INVALID_OPERATION); }
                    for (dst, px) in packed[out.binding].chunks_exact_mut(strides[out.binding]).zip(row.chunks_exact(16)) {
                        dst[out.byte_offset..out.byte_offset + out.width].copy_from_slice(&px[..out.width]);
                    }
                }
                for (i, dest) in dests.iter().enumerate() {
                    let Some((id, base)) = dest else { continue };
                    let offset = base + (u64::from(instance) * u64::from(vertices) + u64::from(start)) * strides[i] as u64;
                    self.device.write_buffer(*id, offset, &packed[i]).map_err(|_| gl::INVALID_OPERATION)?;
                }
                start += width;
            }
        }
        self.current_tf_mut().vertices_written += total;
        if let Some(q) = self.active_queries.get(&gl::TRANSFORM_FEEDBACK_PRIMITIVES_WRITTEN).and_then(|id| self.queries.get_mut(id)) {
            q.result = Some(q.result.unwrap_or(0).wrapping_add((total / u64::from(per_primitive)) as u32));
        }
        Ok(())
    }
}
