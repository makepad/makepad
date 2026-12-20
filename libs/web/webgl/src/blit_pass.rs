//! `blitFramebuffer`: colour from the read buffer into every draw buffer, scaled and mirrored as
//! the two rectangles say, under the scissor test and never the colour mask.
//!
//! A float or normalized colour blit draws one quad over the destination rectangle that samples
//! the source rectangle with the blit's filter. A source that cannot be sampled in place (the
//! canvas, a renderbuffer, a cube face, an array or 3D layer) is first copied whole into a
//! scratch 2D texture. A blit between textures of one format that only moves pixels (a
//! multisampled resolve, say) is a texture copy. An integer blit reads both images back,
//! resamples (nearest) and writes texture data, as a render pass never holds a 32-bit integer
//! target (see `blit_clear`). Depth and stencil copy between textures of one format when the
//! rectangles are a translation; other depth and stencil blits leave the destination as is.

use std::collections::HashMap;

use makepad_web_types::{
    GpuCommand, GpuCullMode, GpuError, GpuFrontFace,
    GpuPrimitiveTopology, GpuRenderPassCmd, GpuRenderPipelineDesc, GpuRenderPipelineId,
    GpuRenderTarget, GpuResourceBinding, GpuShaderId, GpuTexDataLayout, GpuTextureAspect,
    GpuTextureCopyEndpoint, GpuTextureCopyOp, GpuTextureDesc, GpuTextureDimension, GpuTextureFormat,
    GpuTextureId, GpuTextureUsage, GpuTextureViewDimension, GpuTextureWriteDst, ReadbackTarget,
    WebGlProgramCompileReq,
};

use crate::uniform_upload::{put_blit_transform, put_words};
use crate::constants as gl;
use crate::fbo_query::attachment_format;
use crate::pipeline_cache::unblended_color_targets;
use crate::pixel_unpack::{convert_client_pixels, UnpackLayout};
use crate::read_pixels::{decode, read_class, ReadClass};
use crate::resources::Sampling;
use crate::state::{FboAttachment, WebGlContext, MAX_COLOR_ATTACHMENTS};

#[derive(Clone, Copy, Debug)]
struct BlitProgram {
    shader: GpuShaderId,
    block_bytes: u32,
    dst_off: Option<u32>,
    src_off: Option<u32>,
    rt_off: Option<u32>,
    frag_y_off: Option<u32>,
    sampler: u32,
}

/// Per-context resources of drawn blits: one program per number of colour outputs, the
/// pipelines made so far, and the scratch texture of sources that cannot be sampled in place.
#[derive(Debug, Default)]
pub(crate) struct BlitDraw {
    programs: HashMap<u32, BlitProgram>,
    pipelines: HashMap<(GpuShaderId, [Option<GpuTextureFormat>; MAX_COLOR_ATTACHMENTS], [bool; MAX_COLOR_ATTACHMENTS]), GpuRenderPipelineId>,
    scratch: Option<(GpuTextureId, GpuTextureFormat, u32, u32)>,
}

/// One image a blit reads or writes, in GL terms.
#[derive(Clone, Copy, Debug)]
struct Image {
    target: GpuRenderTarget,
    format: GpuTextureFormat,
    internal: u32,
    has_alpha: bool,
    w: u32,
    h: u32,
    /// Stored with the top row first (the canvas, a cube face).
    top_first: bool,
    samples: u32,
    /// A 2D texture level, bindable as a sampled view as it is.
    sampleable: bool,
}

impl Image {
    fn class(&self) -> ReadClass { read_class(self.format, self.internal) }

    fn same_image(&self, other: &Image) -> bool {
        match (self.target, other.target) {
            (GpuRenderTarget::Texture { texture: a, mip_level: am, array_layer: al },
             GpuRenderTarget::Texture { texture: b, mip_level: bm, array_layer: bl }) => (a, am, al) == (b, bm, bl),
            (a, b) => a == b,
        }
    }

    /// The stored row of GL row `y`.
    fn stored_y(&self, y: i64) -> i64 { if self.top_first { i64::from(self.h) - 1 - y } else { y } }
}

/// `[lo, hi)` of a rectangle edge pair in either order.
fn span(a: i32, b: i32) -> (i64, i64) { (i64::from(a.min(b)), i64::from(a.max(b))) }

fn blit_sources_masked(mask: u32) -> (String, String) {
    let vs = "#version 300 es\nuniform vec4 u_mpBlitDst;\nuniform vec4 u_mpBlitSrc;\nout vec2 v_mpUv;\nvoid main() {\n  int i = gl_VertexID;\n  vec2 c = vec2((i == 1 || i == 4 || i == 5) ? 1.0 : 0.0, (i == 2 || i == 3 || i == 5) ? 1.0 : 0.0);\n  v_mpUv = mix(u_mpBlitSrc.xy, u_mpBlitSrc.zw, c);\n  gl_Position = vec4(mix(u_mpBlitDst.xy, u_mpBlitDst.zw, c), 0.0, 1.0);\n}\n".to_string();
    let mut fs = String::from("#version 300 es\nprecision highp float;\nuniform sampler2D u_mpBlitTex;\nin vec2 v_mpUv;\n");
    for i in 0..MAX_COLOR_ATTACHMENTS {
        if mask & (1 << i) != 0 { fs.push_str(&format!("layout(location = {i}) out vec4 o{i};\n")); }
    }
    fs.push_str("void main() {\n  if (v_mpUv.x < 0.0 || v_mpUv.x > 1.0 || v_mpUv.y < 0.0 || v_mpUv.y > 1.0) { discard; }\n  vec4 c = texture(u_mpBlitTex, v_mpUv);");
    for i in 0..MAX_COLOR_ATTACHMENTS {
        if mask & (1 << i) != 0 { fs.push_str(&format!(" o{i} = c;")); }
    }
    fs.push_str("\n}\n");
    (vs, fs)
}

#[cfg(test)]
fn blit_sources(outputs: usize) -> (String, String) {
    blit_sources_masked((1u32 << outputs) - 1)
}

impl WebGlContext {
    fn image_of(&self, att: FboAttachment) -> Option<Image> {
        let (format, internal) = attachment_format(self, att)?;
        match att {
            FboAttachment::Texture { tex_id, textarget, level, layer } => {
                let t = self.textures.get(&tex_id)?;
                let image = t.image(level, layer)?;
                let cube = (gl::TEXTURE_CUBE_MAP_POSITIVE_X..=gl::TEXTURE_CUBE_MAP_NEGATIVE_Z).contains(&textarget);
                Some(Image {
                    target: GpuRenderTarget::Texture { texture: image.id, mip_level: image.mip, array_layer: image.layer },
                    format, internal, has_alpha: !crate::texture_ops::is_rgb_no_alpha(internal),
                    w: image.width, h: image.height,
                    top_first: cube, samples: 0, sampleable: t.target == Some(gl::TEXTURE_2D),
                })
            }
            FboAttachment::Renderbuffer { rbo_id } => {
                let r = self.renderbuffers.get(&rbo_id)?;
                Some(Image {
                    target: GpuRenderTarget::Texture { texture: r.gpu_id?, mip_level: 0, array_layer: 0 },
                    format, internal, has_alpha: !crate::texture_ops::is_rgb_no_alpha(internal),
                    w: r.width, h: r.height, top_first: false, samples: r.samples, sampleable: false,
                })
            }
        }
    }

    fn canvas_image(&self) -> Image {
        Image {
            target: GpuRenderTarget::Canvas(self.surface_id), format: GpuTextureFormat::Bgra8Unorm, internal: gl::RGBA8,
            has_alpha: self.options.alpha,
            w: self.drawing_buffer_width.max(1), h: self.drawing_buffer_height.max(1),
            top_first: true, samples: self.fbo_samples(None), sampleable: false,
        }
    }

    /// The colour image the read buffer selects; `None` when it is NONE or nothing is attached
    /// there (the colour bit is then ignored).
    fn blit_read_color(&self) -> Option<Image> {
        match self.read_framebuffer.and_then(|id| self.framebuffers.get(&id)) {
            None => (self.default_read_buffer != gl::NONE).then(|| self.canvas_image()),
            Some(fbo) if fbo.read_buffer == gl::NONE => None,
            Some(fbo) => fbo.color.get(fbo.read_buffer.wrapping_sub(gl::COLOR_ATTACHMENT0) as usize)
                .copied().flatten().and_then(|a| self.image_of(a)),
        }
    }

    /// The colour image of each draw buffer that has one.
    fn blit_draw_colors(&self) -> Vec<Image> {
        let Some(fbo) = self.draw_framebuffer.and_then(|id| self.framebuffers.get(&id)) else {
            return if self.default_draw_buffer == gl::NONE { Vec::new() } else { vec![self.canvas_image()] };
        };
        fbo.draw_buffers.iter().filter(|&&b| b != gl::NONE)
            .filter_map(|&b| fbo.color.get(b.wrapping_sub(gl::COLOR_ATTACHMENT0) as usize).copied().flatten())
            .filter_map(|a| self.image_of(a)).collect()
    }

    /// The depth/stencil image of a framebuffer (`None`: the canvas, which a blit cannot copy).
    fn blit_depth_stencil(&self, fbo: Option<u64>) -> Option<Image> {
        let fbo = self.framebuffers.get(&fbo?)?;
        fbo.depth_stencil.or(fbo.depth).or(fbo.stencil).and_then(|a| self.image_of(a))
    }

    pub(crate) fn fbo_samples(&self, fbo: Option<u64>) -> u32 {
        let Some(f) = fbo.and_then(|id| self.framebuffers.get(&id)) else { return if self.options.antialias { 4 } else { 0 } };
        f.color.iter().chain([&f.depth, &f.stencil, &f.depth_stencil]).flatten()
            .filter_map(|&a| self.image_of(a)).map(|i| i.samples).max().unwrap_or(0)
    }

    /// `blitFramebuffer(src..., dst..., mask, filter)` with `src`/`dst` as `[x0, y0, x1, y1]`.
    pub(crate) fn blit_framebuffer(&mut self, s: [i32; 4], d: [i32; 4], mask: u32, filter: u32) -> Result<(), u32> {
        let fits_i32 = |a: i32, b: i32| (i64::from(b) - i64::from(a)).abs() <= i64::from(i32::MAX);
        if !fits_i32(s[0], s[2]) || !fits_i32(s[1], s[3]) || !fits_i32(d[0], d[2]) || !fits_i32(d[1], d[3]) {
            return Err(gl::INVALID_VALUE);
        }
        if !matches!(filter, gl::NEAREST | gl::LINEAR) { return Err(gl::INVALID_ENUM); }
        let depth_stencil = gl::DEPTH_BUFFER_BIT | gl::STENCIL_BUFFER_BIT;
        if (mask & !(gl::COLOR_BUFFER_BIT | depth_stencil)) != 0 { return Err(gl::INVALID_VALUE); }
        if (mask & depth_stencil) != 0 && filter == gl::LINEAR { return Err(gl::INVALID_OPERATION); }
        if self.check_fbo_status(self.read_framebuffer) != gl::FRAMEBUFFER_COMPLETE
            || self.check_fbo_status(self.draw_framebuffer) != gl::FRAMEBUFFER_COMPLETE
        {
            return Err(gl::INVALID_FRAMEBUFFER_OPERATION);
        }
        let read_samples = self.fbo_samples(self.read_framebuffer);
        if self.fbo_samples(self.draw_framebuffer) > 0 { return Err(gl::INVALID_OPERATION); }
        let same_rects = s == d;
        let color = if (mask & gl::COLOR_BUFFER_BIT) != 0 { self.blit_read_color() } else { None };
        let dests = if mask & gl::COLOR_BUFFER_BIT != 0 { self.blit_draw_colors() } else { Vec::new() };
        let read_buffer = self.read_framebuffer.and_then(|id| self.framebuffers.get(&id))
            .map_or(self.default_read_buffer, |f| f.read_buffer);
        if color.is_none() && !dests.is_empty() && read_buffer != gl::NONE { return Err(gl::INVALID_OPERATION); }
        if let Some(src) = &color {
            for dst in &dests {
                let (a, b) = (src.class(), dst.class());
                let resolve_compat = (src.format == dst.format
                    || (matches!(dst.target, GpuRenderTarget::Canvas(_))
                        && src.format == GpuTextureFormat::Rgba8Unorm
                        && dst.format == GpuTextureFormat::Bgra8Unorm))
                    && src.has_alpha == dst.has_alpha;
                if a.is_integer() != b.is_integer() || (a.is_integer() && a != b) || src.same_image(dst)
                    || (read_samples > 0 && (!resolve_compat || !same_rects))
                {
                    return Err(gl::INVALID_OPERATION);
                }
            }
            if src.class().is_integer() && filter == gl::LINEAR { return Err(gl::INVALID_OPERATION); }
        }
        let has_aspect = |id: Option<u64>, depth: bool| id.and_then(|id| self.framebuffers.get(&id))
            .map_or(if depth { self.options.depth } else { self.options.stencil }, |f| {
                f.depth_stencil.or(if depth { f.depth } else { f.stencil }).is_some()
            });
        for (bit, depth) in [(gl::DEPTH_BUFFER_BIT, true), (gl::STENCIL_BUFFER_BIT, false)] {
            if mask & bit != 0 && has_aspect(self.draw_framebuffer, depth) && !has_aspect(self.read_framebuffer, depth) {
                return Err(gl::INVALID_OPERATION);
            }
        }
        let ds = if (mask & depth_stencil) != 0 {
            match (self.blit_depth_stencil(self.read_framebuffer), self.blit_depth_stencil(self.draw_framebuffer)) {
                (Some(r), Some(w)) => {
                    if r.format != w.format || r.same_image(&w) || (read_samples > 0 && !same_rects) { return Err(gl::INVALID_OPERATION); }
                    Some((r, w))
                }
                _ => None,
            }
        } else { None };
        if s[0] == s[2] || s[1] == s[3] || d[0] == d[2] || d[1] == d[3] { return Ok(()); }
        self.flush_pending_pass();
        crate::fbo_rbo::ensure_fbo_initialized(self, self.read_framebuffer);
        crate::fbo_rbo::ensure_fbo_initialized(self, self.draw_framebuffer);
        if let Some(src) = color.filter(|_| !dests.is_empty()) {
            if self.draw_framebuffer.is_none() { self.dirty = true; }
            let copy_all = dests.iter().all(|dst| self.copy_blit(&src, dst, s, d, false));
            if !copy_all {
                let result = if src.class().is_integer() { self.blit_int(&src, &dests, s, d) } else { self.blit_draw(&src, s, d, filter) };
                if let Err(e) = result { self.record_gpu_error(e); }
            }
        }
        if let Some((r, w)) = ds {
            let ds_mask = mask & depth_stencil;
            if ds_mask == depth_stencil || !r.format.has_depth() || !r.format.has_stencil() {
                self.copy_blit(&r, &w, s, d, true);
            } else if let Err(e) = self.copy_partial_ds_blit(&r, &w, s, d, ds_mask == gl::STENCIL_BUFFER_BIT) {
                self.record_gpu_error(e);
            }
        }
        Ok(())
    }

    /// Validated translation-only copy region `(src_id, sm, sl, sx, sy, dst_id, dm, dl, dx, dy, w, h)`.
    #[allow(clippy::type_complexity)]
    fn blit_copy_region(&self, src: &Image, dst: &Image, s: [i32; 4], d: [i32; 4])
        -> Option<(GpuTextureId, u32, u32, u32, u32, GpuTextureId, u32, u32, u32, u32, u32, u32)>
    {
        let moves = i64::from(s[2]) - i64::from(s[0]) == i64::from(d[2]) - i64::from(d[0])
            && i64::from(s[3]) - i64::from(s[1]) == i64::from(d[3]) - i64::from(d[1]);
        let (GpuRenderTarget::Texture { texture: st, mip_level: sm, array_layer: sl },
             GpuRenderTarget::Texture { texture: dt, mip_level: dm, array_layer: dl }) = (src.target, dst.target) else { return None };
        if !moves || src.format != dst.format || src.has_alpha != dst.has_alpha || src.top_first || dst.top_first { return None; }
        let ((sx, _), (sy, _)) = (span(s[0], s[2]), span(s[1], s[3]));
        let ((dx, dx1), (dy, dy1)) = (span(d[0], d[2]), span(d[1], d[3]));
        let (tx, ty) = (dx - sx, dy - sy);
        let (cx, cy, cw, ch) = self.scissor_rect(dst.w, dst.h, true);
        let x0 = dx.max(tx).max(i64::from(cx)).max(0);
        let x1 = dx1.min(tx + i64::from(src.w)).min(i64::from(cx + cw)).min(i64::from(dst.w));
        let y0 = dy.max(ty).max(i64::from(cy)).max(0);
        let y1 = dy1.min(ty + i64::from(src.h)).min(i64::from(cy + ch)).min(i64::from(dst.h));
        if x1 <= x0 || y1 <= y0 { return None; }
        Some((st, sm, sl, (x0 - tx) as u32, (y0 - ty) as u32, dt, dm, dl, x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32))
    }

    /// Blits by a texture copy when `src` and `dst` are bottom-row-first textures of one format
    /// and the rectangles only move pixels; `false` (nothing done) otherwise, unless `force`
    /// (depth/stencil), which then leaves the destination as is.
    fn copy_blit(&mut self, src: &Image, dst: &Image, s: [i32; 4], d: [i32; 4], force: bool) -> bool {
        let Some((st, sm, sl, sx, sy, dt, dm, dl, dx, dy, cw, ch)) = self.blit_copy_region(src, dst, s, d) else {
            return force && !matches!((src.target, dst.target), (GpuRenderTarget::Texture { .. }, GpuRenderTarget::Texture { .. }));
        };
        let op = GpuTextureCopyOp {
            src: GpuTextureCopyEndpoint::Texture { texture: st, mip_level: sm, origin: [sx, sy, sl], aspect: GpuTextureAspect::All },
            dst: GpuTextureCopyEndpoint::Texture { texture: dt, mip_level: dm, origin: [dx, dy, dl], aspect: GpuTextureAspect::All },
            extent: [cw, ch, 1],
            linear_filter: false,
        };
        let res = if src.samples > 1 { self.device.resolve_texture(op) } else { self.device.copy_texture(op) };
        if let Err(e) = res { self.record_gpu_error(e); }
        true
    }

    /// Blits only depth or only stencil across a combined depth-stencil format while preserving the other aspect.
    fn copy_partial_ds_blit(&mut self, src: &Image, dst: &Image, s: [i32; 4], d: [i32; 4], stencil_only: bool) -> Result<(), GpuError> {
        let Some((st, sm, sl, sx, sy, dt, dm, dl, dx, dy, cw, ch)) = self.blit_copy_region(src, dst, s, d) else {
            return Ok(());
        };
        if src.samples > 1 { return Ok(()); }
        let s_px = self.device.readback_texture(ReadbackTarget::Texture { id: st, mip_level: sm, array_layer: sl }, [sx, sy, cw, ch])?;
        let (stride, s_off) = match src.format {
            GpuTextureFormat::Depth32FloatStencil8 => (8usize, 4usize),
            _ => (4usize, 3usize),
        };
        let n = cw as usize * ch as usize;
        if s_px.len() < n * stride { return Ok(()); }
        if stencil_only {
            let mut st_bytes = Vec::with_capacity(n);
            for px in s_px.chunks_exact(stride).take(n) { st_bytes.push(px[s_off]); }
            let dst_ep = GpuTextureWriteDst { texture: dt, mip_level: dm, origin: [dx, dy, dl], aspect: GpuTextureAspect::StencilOnly };
            let layout = GpuTexDataLayout { offset: 0, bytes_per_row: Some(cw), rows_per_image: Some(ch), width: cw, height: ch, depth_or_array_layers: 1, flip_y: false, premultiply_alpha: false };
            self.device.write_texture(dst_ep, &st_bytes, layout)?;
        } else if src.format == GpuTextureFormat::Depth32FloatStencil8 {
            let d_px = self.device.readback_texture(ReadbackTarget::Texture { id: dt, mip_level: dm, array_layer: dl }, [dx, dy, cw, ch])?;
            if d_px.len() < n * 8 { return Ok(()); }
            let mut merged = Vec::with_capacity(n * 8);
            for (sp, dp) in s_px.chunks_exact(8).zip(d_px.chunks_exact(8)).take(n) {
                merged.extend_from_slice(&sp[0..4]);
                merged.extend_from_slice(&dp[4..8]);
            }
            let dst_ep = GpuTextureWriteDst { texture: dt, mip_level: dm, origin: [dx, dy, dl], aspect: GpuTextureAspect::All };
            let layout = GpuTexDataLayout { offset: 0, bytes_per_row: Some(cw * 8), rows_per_image: Some(ch), width: cw, height: ch, depth_or_array_layers: 1, flip_y: false, premultiply_alpha: false };
            self.device.write_texture(dst_ep, &merged, layout)?;
        } else {
            let d_px = self.device.readback_texture(ReadbackTarget::Texture { id: dt, mip_level: dm, array_layer: dl }, [dx, dy, cw, ch])?;
            if d_px.len() < n * 4 { return Ok(()); }
            let mut packed = Vec::with_capacity(n * 4);
            for (sp, dp) in s_px.chunks_exact(4).zip(d_px.chunks_exact(4)).take(n) {
                // packed_d24s8 GL upload expects [stencil, d0, d1, d2].
                packed.extend_from_slice(&[dp[3], sp[0], sp[1], sp[2]]);
            }
            let dst_ep = GpuTextureWriteDst { texture: dt, mip_level: dm, origin: [dx, dy, dl], aspect: GpuTextureAspect::All };
            let layout = GpuTexDataLayout { offset: 0, bytes_per_row: Some(cw * 4), rows_per_image: Some(ch), width: cw, height: ch, depth_or_array_layers: 1, flip_y: false, premultiply_alpha: false };
            self.device.write_texture(dst_ep, &packed, layout)?;
        }
        Ok(())
    }

    /// `src` as a sampleable 2D view: in place, or copied whole into the scratch texture.
    fn blit_view(&mut self, src: &Image) -> Result<(GpuTextureId, u32), GpuError> {
        if let (true, GpuRenderTarget::Texture { texture, mip_level, .. }) = (src.sampleable, src.target) {
            return Ok((texture, mip_level));
        }
        let scratch = match self.blit_draw.scratch {
            Some((id, f, w, h)) if (f, w, h) == (src.format, src.w, src.h) => id,
            old => {
                if let Some((id, ..)) = old { self.device.destroy_texture(id); }
                self.blit_draw.scratch = None;
                let id = self.device.create_texture(GpuTextureDesc {
                    width: src.w, height: src.h, depth_or_array_layers: 1, mip_level_count: 1, sample_count: 1,
                    dimension: GpuTextureDimension::D2, format: src.format,
                    usage: GpuTextureUsage::TEXTURE_BINDING.union(GpuTextureUsage::COPY_DST),
                    is_cubemap: false, is_array: false, label: Some("webgl-blit-scratch".to_string()),
                })?;
                self.blit_draw.scratch = Some((id, src.format, src.w, src.h));
                id
            }
        };
        let from = match src.target {
            GpuRenderTarget::None => return Err(GpuError::Validation("missing blit source".into())),
            GpuRenderTarget::Canvas(sid) => GpuTextureCopyEndpoint::Canvas(sid),
            GpuRenderTarget::Texture { texture, mip_level, array_layer } =>
                GpuTextureCopyEndpoint::Texture { texture, mip_level, origin: [0, 0, array_layer], aspect: GpuTextureAspect::All },
        };
        let to = GpuTextureCopyEndpoint::Texture { texture: scratch, mip_level: 0, origin: [0, 0, 0], aspect: GpuTextureAspect::All };
        let op = GpuTextureCopyOp { src: from, dst: to, extent: [src.w, src.h, 1], linear_filter: false };
        if src.samples > 1 { self.device.resolve_texture(op)?; } else { self.device.copy_texture(op)?; }
        Ok((scratch, 0))
    }

    fn blit_program(&mut self, mask: u32) -> Result<BlitProgram, GpuError> {
        if let Some(p) = self.blit_draw.programs.get(&mask) { return Ok(*p); }
        let (vertex_source, fragment_source) = blit_sources_masked(mask);
        let req = WebGlProgramCompileReq { vertex_source, fragment_source, explicit_attrib_locations: Vec::new(), is_webgl2: true };
        let (shader, refl) = self.device.compile_webgl_program(req)?;
        let find = |name: &str| refl.uniforms.iter().find(|u| u.name == name);
        let sampler = find("u_mpBlitTex").and_then(|u| u.sampler_slot)
            .ok_or_else(|| GpuError::Validation("the blit program has no sampler".into()))?;
        let prog = BlitProgram {
            shader, block_bytes: refl.default_uniform_block_bytes,
            dst_off: find("u_mpBlitDst").map(|u| u.byte_offset), src_off: find("u_mpBlitSrc").map(|u| u.byte_offset),
            rt_off: refl.rt_uniform_offset, frag_y_off: refl.frag_y_uniform_offset, sampler,
        };
        self.blit_draw.programs.insert(mask, prog);
        Ok(prog)
    }

    fn blit_pipeline(
        &mut self, shader: GpuShaderId, formats: [Option<GpuTextureFormat>; MAX_COLOR_ATTACHMENTS], rgb_no_alpha: [bool; MAX_COLOR_ATTACHMENTS],
    ) -> Result<GpuRenderPipelineId, GpuError> {
        if let Some(&p) = self.blit_draw.pipelines.get(&(shader, formats, rgb_no_alpha)) { return Ok(p); }
        let color_targets = unblended_color_targets(&formats, rgb_no_alpha.map(|opaque| if opaque { 7 } else { 15 }));
        let pipe = self.device.create_render_pipeline(GpuRenderPipelineDesc {
            shader, fragment_shader: None, vertex_entry: "vertex_main".to_string(), fragment_entry: Some("fragment_main".to_string()),
            vertex_constants: Vec::new(), fragment_constants: Vec::new(), vertex_buffers: Vec::new(),
            topology: GpuPrimitiveTopology::TriangleList, strip_index_format: None, front_face: GpuFrontFace::Ccw,
            cull_mode: GpuCullMode::None, unclipped_depth: false, depth_stencil: None, color_targets,
            sample_count: 1, sample_mask: !0, alpha_to_coverage: false, is_webgl: true, depth_slots: 0, label: Some("webgl-blit".to_string()),
        })?;
        self.blit_draw.pipelines.insert((shader, formats, rgb_no_alpha), pipe);
        Ok(pipe)
    }

    /// A float or normalized blit: one quad over the destination rectangle of every draw
    /// buffer, sampling the source rectangle.
    fn blit_draw(&mut self, src: &Image, s: [i32; 4], d: [i32; 4], filter: u32) -> Result<(), GpuError> {
        let Some(info) = self.resolve_draw_target() else { return Ok(()) };
        let (tw, th) = (info.target_width, info.target_height);
        let (sx, sy, sw, sh) = self.scissor_rect(tw, th, info.is_2d_fbo);
        if sw == 0 || sh == 0 || info.color_formats.iter().all(Option::is_none) { return Ok(()); }
        let (texture, mip) = self.blit_view(src)?;
        let mask = info.color_formats.iter().enumerate().fold(0u32, |m, (i, f)| m | (u32::from(f.is_some()) << i));
        let prog = self.blit_program(mask)?;
        let pipe = self.blit_pipeline(prog.shader, info.color_formats, info.color_rgb_no_alpha)?;
        let mut udata = vec![0u8; prog.block_bytes as usize];
        let ndc = |v: i32, size: u32| (f64::from(v) / f64::from(size) * 2.0 - 1.0) as f32;
        let dst = [ndc(d[0], tw), ndc(d[1], th), ndc(d[2], tw), ndc(d[3], th)];
        put_words(&mut udata, prog.dst_off, &dst.map(f32::to_bits));
        let u = |x: i32| (f64::from(x) / f64::from(src.w)) as f32;
        let v = |y: i32| { let t = f64::from(y) / f64::from(src.h); (if src.top_first { 1.0 - t } else { t }) as f32 };
        put_words(&mut udata, prog.src_off, &[u(s[0]), v(s[1]), u(s[2]), v(s[3])].map(f32::to_bits));
        put_blit_transform(&mut udata, prog.rt_off, prog.frag_y_off, info.is_2d_fbo, th);
        let sampler = Sampling {
            min_filter: filter,
            mag_filter: filter,
            wrap: [gl::CLAMP_TO_EDGE; 3],
            min_lod: 0.0,
            max_lod: 0.0,
            ..Default::default()
        }.descriptor();
        let bindings = vec![
            GpuResourceBinding::InlineUniforms { slot: 0, bytes: udata },
            GpuResourceBinding::Texture {
                sampled_format: None,
                group: 0, binding: prog.sampler, texture, base_mip: mip, mip_count: 1, base_layer: 0, layer_count: 1,
                dimension: GpuTextureViewDimension::D2,
            },
            GpuResourceBinding::Sampler { group: 0, binding: prog.sampler, sampler },
        ];
        let commands = vec![
            GpuRenderPassCmd::SetPipeline(pipe),
            GpuRenderPassCmd::SetBindings(bindings),
            GpuRenderPassCmd::SetViewport { x: 0.0, y: 0.0, width: tw as f32, height: th as f32, min_depth: 0.0, max_depth: 1.0 },
            GpuRenderPassCmd::SetScissorRect { x: sx, y: sy, width: sw, height: sh },
            GpuRenderPassCmd::Draw { vertex_count: 6, instance_count: 1, first_vertex: 0, first_instance: 0 },
        ];
        self.device.submit(&[GpuCommand::RenderPass {
            color_attachments: info.color_attachments(), depth_stencil_attachment: None, commands, label: Some("webgl-blit".to_string()),
        }])
    }

    /// An integer blit: each destination pixel in the rectangle and scissor box takes the
    /// source pixel its centre maps to (nearest); pixels that map outside the source keep theirs.
    fn blit_int(&mut self, src: &Image, dests: &[Image], s: [i32; 4], d: [i32; 4]) -> Result<(), GpuError> {
        let short = || GpuError::Validation("blit readback is shorter than its rectangle".into());
        let (sx0, sx1) = span(s[0], s[2]);
        let (sy0, sy1) = span(s[1], s[3]);
        let (rx0, rx1, ry0, ry1) = (sx0.max(0), sx1.min(i64::from(src.w)), sy0.max(0), sy1.min(i64::from(src.h)));
        if rx1 <= rx0 || ry1 <= ry0 { return Ok(()); }
        let (rw, rh) = ((rx1 - rx0) as u32, (ry1 - ry0) as u32);
        let read_y = src.stored_y(if src.top_first { ry1 - 1 } else { ry0 });
        let src_bpp = src.format.bytes_per_pixel().unwrap_or(4) as usize;
        let src_px = self.device.readback_texture(readback(src.target), [rx0 as u32, read_y as u32, rw, rh])?;
        if src_px.len() < rw as usize * rh as usize * src_bpp { return Err(short()); }
        let src_at = |x: i64, y: i64| -> [f64; 4] {
            let row = (src.stored_y(y) - read_y) as usize;
            let i = (row * rw as usize + (x - rx0) as usize) * src_bpp;
            decode(src.format, src.internal == gl::RGB10_A2UI, &src_px[i..i + src_bpp])
        };
        let ((dx0, dx1), (dy0, dy1)) = (span(d[0], d[2]), span(d[1], d[3]));
        let map = |v: i64, s0: i32, s1: i32, d0: i32, d1: i32| -> i64 {
            let t = (v as f64 + 0.5 - f64::from(d0)) / (f64::from(d1) - f64::from(d0));
            (f64::from(s0) + t * (f64::from(s1) - f64::from(s0))).floor() as i64
        };
        for dst in dests {
            let GpuRenderTarget::Texture { texture, mip_level, array_layer } = dst.target else { continue };
            let (cx, cy, cw, ch) = self.scissor_rect(dst.w, dst.h, !dst.top_first);
            let (cy0, cy1) = if dst.top_first { (i64::from(dst.h) - i64::from(cy + ch), i64::from(dst.h) - i64::from(cy)) } else { (i64::from(cy), i64::from(cy + ch)) };
            let (x0, x1) = (dx0.max(i64::from(cx)), dx1.min(i64::from(cx + cw)));
            let (y0, y1) = (dy0.max(cy0), dy1.min(cy1));
            if x1 <= x0 || y1 <= y0 { continue; }
            let (w, h) = ((x1 - x0) as u32, (y1 - y0) as u32);
            let top = dst.stored_y(if dst.top_first { y1 - 1 } else { y0 });
            let dst_bpp = dst.format.bytes_per_pixel().unwrap_or(4) as usize;
            let old = self.device.readback_texture(readback(dst.target), [x0 as u32, top as u32, w, h])?;
            if old.len() < w as usize * h as usize * dst_bpp { return Err(short()); }
            // RGBA as four 32-bit integers per texel, in stored row order.
            let mut values = Vec::with_capacity(w as usize * h as usize * 16);
            for row in 0..i64::from(h) {
                let y = if dst.top_first { y1 - 1 - row } else { y0 + row };
                for x in x0..x1 {
                    let (fx, fy) = (map(x, s[0], s[2], d[0], d[2]), map(y, s[1], s[3], d[1], d[3]));
                    let c = if (rx0..rx1).contains(&fx) && (ry0..ry1).contains(&fy) { src_at(fx, fy) } else {
                        let i = (row as usize * w as usize + (x - x0) as usize) * dst_bpp;
                        decode(dst.format, dst.internal == gl::RGB10_A2UI, &old[i..i + dst_bpp])
                    };
                    for v in c {
                        values.extend_from_slice(&if dst.class() == ReadClass::Uint { (v as u32).to_le_bytes() } else { (v as i32).to_le_bytes() });
                    }
                }
            }
            let ty = if dst.class() == ReadClass::Uint { gl::UNSIGNED_INT } else { gl::INT };
            let Ok(packed) = convert_client_pixels(&values, gl::RGBA_INTEGER, ty, w, h, 1, &UnpackLayout::default(), dst.format) else { continue };
            let layout = GpuTexDataLayout {
                offset: 0, bytes_per_row: Some(w * dst_bpp as u32), rows_per_image: Some(h),
                width: w, height: h, depth_or_array_layers: 1, flip_y: false, premultiply_alpha: false,
            };
            let write = GpuTextureWriteDst { texture, mip_level, origin: [x0 as u32, top as u32, array_layer], aspect: GpuTextureAspect::All };
            self.device.write_texture(write, &packed, layout)?;
        }
        Ok(())
    }
}

fn readback(target: GpuRenderTarget) -> ReadbackTarget {
    match target {
        GpuRenderTarget::None | GpuRenderTarget::Canvas(_) => {
            let GpuRenderTarget::Canvas(id) = target else { unreachable!("blit target verified non-None") };
            ReadbackTarget::Canvas(id)
        }
        GpuRenderTarget::Texture { texture, mip_level, array_layer } => ReadbackTarget::Texture { id: texture, mip_level, array_layer },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webgl_blit_program_writes_every_output() {
        let (vs, fs) = blit_sources(2);
        assert!(vs.contains("gl_VertexID") && vs.contains("u_mpBlitDst") && vs.contains("u_mpBlitSrc"), "the quad comes from the vertex id");
        assert!(fs.contains("o0 = c;") && fs.contains("o1 = c;") && !fs.contains("o2"), "one output per draw buffer");
        assert_eq!(span(5, 2), (2, 5), "a mirrored edge pair spans the same pixels");
    }
}
