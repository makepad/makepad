//! Lazy render-pass batching, FBO completeness validation, and draw command recording.

use makepad_web_types::{
    GpuBufferDesc, GpuBufferId, GpuBufferUsage, GpuColorAttachment, GpuCommand,
    GpuDepthStencilAttachment, GpuError, GpuIndexFormat, GpuLoadOp, GpuPrimitiveTopology,
    GpuRenderPassCmd, GpuRenderPipelineId, GpuRenderTarget, GpuResourceBinding, GpuStoreOp,
    GpuTextureFormat, GpuTextureSampleType as Sample, GpuTextureId, GpuTextureViewDimension,
};

use crate::blit_clear::{is_int32_format, DrawBufferMask};
use crate::constants as gl;
use crate::pipeline_cache::{map_topology, primitive_indices, PipelineTarget, VertexInput};
use crate::resources::IndexBounds;
use crate::read_pixels::{read_class, ReadClass};
use crate::texture_ops::is_rgb_no_alpha;

/// Commands a pending pass holds before it is submitted (about 8 per draw, so ~6000 draws).
pub(crate) const MAX_PASS_COMMANDS: usize = 48_000;
const OCC_SLOTS: u32 = 512;
use crate::state::{
    FboAttachment, PendingRenderPass, WebGlContext, MAX_COLOR_ATTACHMENTS, MAX_TEXTURE_UNITS,
};

#[derive(Clone, Copy)]
pub(crate) enum DrawSource {
    Arrays { first: i32 },
    Elements { ty: u32, offset: i64 },
}

#[derive(Clone, Copy)]
pub(crate) struct DrawRange {
    pub source: DrawSource,
    pub count: i32,
    pub instances: i32,
}

pub(crate) struct CheckedDraw {
    range: DrawRange,
    indices: Option<IndexBounds>,
}

/// The draw framebuffer's attachments as a render pass sees them.
pub(crate) struct ResolvedTargetInfo {
    pub target_width: u32,
    pub target_height: u32,
    /// A 2D framebuffer texture, stored bottom row first (the canvas and cube faces are not).
    pub is_2d_fbo: bool,
    pub sample_count: u32,
    /// Per GL draw buffer, its attachment's format (`None`: NONE or nothing attached).
    pub color_formats: [Option<GpuTextureFormat>; MAX_COLOR_ATTACHMENTS],
    /// Per GL draw buffer, whether its format is RGB-emulated with no alpha channel.
    pub color_rgb_no_alpha: [bool; MAX_COLOR_ATTACHMENTS],
    pub color_targets: [GpuRenderTarget; MAX_COLOR_ATTACHMENTS],
    pub depth_stencil_format: Option<GpuTextureFormat>,
    pub has_depth: bool,
    pub has_stencil: bool,
    pub depth_stencil_attachment: Option<GpuDepthStencilAttachment>,
}

impl ResolvedTargetInfo {
    /// Materialize the sparse list only when a pass opens. Draw buffer i
    /// occupies slot i, including any gaps before the last active target.
    pub(crate) fn color_attachments(&self) -> Vec<GpuColorAttachment> {
        let Some(last) = self.color_formats.iter().rposition(Option::is_some) else { return Vec::new() };
        (0..=last).map(|i| GpuColorAttachment {
            view_format: None,
            target: self.color_targets[i],
            resolve_target: None,
            load_op: GpuLoadOp::Load,
            store_op: GpuStoreOp::Store,
        }).collect()
    }

    /// The channels of a shared-exponent target can only be written together.
    pub(crate) fn valid_color_mask(&self, db: usize, mask: [bool; 4]) -> bool {
        self.color_formats[db] != Some(GpuTextureFormat::Rgb9e5Ufloat) || mask == [mask[0]; 4]
    }

    /// The draw buffers whose attachment holds 32-bit integers.
    pub(crate) fn int32_draw_buffers(&self) -> DrawBufferMask {
        let mut out = [false; MAX_COLOR_ATTACHMENTS];
        for (db, o) in out.iter_mut().enumerate() {
            *o = self.color_formats[db].is_some_and(is_int32_format);
        }
        out
    }

    /// This target without the colour attachments of the `drop` draw buffers.
    pub(crate) fn without(mut self, drop: DrawBufferMask) -> Self {
        for (db, remove) in drop.into_iter().enumerate() {
            if remove {
                self.color_formats[db] = None;
                self.color_targets[db] = GpuRenderTarget::None;
                self.color_rgb_no_alpha[db] = false;
            }
        }
        self
    }
}

impl PendingRenderPass {
    /// An empty pass of framebuffer `fbo_id` (`None`: the canvas) into `info`'s attachments.
    pub(crate) fn for_target(fbo_id: Option<u64>, info: &ResolvedTargetInfo) -> Self {
        PendingRenderPass {
            fbo_id,
            color_rgb_no_alpha: info.color_rgb_no_alpha,
            color_attachments: info.color_attachments(),
            depth_stencil_attachment: info.depth_stencil_attachment,
            ..Default::default()
        }
    }
}

/// A draw's pipeline, vertex buffers, constant attributes, bindings, and its target's size and
/// whether the target is stored bottom row first (a 2D framebuffer texture).
type PreparedDraw = (
    GpuRenderPipelineId,
    VertexInput,
    Vec<GpuResourceBinding>,
    u32,
    u32,
    bool,
);

/// A GL rect (`y` from the bottom) in the stored rows of a target of height `th`: a target
/// stored top row first (the canvas, a cube face) counts rows from its top.
pub(crate) fn stored_rect_y(y: i32, h: i32, th: u32, bottom_first: bool) -> i64 {
    if bottom_first { i64::from(y) } else { i64::from(th) - i64::from(y) - i64::from(h) }
}

impl WebGlContext {
    /// Reserve first-use clears when opening the pass. A split can submit
    /// earlier clears between resolving the layout and opening this pass.
    pub(crate) fn draw_pass(&mut self, info: &ResolvedTargetInfo) -> &mut PendingRenderPass {
        let id = self.draw_framebuffer;
        self.pending_pass.get_or_insert_with(|| {
            let mut pass = PendingRenderPass::for_target(id, info);
            let Some(fbo) = id.and_then(|id| self.framebuffers.get(&id)) else { return pass };
            let mut take_init = |att| match att {
                FboAttachment::Renderbuffer { rbo_id } => self.renderbuffers.get_mut(&rbo_id)
                    .is_some_and(|r| std::mem::take(&mut r.needs_init)),
                FboAttachment::Texture { tex_id, level, layer, .. } => self.textures.get_mut(&tex_id).is_some_and(|t| {
                    let Some(i) = t.uninit_ds.iter().position(|&p| p == (level, layer)) else { return false };
                    t.uninit_ds.swap_remove(i);
                    true
                }),
            };
            for (i, dst) in pass.color_attachments.iter_mut().enumerate() {
                // Only an RGB renderbuffer needs opaque backing. Color textures
                // receive their initial texels when the image is defined.
                let Some(att @ FboAttachment::Renderbuffer { .. }) = fbo.color[i] else { continue };
                if dst.target != GpuRenderTarget::None && take_init(att) {
                    dst.load_op = GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]);
                    pass.init_colors[i] = true;
                }
            }
            if let (Some(ds), Some(format)) = (&mut pass.depth_stencil_attachment, info.depth_stencil_format) {
                if fbo.depth_stencil.or(fbo.depth).or(fbo.stencil).is_some_and(take_init) {
                    // Packed storage has one initialization bit. The other
                    // aspect can be attached in a later pass.
                    ds.depth_load_op = format.has_depth().then_some(GpuLoadOp::Clear(1.0));
                    ds.depth_store_op = format.has_depth().then_some(GpuStoreOp::Store);
                    ds.stencil_load_op = format.has_stencil().then_some(GpuLoadOp::Clear(0));
                    ds.stencil_store_op = format.has_stencil().then_some(GpuStoreOp::Store);
                    pass.init_depth_stencil = true;
                }
            }
            pass
        })
    }

    pub(crate) fn end_pending_occ_query(&mut self, query_id: Option<u64>) {
        if let Some(pass) = self.pending_pass.as_mut() {
            if pass.active_occ_query.is_some_and(|q| query_id.is_none_or(|id| q == id)) {
                pass.commands.push(GpuRenderPassCmd::EndOcclusionQuery);
                pass.active_occ_query = None;
            }
        }
    }

    pub(crate) fn gc_retired_occ_bufs(&mut self) {
        if self.retired_occ_bufs.is_empty() { return; }
        let mut keep = Vec::new();
        for buf in self.retired_occ_bufs.drain(..) {
            let in_query = self.queries.values().any(|q| q.occ_slots.iter().any(|(b, _)| *b == buf));
            let in_pass = self.pending_pass.as_ref().is_some_and(|p| {
                p.commands.iter().any(|c| matches!(c, GpuRenderPassCmd::BeginOcclusionQuery { set, .. } if *set == buf))
            });
            if in_query || in_pass {
                keep.push(buf);
            } else {
                self.device.destroy_buffer(buf);
            }
        }
        self.retired_occ_bufs = keep;
    }

    fn active_occlusion_query(&self) -> Option<u64> {
        self.active_queries.get(&gl::ANY_SAMPLES_PASSED)
            .or_else(|| self.active_queries.get(&gl::ANY_SAMPLES_PASSED_CONSERVATIVE))
            .copied()
    }

    fn alloc_occlusion_slot(&mut self) -> Result<(GpuBufferId, u32), GpuError> {
        if let Some((buf, OCC_SLOTS)) = self.occlusion_query_buf {
            self.occlusion_query_buf = None;
            self.retired_occ_bufs.push(buf);
        }
        if self.occlusion_query_buf.is_none() {
            self.gc_retired_occ_bufs();
            let buf = self.device.create_buffer(GpuBufferDesc {
                size: u64::from(OCC_SLOTS) * 8,
                usage: GpuBufferUsage::QUERY_RESOLVE.union(GpuBufferUsage::STORAGE)
                    .union(GpuBufferUsage::COPY_SRC).union(GpuBufferUsage::COPY_DST),
                label: Some("webgl-occ-queries".to_string()),
            })?;
            self.occlusion_query_buf = Some((buf, 0));
        }
        let (buf, next) = self.occlusion_query_buf.unwrap();
        self.device.write_buffer(buf, u64::from(next) * 8, &[0u8; 8])?;
        self.occlusion_query_buf = Some((buf, next + 1));
        Ok((buf, next))
    }

    pub(crate) fn flush_pending_pass(&mut self) {
        self.emulated_index_cursor = 0;
        self.end_pending_occ_query(None);
        self.finish_draw_pipelines();
        let Some(pass) = self.pending_pass.take() else { return; };
        if self.context_lost { return; }
        let cmd = GpuCommand::RenderPass {
            color_attachments: pass.color_attachments,
            depth_stencil_attachment: pass.depth_stencil_attachment,
            commands: pass.commands,
            label: Some(if pass.fbo_id.is_some() { "webgl-fbo-pass" } else { "webgl-canvas-pass" }.to_string()),
        };
        self.spare_bindings.clear();
        if let Err(e) = self.device.submit(std::slice::from_ref(&cmd)) {
            // Attachment changes flush first. A rejected pass has initialized
            // none of these images, even if a clear replaced the load op.
            if let Some(fbo) = pass.fbo_id.and_then(|id| self.framebuffers.get(&id)) {
                let colors = fbo.color.iter().zip(pass.init_colors).filter_map(|(&att, init)| att.filter(|_| init));
                let depth = fbo.depth_stencil.or(fbo.depth).or(fbo.stencil).filter(|_| pass.init_depth_stencil);
                for att in colors.chain(depth) {
                    match att {
                        FboAttachment::Renderbuffer { rbo_id } => {
                            if let Some(r) = self.renderbuffers.get_mut(&rbo_id) { r.needs_init = true; }
                        }
                        FboAttachment::Texture { tex_id, level, layer, .. } => {
                            if let Some(t) = self.textures.get_mut(&tex_id) { t.uninit_ds.push((level, layer)); }
                        }
                    }
                }
            }
            self.record_gpu_error(e);
        } else if let GpuCommand::RenderPass { commands, .. } = cmd {
            // The device has consumed the snapshot. Keep only the last pass,
            // so changing workloads release unused blocks on the next submit.
            self.spare_bindings.extend(commands.into_iter().rev().filter_map(|cmd| match cmd {
                GpuRenderPassCmd::SetBindings(b) => Some(b),
                _ => None,
            }));
        }
    }

    /// Submits the pending pass only if it renders to or samples `texture`, so a write to a
    /// texture the pass never touches costs no GPU round trip.
    pub(crate) fn flush_if_pass_uses_texture(&mut self, texture: Option<GpuTextureId>) {
        let Some(texture) = texture else { return };
        if self.pending_pass.as_mut().is_some_and(|p| p.uses_texture(texture)) { self.flush_pending_pass(); }
    }

    /// Replacing storage can also retire or merge individually allocated mip levels.
    pub(crate) fn flush_if_pass_uses_images(&mut self, id: u64) {
        let Some(pass) = self.pending_pass.as_mut() else { return };
        let Some(t) = self.textures.get(&id) else { return };
        if t.gpu_id.is_some_and(|gpu| pass.uses_texture(gpu)) || t.separate_images.values().any(|i| pass.uses_texture(i.id)) {
            self.flush_pending_pass();
        }
    }

    /// Submits the pending pass only if it reads `buffer`.
    pub(crate) fn flush_if_pass_uses_buffer(&mut self, buffer: Option<GpuBufferId>) {
        let Some(buffer) = buffer else { return };
        if self.pending_pass.as_mut().is_some_and(|p| p.uses_buffer(buffer)) { self.flush_pending_pass(); }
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
            let (w, h, fmt, internal, samples) = match att {
                FboAttachment::Texture { tex_id, textarget, level, layer } => {
                    let tex = self.textures.get(&tex_id)?;
                    let Some(image) = tex.image(level, layer) else { return Some(gl::FRAMEBUFFER_INCOMPLETE_ATTACHMENT) };
                    let is_cube = (gl::TEXTURE_CUBE_MAP_POSITIVE_X..=gl::TEXTURE_CUBE_MAP_NEGATIVE_Z).contains(&textarget);
                    let slices = match textarget {
                        gl::TEXTURE_3D => (tex.depth_or_layers >> level).max(1),
                        gl::TEXTURE_2D_ARRAY => tex.depth_or_layers,
                        gl::TEXTURE_CUBE_MAP_POSITIVE_X..=gl::TEXTURE_CUBE_MAP_NEGATIVE_Z => 6,
                        _ => 1,
                    };
                    if layer >= slices {
                        return Some(gl::FRAMEBUFFER_INCOMPLETE_ATTACHMENT);
                    }
                    if is_cube && !tex.level_complete(level) {
                        return Some(gl::FRAMEBUFFER_INCOMPLETE_ATTACHMENT);
                    }
                    if self.is_webgl2 && !tex.immutable && (level < tex.base_level || level > tex.last_image_level()
                        || (level != tex.base_level && !tex.mip_complete()))
                    {
                        return Some(gl::FRAMEBUFFER_INCOMPLETE_ATTACHMENT);
                    }
                    (image.width, image.height, image.format, image.internal, 0u32)
                }
                FboAttachment::Renderbuffer { rbo_id } => {
                    let rbo = self.renderbuffers.get(&rbo_id)?;
                    if rbo.width == 0 || rbo.height == 0 {
                        return Some(gl::FRAMEBUFFER_INCOMPLETE_ATTACHMENT);
                    }
                    (rbo.width, rbo.height, rbo.format, rbo.gl_internal_format, rbo.samples)
                }
            };
            let webgl1_ds_mismatch = !self.is_webgl2
                && ((need_depth && !need_stencil && fmt.has_stencil()) || (need_stencil && !need_depth && fmt.has_depth()));
            if (need_color && !crate::fbo_rbo::color_renderable(self, internal, fmt))
                || (need_depth && !fmt.has_depth())
                || (need_stencil && !fmt.has_stencil())
                || webgl1_ds_mismatch
            {
                return Some(gl::FRAMEBUFFER_INCOMPLETE_ATTACHMENT);
            }
            if let Some((fw, fh)) = first_dims {
                if fw != w || fh != h {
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
        if fbo.depth_stencil.is_some() && (fbo.depth.is_some() || fbo.stencil.is_some()) {
            return gl::FRAMEBUFFER_UNSUPPORTED;
        }
        for i in 0..MAX_COLOR_ATTACHMENTS {
            let Some(a) = fbo.color[i] else { continue };
            if fbo.color[i + 1..].iter().flatten().any(|&b| b == a) {
                return gl::FRAMEBUFFER_UNSUPPORTED;
            }
        }
        if fbo.depth.is_some() && fbo.stencil.is_some() && fbo.depth != fbo.stencil {
            return gl::FRAMEBUFFER_UNSUPPORTED;
        }
        if !any { gl::FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT } else { gl::FRAMEBUFFER_COMPLETE }
    }

    /// The canvas drawing buffer as a render target.
    pub(crate) fn canvas_target(&self) -> ResolvedTargetInfo {
        let mut color_formats = [None; MAX_COLOR_ATTACHMENTS];
        let mut color_rgb_no_alpha = [false; MAX_COLOR_ATTACHMENTS];
        let mut color_targets = [GpuRenderTarget::None; MAX_COLOR_ATTACHMENTS];
        if self.default_draw_buffer != gl::NONE {
            color_formats[0] = Some(GpuTextureFormat::Bgra8Unorm);
            color_rgb_no_alpha[0] = !self.options.alpha;
            color_targets[0] = GpuRenderTarget::Canvas(self.surface_id);
        }
        // What the canvas swapchain allocates: depth+stencil, depth only, or nothing.
        let ds_fmt = if self.options.stencil {
            Some(GpuTextureFormat::Depth24PlusStencil8)
        } else {
            self.options.depth.then_some(GpuTextureFormat::Depth32Float)
        };
        let ds_att = ds_fmt.map(|_| GpuDepthStencilAttachment {
            target: GpuRenderTarget::Canvas(self.surface_id),
            depth_load_op: self.options.depth.then_some(GpuLoadOp::Load),
            depth_store_op: self.options.depth.then_some(GpuStoreOp::Store),
            depth_read_only: false,
            stencil_load_op: self.options.stencil.then_some(GpuLoadOp::Load),
            stencil_store_op: self.options.stencil.then_some(GpuStoreOp::Store),
            stencil_read_only: false,
        });
        ResolvedTargetInfo {
            target_width: self.drawing_buffer_width.max(1),
            target_height: self.drawing_buffer_height.max(1),
            is_2d_fbo: false,
            sample_count: self.fbo_samples(None).max(1),
            color_formats,
            color_rgb_no_alpha,
            color_targets,
            depth_stencil_format: ds_fmt,
            has_depth: self.options.depth,
            has_stencil: self.options.stencil,
            depth_stencil_attachment: ds_att,
        }
    }

    pub(crate) fn resolve_draw_target(&self) -> Option<ResolvedTargetInfo> {
        let Some(fbo_id) = self.draw_framebuffer else { return Some(self.canvas_target()) };

        let fbo = self.framebuffers.get(&fbo_id)?;
        let mut color_formats = [None; MAX_COLOR_ATTACHMENTS];
        let mut color_rgb_no_alpha = [false; MAX_COLOR_ATTACHMENTS];
        let mut color_targets = [GpuRenderTarget::None; MAX_COLOR_ATTACHMENTS];
        let (mut target_w, mut target_h, mut is_2d_fbo, mut sample_count) = (0u32, 0u32, true, 1u32);

        let resolve_att = |att: FboAttachment| -> Option<(GpuRenderTarget, GpuTextureFormat, u32, u32, u32, bool, u32)> {
            match att {
                FboAttachment::Texture { tex_id, textarget, level, layer } => {
                    let t = self.textures.get(&tex_id)?;
                    let image = t.image(level, layer)?;
                    let gid = image.id;
                    let is_cube = matches!(textarget, gl::TEXTURE_CUBE_MAP_POSITIVE_X..=gl::TEXTURE_CUBE_MAP_NEGATIVE_Z);
                    Some((
                        GpuRenderTarget::Texture { texture: gid, mip_level: image.mip, array_layer: image.layer },
                        image.format, image.internal, image.width, image.height, !is_cube, 1,
                    ))
                }
                FboAttachment::Renderbuffer { rbo_id } => {
                    let r = self.renderbuffers.get(&rbo_id)?;
                    let gid = r.gpu_id?;
                    Some((
                        GpuRenderTarget::Texture { texture: gid, mip_level: 0, array_layer: 0 },
                        r.format, r.gl_internal_format, r.width, r.height, true, r.samples.max(1),
                    ))
                }
            }
        };

        for (i, &buf_enum) in fbo.draw_buffers.iter().enumerate() {
            if buf_enum == gl::NONE { continue; }
            let slot_idx = buf_enum.saturating_sub(gl::COLOR_ATTACHMENT0) as usize;
            if let Some((rt, fmt, internal, w, h, is2d, samples)) =
                fbo.color.get(slot_idx).and_then(|o| *o).and_then(resolve_att)
            {
                if target_w == 0 { target_w = w; target_h = h; is_2d_fbo = is2d; sample_count = samples; }
                color_formats[i] = Some(fmt);
                // RGB9E5 has no backing alpha channel to mask off.
                color_rgb_no_alpha[i] = is_rgb_no_alpha(internal) && fmt != GpuTextureFormat::Rgb9e5Ufloat;
                color_targets[i] = rt;
            }
        }

        let has_depth = fbo.depth_stencil.or(fbo.depth).is_some();
        let has_stencil = fbo.depth_stencil.or(fbo.stencil).is_some();
        let mut depth_stencil_format = None;
        let mut depth_stencil_attachment = None;
        if let Some((rt, fmt, _, w, h, is2d, samples)) =
            fbo.depth_stencil.or(fbo.depth).or(fbo.stencil).and_then(resolve_att)
        {
            if target_w == 0 { target_w = w; target_h = h; is_2d_fbo = is2d; sample_count = samples; }
            depth_stencil_format = Some(fmt);
            depth_stencil_attachment = Some(GpuDepthStencilAttachment {
                target: rt,
                depth_load_op: has_depth.then_some(GpuLoadOp::Load),
                depth_store_op: has_depth.then_some(GpuStoreOp::Store),
                depth_read_only: false,
                stencil_load_op: has_stencil.then_some(GpuLoadOp::Load),
                stencil_store_op: has_stencil.then_some(GpuStoreOp::Store),
                stencil_read_only: false,
            });
        }

        Some(ResolvedTargetInfo {
            target_width: target_w.max(1),
            target_height: target_h.max(1),
            is_2d_fbo,
            sample_count,
            color_formats,
            color_rgb_no_alpha,
            color_targets,
            depth_stencil_format,
            has_depth,
            has_stencil,
            depth_stencil_attachment,
        })
    }

    pub(crate) fn build_draw_bindings(
        &mut self,
        prog_id: u64,
        is_2d_fbo: bool,
        target_height: u32,
        samples: u32,
        draw_id: i32,
    ) -> Result<(Vec<GpuResourceBinding>, bool, Vec<u64>, u32), u32> {
        let Some(prog) = self.programs.get(&prog_id) else { return Ok((Vec::new(), false, Vec::new(), 0)); };
        let cap = usize::from(!prog.default_uniform_data.is_empty())
            + prog.reflection.uniform_blocks.len()
            + prog.sampler_slots.len() * 2;
        if cap == 0 { return Ok((Vec::new(), false, Vec::new(), 0)); }
        let mut bindings = self.spare_bindings.pop().filter(|v| v.capacity() == cap)
            .unwrap_or_else(|| Vec::with_capacity(cap));
        // Inline uniforms come last. Only reuse storage of the right size,
        // always taking a fresh snapshot of this program's current values.
        let mut udata = match bindings.pop() {
            Some(GpuResourceBinding::InlineUniforms { mut bytes, .. }) if bytes.len() == prog.default_uniform_data.len() => {
                bytes.copy_from_slice(&prog.default_uniform_data);
                bytes
            }
            _ => prog.default_uniform_data.clone(),
        };
        bindings.clear();
        let mut samples_attached = false;
        let mut flush_tids = Vec::new();
        let mut depth_slots = 0u32;

        let texture_views = prog.reflection.frag_y_uniform_offset.map(|off| off as usize + 16);
        let mut write_slot = |off: u32, words: [u32; 4]| {
            if off as usize + 16 <= udata.len() {
                crate::uniform_upload::put_words(&mut udata, Some(off), &words);
            }
        };
        if let Some(off) = prog.reflection.rt_uniform_offset {
            // The clip origin changes NDC winding, not window coordinates or dFdy.
            let inverted = is_2d_fbo != (self.clip_origin == gl::UPPER_LEFT_EXT);
            let clip_y = if inverted { -1.0 } else { 1.0 };
            let rt = [clip_y, target_height as f32, self.depth_range[0], self.depth_range[1]];
            write_slot(off, rt.map(f32::to_bits));
        }
        if let Some(off) = prog.reflection.frag_y_uniform_offset {
            let fy = if is_2d_fbo { [0.0, 1.0] } else { [target_height as f32, -1.0] };
            let zero_to_one = u32::from(self.clip_depth_mode == gl::ZERO_TO_ONE_EXT);
            write_slot(off, [fy[0].to_bits(), fy[1].to_bits(), zero_to_one, draw_id as u32]);
        }
        if let Some(off) = prog.reflection.raster_uniform_offset {
            write_slot(off, self.raster_uniforms(samples));
        }

        // WebGL 2: an active uniform block must have a valid buffer binding of at least
        // UNIFORM_BLOCK_DATA_SIZE, else the draw generates INVALID_OPERATION.
        for block in &prog.reflection.uniform_blocks {
            let bp = prog.ubo_bindings.get(&block.index).copied().unwrap_or(0) as usize;
            let Some(slot) = self.indexed_uniform_buffers.get(bp) else { return Err(gl::INVALID_OPERATION); };
            let Some(buf) = slot.buffer.and_then(|id| self.buffers.get(&id)) else { return Err(gl::INVALID_OPERATION); };
            let Some(gpu_buf) = buf.gpu_id else { return Err(gl::INVALID_OPERATION); };
            // bufferData can replace the store without changing the indexed range.
            let size = u64::from(block.byte_size);
            if buf.size.saturating_sub(slot.offset) < size || slot.size.is_some_and(|len| len < size) {
                return Err(gl::INVALID_OPERATION);
            }
            // Only the reflected block must fit the backend's uniform range.
            bindings.push(GpuResourceBinding::UniformBuffer {
                group: 0, binding: block.ubo_slot, buffer: gpu_buf, offset: slot.offset, size: Some(size),
            });
        }

        let fbo = self.draw_framebuffer.and_then(|id| self.framebuffers.get(&id));
        let pass = self.pending_pass.as_ref()
            .filter(|p| p.fbo_id == self.draw_framebuffer && p.commands.len() <= MAX_PASS_COMMANDS);

        for (&sampler_slot, &slot) in &prog.sampler_slots {
            let idx = slot.unit as usize;
            if idx >= MAX_TEXTURE_UNITS { continue; }
            let view = texture_views.and_then(|start| {
                let offset = start + sampler_slot as usize * 16;
                udata.get_mut(offset..offset + 16)
            });
            let u = &self.texture_units[idx];
            // The unit's texture of the target the sampler's reflected type reads.
            let dim = slot.dimension;
            let picked = match dim {
                GpuTextureViewDimension::Cube => u.tex_cube,
                GpuTextureViewDimension::D3 => u.tex_3d,
                GpuTextureViewDimension::D2Array => u.tex_2d_array,
                _ => u.tex_2d,
            };
            if let Some((tid, tex)) = picked.and_then(|id| self.textures.get(&id).map(|t| (id, t))) {
                let sampling = self.bound_samplers[idx].and_then(|sid| self.samplers.get(&sid))
                    .map_or(&tex.sampling, |s| &s.sampling);
                if self.is_webgl2 {
                    let (format, internal) = tex.image(tex.base_image_level(), 0)
                        .map_or((tex.format, tex.gl_internal_format), |i| (i.format, i.internal));
                    let stencil = tex.samples_stencil(format);
                    let rc = if stencil { ReadClass::Uint } else { read_class(format, internal) };
                    let depth = format.has_depth() && !stencil;
                    let ok = match slot.sample_type {
                        Sample::Sint => rc == ReadClass::Sint,
                        Sample::Uint => rc == ReadClass::Uint,
                        Sample::Depth => depth && sampling.compare_mode == gl::COMPARE_REF_TO_TEXTURE,
                        _ => matches!(rc, ReadClass::Normalized | ReadClass::Float) && (!depth || sampling.compare_mode == gl::NONE),
                    };
                    if !ok { return Err(gl::INVALID_OPERATION); }
                }
                let Some((eff_base, eff_max)) = tex.sampled_levels(self.is_webgl2, &self.enabled_extensions, sampling) else {
                    self.incomplete_textures.bind(self.device.as_mut(), sampler_slot, slot, &mut bindings)?;
                    continue;
                };
                if fbo.is_some_and(|f| f.attachments().any(|a| matches!(a,
                    FboAttachment::Texture { tex_id, level, .. } if tex_id == tid && (eff_base..=eff_max).contains(&level)))) {
                    return Err(gl::INVALID_OPERATION);
                }
                if let Some(image) = tex.image(eff_base, 0) {
                    let gpu_tex = image.id;
                    if !samples_attached && pass.is_some_and(|p| p.attaches_texture(gpu_tex)) {
                        samples_attached = true;
                    }
                    if !tex.uninit_ds.is_empty() {
                        flush_tids.push(tid);
                    }
                    let capacity = if tex.gpu_id == Some(image.id) { tex.mip_levels } else { image.mip + 32 - image.width.max(image.height).leading_zeros() };
                    let mip_count = (tex.last_image_level() - eff_base + 1).min(capacity - image.mip);
                    if let Some(view) = view {
                        let depth = if dim == GpuTextureViewDimension::D3 { (tex.depth_or_layers >> eff_base).max(1) } else { tex.depth_or_layers };
                        // Negative extents tell the shader to reflect the corresponding
                        // coordinate once. The sampler then clamps to the edge as usual.
                        let [s,t,r] = sampling.wrap;
                        let extent = |n: u32, wrap| if wrap == gl::MIRROR_CLAMP_TO_EDGE_EXT { -(n as i32) } else { n as i32 };
                        let dims = [extent(image.width, s), extent(image.height, t), extent(depth, r), mip_count as i32];
                        for (out, n) in view.chunks_exact_mut(4).zip(dims) {
                            out.copy_from_slice(&n.to_le_bytes());
                        }
                    }
                    bindings.push(GpuResourceBinding::Texture {
                        sampled_format: tex.samples_stencil(image.format).then_some(GpuTextureFormat::Stencil8),
                        group: 0, binding: sampler_slot, texture: gpu_tex,
                        base_mip: image.mip, mip_count,
                        base_layer: 0, layer_count: if dim == GpuTextureViewDimension::Cube { 6 } else { tex.depth_or_layers }, dimension: dim,
                    });
                    let mut sampler = sampling.descriptor();
                    if slot.sample_type != Sample::Depth {
                        sampler.compare = None;
                        if self.is_webgl2 && image.format.has_depth() && !tex.samples_stencil(image.format) {
                            depth_slots |= 1u32.checked_shl(sampler_slot).unwrap_or(0);
                        }
                    }
                    let max = (eff_max - eff_base) as f32;
                    sampler.lod_min_clamp = sampler.lod_min_clamp.min(max);
                    sampler.lod_max_clamp = sampler.lod_max_clamp.clamp(sampler.lod_min_clamp, max + 0.25);
                    bindings.push(GpuResourceBinding::Sampler { group: 0, binding: sampler_slot, sampler });
                }
            } else {
                self.incomplete_textures.bind(self.device.as_mut(), sampler_slot, slot, &mut bindings)?;
            }
        }
        if !udata.is_empty() { bindings.push(GpuResourceBinding::InlineUniforms { slot: 0, bytes: udata }); }
        Ok((bindings, samples_attached, flush_tids, depth_slots))
    }

    fn upload_emulated_indices(&mut self, bytes: &[u8]) -> Result<(GpuBufferId, u64, u64), u32> {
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
        if let Err(e) = self.device.write_buffer(buf_id, write_off, bytes) {
            self.record_gpu_error(e);
            return Err(gl::OUT_OF_MEMORY);
        }
        self.emulated_index_cursor = write_off.saturating_add(byte_len.max(4));
        Ok((buf_id, write_off, byte_len))
    }

    pub(crate) fn raster_draw_target(&self, prog_id: u64) -> Result<ResolvedTargetInfo, u32> {
        if self.check_fbo_status(self.draw_framebuffer) != gl::FRAMEBUFFER_COMPLETE {
            return Err(gl::INVALID_FRAMEBUFFER_OPERATION);
        }
        let Some(info) = self.resolve_draw_target() else { return Err(gl::INVALID_FRAMEBUFFER_OPERATION); };
        if self.is_webgl2 || self.enabled_extensions.contains("WEBGL_draw_buffers") {
            let (mask, kinds) = self.programs.get(&prog_id).map_or((0, 0), |p| (p.reflection.frag_output_mask, p.reflection.frag_output_kinds));
            for (i, fmt) in info.color_formats.iter().enumerate() {
                if !info.valid_color_mask(i, self.draw_buffers[i].mask) { return Err(gl::INVALID_OPERATION); }
                if self.draw_buffers[i].mask == [false; 4] { continue; }
                if let Some(f) = fmt {
                    if (mask & (1u32 << i)) == 0 {
                        return Err(gl::INVALID_OPERATION);
                    }
                    let fk = (kinds >> (i * 2)) & 0b11;
                    if fk != 0 {
                        let rc = read_class(*f, 0);
                        let ok = match fk {
                            2 => rc == ReadClass::Sint,
                            3 => rc == ReadClass::Uint,
                            _ => matches!(rc, ReadClass::Normalized | ReadClass::Float),
                        };
                        if !ok { return Err(gl::INVALID_OPERATION); }
                    }
                }
            }
        }
        let mut uses_color = false;
        let mut uses_alpha = false;
        for (format, b) in info.color_formats.iter().zip(&self.draw_buffers) {
            let Some(format) = format else { continue };
            if !b.blend { continue; }
            if matches!(format, GpuTextureFormat::R32Float | GpuTextureFormat::Rg32Float | GpuTextureFormat::Rgba32Float)
                && !self.enabled_extensions.contains("EXT_float_blend") { return Err(gl::INVALID_OPERATION); }
            uses_color |= b.factors[..2].iter().any(|f| matches!(*f, gl::CONSTANT_COLOR | gl::ONE_MINUS_CONSTANT_COLOR));
            uses_alpha |= b.uses_constant_alpha();
        }
        if uses_color && uses_alpha { return Err(gl::INVALID_OPERATION); }
        Ok(info)
    }

    /// Resolves a draw and opens (or continues) its pass. Every reason to split the pass is
    /// decided before `emulated` indices take bytes of the shared index buffer, so a split never
    /// resets the cursor under a reservation this draw refers to. Returns the reservation.
    fn prepare_draw_pass(
        &mut self, mode: u32, index_fmt: Option<GpuIndexFormat>, emulated: Option<&[u8]>, draw_id: i32,
    ) -> Result<(PreparedDraw, Option<(GpuBufferId, u64, u64)>), u32> {
        let Some(prog_id) = self.current_program else { return Err(gl::INVALID_OPERATION); };
        let Some(shader) = self.programs.get(&prog_id).and_then(|p| p.link_status.then_some(p.gpu_shader).flatten()) else {
            return Err(gl::INVALID_OPERATION);
        };
        let info = self.raster_draw_target(prog_id)?;
        let topology = map_topology(mode).ok_or(gl::INVALID_ENUM)?;
        let strip_fmt = matches!(topology, GpuPrimitiveTopology::LineStrip | GpuPrimitiveTopology::TriangleStrip)
            .then_some(index_fmt).flatten();
        let (bindings, samples_attached, flush_tids, depth_slots) = self.build_draw_bindings(prog_id, info.is_2d_fbo, info.target_height, info.sample_count, draw_id)?;
        for tid in flush_tids { crate::textures_fbo::flush_tex_init(self, tid); }
        let attrs = crate::pipeline_cache::active_attrib_kinds(&self.programs[&prog_id].reflection.attributes);
        let input = self.vertex_input(attrs)?;

        // A pass splits before it samples its own attachment, well before the GPU layer's
        // per-submit draw limit, and before a constant attribute takes a stream slot an earlier
        // draw of the pass bound a buffer to.
        let must_flush = self.pending_pass.as_ref().is_some_and(|p| {
            p.fbo_id != self.draw_framebuffer
                || p.commands.len() > MAX_PASS_COMMANDS
                || samples_attached
                || p.bound_vb_slots & input.const_slots != 0
                // A native pass binds just one occlusion buffer. A clear can
                // suspend a query and its next draw may need a fresh buffer.
                || (self.occlusion_query_buf.is_some_and(|(_, next)| next == OCC_SLOTS)
                    && self.active_occlusion_query().is_some_and(|q| p.active_occ_query != Some(q)))
        });
        if must_flush { self.flush_pending_pass(); }
        if info.depth_stencil_attachment.is_none() && info.color_formats.iter().all(Option::is_none) {
            return Err(0);
        }
        let reserved = match emulated {
            Some(indices) => Some(self.upload_emulated_indices(indices)?),
            None => None,
        };
        // A split can settle and invalidate a provisional pipeline. Look it up only
        // once the pass which will record this draw has been selected.
        if self.context_lost { return Err(0); }
        let pipe = self.resolve_pipeline(shader, &input, topology, strip_fmt, PipelineTarget::Draw(&info), depth_slots)?;
        let (tw, th, bottom_first) = (info.target_width, info.target_height, info.is_2d_fbo);
        let pass = self.draw_pass(&info);
        pass.bound_vb_slots |= input.buffer_slots;
        Ok(((pipe, input, bindings, tw, th, bottom_first), reserved))
    }

    /// The scissor box clamped into a `tw` x `th` target, in its stored rows.
    pub(crate) fn scissor_rect(&self, tw: u32, th: u32, bottom_first: bool) -> (u32, u32, u32, u32) {
        if !self.scissor_test { return (0, 0, tw, th); }
        let [x, y, w, h] = self.scissor_box;
        let sy = stored_rect_y(y, h.max(0), th, bottom_first);
        let (x0, y0) = (i64::from(x).clamp(0, i64::from(tw)), sy.clamp(0, i64::from(th)));
        let x1 = (i64::from(x) + i64::from(w.max(0))).clamp(0, i64::from(tw));
        let y1 = (sy + i64::from(h.max(0))).clamp(0, i64::from(th));
        (x0 as u32, y0 as u32, (x1 - x0).max(0) as u32, (y1 - y0).max(0) as u32)
    }

    fn push_common_draw_cmds(&mut self, (pipe, input, bindings, tw, th, bottom_first): PreparedDraw) -> Result<(), u32> {
        let active_occ = self.active_occlusion_query();
        let cur_occ = self.pending_pass.as_ref().and_then(|p| p.active_occ_query);
        if cur_occ != active_occ {
            if cur_occ.is_some() { self.end_pending_occ_query(None); }
            if let Some(qid) = active_occ {
                let (set, index) = self.alloc_occlusion_slot().map_err(|e| self.map_gpu_error(e))?;
                if let Some(pass) = self.pending_pass.as_mut() {
                    pass.commands.push(GpuRenderPassCmd::BeginOcclusionQuery { set, index });
                    pass.active_occ_query = Some(qid);
                }
                if let Some(q) = self.queries.get_mut(&qid) { q.occ_slots.push((set, index)); }
            }
        }
        let (sx, sy, sw, sh) = self.scissor_rect(tw, th, bottom_first);
        let vy = stored_rect_y(self.viewport[1], self.viewport[3].max(0), th, bottom_first);
        let Some(pass) = self.pending_pass.as_mut() else { return Ok(()); };
        pass.commands.reserve(6 + input.len() + usize::from(!bindings.is_empty()));
        pass.commands.push(GpuRenderPassCmd::SetPipeline(pipe));
        if !bindings.is_empty() { pass.commands.push(GpuRenderPassCmd::SetBindings(bindings)); }
        input.append_commands(&mut pass.commands);
        pass.commands.push(GpuRenderPassCmd::SetViewport {
            x: self.viewport[0] as f32, y: vy as f32,
            width: self.viewport[2].max(0) as f32, height: self.viewport[3].max(0) as f32,
            min_depth: self.depth_range[0], max_depth: self.depth_range[1],
        });
        pass.commands.push(GpuRenderPassCmd::SetScissorRect { x: sx, y: sy, width: sw, height: sh });
        let rgb_const_alpha = pass.color_attachments.iter().zip(&self.draw_buffers).any(|(att, b)|
            !matches!(att.target, GpuRenderTarget::None) && b.blend && b.uses_constant_alpha());
        let bc = if rgb_const_alpha { [self.blend_color[3]; 4] } else { self.blend_color };
        pass.commands.push(GpuRenderPassCmd::SetBlendConstant(bc));
        pass.commands.push(GpuRenderPassCmd::SetStencilReference(self.stencil_front.ref_val.clamp(0, 255) as u32));
        Ok(())
    }

    fn stencil_draw_valid(&self) -> bool {
        if !self.stencil_test { return true; }
        let front = self.stencil_front;
        let back = self.stencil_back;
        if front.ref_val.clamp(0, 255) == back.ref_val.clamp(0, 255)
            && ((front.value_mask ^ back.value_mask) | (front.write_mask ^ back.write_mask)) & 255 == 0 {
            return true;
        }
        !self.draw_framebuffer.map_or(self.options.stencil, |id| {
            self.framebuffers.get(&id).and_then(|f| f.stencil.or(f.depth_stencil))
                .and_then(|a| crate::fbo_query::attachment_format(self, a)).is_some_and(|(f, _)| f.has_stencil())
        })
    }

    pub(crate) fn draw_single(&mut self, mode: u32, draw: DrawRange) {
        if self.is_lost() { return; }
        if let Err(code) = self.validate_draw(mode, draw).and_then(|checked| self.record_draw(mode, checked, 0)) {
            self.record_error(code);
        }
    }

    /// Check every range in a multi-draw before any commands or transform feedback are recorded.
    pub(crate) fn validate_draw(&self, mode: u32, draw: DrawRange) -> Result<CheckedDraw, u32> {
        if map_topology(mode).is_none() { return Err(gl::INVALID_ENUM); }
        let DrawRange { source, count, instances } = draw;
        let active = count > 0 && instances > 0;
        let mut indices = None;
        let last = match source {
            DrawSource::Arrays { first } => {
                if first < 0 || count < 0 || instances < 0 { return Err(gl::INVALID_VALUE); }
                active.then(|| first as u32 + count as u32 - 1)
            }
            DrawSource::Elements { ty, offset } => {
                let elem_bytes = match ty {
                    gl::UNSIGNED_BYTE => 1,
                    gl::UNSIGNED_SHORT => 2,
                    gl::UNSIGNED_INT if self.is_webgl2 || self.enabled_extensions.contains("OES_element_index_uint") => 4,
                    _ => return Err(gl::INVALID_ENUM),
                };
                if count < 0 || offset < 0 || instances < 0 { return Err(gl::INVALID_VALUE); }
                let offset = usize::try_from(offset).map_err(|_| gl::INVALID_OPERATION)?;
                if offset % elem_bytes != 0 { return Err(gl::INVALID_OPERATION); }
                let ebo = self.current_vao().element_array_buffer.and_then(|id| self.buffers.get(&id)).ok_or(gl::INVALID_OPERATION)?;
                if active {
                    if ebo.gpu_id.is_none() || offset as u64 + count as u64 * elem_bytes as u64 > ebo.size {
                        return Err(gl::INVALID_OPERATION);
                    }
                    let bounds = ebo.index_bounds(offset, count as usize, elem_bytes, self.is_webgl2)?;
                    indices = Some(bounds);
                    bounds.max
                } else { None }
            }
        };
        if !self.stencil_draw_valid() || !self.valid_feedback_bindings(matches!(source, DrawSource::Elements { .. }))
            || last.is_some_and(|v| !self.valid_draw_inputs(v, instances as u32)) {
            return Err(gl::INVALID_OPERATION);
        }
        Ok(CheckedDraw { range: draw, indices })
    }

    pub(crate) fn record_draw(&mut self, mode: u32, draw: CheckedDraw, draw_id: i32) -> Result<(), u32> {
        let DrawRange { source, count, instances } = draw.range;
        if count == 0 || instances == 0 || self.is_lost() { return Ok(()); }
        let (count, instance_count) = (count as u32, instances as u32);
        if let DrawSource::Arrays { first } = source {
            if self.current_tf().capturing() {
                self.capture_vertices(mode, first as u32, count, instance_count, draw_id)?;
            }
        }
        if self.rasterizer_discard { return Ok(()); }
        if self.draw_framebuffer.is_none() { self.dirty = true; }

        let provoking = (mode != gl::POINTS && self.is_webgl2
            && self.current_program.and_then(|id| self.programs.get(&id)).is_some_and(|p| p.reflection.has_flat_varyings)
            && self.device.first_provoking_vertex()).then_some(self.provoking_vertex);
        let convert = matches!(mode, gl::LINE_LOOP | gl::TRIANGLE_FAN)
            || provoking == Some(gl::LAST_VERTEX_CONVENTION_WEBGL);
        let limit = self.limits.max_buffer_size;
        let mut native_index = None;
        let emulated = match source {
            DrawSource::Arrays { first } if convert => {
                let first = first as u32;
                Some(primitive_indices(mode, first..first+count, None, provoking, limit)?)
            }
            DrawSource::Arrays { .. } => None,
            DrawSource::Elements { ty, offset } => {
                let ebo = self.current_vao().element_array_buffer.and_then(|id| self.buffers.get(&id)).ok_or(gl::INVALID_OPERATION)?;
                let range = draw.indices.ok_or(gl::INVALID_OPERATION)?;
                if convert || ty == gl::UNSIGNED_BYTE || range.restart.is_some() {
                    Some(primitive_indices(mode, ebo.indices(range)?, range.restart, provoking, limit)?)
                } else {
                    let fmt = if ty == gl::UNSIGNED_INT { GpuIndexFormat::Uint32 } else { GpuIndexFormat::Uint16 };
                    native_index = Some((ebo.gpu_id.ok_or(gl::INVALID_OPERATION)?, fmt, offset as u64));
                    None
                }
            }
        };
        if emulated.as_ref().is_some_and(Vec::is_empty) { return Ok(()); }
        let mode = match mode {
            gl::LINE_LOOP | gl::LINE_STRIP if emulated.is_some() => gl::LINES,
            gl::TRIANGLE_FAN | gl::TRIANGLE_STRIP if emulated.is_some() => gl::TRIANGLES,
            m => m,
        };
        let fmt = if emulated.is_some() { Some(GpuIndexFormat::Uint32) } else { native_index.map(|(_, fmt, _)| fmt) };
        let (prep, reserved) = match self.prepare_draw_pass(mode, fmt, emulated.as_deref(), draw_id) {
            Err(0) => return Ok(()),
            result => result?,
        };
        if self.cull_face && self.cull_face_mode == gl::FRONT_AND_BACK && matches!(mode, gl::TRIANGLES | gl::TRIANGLE_STRIP) {
            return Ok(());
        }
        self.push_common_draw_cmds(prep)?;
        let Some(pass) = self.pending_pass.as_mut() else { return Ok(()) };
        let wireframe = self.polygon_mode == gl::LINE_WEBGL && matches!(mode, gl::TRIANGLES | gl::TRIANGLE_STRIP);
        if wireframe { pass.commands.push(GpuRenderPassCmd::SetWireframe(true)); }
        let indices = match (reserved, native_index) {
            (Some((buffer, offset, size)), _) => Some((buffer, GpuIndexFormat::Uint32, offset, Some(size))),
            (_, Some((buffer, format, offset))) => Some((buffer, format, offset, None)),
            _ => None,
        };
        if let Some((buffer, format, offset, size)) = indices {
            let index_count = emulated.as_ref().map_or(count, |v| (v.len() / 4) as u32);
            pass.commands.push(GpuRenderPassCmd::SetIndexBuffer { buffer, format, offset, size });
            pass.commands.push(GpuRenderPassCmd::DrawIndexed { index_count, instance_count, first_index: 0, base_vertex: 0, first_instance: 0 });
        } else if let DrawSource::Arrays { first } = source {
            pass.commands.push(GpuRenderPassCmd::Draw { vertex_count: count, instance_count, first_vertex: first as u32, first_instance: 0 });
        }
        // Internal clears and blits may append triangles to this same pass.
        if wireframe { pass.commands.push(GpuRenderPassCmd::SetWireframe(false)); }
        Ok(())
    }
}
