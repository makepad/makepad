//! WebGL 2 samplers, renderbuffers, framebuffers, MRT drawBuffers, and blitFramebuffer.

use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue};
use makepad_web_types::{
    GpuColorAttachment, GpuCommand, GpuDepthStencilAttachment, GpuLoadOp, GpuRenderTarget,
    GpuStoreOp, GpuTextureDesc, GpuTextureDimension, GpuTextureFormat, GpuTextureUsage,
};

use crate::constants as gl;
use crate::scalar::components;
use crate::state::{
    FboAttachment, GlFramebuffer, GlRenderbuffer, GlSampler, MAX_COLOR_ATTACHMENTS,
    MAX_TEXTURE_UNITS,
};
use crate::texture_ops::gl_to_gpu_texture_format;
use crate::{arg, update_ctx, with_active_ctx, with_ctx_mut, ResKind};

// --- WebGL 2 Samplers ---

pub(crate) fn gl_create_sampler(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    crate::create_resource(cx, this, ResKind::Sampler, |ctx, id, obj| {
        ctx.samplers.insert(id, GlSampler { sampling: Default::default(), js_obj: obj });
    })
}

pub(crate) fn gl_delete_sampler(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    crate::delete_resource(cx, this, args, ResKind::Sampler, |ctx, id| {
        if ctx.samplers.remove(&id).is_none() { return; }
        for slot in &mut ctx.bound_samplers {
            if *slot == Some(id) { *slot = None; }
        }
    })
}

pub(crate) fn gl_is_sampler(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    crate::is_resource(cx, this, args, ResKind::Sampler, |ctx, id| {
        ctx.samplers.contains_key(&id)
    })
}

pub(crate) fn gl_bind_sampler(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let unit = cx.to_uint32(arg(args, 0))? as usize;
    let val = arg(args, 1);
    crate::with_binding(cx, this, ResKind::Sampler, val, |ctx, handle| {
        if unit >= MAX_TEXTURE_UNITS { return Err(gl::INVALID_VALUE); }
        if handle.is_some_and(|id| !ctx.samplers.contains_key(&id)) {
            return Err(gl::INVALID_OPERATION);
        }
        ctx.bound_samplers[unit] = handle;
        Ok(())
    })
}

// --- Renderbuffers ---

pub(crate) fn gl_create_renderbuffer(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    crate::create_resource(cx, this, ResKind::Renderbuffer, |ctx, id, obj| {
        ctx.renderbuffers.insert(
            id,
            GlRenderbuffer {
                gpu_id: None,
                gl_internal_format: gl::RGBA4,
                format: GpuTextureFormat::Rgba8Unorm,
                width: 0,
                height: 0,
                samples: 0,
                ever_bound: false,
                needs_init: false,
                deleted: false,
                js_obj: obj,
            },
        );
    })
}

pub(crate) fn gl_delete_renderbuffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    crate::delete_resource(cx, this, args, ResKind::Renderbuffer, |ctx, id| {
        if ctx.renderbuffers.get(&id).is_some_and(|r| r.deleted) { return; }
        ctx.flush_pending_pass();
        ctx.detach_bound_fbo_resource(|a| matches!(a, FboAttachment::Renderbuffer { rbo_id } if rbo_id == id));
        let attached = ctx.has_fbo_attachment(|a| matches!(a, FboAttachment::Renderbuffer { rbo_id } if rbo_id == id));
        if let Some(rbo) = ctx.renderbuffers.get_mut(&id) {
            rbo.deleted = true;
            if !attached {
                if let Some(gid) = rbo.gpu_id.take() { ctx.device.destroy_texture(gid); }
            }
        }
        if ctx.renderbuffer == Some(id) { ctx.renderbuffer = None; }
    })
}

pub(crate) fn gl_is_renderbuffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    crate::is_resource(cx, this, args, ResKind::Renderbuffer, |ctx, id| {
        ctx.renderbuffers.get(&id).is_some_and(|r| !r.deleted && r.ever_bound)
    })
}

pub(crate) fn gl_bind_renderbuffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let val = arg(args, 1);
    crate::with_binding(cx, this, ResKind::Renderbuffer, val, |ctx, handle| {
        if target != gl::RENDERBUFFER { return Err(gl::INVALID_ENUM); }
        if let Some(id) = handle {
            let r = ctx.renderbuffers.get_mut(&id).filter(|r| !r.deleted).ok_or(gl::INVALID_OPERATION)?;
            r.ever_bound = true;
        }
        ctx.renderbuffer = handle;
        Ok(())
    })
}

pub(crate) fn color_renderable(ctx: &crate::state::WebGlContext, internal: u32, format: GpuTextureFormat) -> bool {
    use GpuTextureFormat::*;
    if crate::compressed_texture::format(internal).is_some() || matches!(internal, gl::ALPHA | gl::LUMINANCE | gl::LUMINANCE_ALPHA | gl::SRGB | gl::SRGB8
        | gl::RGB8_SNORM | gl::RGB8I | gl::RGB8UI | gl::RGB16I | gl::RGB16UI | gl::RGB32I | gl::RGB32UI)
        || (ctx.is_webgl2 && matches!(internal, gl::RGB16F | gl::RGB32F)) {
        return false;
    }
    let exts = &ctx.enabled_extensions;
    match format {
        R16Float | Rg16Float | Rgba16Float => exts.contains("EXT_color_buffer_half_float") || exts.contains("EXT_color_buffer_float"),
        R32Float | Rg32Float | Rgba32Float | Rg11b10Ufloat => exts.contains("EXT_color_buffer_float")
            || (!ctx.is_webgl2 && internal != gl::RGB && exts.contains("WEBGL_color_buffer_float")),
        R8Snorm | Rg8Snorm | Rgba8Snorm => exts.contains("EXT_render_snorm"),
        Rgba8UnormSrgb => ctx.is_webgl2 || exts.contains("EXT_sRGB"),
        Rgb9e5Ufloat => exts.contains("WEBGL_render_shared_exponent"),
        _ => !format.is_compressed() && !format.is_depth_stencil(),
    }
}

pub(crate) fn renderbuffer_format(ctx: &crate::state::WebGlContext, internal: u32) -> Option<GpuTextureFormat> {
    let fmt = gl_to_gpu_texture_format(internal, gl::UNSIGNED_BYTE)?;
    if matches!(internal, gl::RGBA4 | gl::RGB5_A1 | gl::RGB565 | gl::DEPTH_COMPONENT16 | gl::STENCIL_INDEX8 | gl::DEPTH_STENCIL) {
        return Some(fmt);
    }
    if !ctx.is_webgl2 && !matches!(internal, gl::SRGB8_ALPHA8 | gl::RGB16F | gl::RGBA16F | gl::RGBA32F) { return None; }
    match internal {
        gl::DEPTH_COMPONENT24 | gl::DEPTH_COMPONENT32F | gl::DEPTH24_STENCIL8 | gl::DEPTH32F_STENCIL8 => Some(fmt),
        gl::RGB | gl::RGBA | gl::ALPHA | gl::LUMINANCE | gl::LUMINANCE_ALPHA | gl::DEPTH_COMPONENT
            | gl::SRGB | gl::SRGB_ALPHA | gl::RED | gl::RG => None,
        _ => color_renderable(ctx, internal, fmt).then_some(fmt),
    }
}

/// Descending supported sample counts for non-integer renderbuffers.
pub(crate) const RENDERBUFFER_SAMPLE_COUNTS: &[i32] = &[makepad_web_types::WEBGL_MAX_SAMPLES as i32, 2];

fn alloc_rbo_storage(
    cx: &mut JsContext<'_>,
    this: JsValue,
    target: u32,
    samples: i32,
    internalformat: u32,
    width: i32,
    height: i32,
) -> JsResult<JsValue> {
    with_active_ctx(cx, this, JsValue::UNDEFINED, |_, ctx| {
        if target != gl::RENDERBUFFER { return Err(gl::INVALID_ENUM); }
        let max_dim = ctx.limits.max_texture_dim_2d as i32;
        if samples < 0 || width < 0 || height < 0 || width > max_dim || height > max_dim {
            return Err(gl::INVALID_VALUE);
        }
        let gpu_fmt = renderbuffer_format(ctx, internalformat).ok_or(gl::INVALID_ENUM)?;
        let int_fmt = crate::read_pixels::read_class(gpu_fmt, internalformat).is_integer();
        if samples > RENDERBUFFER_SAMPLE_COUNTS[0] || (samples > 0 && (internalformat == gl::DEPTH_STENCIL || int_fmt)) {
            return Err(gl::INVALID_OPERATION);
        }
        let rbo_id = ctx.renderbuffer.ok_or(gl::INVALID_OPERATION)?;
        ctx.flush_pending_pass();
        let sc = if samples == 0 { 0 } else {
            *RENDERBUFFER_SAMPLE_COUNTS.iter().rev().find(|&&n| n >= samples).unwrap() as u32
        };
        let new_gid = if width > 0 && height > 0 {
            let desc = GpuTextureDesc {
                width: width as u32,
                height: height as u32,
                depth_or_array_layers: 1,
                mip_level_count: 1,
                sample_count: sc.max(1),
                dimension: GpuTextureDimension::D2,
                format: gpu_fmt,
                usage: GpuTextureUsage::RENDER_ATTACHMENT
                    .union(GpuTextureUsage::COPY_SRC)
                    .union(GpuTextureUsage::COPY_DST),
                is_cubemap: false,
                is_array: false,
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
            rbo.needs_init = new_gid.is_some()
                && (gpu_fmt.is_depth_stencil() || (!int_fmt && crate::texture_ops::is_rgb_no_alpha(internalformat)));
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn flush_rbo_init(ctx: &mut crate::state::WebGlContext, rbo_id: u64) {
    let Some(rbo) = ctx.renderbuffers.get_mut(&rbo_id) else { return; };
    if !rbo.needs_init { return; }
    rbo.needs_init = false;
    let Some(gid) = rbo.gpu_id else { return; };
    let (gpu_fmt, internal) = (rbo.format, rbo.gl_internal_format);
    if gpu_fmt.is_depth_stencil() {
        let _ = ctx.device.submit(&[GpuCommand::RenderPass {
            color_attachments: Vec::new(),
            depth_stencil_attachment: Some(GpuDepthStencilAttachment {
                target: GpuRenderTarget::Texture { texture: gid, mip_level: 0, array_layer: 0 },
                depth_load_op: gpu_fmt.has_depth().then_some(GpuLoadOp::Clear(1.0)),
                depth_store_op: gpu_fmt.has_depth().then_some(GpuStoreOp::Store),
                depth_read_only: false,
                stencil_load_op: gpu_fmt.has_stencil().then_some(GpuLoadOp::Clear(0)),
                stencil_store_op: gpu_fmt.has_stencil().then_some(GpuStoreOp::Store),
                stencil_read_only: false,
            }),
            commands: Vec::new(),
            label: Some("webgl-rbo-ds-init".to_string()),
        }]);
    } else if crate::texture_ops::is_rgb_no_alpha(internal) {
        let _ = ctx.device.submit(&[GpuCommand::RenderPass {
            color_attachments: vec![GpuColorAttachment {
                view_format: None,
                target: GpuRenderTarget::Texture { texture: gid, mip_level: 0, array_layer: 0 },
                resolve_target: None,
                load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                store_op: GpuStoreOp::Store,
            }],
            depth_stencil_attachment: None,
            commands: Vec::new(),
            label: Some("webgl-rbo-rgb-init".to_string()),
        }]);
    }
}

pub(crate) fn ensure_fbo_initialized(ctx: &mut crate::state::WebGlContext, fbo_id: Option<u64>) {
    let Some(fbo) = fbo_id.and_then(|id| ctx.framebuffers.get(&id)) else { return; };
    let atts: Vec<FboAttachment> = fbo.color.iter().chain([&fbo.depth, &fbo.stencil, &fbo.depth_stencil])
        .flatten().copied().collect();
    for att in atts {
        match att {
            FboAttachment::Renderbuffer { rbo_id } => flush_rbo_init(ctx, rbo_id),
            FboAttachment::Texture { tex_id, level, layer, .. } => crate::textures_fbo::flush_tex_level_init(ctx, tex_id, level, layer),
        }
    }
}

pub(crate) fn gl_renderbuffer_storage<const MULTISAMPLE: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let samples = if MULTISAMPLE { cx.to_int32(arg(args, 1))? } else { 0 };
    let index = 1 + usize::from(MULTISAMPLE);
    let internalformat = cx.to_uint32(arg(args, index))?;
    let [width, height] = components::<i32, 2>(cx, args, index + 1)?;
    alloc_rbo_storage(cx, this, target, samples, internalformat, width, height)
}

pub(crate) fn gl_get_renderbuffer_parameter(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let [target, pname] = components::<u32, 2>(cx, args, 0)?;
    with_active_ctx(cx, this, JsValue::NULL, |_, ctx| {
        if target != gl::RENDERBUFFER { return Err(gl::INVALID_ENUM); }
        let rbo_id = ctx.renderbuffer.ok_or(gl::INVALID_OPERATION)?;
        let rbo = &ctx.renderbuffers[&rbo_id];
        let v = match pname {
            gl::RENDERBUFFER_WIDTH => rbo.width as i32,
            gl::RENDERBUFFER_HEIGHT => rbo.height as i32,
            gl::RENDERBUFFER_INTERNAL_FORMAT => rbo.gl_internal_format as i32,
            gl::RENDERBUFFER_SAMPLES if ctx.is_webgl2 => rbo.samples as i32,
            gl::RENDERBUFFER_RED_SIZE | gl::RENDERBUFFER_GREEN_SIZE | gl::RENDERBUFFER_BLUE_SIZE | gl::RENDERBUFFER_ALPHA_SIZE => {
                if rbo.format.is_depth_stencil() { 0 } else { 8 }
            }
            gl::RENDERBUFFER_DEPTH_SIZE => if rbo.format.has_depth() { 24 } else { 0 },
            gl::RENDERBUFFER_STENCIL_SIZE => if rbo.format.has_stencil() { 8 } else { 0 },
            _ => return Err(gl::INVALID_ENUM),
        };
        Ok(JsValue::from_i32(v))
    })
}

// --- Framebuffers & MRT ---

pub(crate) fn gl_create_framebuffer(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    crate::create_resource(cx, this, ResKind::Framebuffer, |ctx, id, obj| {
        ctx.framebuffers.insert(id, GlFramebuffer::new(obj));
    })
}

pub(crate) fn gl_delete_framebuffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    crate::delete_resource(cx, this, args, ResKind::Framebuffer, |ctx, id| {
        ctx.flush_pending_pass();
        if let Some(fbo) = ctx.framebuffers.get_mut(&id) { fbo.deleted = true; }
        if ctx.draw_framebuffer == Some(id) { ctx.draw_framebuffer = None; }
        if ctx.read_framebuffer == Some(id) { ctx.read_framebuffer = None; }
    })
}

pub(crate) fn gl_is_framebuffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    crate::is_resource(cx, this, args, ResKind::Framebuffer, |ctx, id| {
        ctx.framebuffers.get(&id).is_some_and(|f| !f.deleted && f.ever_bound)
    })
}

pub(crate) fn gl_bind_framebuffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let val = arg(args, 1);
    crate::with_binding(cx, this, ResKind::Framebuffer, val, |ctx, handle| {
        fbo_for_target(ctx, target)?;
        if let Some(id) = handle {
            let f = ctx.framebuffers.get_mut(&id).filter(|f| !f.deleted).ok_or(gl::INVALID_OPERATION)?;
            f.ever_bound = true;
        }
        if target != gl::READ_FRAMEBUFFER {
            if ctx.draw_framebuffer != handle { ctx.flush_pending_pass(); }
            ctx.draw_framebuffer = handle;
        }
        if target != gl::DRAW_FRAMEBUFFER {
            ctx.read_framebuffer = handle;
        }
        Ok(())
    })
}

pub(crate) fn fbo_for_target(ctx: &crate::state::WebGlContext, target: u32) -> Result<Option<u64>, u32> {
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
) -> Result<(), u32> {
    let fbo_id = fbo_for_target(ctx, target)?.ok_or(gl::INVALID_OPERATION)?;
    ctx.flush_pending_pass();
    let max_c = if ctx.is_webgl2 || ctx.enabled_extensions.contains("WEBGL_draw_buffers") {
        MAX_COLOR_ATTACHMENTS
    } else {
        1
    };
    let fbo = ctx.framebuffers.get_mut(&fbo_id).ok_or(gl::INVALID_OPERATION)?;
    if attachment >= gl::COLOR_ATTACHMENT0 && (attachment - gl::COLOR_ATTACHMENT0) < max_c as u32 {
        fbo.color[(attachment - gl::COLOR_ATTACHMENT0) as usize] = att;
    } else if attachment == gl::DEPTH_ATTACHMENT {
        fbo.depth = att;
    } else if attachment == gl::STENCIL_ATTACHMENT {
        fbo.stencil = att;
    } else if attachment == gl::DEPTH_STENCIL_ATTACHMENT {
        if ctx.is_webgl2 {
            fbo.depth = att;
            fbo.stencil = att;
            fbo.depth_stencil = None;
        } else {
            fbo.depth_stencil = att;
        }
    } else {
        return Err(gl::INVALID_ENUM);
    }
    Ok(())
}

pub(crate) fn gl_framebuffer_texture_2d(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let [target, attachment, textarget] = components::<u32, 3>(cx, args, 0)?;
    let tex_val = arg(args, 3);
    let level = cx.to_int32(arg(args, 4))?;
    crate::with_binding(cx, this, ResKind::Texture, tex_val, |ctx, handle| {
        let max_dim = ctx.limits.max_texture_dim_2d;
        let mip_targets = ctx.is_webgl2 || ctx.enabled_extensions.contains("OES_fbo_render_mipmap");
        if level < 0 || (!mip_targets && level != 0) || (handle.is_some() && level >= (32 - max_dim.leading_zeros()) as i32) {
            return Err(gl::INVALID_VALUE);
        }
        let (expected, layer) = if textarget == gl::TEXTURE_2D {
            (gl::TEXTURE_2D, 0)
        } else {
            (gl::TEXTURE_CUBE_MAP, crate::texture_ops::cube_face_layer(textarget).ok_or(gl::INVALID_ENUM)?)
        };
        if let Some(id) = handle {
            if !ctx.textures.get(&id).is_some_and(|t| !t.deleted && t.target == Some(expected)) {
                return Err(gl::INVALID_OPERATION);
            }
        }
        let att = handle.map(|tex_id| FboAttachment::Texture { tex_id, textarget, level: level as u32, layer });
        set_fbo_attachment(ctx, target, attachment, att)
    })
}

pub(crate) fn gl_framebuffer_texture_layer(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let [target, attachment] = components::<u32, 2>(cx, args, 0)?;
    let tex_val = arg(args, 2);
    let [level, layer] = components::<i32, 2>(cx, args, 3)?;
    crate::with_binding(cx, this, ResKind::Texture, tex_val, |ctx, handle| {
        if level < 0 || layer < 0 { return Err(gl::INVALID_VALUE); }
        let att = if let Some(tex_id) = handle {
            let textarget = ctx.textures.get(&tex_id).filter(|t| !t.deleted)
                .and_then(|t| t.target).ok_or(gl::INVALID_OPERATION)?;
            let limits = &ctx.limits;
            let (dimension, layers) = match textarget {
                gl::TEXTURE_3D => (limits.max_texture_dim_3d, limits.max_texture_dim_3d),
                gl::TEXTURE_2D_ARRAY => (limits.max_texture_dim_2d, limits.max_texture_array_layers),
                _ => return Err(gl::INVALID_OPERATION),
            };
            if level >= (32 - dimension.leading_zeros()) as i32 || layer >= layers as i32 {
                return Err(gl::INVALID_VALUE);
            }
            Some(FboAttachment::Texture { tex_id, textarget, level: level as u32, layer: layer as u32 })
        } else {
            None
        };
        set_fbo_attachment(ctx, target, attachment, att)
    })
}

pub(crate) fn gl_framebuffer_renderbuffer(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let [target, attachment, rbo_target] = components::<u32, 3>(cx, args, 0)?;
    let rbo_val = arg(args, 3);
    crate::with_binding(cx, this, ResKind::Renderbuffer, rbo_val, |ctx, handle| {
        if rbo_target != gl::RENDERBUFFER { return Err(gl::INVALID_ENUM); }
        if let Some(id) = handle {
            if !ctx.renderbuffers.get(&id).is_some_and(|r| !r.deleted && r.ever_bound) {
                return Err(gl::INVALID_OPERATION);
            }
        }
        let att = handle.map(|rbo_id| FboAttachment::Renderbuffer { rbo_id });
        set_fbo_attachment(ctx, target, attachment, att)
    })
}

pub(crate) fn gl_check_framebuffer_status(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(JsValue::from_i32(gl::FRAMEBUFFER_UNSUPPORTED as i32)); }
        let fbo_id = match fbo_for_target(ctx, target) {
            Ok(id) => id,
            Err(c) => { ctx.record_error(c); return Ok(JsValue::from_i32(0)); }
        };
        Ok(JsValue::from_i32(ctx.check_fbo_status(fbo_id) as i32))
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
    } else if !matches!(bufs, [gl::NONE] | [gl::BACK]) {
        ctx.record_error(gl::INVALID_OPERATION);
    } else {
        ctx.flush_pending_pass();
        ctx.default_draw_buffer = if bufs.first().copied() == Some(gl::BACK) { gl::BACK } else { gl::NONE };
    }
}

fn read_enum_seq(cx: &mut JsContext<'_>, val: JsValue) -> JsResult<Vec<u32>> {
    let len = cx.length_of(val)?;
    let mut out = Vec::with_capacity(len.min(64));
    for i in 0..len {
        cx.vm.tick()?;
        let v = cx.get_index(val, i)?;
        out.push(cx.to_uint32(v)?);
    }
    Ok(out)
}

pub(crate) fn gl_draw_buffers(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let bufs = read_enum_seq(cx, arg(args, 0))?;
    with_ctx_mut(cx, this, |_, ctx| {
        draw_buffers_for_ctx(ctx, &bufs);
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_read_buffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let src = cx.to_uint32(arg(args, 0))?;
    update_ctx(cx, this, |ctx| {
        if let Some(fbo_id) = ctx.read_framebuffer {
            if src == gl::BACK || (gl::COLOR_ATTACHMENT0 + MAX_COLOR_ATTACHMENTS as u32..=gl::COLOR_ATTACHMENT0 + 15).contains(&src) {
                return ctx.record_error(gl::INVALID_OPERATION);
            }
            if src != gl::NONE && !(gl::COLOR_ATTACHMENT0..gl::COLOR_ATTACHMENT0 + MAX_COLOR_ATTACHMENTS as u32).contains(&src) {
                return ctx.record_error(gl::INVALID_ENUM);
            }
            if let Some(fbo) = ctx.framebuffers.get_mut(&fbo_id) {
                fbo.read_buffer = src;
            }
        } else if src != gl::NONE && src != gl::BACK {
            ctx.record_error(gl::INVALID_OPERATION);
        } else {
            ctx.default_read_buffer = src;
        }
    })
}

pub(crate) fn gl_blit_framebuffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let v = components::<i32, 8>(cx, args, 0)?;
    let [mask, filter] = components::<u32, 2>(cx, args, 8)?;
    with_active_ctx(cx, this, JsValue::UNDEFINED, |_, ctx| {
        ctx.blit_framebuffer([v[0], v[1], v[2], v[3]], [v[4], v[5], v[6], v[7]], mask, filter)?;
        Ok(JsValue::UNDEFINED)
    })
}

fn validate_invalidate_attachments(is_fbo: bool, atts: &[u32]) -> Result<(), u32> {
    for &a in atts {
        if is_fbo {
            if (gl::COLOR_ATTACHMENT0..gl::COLOR_ATTACHMENT0 + MAX_COLOR_ATTACHMENTS as u32).contains(&a)
                || matches!(a, gl::DEPTH_ATTACHMENT | gl::STENCIL_ATTACHMENT | gl::DEPTH_STENCIL_ATTACHMENT)
            {
                continue;
            }
            if (gl::COLOR_ATTACHMENT0..=gl::COLOR_ATTACHMENT0 + 15).contains(&a) {
                return Err(gl::INVALID_OPERATION);
            }
            return Err(gl::INVALID_ENUM);
        } else if !matches!(a, gl::COLOR | gl::DEPTH | gl::STENCIL) {
            return Err(gl::INVALID_ENUM);
        }
    }
    Ok(())
}

pub(crate) fn gl_invalidate_framebuffer<const SUB: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let atts = read_enum_seq(cx, arg(args, 1))?;
    let invalid_size = if SUB {
        let [width, height] = components::<i32, 2>(cx, args, 4)?;
        width < 0 || height < 0
    } else {
        false
    };
    update_ctx(cx, this, |ctx| {
        if invalid_size {
            return ctx.record_error(gl::INVALID_VALUE);
        }
        let result = fbo_for_target(ctx, target)
            .and_then(|id| validate_invalidate_attachments(id.is_some(), &atts));
        if let Err(code) = result { ctx.record_error(code); }
    })
}
