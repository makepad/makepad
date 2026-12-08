//! WebGL 2 samplers, renderbuffers, framebuffers, MRT drawBuffers, and blitFramebuffer.

use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue};
use makepad_web_types::{
    GpuTextureAspect, GpuTextureCopyEndpoint, GpuTextureCopyOp, GpuTextureDesc,
    GpuTextureDimension, GpuTextureFormat, GpuTextureUsage,
};

use crate::constants as gl;
use crate::state::{
    FboAttachment, GlFramebuffer, GlRenderbuffer, GlSampler, MAX_COLOR_ATTACHMENTS,
    MAX_TEXTURE_UNITS,
};
use crate::texture_ops::gl_to_gpu_texture_format;
use crate::{arg, extract_res_handle, make_res_obj, with_ctx_and_state, with_ctx_mut, ResKind};

// --- WebGL 2 Samplers ---

pub(crate) fn gl_create_sampler(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let id = ctx.alloc_res_id();
        let obj = make_res_obj(vm, state, ResKind::Sampler, ctx_id, id);
        state.ctx_mut(ctx_id).unwrap().samplers.insert(id, GlSampler::new(Some(obj)));
        Ok(JsValue::from_obj(obj))
    })
}

pub(crate) fn gl_delete_sampler(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Sampler, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        let Some((c, id)) = handle else { return Ok(JsValue::UNDEFINED); };
        if c != ctx_id { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
        if let Some(s) = ctx.samplers.get_mut(&id) { s.deleted = true; }
        for slot in &mut ctx.bound_samplers {
            if *slot == Some(id) { *slot = None; }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_is_sampler(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Sampler, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::FALSE); }
        let ok = handle
            .filter(|(c, _)| *c == ctx_id)
            .and_then(|(_, id)| ctx.samplers.get(&id))
            .is_some_and(|s| !s.deleted);
        Ok(JsValue::from_bool(ok))
    })
}

pub(crate) fn gl_bind_sampler(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let unit = cx.to_uint32(arg(args, 0))? as usize;
    let val = arg(args, 1);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = if val.is_nullish() {
            None
        } else {
            match extract_res_handle(vm, state, ResKind::Sampler, val) {
                Some((c, id)) if c == ctx_id => Some(id),
                _ => {
                    state.ctx_mut(ctx_id).unwrap().record_error(gl::INVALID_OPERATION);
                    return Ok(JsValue::UNDEFINED);
                }
            }
        };
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if unit >= MAX_TEXTURE_UNITS { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); }
        if let Some(id) = handle {
            if !ctx.samplers.get(&id).is_some_and(|s| !s.deleted) {
                ctx.record_error(gl::INVALID_OPERATION);
                return Ok(JsValue::UNDEFINED);
            }
        }
        ctx.bound_samplers[unit] = handle;
        Ok(JsValue::UNDEFINED)
    })
}

fn set_sampler_param(cx: &mut JsContext<'_>, this: JsValue, val: JsValue, pname: u32, fval: f32, ival: i32) -> JsResult<JsValue> {
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Sampler, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        let Some((c, id)) = handle else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); };
        if c != ctx_id { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
        let aniso_ok = ctx.enabled_extensions.contains("EXT_texture_filter_anisotropic");
        let Some(s) = ctx.samplers.get_mut(&id) else {
            ctx.record_error(gl::INVALID_OPERATION);
            return Ok(JsValue::UNDEFINED);
        };
        let uval = ival as u32;
        match pname {
            gl::TEXTURE_MIN_FILTER => s.min_filter = uval,
            gl::TEXTURE_MAG_FILTER => s.mag_filter = uval,
            gl::TEXTURE_WRAP_S => s.wrap_s = uval,
            gl::TEXTURE_WRAP_T => s.wrap_t = uval,
            gl::TEXTURE_WRAP_R => s.wrap_r = uval,
            gl::TEXTURE_MIN_LOD => s.min_lod = fval,
            gl::TEXTURE_MAX_LOD => s.max_lod = fval,
            gl::TEXTURE_COMPARE_MODE => s.compare_mode = uval,
            gl::TEXTURE_COMPARE_FUNC => s.compare_func = uval,
            gl::TEXTURE_MAX_ANISOTROPY_EXT if aniso_ok => s.max_anisotropy = fval.clamp(1.0, 16.0),
            _ => ctx.record_error(gl::INVALID_ENUM),
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_sampler_parameteri(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    let pname = cx.to_uint32(arg(args, 1))?;
    let p = cx.to_int32(arg(args, 2))?;
    set_sampler_param(cx, this, val, pname, p as f32, p)
}

pub(crate) fn gl_sampler_parameterf(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    let pname = cx.to_uint32(arg(args, 1))?;
    let p = cx.to_number(arg(args, 2))? as f32;
    set_sampler_param(cx, this, val, pname, p, p as i32)
}

pub(crate) fn gl_get_sampler_parameter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    let pname = cx.to_uint32(arg(args, 1))?;
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Sampler, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let Some((c, id)) = handle else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL); };
        if c != ctx_id { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL); }
        let Some(s) = ctx.samplers.get(&id) else { return Ok(JsValue::NULL); };
        match pname {
            gl::TEXTURE_MIN_FILTER => Ok(JsValue::from_i32(s.min_filter as i32)),
            gl::TEXTURE_MAG_FILTER => Ok(JsValue::from_i32(s.mag_filter as i32)),
            gl::TEXTURE_WRAP_S => Ok(JsValue::from_i32(s.wrap_s as i32)),
            gl::TEXTURE_WRAP_T => Ok(JsValue::from_i32(s.wrap_t as i32)),
            gl::TEXTURE_WRAP_R => Ok(JsValue::from_i32(s.wrap_r as i32)),
            gl::TEXTURE_MIN_LOD => Ok(JsValue::number(s.min_lod as f64)),
            gl::TEXTURE_MAX_LOD => Ok(JsValue::number(s.max_lod as f64)),
            gl::TEXTURE_COMPARE_MODE => Ok(JsValue::from_i32(s.compare_mode as i32)),
            gl::TEXTURE_COMPARE_FUNC => Ok(JsValue::from_i32(s.compare_func as i32)),
            gl::TEXTURE_MAX_ANISOTROPY_EXT if ctx.enabled_extensions.contains("EXT_texture_filter_anisotropic") => {
                Ok(JsValue::number(s.max_anisotropy as f64))
            }
            _ => { ctx.record_error(gl::INVALID_ENUM); Ok(JsValue::NULL) }
        }
    })
}

// --- Renderbuffers ---

pub(crate) fn gl_create_renderbuffer(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let id = ctx.alloc_res_id();
        let obj = make_res_obj(vm, state, ResKind::Renderbuffer, ctx_id, id);
        state.ctx_mut(ctx_id).unwrap().renderbuffers.insert(
            id,
            GlRenderbuffer {
                gpu_id: None,
                gl_internal_format: gl::RGBA4,
                format: GpuTextureFormat::Rgba8Unorm,
                width: 0,
                height: 0,
                samples: 1,
                deleted: false,
                js_obj: Some(obj),
            },
        );
        Ok(JsValue::from_obj(obj))
    })
}

pub(crate) fn gl_delete_renderbuffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Renderbuffer, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        let Some((c, id)) = handle else { return Ok(JsValue::UNDEFINED); };
        if c != ctx_id { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
        ctx.flush_pending_pass();
        if let Some(rbo) = ctx.renderbuffers.get_mut(&id) {
            rbo.deleted = true;
            if let Some(gid) = rbo.gpu_id.take() { ctx.device.destroy_texture(gid); }
        }
        if ctx.renderbuffer == Some(id) { ctx.renderbuffer = None; }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_is_renderbuffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Renderbuffer, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::FALSE); }
        let ok = handle
            .filter(|(c, _)| *c == ctx_id)
            .and_then(|(_, id)| ctx.renderbuffers.get(&id))
            .is_some_and(|r| !r.deleted);
        Ok(JsValue::from_bool(ok))
    })
}

pub(crate) fn gl_bind_renderbuffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let val = arg(args, 1);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = if val.is_nullish() {
            None
        } else {
            match extract_res_handle(vm, state, ResKind::Renderbuffer, val) {
                Some((c, id)) if c == ctx_id => Some(id),
                _ => {
                    state.ctx_mut(ctx_id).unwrap().record_error(gl::INVALID_OPERATION);
                    return Ok(JsValue::UNDEFINED);
                }
            }
        };
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if target != gl::RENDERBUFFER { ctx.record_error(gl::INVALID_ENUM); return Ok(JsValue::UNDEFINED); }
        if let Some(id) = handle {
            if !ctx.renderbuffers.get(&id).is_some_and(|r| !r.deleted) {
                ctx.record_error(gl::INVALID_OPERATION);
                return Ok(JsValue::UNDEFINED);
            }
        }
        ctx.renderbuffer = handle;
        Ok(JsValue::UNDEFINED)
    })
}

fn alloc_rbo_storage(
    cx: &mut JsContext<'_>,
    this: JsValue,
    target: u32,
    samples: i32,
    internalformat: u32,
    width: i32,
    height: i32,
) -> JsResult<JsValue> {
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if target != gl::RENDERBUFFER { ctx.record_error(gl::INVALID_ENUM); return Ok(JsValue::UNDEFINED); }
        let max_dim = ctx.limits.max_texture_dim_2d as i32;
        if samples < 0 || samples > 4 || width < 0 || height < 0 || width > max_dim || height > max_dim {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::UNDEFINED);
        }
        let Some(gpu_fmt) = gl_to_gpu_texture_format(internalformat, gl::RGBA, gl::UNSIGNED_BYTE) else {
            ctx.record_error(gl::INVALID_ENUM);
            return Ok(JsValue::UNDEFINED);
        };
        let Some(rbo_id) = ctx.renderbuffer else {
            ctx.record_error(gl::INVALID_OPERATION);
            return Ok(JsValue::UNDEFINED);
        };
        ctx.flush_pending_pass();
        let sc = (samples as u32).max(1);
        let new_gid = if width > 0 && height > 0 {
            let desc = GpuTextureDesc {
                width: width as u32,
                height: height as u32,
                depth_or_array_layers: 1,
                mip_level_count: 1,
                sample_count: sc,
                dimension: GpuTextureDimension::D2,
                format: gpu_fmt,
                usage: GpuTextureUsage::RENDER_ATTACHMENT
                    .union(GpuTextureUsage::COPY_SRC)
                    .union(GpuTextureUsage::COPY_DST),
                is_cubemap: false,
                label: Some("webgl-rbo".to_string()),
            };
            match ctx.device.create_texture(desc) {
                Ok(g) => Some(g),
                Err(e) => { ctx.record_gpu_error(e); return Ok(JsValue::UNDEFINED); }
            }
        } else {
            None
        };
        if let Some(rbo) = ctx.renderbuffers.get_mut(&rbo_id) {
            if let Some(old) = rbo.gpu_id.take() { ctx.device.destroy_texture(old); }
            rbo.gpu_id = new_gid;
            rbo.gl_internal_format = internalformat;
            rbo.format = gpu_fmt;
            rbo.width = width as u32;
            rbo.height = height as u32;
            rbo.samples = sc;
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_renderbuffer_storage(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let internalformat = cx.to_uint32(arg(args, 1))?;
    let width = cx.to_int32(arg(args, 2))?;
    let height = cx.to_int32(arg(args, 3))?;
    alloc_rbo_storage(cx, this, target, 0, internalformat, width, height)
}

pub(crate) fn gl_renderbuffer_storage_multisample(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let samples = cx.to_int32(arg(args, 1))?;
    let internalformat = cx.to_uint32(arg(args, 2))?;
    let width = cx.to_int32(arg(args, 3))?;
    let height = cx.to_int32(arg(args, 4))?;
    alloc_rbo_storage(cx, this, target, samples, internalformat, width, height)
}

pub(crate) fn gl_get_renderbuffer_parameter(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let pname = cx.to_uint32(arg(args, 1))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        if target != gl::RENDERBUFFER { ctx.record_error(gl::INVALID_ENUM); return Ok(JsValue::NULL); }
        let Some(rbo_id) = ctx.renderbuffer else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL); };
        let rbo = &ctx.renderbuffers[&rbo_id];
        let v = match pname {
            gl::RENDERBUFFER_WIDTH => rbo.width as i32,
            gl::RENDERBUFFER_HEIGHT => rbo.height as i32,
            gl::RENDERBUFFER_INTERNAL_FORMAT => rbo.gl_internal_format as i32,
            gl::RENDERBUFFER_SAMPLES if ctx.is_webgl2 => if rbo.samples <= 1 { 0 } else { rbo.samples as i32 },
            gl::RENDERBUFFER_RED_SIZE | gl::RENDERBUFFER_GREEN_SIZE | gl::RENDERBUFFER_BLUE_SIZE | gl::RENDERBUFFER_ALPHA_SIZE => {
                if rbo.format.is_depth_stencil() { 0 } else { 8 }
            }
            gl::RENDERBUFFER_DEPTH_SIZE => if rbo.format.has_depth() { 24 } else { 0 },
            gl::RENDERBUFFER_STENCIL_SIZE => if rbo.format.has_stencil() { 8 } else { 0 },
            _ => { ctx.record_error(gl::INVALID_ENUM); return Ok(JsValue::NULL); }
        };
        Ok(JsValue::from_i32(v))
    })
}

// --- Framebuffers & MRT ---

pub(crate) fn gl_create_framebuffer(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let id = ctx.alloc_res_id();
        let obj = make_res_obj(vm, state, ResKind::Framebuffer, ctx_id, id);
        state.ctx_mut(ctx_id).unwrap().framebuffers.insert(id, GlFramebuffer::new(Some(obj)));
        Ok(JsValue::from_obj(obj))
    })
}

pub(crate) fn gl_delete_framebuffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Framebuffer, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        let Some((c, id)) = handle else { return Ok(JsValue::UNDEFINED); };
        if c != ctx_id { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
        ctx.flush_pending_pass();
        if let Some(fbo) = ctx.framebuffers.get_mut(&id) { fbo.deleted = true; }
        if ctx.draw_framebuffer == Some(id) { ctx.draw_framebuffer = None; }
        if ctx.read_framebuffer == Some(id) { ctx.read_framebuffer = None; }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_is_framebuffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Framebuffer, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::FALSE); }
        let ok = handle
            .filter(|(c, _)| *c == ctx_id)
            .and_then(|(_, id)| ctx.framebuffers.get(&id))
            .is_some_and(|f| !f.deleted);
        Ok(JsValue::from_bool(ok))
    })
}

pub(crate) fn gl_bind_framebuffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let val = arg(args, 1);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = if val.is_nullish() {
            None
        } else {
            match extract_res_handle(vm, state, ResKind::Framebuffer, val) {
                Some((c, id)) if c == ctx_id => Some(id),
                _ => {
                    state.ctx_mut(ctx_id).unwrap().record_error(gl::INVALID_OPERATION);
                    return Ok(JsValue::UNDEFINED);
                }
            }
        };
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if let Some(id) = handle {
            if !ctx.framebuffers.get(&id).is_some_and(|f| !f.deleted) {
                ctx.record_error(gl::INVALID_OPERATION);
                return Ok(JsValue::UNDEFINED);
            }
        }
        match target {
            gl::FRAMEBUFFER => {
                if ctx.draw_framebuffer != handle { ctx.flush_pending_pass(); }
                ctx.draw_framebuffer = handle;
                ctx.read_framebuffer = handle;
            }
            gl::DRAW_FRAMEBUFFER if ctx.is_webgl2 => {
                if ctx.draw_framebuffer != handle { ctx.flush_pending_pass(); }
                ctx.draw_framebuffer = handle;
            }
            gl::READ_FRAMEBUFFER if ctx.is_webgl2 => ctx.read_framebuffer = handle,
            _ => ctx.record_error(gl::INVALID_ENUM),
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn fbo_for_target(ctx: &crate::state::WebGlContext, target: u32) -> Result<Option<u64>, u32> {
    match target {
        gl::FRAMEBUFFER | gl::DRAW_FRAMEBUFFER if target == gl::FRAMEBUFFER || ctx.is_webgl2 => Ok(ctx.draw_framebuffer),
        gl::READ_FRAMEBUFFER if ctx.is_webgl2 => Ok(ctx.read_framebuffer),
        _ => Err(gl::INVALID_ENUM),
    }
}

fn set_fbo_attachment(
    ctx: &mut crate::state::WebGlContext,
    target: u32,
    attachment: u32,
    att: Option<FboAttachment>,
) {
    let fbo_id = match fbo_for_target(ctx, target) {
        Ok(Some(id)) => id,
        Ok(None) => { ctx.record_error(gl::INVALID_OPERATION); return; }
        Err(c) => { ctx.record_error(c); return; }
    };
    ctx.flush_pending_pass();
    let max_c = if ctx.is_webgl2 || ctx.enabled_extensions.contains("WEBGL_draw_buffers") {
        MAX_COLOR_ATTACHMENTS
    } else {
        1
    };
    let Some(fbo) = ctx.framebuffers.get_mut(&fbo_id) else {
        ctx.record_error(gl::INVALID_OPERATION);
        return;
    };
    if attachment >= gl::COLOR_ATTACHMENT0 && (attachment - gl::COLOR_ATTACHMENT0) < max_c as u32 {
        fbo.color[(attachment - gl::COLOR_ATTACHMENT0) as usize] = att;
    } else if attachment == gl::DEPTH_ATTACHMENT {
        fbo.depth = att;
    } else if attachment == gl::STENCIL_ATTACHMENT {
        fbo.stencil = att;
    } else if attachment == gl::DEPTH_STENCIL_ATTACHMENT {
        fbo.depth_stencil = att;
    } else {
        ctx.record_error(gl::INVALID_ENUM);
    }
}

pub(crate) fn gl_framebuffer_texture_2d(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let attachment = cx.to_uint32(arg(args, 1))?;
    let textarget = cx.to_uint32(arg(args, 2))?;
    let tex_val = arg(args, 3);
    let level = cx.to_int32(arg(args, 4))?;
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = if tex_val.is_nullish() {
            None
        } else {
            match extract_res_handle(vm, state, ResKind::Texture, tex_val) {
                Some((c, id)) if c == ctx_id => Some(id),
                _ => {
                    state.ctx_mut(ctx_id).unwrap().record_error(gl::INVALID_OPERATION);
                    return Ok(JsValue::UNDEFINED);
                }
            }
        };
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if level < 0 || (!ctx.is_webgl2 && level != 0) {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::UNDEFINED);
        }
        let layer = match textarget {
            gl::TEXTURE_2D => 0,
            gl::TEXTURE_CUBE_MAP_POSITIVE_X..=gl::TEXTURE_CUBE_MAP_NEGATIVE_Z => {
                textarget - gl::TEXTURE_CUBE_MAP_POSITIVE_X
            }
            _ => {
                ctx.record_error(gl::INVALID_ENUM);
                return Ok(JsValue::UNDEFINED);
            }
        };
        let att = handle.map(|tex_id| FboAttachment::Texture { tex_id, textarget, level: level as u32, layer });
        set_fbo_attachment(ctx, target, attachment, att);
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_framebuffer_texture_layer(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let attachment = cx.to_uint32(arg(args, 1))?;
    let tex_val = arg(args, 2);
    let level = cx.to_int32(arg(args, 3))?;
    let layer = cx.to_int32(arg(args, 4))?;
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = if tex_val.is_nullish() {
            None
        } else {
            match extract_res_handle(vm, state, ResKind::Texture, tex_val) {
                Some((c, id)) if c == ctx_id => Some(id),
                _ => {
                    state.ctx_mut(ctx_id).unwrap().record_error(gl::INVALID_OPERATION);
                    return Ok(JsValue::UNDEFINED);
                }
            }
        };
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if level < 0 || layer < 0 {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::UNDEFINED);
        }
        let att = handle.map(|tex_id| FboAttachment::Texture {
            tex_id,
            textarget: gl::TEXTURE_2D_ARRAY,
            level: level as u32,
            layer: layer as u32,
        });
        set_fbo_attachment(ctx, target, attachment, att);
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_framebuffer_renderbuffer(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let attachment = cx.to_uint32(arg(args, 1))?;
    let rbo_target = cx.to_uint32(arg(args, 2))?;
    let rbo_val = arg(args, 3);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = if rbo_val.is_nullish() {
            None
        } else {
            match extract_res_handle(vm, state, ResKind::Renderbuffer, rbo_val) {
                Some((c, id)) if c == ctx_id => Some(id),
                _ => {
                    state.ctx_mut(ctx_id).unwrap().record_error(gl::INVALID_OPERATION);
                    return Ok(JsValue::UNDEFINED);
                }
            }
        };
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if rbo_target != gl::RENDERBUFFER {
            ctx.record_error(gl::INVALID_ENUM);
            return Ok(JsValue::UNDEFINED);
        }
        let att = handle.map(|rbo_id| FboAttachment::Renderbuffer { rbo_id });
        set_fbo_attachment(ctx, target, attachment, att);
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_check_framebuffer_status(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(JsValue::from_i32(0)); }
        let fbo_id = match fbo_for_target(ctx, target) {
            Ok(id) => id,
            Err(c) => { ctx.record_error(c); return Ok(JsValue::from_i32(0)); }
        };
        Ok(JsValue::from_i32(ctx.check_fbo_status(fbo_id) as i32))
    })
}

pub(crate) fn gl_get_framebuffer_attachment_parameter(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let attachment = cx.to_uint32(arg(args, 1))?;
    let pname = cx.to_uint32(arg(args, 2))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let fbo_id = match fbo_for_target(ctx, target) {
            Ok(Some(id)) => id,
            Ok(None) => {
                return Ok(match pname {
                    gl::FRAMEBUFFER_ATTACHMENT_OBJECT_TYPE => JsValue::from_i32(gl::FRAMEBUFFER_DEFAULT as i32),
                    gl::FRAMEBUFFER_ATTACHMENT_COLOR_ENCODING => JsValue::from_i32(gl::LINEAR as i32),
                    gl::FRAMEBUFFER_ATTACHMENT_COMPONENT_TYPE => JsValue::from_i32(gl::UNSIGNED_NORMALIZED as i32),
                    _ => JsValue::from_i32(8),
                });
            }
            Err(c) => { ctx.record_error(c); return Ok(JsValue::NULL); }
        };
        let Some(fbo) = ctx.framebuffers.get(&fbo_id) else { return Ok(JsValue::NULL); };
        let att = if attachment >= gl::COLOR_ATTACHMENT0 && (attachment - gl::COLOR_ATTACHMENT0) < MAX_COLOR_ATTACHMENTS as u32 {
            fbo.color[(attachment - gl::COLOR_ATTACHMENT0) as usize]
        } else if attachment == gl::DEPTH_ATTACHMENT { fbo.depth }
        else if attachment == gl::STENCIL_ATTACHMENT { fbo.stencil }
        else if attachment == gl::DEPTH_STENCIL_ATTACHMENT { fbo.depth_stencil }
        else { ctx.record_error(gl::INVALID_ENUM); return Ok(JsValue::NULL); };

        let Some(att) = att else {
            return Ok(if pname == gl::FRAMEBUFFER_ATTACHMENT_OBJECT_TYPE {
                JsValue::from_i32(gl::NONE as i32)
            } else {
                JsValue::NULL
            });
        };
        match (att, pname) {
            (FboAttachment::Texture { .. }, gl::FRAMEBUFFER_ATTACHMENT_OBJECT_TYPE) => Ok(JsValue::from_i32(gl::TEXTURE as i32)),
            (FboAttachment::Renderbuffer { .. }, gl::FRAMEBUFFER_ATTACHMENT_OBJECT_TYPE) => Ok(JsValue::from_i32(gl::RENDERBUFFER as i32)),
            (FboAttachment::Texture { tex_id, .. }, gl::FRAMEBUFFER_ATTACHMENT_OBJECT_NAME) => {
                Ok(ctx.textures.get(&tex_id).and_then(|t| t.js_obj).map_or(JsValue::NULL, JsValue::from_obj))
            }
            (FboAttachment::Renderbuffer { rbo_id }, gl::FRAMEBUFFER_ATTACHMENT_OBJECT_NAME) => {
                Ok(ctx.renderbuffers.get(&rbo_id).and_then(|r| r.js_obj).map_or(JsValue::NULL, JsValue::from_obj))
            }
            (FboAttachment::Texture { level, .. }, gl::FRAMEBUFFER_ATTACHMENT_TEXTURE_LEVEL) => Ok(JsValue::from_i32(level as i32)),
            (FboAttachment::Texture { textarget, .. }, gl::FRAMEBUFFER_ATTACHMENT_TEXTURE_CUBE_MAP_FACE) => {
                Ok(JsValue::from_i32(if textarget == gl::TEXTURE_2D { 0 } else { textarget as i32 }))
            }
            (FboAttachment::Texture { layer, .. }, gl::FRAMEBUFFER_ATTACHMENT_TEXTURE_LAYER) => Ok(JsValue::from_i32(layer as i32)),
            (_, gl::FRAMEBUFFER_ATTACHMENT_COLOR_ENCODING) => Ok(JsValue::from_i32(gl::LINEAR as i32)),
            (_, gl::FRAMEBUFFER_ATTACHMENT_COMPONENT_TYPE) => Ok(JsValue::from_i32(gl::UNSIGNED_NORMALIZED as i32)),
            _ => { ctx.record_error(gl::INVALID_ENUM); Ok(JsValue::NULL) }
        }
    })
}

pub(crate) fn draw_buffers_for_ctx(
    ctx: &mut crate::state::WebGlContext,
    bufs: &[u32],
) {
    if ctx.is_lost() {
        return;
    }
    if bufs.len() > MAX_COLOR_ATTACHMENTS {
        ctx.record_error(gl::INVALID_VALUE);
        return;
    }
    if let Some(fbo_id) = ctx.draw_framebuffer {
        for (i, &b) in bufs.iter().enumerate() {
            if b != gl::NONE && b != gl::COLOR_ATTACHMENT0 + i as u32 {
                ctx.record_error(gl::INVALID_OPERATION);
                return;
            }
        }
        ctx.flush_pending_pass();
        if let Some(fbo) = ctx.framebuffers.get_mut(&fbo_id) {
            fbo.draw_buffers = [gl::NONE; MAX_COLOR_ATTACHMENTS];
            for (i, &b) in bufs.iter().enumerate() {
                fbo.draw_buffers[i] = b;
            }
        }
    } else if bufs.len() > 1 || (bufs.len() == 1 && bufs[0] != gl::NONE && bufs[0] != gl::BACK) {
        ctx.record_error(gl::INVALID_OPERATION);
    }
}

pub(crate) fn gl_draw_buffers(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let arr = arg(args, 0);
    let len = cx.length_of(arr)?;
    let mut bufs = Vec::with_capacity(len);
    for i in 0..len {
        let v = cx.get_index(arr, i)?;
        bufs.push(cx.to_uint32(v)?);
    }
    with_ctx_mut(cx, this, |_, ctx| {
        draw_buffers_for_ctx(ctx, &bufs);
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_read_buffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let src = cx.to_uint32(arg(args, 0))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if let Some(fbo_id) = ctx.read_framebuffer {
            if src != gl::NONE && !(gl::COLOR_ATTACHMENT0..gl::COLOR_ATTACHMENT0 + MAX_COLOR_ATTACHMENTS as u32).contains(&src) {
                ctx.record_error(gl::INVALID_ENUM);
                return Ok(JsValue::UNDEFINED);
            }
            if let Some(fbo) = ctx.framebuffers.get_mut(&fbo_id) {
                fbo.read_buffer = src;
            }
        } else if src != gl::NONE && src != gl::BACK {
            ctx.record_error(gl::INVALID_OPERATION);
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_blit_framebuffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let sx0 = cx.to_int32(arg(args, 0))?;
    let sy0 = cx.to_int32(arg(args, 1))?;
    let sx1 = cx.to_int32(arg(args, 2))?;
    let sy1 = cx.to_int32(arg(args, 3))?;
    let dx0 = cx.to_int32(arg(args, 4))?;
    let dy0 = cx.to_int32(arg(args, 5))?;
    let dx1 = cx.to_int32(arg(args, 6))?;
    let dy1 = cx.to_int32(arg(args, 7))?;
    let mask = cx.to_uint32(arg(args, 8))?;
    let filter = cx.to_uint32(arg(args, 9))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if !matches!(filter, gl::NEAREST | gl::LINEAR) {
            ctx.record_error(gl::INVALID_ENUM);
            return Ok(JsValue::UNDEFINED);
        }
        let valid_mask = gl::COLOR_BUFFER_BIT | gl::DEPTH_BUFFER_BIT | gl::STENCIL_BUFFER_BIT;
        if (mask & !valid_mask) != 0 {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::UNDEFINED);
        }
        if ctx.check_fbo_status(ctx.read_framebuffer) != gl::FRAMEBUFFER_COMPLETE
            || ctx.check_fbo_status(ctx.draw_framebuffer) != gl::FRAMEBUFFER_COMPLETE
        {
            ctx.record_error(gl::INVALID_FRAMEBUFFER_OPERATION);
            return Ok(JsValue::UNDEFINED);
        }
        let w = (dx1 - dx0).unsigned_abs().min((sx1 - sx0).unsigned_abs());
        let h = (dy1 - dy0).unsigned_abs().min((sy1 - sy0).unsigned_abs());
        if w == 0 || h == 0 || mask == 0 {
            return Ok(JsValue::UNDEFINED);
        }
        ctx.flush_pending_pass();
        let endpoint = |fbo_opt: Option<u64>, x: u32, y: u32| -> Option<GpuTextureCopyEndpoint> {
            match fbo_opt {
                None => Some(GpuTextureCopyEndpoint::Canvas(ctx.surface_id)),
                Some(fid) => {
                    let fbo = ctx.framebuffers.get(&fid)?;
                    match fbo.color[0]? {
                        FboAttachment::Texture { tex_id, level, layer, .. } => {
                            Some(GpuTextureCopyEndpoint::Texture {
                                texture: ctx.textures.get(&tex_id)?.gpu_id?,
                                mip_level: level,
                                origin: [x, y, layer],
                                aspect: GpuTextureAspect::All,
                            })
                        }
                        FboAttachment::Renderbuffer { rbo_id } => Some(GpuTextureCopyEndpoint::Texture {
                            texture: ctx.renderbuffers.get(&rbo_id)?.gpu_id?,
                            mip_level: 0,
                            origin: [x, y, 0],
                            aspect: GpuTextureAspect::All,
                        }),
                    }
                }
            }
        };
        if let (Some(src), Some(dst)) = (
            endpoint(ctx.read_framebuffer, sx0.min(sx1).max(0) as u32, sy0.min(sy1).max(0) as u32),
            endpoint(ctx.draw_framebuffer, dx0.min(dx1).max(0) as u32, dy0.min(dy1).max(0) as u32),
        ) {
            if ctx.draw_framebuffer.is_none() {
                ctx.dirty = true;
            }
            if let Err(e) = ctx.device.copy_texture(GpuTextureCopyOp {
                src,
                dst,
                extent: [w, h, 1],
                linear_filter: filter == gl::LINEAR,
            }) {
                ctx.record_gpu_error(e);
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_invalidate_framebuffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if !ctx.is_lost() && fbo_for_target(ctx, target).is_err() {
            ctx.record_error(gl::INVALID_ENUM);
        }
        Ok(JsValue::UNDEFINED)
    })
}
