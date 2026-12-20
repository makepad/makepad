//! Clears. A clear of the whole target with full write masks, into a pass that holds no draws
//! yet, is a load op of that pass. Any other (a scissored clear: three.js `PMREMGenerator`
//! clears each tile of its cube-UV atlas that way; a colour, depth or stencil-masked one; one
//! into a pass that already draws) is one triangle drawn in the pending pass.
//!
//! A 32-bit integer colour target never enters a render pass: a pass into one aborts the
//! process in the driver of M1-generation Apple GPUs (load-op clear or drawn alike). Its clear
//! is texture data written outside any pass (read back and merged under a partial colour
//! mask), and the clear of the framebuffer's other buffers runs in a pass of its own that
//! leaves the 32-bit integer attachments out.
//!
//! The internal program reads no vertex attribute: `gl_VertexID` places one triangle over the
//! viewport, so the draw binds no vertex buffer.

use std::collections::HashMap;

use makepad_web_types::{
    GpuCompareFunction, GpuCullMode, GpuDepthStencilState,
    GpuError, GpuFrontFace, GpuLoadOp, GpuPrimitiveTopology, GpuRenderPassCmd, GpuRenderPipelineDesc,
    GpuRenderPipelineId, GpuRenderTarget, GpuResourceBinding, GpuShaderId, GpuStencilFaceState,
    GpuStencilOperation, GpuTexDataLayout, GpuTextureAspect, GpuTextureFormat, GpuTextureWriteDst,
    ReadbackTarget, WebGlProgramCompileReq,
};

use crate::constants as gl;
use crate::fbo_query::attachment_format;
use crate::pipeline_cache::unblended_color_targets;
use crate::pixel_unpack::color_channels;
use crate::pipeline_pass::{ResolvedTargetInfo, MAX_PASS_COMMANDS};
use crate::read_pixels::{read_class, ReadClass};
use crate::uniform_upload::{put_blit_transform, put_words};
use crate::state::{WebGlContext, MAX_COLOR_ATTACHMENTS};

/// The internal program writing the clear value to every colour output at depth `u_mpClearDepth`:
/// `u_mpClearColor` to a float or normalized output, `u_mpClearUint` / `u_mpClearInt` to an
/// integer one.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ClearProgram {
    shader: GpuShaderId,
    block_bytes: u32,
    color_off: Option<u32>,
    uint_off: Option<u32>,
    int_off: Option<u32>,
    depth_off: Option<u32>,
    rt_off: Option<u32>,
    frag_y_off: Option<u32>,
}

/// The output type of each colour slot: 0 float, 1 unsigned integer, 2 signed integer.
type OutKinds = [Option<u8>; MAX_COLOR_ATTACHMENTS];

/// Per GL draw buffer: whether a clear writes it.
pub(crate) type DrawBufferMask = [bool; MAX_COLOR_ATTACHMENTS];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ClearPipeKey {
    shader: GpuShaderId,
    color_formats: [Option<GpuTextureFormat>; MAX_COLOR_ATTACHMENTS],
    write_masks: [u8; MAX_COLOR_ATTACHMENTS],
    ds_format: Option<GpuTextureFormat>,
    depth_write: bool,
    stencil_write_mask: Option<u8>,
    samples: u32,
}

/// Per-context resources of drawn clears: one program per set of colour outputs and the
/// pipelines made so far.
#[derive(Debug, Default)]
pub(crate) struct ClearDraw {
    programs: HashMap<OutKinds, ClearProgram>,
    pipelines: HashMap<ClearPipeKey, GpuRenderPipelineId>,
}

/// The call that clears colour, and so the draw-buffer types it accepts (WebGL 2): `clear`
/// none of integer type, `clearBufferfv` a float or normalized one, `clearBufferiv` a signed
/// and `clearBufferuiv` an unsigned integer one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClearKind { Clear, Float, Sint, Uint }

/// What one clear writes: the colour (and the one draw buffer it is limited to, for
/// `clearBuffer*`), the depth, the stencil value. The colour is f64 so an integer
/// `clearBufferuiv` / `clearBufferiv` value stays exact.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ClearValues {
    pub color: Option<[f64; 4]>,
    pub draw_buffer: Option<usize>,
    pub depth: Option<f32>,
    pub stencil: Option<u32>,
}

fn out_kind(format: GpuTextureFormat) -> u8 {
    match read_class(format, 0) {
        ReadClass::Uint => 1,
        ReadClass::Sint => 2,
        _ => 0,
    }
}

/// 32-bit integer colour formats: never a render-pass attachment of a clear.
pub(crate) fn is_int32_format(format: GpuTextureFormat) -> bool {
    use GpuTextureFormat::*;
    matches!(format, R32Uint | R32Sint | Rg32Uint | Rg32Sint | Rgba32Uint | Rgba32Sint)
}

/// Writes the channels of `texel` (4 bytes each) that `mask` enables into every texel of
/// `pixels`; the other channels keep their bytes.
pub(crate) fn merge_masked(pixels: &mut [u8], texel: &[u8], mask: [bool; 4]) {
    if texel.is_empty() { return; }
    for px in pixels.chunks_exact_mut(texel.len()) {
        for (c, (dst, src)) in px.chunks_exact_mut(4).zip(texel.chunks_exact(4)).enumerate() {
            if mask[c] { dst.copy_from_slice(src); }
        }
    }
}

pub(crate) fn mask_bits(m: [bool; 4]) -> u8 {
    (m[0] as u8) | ((m[1] as u8) << 1) | ((m[2] as u8) << 2) | ((m[3] as u8) << 3)
}

fn clear_sources(kinds: &[Option<u8>]) -> (String, String) {
    let vs = "#version 300 es\nuniform float u_mpClearDepth;\nvoid main() { gl_Position = vec4(gl_VertexID == 1 ? 3.0 : -1.0, gl_VertexID == 2 ? 3.0 : -1.0, u_mpClearDepth, 1.0); }".to_string();
    let mut fs = String::from("#version 300 es\nprecision highp float;\nprecision highp int;\n");
    const TYPES: [&str; 3] = ["vec4", "uvec4", "ivec4"];
    const NAMES: [&str; 3] = ["u_mpClearColor", "u_mpClearUint", "u_mpClearInt"];
    for k in 0..3u8 {
        if kinds.contains(&Some(k)) { fs.push_str(&format!("uniform {} {};\n", TYPES[k as usize], NAMES[k as usize])); }
    }
    for (i, opt) in kinds.iter().enumerate() {
        if let Some(k) = *opt {
            fs.push_str(&format!("layout(location = {i}) out {} o{i};\n", TYPES[k as usize]));
        }
    }
    fs.push_str("void main() {");
    for (i, opt) in kinds.iter().enumerate() {
        if let Some(k) = *opt {
            fs.push_str(&format!(" o{i} = {};", NAMES[k as usize]));
        }
    }
    fs.push_str(" }\n");
    (vs, fs)
}

impl WebGlContext {
    /// Whether a colour clear of `kind` (of draw buffer `draw_buffer` for `clearBuffer*`) meets
    /// a draw buffer of the wrong type: INVALID_OPERATION in WebGL 2.
    fn clear_type_mismatch(&self, kind: ClearKind, draw_buffer: Option<usize>) -> bool {
        if !self.is_webgl2 { return false; }
        let mut classes = [None; MAX_COLOR_ATTACHMENTS];
        match self.draw_framebuffer.and_then(|id| self.framebuffers.get(&id)) {
            None => classes[0] = Some(ReadClass::Normalized),
            Some(fbo) => for (class, &b) in classes.iter_mut().zip(&fbo.draw_buffers) {
                let att = fbo.color.get(b.wrapping_sub(gl::COLOR_ATTACHMENT0) as usize).copied().flatten();
                *class = att.filter(|_| b != gl::NONE).and_then(|a| attachment_format(self, a)).map(|(f, i)| read_class(f, i));
            },
        }
        match (kind, draw_buffer) {
            (ClearKind::Clear, _) => classes.iter().flatten().any(|c| c.is_integer()),
            (_, None) => false,
            (kind, Some(db)) => classes.get(db).copied().flatten().is_some_and(|c| match kind {
                ClearKind::Float => c.is_integer(),
                ClearKind::Sint => c != ReadClass::Sint,
                ClearKind::Uint => c != ReadClass::Uint,
                ClearKind::Clear => false,
            }),
        }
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
        if (mask & gl::COLOR_BUFFER_BIT) != 0 && self.clear_type_mismatch(ClearKind::Clear, None) {
            self.record_error(gl::INVALID_OPERATION);
            return;
        }
        // Each buffer the write masks leave writable.
        let v = ClearValues {
            color: ((mask & gl::COLOR_BUFFER_BIT) != 0).then_some(self.clear_color.map(f64::from)),
            draw_buffer: None,
            depth: ((mask & gl::DEPTH_BUFFER_BIT) != 0 && self.depth_mask).then_some(self.clear_depth),
            stencil: ((mask & gl::STENCIL_BUFFER_BIT) != 0 && (self.stencil_front.write_mask & 0xff) != 0)
                .then_some(self.clear_stencil as u32 & 0xff),
        };
        self.clear_values(v);
    }

    pub(crate) fn clear_buffer_color(&mut self, kind: ClearKind, drawbuffer: i32, rgba: [f64; 4]) {
        if self.is_lost() { return; }
        if drawbuffer < 0 || drawbuffer as usize >= MAX_COLOR_ATTACHMENTS {
            self.record_error(gl::INVALID_VALUE);
            return;
        }
        if self.check_fbo_status(self.draw_framebuffer) != gl::FRAMEBUFFER_COMPLETE {
            self.record_error(gl::INVALID_FRAMEBUFFER_OPERATION);
            return;
        }
        if self.clear_type_mismatch(kind, Some(drawbuffer as usize)) {
            self.record_error(gl::INVALID_OPERATION);
            return;
        }
        if self.rasterizer_discard || !self.draw_buffers[drawbuffer as usize].mask.contains(&true) { return; }
        self.clear_values(ClearValues { color: Some(rgba), draw_buffer: Some(drawbuffer as usize), depth: None, stencil: None });
    }

    pub(crate) fn clear_buffer_depth_stencil(&mut self, depth: Option<f32>, stencil: Option<u32>) {
        if self.is_lost() || self.rasterizer_discard { return; }
        if self.check_fbo_status(self.draw_framebuffer) != gl::FRAMEBUFFER_COMPLETE {
            self.record_error(gl::INVALID_FRAMEBUFFER_OPERATION);
            return;
        }
        let v = ClearValues {
            color: None,
            draw_buffer: None,
            depth: depth.filter(|_| self.depth_mask).map(|d| d.clamp(0.0, 1.0)),
            stencil: stencil.filter(|_| (self.stencil_front.write_mask & 0xff) != 0).map(|s| s & 0xff),
        };
        self.clear_values(v);
    }

    /// Clears `v` in the draw framebuffer: 32-bit integer targets as texture data, the rest
    /// with load ops of a fresh pass when the whole target is cleared, else with a triangle.
    fn clear_values(&mut self, mut v: ClearValues) {
        let Some(info) = self.resolve_draw_target() else { return; };
        if !info.has_depth { v.depth = None; }
        if !info.has_stencil { v.stencil = None; }
        // The draw buffers the colour clear writes; `clearBuffer*` of a NONE one writes nothing.
        let mut targets: DrawBufferMask = [false; MAX_COLOR_ATTACHMENTS];
        if v.color.is_some() {
            for (db, t) in targets.iter_mut().enumerate() {
                *t = self.draw_buffers[db].mask.contains(&true) && info.color_formats[db].is_some() && v.draw_buffer.is_none_or(|d| d == db);
                if *t && !info.valid_color_mask(db, self.draw_buffers[db].mask) {
                    self.record_error(gl::INVALID_OPERATION);
                    return;
                }
            }
        }
        let int32 = info.int32_draw_buffers();
        if let Some(c) = v.color {
            let mut upload = [false; MAX_COLOR_ATTACHMENTS];
            for db in 0..MAX_COLOR_ATTACHMENTS {
                upload[db] = targets[db] && int32[db];
                targets[db] &= !int32[db];
            }
            if upload.contains(&true) { self.clear_int32_by_upload(&info, upload, c); }
            if !targets.contains(&true) { v.color = None; }
        }
        if v.color.is_none() && v.depth.is_none() && v.stencil.is_none() { return; }
        if self.draw_framebuffer.is_none() { self.dirty = true; }
        // The other buffers clear in a pass of their own that leaves the 32-bit targets out.
        let isolated = int32.contains(&true);
        let info = if isolated { self.flush_pending_pass(); info.without(int32) } else { info };
        if self.clear_needs_draw(&info, &v) {
            if let Err(e) = self.clear_with_draw(&info, &v, targets) { self.record_gpu_error(e); }
        } else {
            self.clear_with_load_ops(info, &v, targets);
        }
        if isolated { self.flush_pending_pass(); }
    }

    /// Writes clear colour `c` into the `upload` draw buffers (32-bit integer textures) over
    /// the scissor box as texture data. A partial colour mask reads the box back and keeps the
    /// masked-out channels.
    fn clear_int32_by_upload(&mut self, info: &ResolvedTargetInfo, upload: DrawBufferMask, c: [f64; 4]) {
        let (sx, sy, sw, sh) = self.scissor_rect(info.target_width, info.target_height, info.is_2d_fbo);
        if sw == 0 || sh == 0 { return; }
        let texels = sw as usize * sh as usize;
        for db in 0..MAX_COLOR_ATTACHMENTS {
            let (true, Some(format)) = (upload[db], info.color_formats[db]) else { continue };
            let GpuRenderTarget::Texture { texture, mip_level, array_layer } = info.color_targets[db] else { continue };
            let channels = color_channels(format);
            let texel: Vec<u8> = c[..channels].iter()
                .flat_map(|&x| if out_kind(format) == 1 { (x as u32).to_le_bytes() } else { (x as i32).to_le_bytes() })
                .collect();
            let bytes = texels * texel.len();
            self.flush_if_pass_uses_texture(Some(texture));
            let data = if self.draw_buffers[db].mask[..channels].iter().all(|m| *m) {
                texel.repeat(texels)
            } else {
                let src = ReadbackTarget::Texture { id: texture, mip_level, array_layer };
                match self.device.readback_texture(src, [sx, sy, sw, sh]) {
                    Ok(mut px) if px.len() >= bytes => {
                        px.truncate(bytes);
                        merge_masked(&mut px, &texel, self.draw_buffers[db].mask);
                        px
                    }
                    Ok(_) => { self.record_error(gl::INVALID_OPERATION); continue; }
                    Err(e) => { self.record_gpu_error(e); continue; }
                }
            };
            let dst = GpuTextureWriteDst { texture, mip_level, origin: [sx, sy, array_layer], aspect: GpuTextureAspect::All };
            let layout = GpuTexDataLayout {
                offset: 0, bytes_per_row: Some(sw * texel.len() as u32), rows_per_image: Some(sh),
                width: sw, height: sh, depth_or_array_layers: 1, flip_y: false, premultiply_alpha: false,
            };
            if let Err(e) = self.device.write_texture(dst, &data, layout) { self.record_gpu_error(e); }
        }
    }

    /// Whether a clear of these buffers needs drawing rather than load ops: the scissor cuts
    /// the target, a write mask is partial, or the pass for the target already holds draws.
    fn clear_needs_draw(&self, info: &ResolvedTargetInfo, v: &ClearValues) -> bool {
        let (tw, th) = (info.target_width, info.target_height);
        let scissored = self.scissor_rect(tw, th, info.is_2d_fbo) != (0, 0, tw, th);
        let color_masked = v.color.is_some() && info.color_formats.iter().zip(&self.draw_buffers).any(|(fmt, b)| fmt.is_some() && b.mask != [true; 4]);
        let stencil_masked = v.stencil.is_some() && (self.stencil_front.write_mask & 0xff) != 0xff;
        let busy = self.pending_pass.as_ref()
            .is_some_and(|p| p.fbo_id == self.draw_framebuffer && !p.commands.is_empty());
        scissored || color_masked || stencil_masked || busy
    }

    /// Clears with the load ops of a pass of the draw framebuffer that holds no draws yet.
    fn clear_with_load_ops(&mut self, info: ResolvedTargetInfo, v: &ClearValues, targets: DrawBufferMask) {
        let stale = self.pending_pass.as_ref().is_some_and(|p| p.fbo_id != self.draw_framebuffer || !p.commands.is_empty());
        if stale { self.flush_pending_pass(); }
        let pass = self.draw_pass(&info);
        if let Some(c) = v.color {
            for (db, att) in pass.color_attachments.iter_mut().enumerate() {
                if targets[db] {
                    let mut c_adj = c;
                    if pass.color_rgb_no_alpha[db] { c_adj[3] = 1.0; }
                    att.load_op = GpuLoadOp::Clear(c_adj);
                }
            }
        }
        if let Some(ds) = pass.depth_stencil_attachment.as_mut() {
            if let (Some(d), true) = (v.depth, ds.depth_load_op.is_some()) {
                ds.depth_load_op = Some(GpuLoadOp::Clear(d));
            }
            if let (Some(st), true) = (v.stencil, ds.stencil_load_op.is_some()) {
                ds.stencil_load_op = Some(GpuLoadOp::Clear(st));
            }
        }
    }

    fn clear_program(&mut self, kinds: OutKinds) -> Result<ClearProgram, GpuError> {
        if let Some(p) = self.clear_draw.programs.get(&kinds) { return Ok(*p); }
        let slice = kinds.iter().rposition(Option::is_some).map_or(&[][..], |end| &kinds[..=end]);
        let (vertex_source, fragment_source) = clear_sources(slice);
        // GLSL ES 3.00 in a WebGL 1 context too: the program is the engine's, not the page's.
        let req = WebGlProgramCompileReq { vertex_source, fragment_source, explicit_attrib_locations: Vec::new(), is_webgl2: true };
        let (shader, refl) = self.device.compile_webgl_program(req)?;
        let off = |name: &str| refl.uniforms.iter().find(|u| u.name == name).map(|u| u.byte_offset);
        let prog = ClearProgram {
            shader,
            block_bytes: refl.default_uniform_block_bytes,
            color_off: off("u_mpClearColor"),
            uint_off: off("u_mpClearUint"),
            int_off: off("u_mpClearInt"),
            depth_off: off("u_mpClearDepth"),
            rt_off: refl.rt_uniform_offset,
            frag_y_off: refl.frag_y_uniform_offset,
        };
        self.clear_draw.programs.insert(kinds, prog);
        Ok(prog)
    }

    fn clear_pipeline(&mut self, key: ClearPipeKey) -> Result<GpuRenderPipelineId, GpuError> {
        if let Some(&p) = self.clear_draw.pipelines.get(&key) { return Ok(p); }
        let color_targets = unblended_color_targets(&key.color_formats, key.write_masks);
        let stencil_op = if key.stencil_write_mask.is_some() { GpuStencilOperation::Replace } else { GpuStencilOperation::Keep };
        let face = GpuStencilFaceState { compare: GpuCompareFunction::Always, fail_op: stencil_op, depth_fail_op: stencil_op, pass_op: stencil_op };
        let depth_stencil = key.ds_format.map(|format| GpuDepthStencilState {
            format,
            depth_write_enabled: key.depth_write,
            depth_compare: GpuCompareFunction::Always,
            stencil_front: face,
            stencil_back: face,
            stencil_read_mask: 0xff,
            stencil_write_mask: u32::from(key.stencil_write_mask.unwrap_or(0)),
            depth_bias: 0,
            depth_bias_slope_scale: 0.0,
            depth_bias_clamp: 0.0,
        });
        let desc = GpuRenderPipelineDesc {
            shader: key.shader,
            fragment_shader: None,
            vertex_entry: "vertex_main".to_string(),
            fragment_entry: Some("fragment_main".to_string()),
            vertex_constants: Vec::new(),
            fragment_constants: Vec::new(),
            vertex_buffers: Vec::new(),
            topology: GpuPrimitiveTopology::TriangleList,
            strip_index_format: None,
            front_face: GpuFrontFace::Ccw,
            cull_mode: GpuCullMode::None,
            unclipped_depth: false,
            depth_stencil,
            color_targets,
            sample_count: key.samples,
            sample_mask: !0,
            alpha_to_coverage: false,
            is_webgl: true,
            depth_slots: 0,
            label: Some("webgl-clear".to_string()),
        };
        let pipe = self.device.create_render_pipeline(desc)?;
        self.clear_draw.pipelines.insert(key, pipe);
        Ok(pipe)
    }

    /// Clears `v` within the scissor box and write masks by drawing into the pass of the draw
    /// framebuffer. A failure to make the internal program or pipeline changes no pixel.
    fn clear_with_draw(&mut self, info: &ResolvedTargetInfo, v: &ClearValues, targets: DrawBufferMask) -> Result<(), GpuError> {
        let mut kinds: OutKinds = [None; MAX_COLOR_ATTACHMENTS];
        let mut write_masks = [0u8; MAX_COLOR_ATTACHMENTS];
        for (db, &format) in info.color_formats.iter().enumerate() {
            let Some(f) = format else { continue };
            kinds[db] = Some(out_kind(f));
            if v.color.is_some() && targets[db] {
                let bits = mask_bits(self.draw_buffers[db].mask);
                write_masks[db] = if info.color_rgb_no_alpha[db] { bits & 0b0111 } else { bits };
            }
        }
        let ds = info.depth_stencil_format;
        let depth_write = v.depth.is_some();
        let stencil_write_mask = v.stencil.map(|_| (self.stencil_front.write_mask & 0xff) as u8);
        let prog = self.clear_program(kinds)?;
        let key = ClearPipeKey {
            shader: prog.shader, color_formats: info.color_formats, write_masks, ds_format: ds,
            depth_write, stencil_write_mask, samples: info.sample_count,
        };
        let pipe = self.clear_pipeline(key)?;

        let (tw, th) = (info.target_width, info.target_height);
        let mut udata = vec![0u8; prog.block_bytes as usize];
        let c = v.color.unwrap_or([0.0; 4]);
        put_words(&mut udata, prog.color_off, &c.map(|x| (x as f32).to_bits()));
        put_words(&mut udata, prog.uint_off, &c.map(|x| x as u32));
        put_words(&mut udata, prog.int_off, &c.map(|x| x as i32 as u32));
        let depth = v.depth.unwrap_or(0.0).clamp(0.0, 1.0) * 2.0 - 1.0;
        put_words(&mut udata, prog.depth_off, &[depth.to_bits()]);
        put_blit_transform(&mut udata, prog.rt_off, prog.frag_y_off, info.is_2d_fbo, th);
        let (sx, sy, sw, sh) = self.scissor_rect(tw, th, info.is_2d_fbo);
        if sw == 0 || sh == 0 { return Ok(()); }

        if self.pending_pass.as_ref().is_some_and(|p| p.fbo_id != self.draw_framebuffer || p.commands.len() > MAX_PASS_COMMANDS) {
            self.flush_pending_pass();
        }
        // The clear triangle must never contribute samples to a user's query.
        self.end_pending_occ_query(None);
        let pass = self.draw_pass(info);
        let mut bindings = Vec::new();
        if !udata.is_empty() { bindings.push(GpuResourceBinding::InlineUniforms { slot: 0, bytes: udata }); }
        pass.commands.push(GpuRenderPassCmd::SetPipeline(pipe));
        if !bindings.is_empty() { pass.commands.push(GpuRenderPassCmd::SetBindings(bindings)); }
        pass.commands.push(GpuRenderPassCmd::SetViewport {
            x: 0.0, y: 0.0, width: tw as f32, height: th as f32, min_depth: 0.0, max_depth: 1.0,
        });
        pass.commands.push(GpuRenderPassCmd::SetScissorRect { x: sx, y: sy, width: sw, height: sh });
        pass.commands.push(GpuRenderPassCmd::SetStencilReference(v.stencil.unwrap_or(0) & 0xff));
        pass.commands.push(GpuRenderPassCmd::Draw { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webgl_masked_int32_clear_keeps_other_channels() {
        // Two RGBA32UI texels; the mask writes red and blue only.
        let mut px: Vec<u8> = (0u32..8).flat_map(|v| (100 + v).to_le_bytes()).collect();
        let texel: Vec<u8> = [7u32, 8, 9, 10].iter().flat_map(|v| v.to_le_bytes()).collect();
        merge_masked(&mut px, &texel, [true, false, true, false]);
        let words: Vec<u32> = px.chunks_exact(4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
        assert_eq!(words, [7, 101, 9, 103, 7, 105, 9, 107], "red and blue replaced, green and alpha kept");
        // An R32UI texel has one channel: only its red mask bit counts.
        let mut r = 5u32.to_le_bytes().to_vec();
        merge_masked(&mut r, &3u32.to_le_bytes(), [false, true, true, true]);
        assert_eq!(r, 5u32.to_le_bytes(), "a masked-out red keeps the value");
        assert_eq!(color_channels(GpuTextureFormat::Rg32Sint), 2, "RG32I has two channels");
    }
}
