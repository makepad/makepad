//! Lazy render-pass batching, FBO completeness validation, and draw command recording.

use makepad_web_types::{
    GpuBufferDesc, GpuBufferId, GpuBufferUsage, GpuColorAttachment, GpuCommand,
    GpuDepthStencilAttachment, GpuIndexFormat, GpuLoadOp, GpuPrimitiveTopology, GpuRenderPassCmd,
    GpuRenderPipelineId, GpuRenderTarget, GpuResourceBinding, GpuStoreOp, GpuTextureFormat,
    GpuShaderVarType as T, GpuTextureId, GpuTextureViewDimension,
};

use crate::constants as gl;
use crate::pipeline_cache::{
    convert_indexed_topology, convert_non_indexed_topology, decode_indices, map_topology,
};
use crate::state::{
    FboAttachment, PendingRenderPass, WebGlContext, MAX_COLOR_ATTACHMENTS, MAX_TEXTURE_UNITS,
};

struct ResolvedTargetInfo {
    target_width: u32,
    target_height: u32,
    is_2d_fbo: bool,
    sample_count: u32,
    color_formats: [Option<GpuTextureFormat>; MAX_COLOR_ATTACHMENTS],
    depth_stencil_format: Option<GpuTextureFormat>,
    color_attachments: Vec<GpuColorAttachment>,
    depth_stencil_attachment: Option<GpuDepthStencilAttachment>,
    attached_textures: Vec<GpuTextureId>,
}

type PreparedDraw = (
    GpuRenderPipelineId,
    Vec<(u32, GpuBufferId, u64)>,
    Vec<(u32, [f32; 4])>,
    Vec<GpuResourceBinding>,
    u32,
    u32,
);

impl WebGlContext {
    pub(crate) fn flush_pending_pass(&mut self) {
        self.emulated_index_cursor = 0;
        let Some(pass) = self.pending_pass.take() else { return; };
        if self.context_lost { return; }
        let cmd = GpuCommand::RenderPass {
            color_attachments: pass.color_attachments,
            depth_stencil_attachment: pass.depth_stencil_attachment,
            commands: pass.commands,
            label: Some(if pass.fbo_id.is_some() { "webgl-fbo-pass" } else { "webgl-canvas-pass" }.to_string()),
        };
        if let Err(e) = self.device.submit(&[cmd]) {
            self.record_gpu_error(e);
        }
    }

    pub(crate) fn check_fbo_status(&self, fbo_id: Option<u64>) -> u32 {
        if self.context_lost { return 0; }
        let Some(id) = fbo_id else { return gl::FRAMEBUFFER_COMPLETE; };
        let Some(fbo) = self.framebuffers.get(&id) else {
            return gl::FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT;
        };
        let mut any = false;
        let mut first_dims: Option<(u32, u32)> = None;
        let mut first_samples: Option<u32> = None;

        let mut check_slot = |att: Option<FboAttachment>, need_color: bool, need_depth: bool, need_stencil: bool| -> Option<u32> {
            let att = att?;
            any = true;
            let (w, h, fmt, samples) = match att {
                FboAttachment::Texture { tex_id, level, .. } => {
                    let tex = self.textures.get(&tex_id)?;
                    if tex.deleted || tex.width == 0 || tex.height == 0 {
                        return Some(gl::FRAMEBUFFER_INCOMPLETE_ATTACHMENT);
                    }
                    ((tex.width >> level).max(1), (tex.height >> level).max(1), tex.format, 1u32)
                }
                FboAttachment::Renderbuffer { rbo_id } => {
                    let rbo = self.renderbuffers.get(&rbo_id)?;
                    if rbo.deleted || rbo.width == 0 || rbo.height == 0 {
                        return Some(gl::FRAMEBUFFER_INCOMPLETE_ATTACHMENT);
                    }
                    (rbo.width, rbo.height, rbo.format, rbo.samples.max(1))
                }
            };
            if (need_color && (fmt.is_depth_stencil() || fmt.is_compressed()))
                || (need_depth && !fmt.has_depth())
                || (need_stencil && !fmt.has_stencil())
            {
                return Some(gl::FRAMEBUFFER_INCOMPLETE_ATTACHMENT);
            }
            if let Some((fw, fh)) = first_dims {
                if !self.is_webgl2 && (fw != w || fh != h) {
                    return Some(gl::FRAMEBUFFER_INCOMPLETE_DIMENSIONS);
                }
            } else {
                first_dims = Some((w, h));
            }
            if let Some(fs) = first_samples {
                if fs != samples { return Some(gl::FRAMEBUFFER_INCOMPLETE_MULTISAMPLE); }
            } else {
                first_samples = Some(samples);
            }
            None
        };

        for slot in fbo.color {
            if let Some(err) = check_slot(slot, true, false, false) { return err; }
        }
        if let Some(err) = check_slot(fbo.depth, false, true, false) { return err; }
        if let Some(err) = check_slot(fbo.stencil, false, false, true) { return err; }
        if let Some(err) = check_slot(fbo.depth_stencil, false, true, true) { return err; }
        if !any { gl::FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT } else { gl::FRAMEBUFFER_COMPLETE }
    }

    fn resolve_draw_target(&self) -> Option<ResolvedTargetInfo> {
        let Some(fbo_id) = self.draw_framebuffer else {
            let mut color_formats = [None; MAX_COLOR_ATTACHMENTS];
            color_formats[0] = Some(GpuTextureFormat::Bgra8Unorm);
            let ds_fmt = (self.options.depth || self.options.stencil).then_some(GpuTextureFormat::Depth24PlusStencil8);
            let ds_att = ds_fmt.map(|_| GpuDepthStencilAttachment {
                target: GpuRenderTarget::Canvas(self.surface_id),
                depth_load_op: self.options.depth.then_some(GpuLoadOp::Load),
                depth_store_op: self.options.depth.then_some(GpuStoreOp::Store),
                depth_read_only: false,
                stencil_load_op: self.options.stencil.then_some(GpuLoadOp::Load),
                stencil_store_op: self.options.stencil.then_some(GpuStoreOp::Store),
                stencil_read_only: false,
            });
            return Some(ResolvedTargetInfo {
                target_width: self.drawing_buffer_width.max(1),
                target_height: self.drawing_buffer_height.max(1),
                is_2d_fbo: false,
                sample_count: if self.options.antialias { 4 } else { 1 },
                color_formats,
                depth_stencil_format: ds_fmt,
                color_attachments: vec![GpuColorAttachment {
                    target: GpuRenderTarget::Canvas(self.surface_id),
                    resolve_target: None,
                    load_op: GpuLoadOp::Load,
                    store_op: GpuStoreOp::Store,
                }],
                depth_stencil_attachment: ds_att,
                attached_textures: Vec::new(),
            });
        };

        let fbo = self.framebuffers.get(&fbo_id)?;
        let mut color_formats = [None; MAX_COLOR_ATTACHMENTS];
        let mut color_attachments = Vec::new();
        let mut attached_textures = Vec::new();
        let (mut target_w, mut target_h, mut is_2d_fbo, mut sample_count) = (0u32, 0u32, true, 1u32);

        let resolve_att = |att: FboAttachment| -> Option<(GpuRenderTarget, GpuTextureFormat, u32, u32, bool, u32, GpuTextureId)> {
            match att {
                FboAttachment::Texture { tex_id, textarget, level, layer } => {
                    let t = self.textures.get(&tex_id)?;
                    let gid = t.gpu_id?;
                    let is_cube = matches!(textarget, gl::TEXTURE_CUBE_MAP_POSITIVE_X..=gl::TEXTURE_CUBE_MAP_NEGATIVE_Z);
                    Some((
                        GpuRenderTarget::Texture { texture: gid, mip_level: level, array_layer: layer },
                        t.format, (t.width >> level).max(1), (t.height >> level).max(1), !is_cube, 1, gid,
                    ))
                }
                FboAttachment::Renderbuffer { rbo_id } => {
                    let r = self.renderbuffers.get(&rbo_id)?;
                    let gid = r.gpu_id?;
                    Some((
                        GpuRenderTarget::Texture { texture: gid, mip_level: 0, array_layer: 0 },
                        r.format, r.width, r.height, true, r.samples.max(1), gid,
                    ))
                }
            }
        };

        for (i, &buf_enum) in fbo.draw_buffers.iter().enumerate() {
            if buf_enum == gl::NONE { continue; }
            let slot_idx = buf_enum.saturating_sub(gl::COLOR_ATTACHMENT0) as usize;
            if let Some((rt, fmt, w, h, is2d, samples, tid)) =
                fbo.color.get(slot_idx).and_then(|o| *o).and_then(resolve_att)
            {
                if target_w == 0 { target_w = w; target_h = h; is_2d_fbo = is2d; sample_count = samples; }
                color_formats[i] = Some(fmt);
                color_attachments.push(GpuColorAttachment {
                    target: rt, resolve_target: None, load_op: GpuLoadOp::Load, store_op: GpuStoreOp::Store,
                });
                attached_textures.push(tid);
            }
        }

        let mut depth_stencil_format = None;
        let mut depth_stencil_attachment = None;
        if let Some((rt, fmt, w, h, is2d, samples, tid)) =
            fbo.depth_stencil.or(fbo.depth).or(fbo.stencil).and_then(resolve_att)
        {
            if target_w == 0 { target_w = w; target_h = h; is_2d_fbo = is2d; sample_count = samples; }
            depth_stencil_format = Some(fmt);
            depth_stencil_attachment = Some(GpuDepthStencilAttachment {
                target: rt,
                depth_load_op: fmt.has_depth().then_some(GpuLoadOp::Load),
                depth_store_op: fmt.has_depth().then_some(GpuStoreOp::Store),
                depth_read_only: false,
                stencil_load_op: fmt.has_stencil().then_some(GpuLoadOp::Load),
                stencil_store_op: fmt.has_stencil().then_some(GpuStoreOp::Store),
                stencil_read_only: false,
            });
            attached_textures.push(tid);
        }

        Some(ResolvedTargetInfo {
            target_width: target_w.max(1),
            target_height: target_h.max(1),
            is_2d_fbo,
            sample_count,
            color_formats,
            depth_stencil_format,
            color_attachments,
            depth_stencil_attachment,
            attached_textures,
        })
    }

    fn ensure_fresh_clear_pass(&mut self) -> bool {
        if self.draw_framebuffer.is_none() { self.dirty = true; }
        let need_flush = self.pending_pass.as_ref()
            .is_some_and(|p| p.fbo_id != self.draw_framebuffer || !p.commands.is_empty());
        if need_flush { self.flush_pending_pass(); }
        if self.pending_pass.is_none() {
            let Some(info) = self.resolve_draw_target() else { return false; };
            self.pending_pass = Some(PendingRenderPass {
                fbo_id: self.draw_framebuffer,
                attached_textures: info.attached_textures,
                color_attachments: info.color_attachments,
                depth_stencil_attachment: info.depth_stencil_attachment,
                commands: Vec::new(),
            });
        }
        self.pending_pass.is_some()
    }

    pub(crate) fn clear_current_target(&mut self, mask: u32) {
        if self.is_lost() { return; }
        let valid = gl::COLOR_BUFFER_BIT | gl::DEPTH_BUFFER_BIT | gl::STENCIL_BUFFER_BIT;
        if (mask & !valid) != 0 { self.record_error(gl::INVALID_VALUE); return; }
        if mask == 0 || self.rasterizer_discard { return; }
        if self.check_fbo_status(self.draw_framebuffer) != gl::FRAMEBUFFER_COMPLETE {
            self.record_error(gl::INVALID_FRAMEBUFFER_OPERATION);
            return;
        }
        if !self.ensure_fresh_clear_pass() { return; }
        if let Some(pass) = self.pending_pass.as_mut() {
            if (mask & gl::COLOR_BUFFER_BIT) != 0 {
                let c = self.clear_color.map(|v| v as f64);
                for att in &mut pass.color_attachments { att.load_op = GpuLoadOp::Clear(c); }
            }
            if let Some(ds) = pass.depth_stencil_attachment.as_mut() {
                if (mask & gl::DEPTH_BUFFER_BIT) != 0 && ds.depth_load_op.is_some() {
                    ds.depth_load_op = Some(GpuLoadOp::Clear(self.clear_depth));
                }
                if (mask & gl::STENCIL_BUFFER_BIT) != 0 && ds.stencil_load_op.is_some() {
                    ds.stencil_load_op = Some(GpuLoadOp::Clear(self.clear_stencil as u32));
                }
            }
        }
    }

    pub(crate) fn clear_buffer_color(&mut self, drawbuffer: i32, rgba: [f64; 4]) {
        if self.is_lost() { return; }
        if drawbuffer < 0 || drawbuffer as usize >= MAX_COLOR_ATTACHMENTS {
            self.record_error(gl::INVALID_VALUE);
            return;
        }
        if self.ensure_fresh_clear_pass() {
            if let Some(att) = self.pending_pass.as_mut().and_then(|p| p.color_attachments.get_mut(drawbuffer as usize)) {
                att.load_op = GpuLoadOp::Clear(rgba);
            }
        }
    }

    pub(crate) fn clear_buffer_depth_stencil(&mut self, depth: Option<f32>, stencil: Option<u32>) {
        if self.is_lost() { return; }
        if self.ensure_fresh_clear_pass() {
            if let Some(ds) = self.pending_pass.as_mut().and_then(|p| p.depth_stencil_attachment.as_mut()) {
                if let Some(d) = depth { ds.depth_load_op = Some(GpuLoadOp::Clear(d)); }
                if let Some(s) = stencil { ds.stencil_load_op = Some(GpuLoadOp::Clear(s)); }
            }
        }
    }

    fn build_draw_bindings(
        &self,
        prog_id: u64,
        is_2d_fbo: bool,
        target_height: u32,
    ) -> Result<(Vec<GpuResourceBinding>, Vec<GpuTextureId>), u32> {
        let mut bindings = Vec::new();
        let mut sampled_textures = Vec::new();
        let Some(prog) = self.programs.get(&prog_id) else { return Ok((bindings, sampled_textures)); };

        if !prog.default_uniform_data.is_empty() {
            let mut udata = prog.default_uniform_data.clone();
            let y_flip: f32 = if is_2d_fbo { -1.0 } else { 1.0 };
            if let Some(off) = prog.reflection.rt_uniform_offset {
                let o = off as usize;
                if o + 16 <= udata.len() {
                    let rt = [y_flip, target_height as f32, self.depth_range[0], self.depth_range[1]];
                    for (i, f) in rt.iter().enumerate() {
                        udata[o + i * 4..o + i * 4 + 4].copy_from_slice(&f.to_le_bytes());
                    }
                }
            }
            if let Some(off) = prog.reflection.frag_y_uniform_offset {
                let o = off as usize;
                if o + 8 <= udata.len() {
                    let fy = if y_flip >= 0.0 { [target_height as f32, -1.0f32] } else { [0.0f32, 1.0f32] };
                    udata[o..o + 4].copy_from_slice(&fy[0].to_le_bytes());
                    udata[o + 4..o + 8].copy_from_slice(&fy[1].to_le_bytes());
                }
            }
            bindings.push(GpuResourceBinding::InlineUniforms { slot: 0, bytes: udata });
        }

        // WebGL 2: a buffer range bound for an active uniform block must hold at least its
        // UNIFORM_BLOCK_DATA_SIZE, else the draw generates INVALID_OPERATION. (A block with no
        // buffer bound is still drawn with its slot unbound.)
        for block in &prog.reflection.uniform_blocks {
            let bp = prog.ubo_bindings.get(&block.index).copied().unwrap_or(0) as usize;
            let Some(slot) = self.indexed_uniform_buffers.get(bp) else { continue };
            let Some(buf) = slot.buffer.and_then(|id| self.buffers.get(&id)) else { continue };
            let Some(gpu_buf) = buf.gpu_id else { continue };
            let bound = slot.size.unwrap_or_else(|| buf.size.saturating_sub(slot.offset));
            if bound < u64::from(block.byte_size) { return Err(gl::INVALID_OPERATION); }
            bindings.push(GpuResourceBinding::UniformBuffer {
                group: 0, binding: block.ubo_slot, buffer: gpu_buf, offset: slot.offset, size: slot.size,
            });
        }

        for (&sampler_slot, &tex_unit) in &prog.sampler_units {
            let idx = tex_unit as usize;
            if idx >= MAX_TEXTURE_UNITS { continue; }
            let u = &self.texture_units[idx];
            // The unit's texture of the target the sampler's reflected type reads.
            let var_type = prog.reflection.uniforms.iter().find(|r| {
                r.sampler_slot.is_some_and(|base| sampler_slot >= base && sampler_slot - base < r.size.max(1))
            }).map(|r| r.var_type);
            let picked = match var_type {
                Some(T::SamplerCube | T::SamplerCubeShadow) => u.tex_cube,
                Some(T::Sampler3d | T::ISampler3d | T::USampler3d) => u.tex_3d,
                Some(T::Sampler2dArray | T::Sampler2dArrayShadow | T::ISampler2dArray | T::USampler2dArray) => u.tex_2d_array,
                Some(_) => u.tex_2d,
                None => u.tex_2d.or(u.tex_cube).or(u.tex_3d).or(u.tex_2d_array),
            };
            if let Some(tex) = picked.and_then(|id| self.textures.get(&id)) {
                if let Some(gpu_tex) = tex.gpu_id {
                    let dim = match tex.target {
                        Some(gl::TEXTURE_CUBE_MAP) => GpuTextureViewDimension::Cube,
                        Some(gl::TEXTURE_3D) => GpuTextureViewDimension::D3,
                        Some(gl::TEXTURE_2D_ARRAY) => GpuTextureViewDimension::D2Array,
                        _ => GpuTextureViewDimension::D2,
                    };
                    sampled_textures.push(gpu_tex);
                    bindings.push(GpuResourceBinding::Texture {
                        group: 0, binding: sampler_slot, texture: gpu_tex,
                        base_mip: 0, mip_count: tex.mip_levels, base_layer: 0, layer_count: tex.depth_or_layers, dimension: dim,
                    });
                    let sampler = self.bound_samplers[idx]
                        .and_then(|sid| self.samplers.get(&sid))
                        .map(|s| s.sampler_desc())
                        .unwrap_or_else(|| tex.sampler_desc());
                    bindings.push(GpuResourceBinding::Sampler { group: 0, binding: sampler_slot, sampler });
                }
            }
        }
        Ok((bindings, sampled_textures))
    }

    fn upload_emulated_indices(&mut self, indices_u32: &[u32]) -> Result<(GpuBufferId, u64, u64), u32> {
        let mut bytes = Vec::with_capacity(indices_u32.len() * 4);
        for &idx in indices_u32 { bytes.extend_from_slice(&idx.to_le_bytes()); }
        let byte_len = bytes.len() as u64;
        let needed_end = self.emulated_index_cursor.saturating_add(byte_len.max(4));
        let buf_id = if let Some((id, _)) = self.emulated_index_buf.filter(|&(_, cap)| cap >= needed_end) {
            id
        } else {
            // Flush any draws referencing the old buffer before destroying and reallocating it.
            if self.emulated_index_cursor > 0 {
                self.flush_pending_pass();
            }
            if let Some((old, _)) = self.emulated_index_buf.take() { self.device.destroy_buffer(old); }
            let cap = byte_len.max(4).next_power_of_two().max(4096);
            let id = self.device.create_buffer(GpuBufferDesc {
                size: cap,
                usage: GpuBufferUsage::INDEX.union(GpuBufferUsage::COPY_DST),
                label: Some("webgl-emulated-ib".to_string()),
            }).map_err(|e| { self.record_gpu_error(e); gl::OUT_OF_MEMORY })?;
            self.emulated_index_buf = Some((id, cap));
            id
        };
        let write_off = self.emulated_index_cursor;
        if let Err(e) = self.device.write_buffer(buf_id, write_off, &bytes) {
            self.record_gpu_error(e);
            return Err(gl::OUT_OF_MEMORY);
        }
        self.emulated_index_cursor = write_off.saturating_add(byte_len.max(4));
        Ok((buf_id, write_off, byte_len))
    }

    fn prepare_draw_pass(&mut self, mode: u32, index_fmt: Option<GpuIndexFormat>) -> Result<PreparedDraw, u32> {
        let Some(prog_id) = self.current_program else { return Err(gl::INVALID_OPERATION); };
        let Some(shader) = self.programs.get(&prog_id).and_then(|p| p.link_status.then_some(p.gpu_shader).flatten()) else {
            return Err(gl::INVALID_OPERATION);
        };
        if self.check_fbo_status(self.draw_framebuffer) != gl::FRAMEBUFFER_COMPLETE {
            return Err(gl::INVALID_FRAMEBUFFER_OPERATION);
        }
        let Some(info) = self.resolve_draw_target() else { return Err(gl::INVALID_FRAMEBUFFER_OPERATION); };
        let topology = map_topology(mode).ok_or(gl::INVALID_ENUM)?;
        let strip_fmt = matches!(topology, GpuPrimitiveTopology::LineStrip | GpuPrimitiveTopology::TriangleStrip)
            .then_some(index_fmt).flatten();
        let (bindings, sampled) = self.build_draw_bindings(prog_id, info.is_2d_fbo, info.target_height)?;

        let must_flush = self.pending_pass.as_ref().is_some_and(|p| {
            p.fbo_id != self.draw_framebuffer || sampled.iter().any(|st| p.attached_textures.contains(st))
        });
        if must_flush { self.flush_pending_pass(); }

        let (pipe, vbs, consts) = self.resolve_pipeline_and_vbs(
            shader, topology, strip_fmt, info.color_formats, info.depth_stencil_format, info.sample_count,
        )?;
        if self.pending_pass.is_none() {
            self.pending_pass = Some(PendingRenderPass {
                fbo_id: self.draw_framebuffer,
                attached_textures: info.attached_textures,
                color_attachments: info.color_attachments,
                depth_stencil_attachment: info.depth_stencil_attachment,
                commands: Vec::new(),
            });
        }
        Ok((pipe, vbs, consts, bindings, info.target_width, info.target_height))
    }

    fn push_common_draw_cmds(&mut self, (pipe, vbs, consts, bindings, tw, th): PreparedDraw) {
        let Some(pass) = self.pending_pass.as_mut() else { return; };
        pass.commands.push(GpuRenderPassCmd::SetPipeline(pipe));
        if !bindings.is_empty() { pass.commands.push(GpuRenderPassCmd::SetBindings(bindings)); }
        for (slot, buffer, offset) in vbs {
            pass.commands.push(GpuRenderPassCmd::SetVertexBuffer { slot, buffer, offset, size: None });
        }
        for (location, values) in consts {
            pass.commands.push(GpuRenderPassCmd::SetConstantVertexAttrib { location, values });
        }
        pass.commands.push(GpuRenderPassCmd::SetViewport {
            x: self.viewport[0] as f32, y: self.viewport[1] as f32,
            width: self.viewport[2].max(0) as f32, height: self.viewport[3].max(0) as f32,
            min_depth: self.depth_range[0], max_depth: self.depth_range[1],
        });
        let (sx, sy, sw, sh) = if self.scissor_test {
            let x = self.scissor_box[0].max(0) as u32;
            let y = self.scissor_box[1].max(0) as u32;
            (x, y, (self.scissor_box[2].max(0) as u32).min(tw.saturating_sub(x)), (self.scissor_box[3].max(0) as u32).min(th.saturating_sub(y)))
        } else { (0, 0, tw, th) };
        pass.commands.push(GpuRenderPassCmd::SetScissorRect { x: sx, y: sy, width: sw, height: sh });
        pass.commands.push(GpuRenderPassCmd::SetBlendConstant(self.blend_color));
        pass.commands.push(GpuRenderPassCmd::SetStencilReference(self.stencil_front.ref_val as u32));
    }

    pub(crate) fn draw_arrays_impl(&mut self, mode: u32, first: i32, count: i32, instance_count: i32) {
        if self.is_lost() { return; }
        if map_topology(mode).is_none() { self.record_error(gl::INVALID_ENUM); return; }
        if first < 0 || count < 0 || instance_count < 0 { self.record_error(gl::INVALID_VALUE); return; }
        if count == 0 || instance_count == 0 || self.rasterizer_discard { return; }
        if self.draw_framebuffer.is_none() { self.dirty = true; }

        if mode == gl::LINE_LOOP || mode == gl::TRIANGLE_FAN {
            let emulated = convert_non_indexed_topology(mode, first as u32, count as u32);
            if emulated.is_empty() { return; }
            let Ok((ib, ib_off, ib_sz)) = self.upload_emulated_indices(&emulated) else { return; };
            let emu_mode = if mode == gl::LINE_LOOP { gl::LINES } else { gl::TRIANGLES };
            match self.prepare_draw_pass(emu_mode, Some(GpuIndexFormat::Uint32)) {
                Ok(prep) => {
                    self.push_common_draw_cmds(prep);
                    if let Some(pass) = self.pending_pass.as_mut() {
                        pass.commands.push(GpuRenderPassCmd::SetIndexBuffer { buffer: ib, format: GpuIndexFormat::Uint32, offset: ib_off, size: Some(ib_sz) });
                        pass.commands.push(GpuRenderPassCmd::DrawIndexed { index_count: emulated.len() as u32, instance_count: instance_count as u32, first_index: 0, base_vertex: 0, first_instance: 0 });
                    }
                }
                Err(code) => self.record_error(code),
            }
            return;
        }

        match self.prepare_draw_pass(mode, None) {
            Ok(prep) => {
                self.push_common_draw_cmds(prep);
                if let Some(pass) = self.pending_pass.as_mut() {
                    pass.commands.push(GpuRenderPassCmd::Draw {
                        vertex_count: count as u32, instance_count: instance_count as u32, first_vertex: first as u32, first_instance: 0,
                    });
                }
            }
            Err(code) => self.record_error(code),
        }
    }

    pub(crate) fn draw_elements_impl(&mut self, mode: u32, count: i32, ty: u32, offset: i64, instance_count: i32) {
        if self.is_lost() { return; }
        if map_topology(mode).is_none() { self.record_error(gl::INVALID_ENUM); return; }
        let elem_bytes: usize = match ty {
            gl::UNSIGNED_BYTE => 1,
            gl::UNSIGNED_SHORT => 2,
            gl::UNSIGNED_INT if self.is_webgl2 || self.enabled_extensions.contains("OES_element_index_uint") => 4,
            _ => { self.record_error(gl::INVALID_ENUM); return; }
        };
        if count < 0 || offset < 0 || instance_count < 0 { self.record_error(gl::INVALID_VALUE); return; }
        if (offset as usize) % elem_bytes != 0 { self.record_error(gl::INVALID_OPERATION); return; }
        let Some(ebo) = self.current_vao().element_array_buffer.and_then(|id| self.buffers.get(&id)) else {
            self.record_error(gl::INVALID_OPERATION);
            return;
        };
        let Some(ebo_gpu_id) = ebo.gpu_id else { self.record_error(gl::INVALID_OPERATION); return; };
        if (offset as u64).saturating_add((count as u64).saturating_mul(elem_bytes as u64)) > ebo.size {
            self.record_error(gl::INVALID_OPERATION);
            return;
        }
        if count == 0 || instance_count == 0 || self.rasterizer_discard { return; }
        if self.draw_framebuffer.is_none() { self.dirty = true; }

        if mode == gl::LINE_LOOP || mode == gl::TRIANGLE_FAN || ty == gl::UNSIGNED_BYTE {
            let raw = ebo.index_shadow.clone().unwrap_or_default();
            let indices = decode_indices(&raw, offset as usize, count as usize, ty);
            let converted = if mode == gl::LINE_LOOP || mode == gl::TRIANGLE_FAN {
                convert_indexed_topology(mode, &indices)
            } else { indices };
            if converted.is_empty() { return; }
            let Ok((ib, ib_off, ib_sz)) = self.upload_emulated_indices(&converted) else { return; };
            let emu_mode = match mode { gl::LINE_LOOP => gl::LINES, gl::TRIANGLE_FAN => gl::TRIANGLES, m => m };
            match self.prepare_draw_pass(emu_mode, Some(GpuIndexFormat::Uint32)) {
                Ok(prep) => {
                    self.push_common_draw_cmds(prep);
                    if let Some(pass) = self.pending_pass.as_mut() {
                        pass.commands.push(GpuRenderPassCmd::SetIndexBuffer { buffer: ib, format: GpuIndexFormat::Uint32, offset: ib_off, size: Some(ib_sz) });
                        pass.commands.push(GpuRenderPassCmd::DrawIndexed { index_count: converted.len() as u32, instance_count: instance_count as u32, first_index: 0, base_vertex: 0, first_instance: 0 });
                    }
                }
                Err(code) => self.record_error(code),
            }
            return;
        }

        let fmt = if ty == gl::UNSIGNED_INT { GpuIndexFormat::Uint32 } else { GpuIndexFormat::Uint16 };
        match self.prepare_draw_pass(mode, Some(fmt)) {
            Ok(prep) => {
                self.push_common_draw_cmds(prep);
                if let Some(pass) = self.pending_pass.as_mut() {
                    pass.commands.push(GpuRenderPassCmd::SetIndexBuffer { buffer: ebo_gpu_id, format: fmt, offset: offset as u64, size: None });
                    pass.commands.push(GpuRenderPassCmd::DrawIndexed { index_count: count as u32, instance_count: instance_count as u32, first_index: 0, base_vertex: 0, first_instance: 0 });
                }
            }
            Err(code) => self.record_error(code),
        }
    }
}
