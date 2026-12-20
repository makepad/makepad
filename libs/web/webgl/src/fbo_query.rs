//! `getFramebufferAttachmentParameter`: the attached object, its level/face/layer, and the
//! format facts (component type, color encoding, channel sizes) of the default framebuffer and
//! of FBO attachments, with the WebGL 2 rules for DEPTH_STENCIL_ATTACHMENT.

use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue};
use makepad_web_types::GpuTextureFormat;

use crate::constants as gl;
use crate::fbo_rbo::fbo_for_target;
use crate::read_pixels::{read_class, ReadClass};
use crate::state::{FboAttachment, WebGlContext, MAX_COLOR_ATTACHMENTS};
use crate::{arg, with_active_ctx};

/// `[red, green, blue, alpha, depth, stencil]` bits of an internal format.
pub(crate) fn format_bits(format: GpuTextureFormat, internal: u32) -> [i32; 6] {
    use GpuTextureFormat::*;
    match internal {
        gl::RGB565 => return [5, 6, 5, 0, 0, 0],
        gl::RGBA4 => return [4, 4, 4, 4, 0, 0],
        gl::RGB5_A1 => return [5, 5, 5, 1, 0, 0],
        gl::RGB8 | gl::RGB | gl::SRGB8 => return [8, 8, 8, 0, 0, 0],
        gl::RGB10_A2 | gl::RGB10_A2UI => return [10, 10, 10, 2, 0, 0],
        gl::R11F_G11F_B10F => return [11, 11, 10, 0, 0, 0],
        gl::RGB9_E5 => return [9, 9, 9, 0, 0, 0],
        gl::RGB16F | gl::RGB16UI | gl::RGB16I => return [16, 16, 16, 0, 0, 0],
        gl::RGB32F | gl::RGB32UI | gl::RGB32I => return [32, 32, 32, 0, 0, 0],
        gl::RGB8UI | gl::RGB8I | gl::RGB8_SNORM => return [8, 8, 8, 0, 0, 0],
        _ => {}
    }
    match format {
        Depth16Unorm => [0, 0, 0, 0, 16, 0],
        Depth24Plus => [0, 0, 0, 0, 24, 0],
        Depth32Float => [0, 0, 0, 0, 32, 0],
        Depth24PlusStencil8 => [0, 0, 0, 0, 24, 8],
        Depth32FloatStencil8 => [0, 0, 0, 0, 32, 8],
        Stencil8 => [0, 0, 0, 0, 0, 8],
        _ => {
            let bytes = format.bytes_per_pixel().unwrap_or(4) as i32;
            let channels = crate::pixel_unpack::color_channels(format);
            let mut out = [0; 6];
            out[..channels].fill(bytes * 8 / channels as i32);
            out
        }
    }
}

fn component_type(format: GpuTextureFormat, internal: u32) -> u32 {
    use GpuTextureFormat::*;
    match format {
        Depth32Float | Depth32FloatStencil8 => gl::FLOAT,
        Depth16Unorm | Depth24Plus | Depth24PlusStencil8 => gl::UNSIGNED_NORMALIZED,
        R8Snorm | Rg8Snorm | Rgba8Snorm => gl::SIGNED_NORMALIZED,
        _ => match read_class(format, internal) {
            ReadClass::Float => gl::FLOAT,
            ReadClass::Uint => gl::UNSIGNED_INT,
            ReadClass::Sint => gl::INT,
            ReadClass::Normalized => gl::UNSIGNED_NORMALIZED,
        },
    }
}

pub(crate) fn attachment_format(ctx: &WebGlContext, att: FboAttachment) -> Option<(GpuTextureFormat, u32)> {
    match att {
        FboAttachment::Texture { tex_id, level, layer, .. } => ctx.textures.get(&tex_id)?.image(level, layer).map(|i| (i.format, i.internal)),
        FboAttachment::Renderbuffer { rbo_id } => ctx.renderbuffers.get(&rbo_id).map(|r| (r.format, r.gl_internal_format)),
    }
}

pub(crate) fn gl_get_framebuffer_attachment_parameter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (target, attachment, pname) = (cx.to_uint32(arg(args, 0))?, cx.to_uint32(arg(args, 1))?, cx.to_uint32(arg(args, 2))?);
    with_active_ctx(cx, this, JsValue::NULL, |_, ctx| {
        query(ctx, target, attachment, pname)
    })
}

fn bits_value(bits: [i32; 6], pname: u32) -> Option<JsValue> {
    let channel = pname.checked_sub(gl::FRAMEBUFFER_ATTACHMENT_RED_SIZE)?;
    bits.get(channel as usize).copied().map(JsValue::from_i32)
}

fn query(ctx: &WebGlContext, target: u32, attachment: u32, pname: u32) -> Result<JsValue, u32> {
    let webgl2 = ctx.is_webgl2;
    let Some(fbo_id) = fbo_for_target(ctx, target)? else {
        // The default framebuffer (WebGL 2): BACK, DEPTH and STENCIL.
        if !webgl2 { return Err(gl::INVALID_OPERATION); }
        let o = &ctx.options;
        let (present, bits, comp) = match attachment {
            gl::BACK => (true, [8, 8, 8, if o.alpha { 8 } else { 0 }, 0, 0], gl::UNSIGNED_NORMALIZED),
            gl::DEPTH => {
                if o.stencil { (o.depth, [0, 0, 0, 0, 24, 0], gl::UNSIGNED_NORMALIZED) }
                else { (o.depth, [0, 0, 0, 0, 32, 0], gl::FLOAT) }
            }
            gl::STENCIL => (o.stencil, [0, 0, 0, 0, 0, 8], gl::UNSIGNED_INT),
            _ => return Err(gl::INVALID_ENUM),
        };
        if pname == gl::FRAMEBUFFER_ATTACHMENT_OBJECT_TYPE {
            return Ok(JsValue::from_i32(if present { gl::FRAMEBUFFER_DEFAULT } else { gl::NONE } as i32));
        }
        if !present { return Err(gl::INVALID_OPERATION); }
        return match pname {
            gl::FRAMEBUFFER_ATTACHMENT_COLOR_ENCODING => Ok(JsValue::from_i32(gl::LINEAR as i32)),
            gl::FRAMEBUFFER_ATTACHMENT_COMPONENT_TYPE => Ok(JsValue::from_i32(comp as i32)),
            _ => bits_value(bits, pname).ok_or(gl::INVALID_ENUM),
        };
    };
    let fbo = ctx.framebuffers.get(&fbo_id).ok_or(gl::INVALID_OPERATION)?;
    let color_slots = if webgl2 || ctx.enabled_extensions.contains("WEBGL_draw_buffers") { MAX_COLOR_ATTACHMENTS as u32 } else { 1 };
    let depth = fbo.depth.or(fbo.depth_stencil);
    let stencil = fbo.stencil.or(fbo.depth_stencil);
    let same_res = |a: Option<FboAttachment>, b: Option<FboAttachment>| match (a, b) {
        (Some(FboAttachment::Texture { tex_id: ta, .. }), Some(FboAttachment::Texture { tex_id: tb, .. })) => ta == tb,
        (Some(FboAttachment::Renderbuffer { rbo_id: ra }), Some(FboAttachment::Renderbuffer { rbo_id: rb })) => ra == rb,
        _ => false,
    };
    let obj_only = matches!(
        pname,
        gl::FRAMEBUFFER_ATTACHMENT_OBJECT_TYPE | gl::FRAMEBUFFER_ATTACHMENT_OBJECT_NAME
    );
    let att = match attachment {
        a if (gl::COLOR_ATTACHMENT0..gl::COLOR_ATTACHMENT0 + color_slots).contains(&a) => fbo.color[(a - gl::COLOR_ATTACHMENT0) as usize],
        gl::DEPTH_ATTACHMENT => depth,
        gl::STENCIL_ATTACHMENT => stencil,
        gl::DEPTH_STENCIL_ATTACHMENT if fbo.depth_stencil.is_some() || !webgl2 => fbo.depth_stencil,
        // WebGL 2: same subresource gives full query; different subresources of the same object give object type/name.
        gl::DEPTH_STENCIL_ATTACHMENT if depth == stencil => depth,
        gl::DEPTH_STENCIL_ATTACHMENT if same_res(depth, stencil) && obj_only => depth,
        gl::DEPTH_STENCIL_ATTACHMENT => return Err(gl::INVALID_OPERATION),
        _ => return Err(gl::INVALID_ENUM),
    };
    let Some(att) = att else {
        return match pname {
            gl::FRAMEBUFFER_ATTACHMENT_OBJECT_TYPE => Ok(JsValue::from_i32(gl::NONE as i32)),
            gl::FRAMEBUFFER_ATTACHMENT_OBJECT_NAME if webgl2 => Ok(JsValue::NULL),
            _ if webgl2 => Err(gl::INVALID_OPERATION),
            _ => Err(gl::INVALID_ENUM),
        };
    };
    let format = attachment_format(ctx, att);
    match (att, pname) {
        (FboAttachment::Texture { .. }, gl::FRAMEBUFFER_ATTACHMENT_OBJECT_TYPE) => Ok(JsValue::from_i32(gl::TEXTURE as i32)),
        (FboAttachment::Renderbuffer { .. }, gl::FRAMEBUFFER_ATTACHMENT_OBJECT_TYPE) => Ok(JsValue::from_i32(gl::RENDERBUFFER as i32)),
        (FboAttachment::Texture { tex_id, .. }, gl::FRAMEBUFFER_ATTACHMENT_OBJECT_NAME) => {
            Ok(ctx.textures.get(&tex_id).map(|t| t.js_obj).map_or(JsValue::NULL, JsValue::from_obj))
        }
        (FboAttachment::Renderbuffer { rbo_id }, gl::FRAMEBUFFER_ATTACHMENT_OBJECT_NAME) => {
            Ok(ctx.renderbuffers.get(&rbo_id).map(|r| r.js_obj).map_or(JsValue::NULL, JsValue::from_obj))
        }
        (FboAttachment::Texture { level, .. }, gl::FRAMEBUFFER_ATTACHMENT_TEXTURE_LEVEL) => Ok(JsValue::from_i32(level as i32)),
        (FboAttachment::Texture { textarget, .. }, gl::FRAMEBUFFER_ATTACHMENT_TEXTURE_CUBE_MAP_FACE) => {
            let face = (gl::TEXTURE_CUBE_MAP_POSITIVE_X..=gl::TEXTURE_CUBE_MAP_NEGATIVE_Z).contains(&textarget);
            Ok(JsValue::from_i32(if face { textarget as i32 } else { 0 }))
        }
        (FboAttachment::Texture { layer, .. }, gl::FRAMEBUFFER_ATTACHMENT_TEXTURE_LAYER) if webgl2 => Ok(JsValue::from_i32(layer as i32)),
        (_, gl::FRAMEBUFFER_ATTACHMENT_COLOR_ENCODING) if webgl2 || ctx.enabled_extensions.contains("EXT_sRGB") => {
            let srgb = format.is_some_and(|(f, _)| f == GpuTextureFormat::Rgba8UnormSrgb);
            Ok(JsValue::from_i32(if srgb { gl::SRGB } else { gl::LINEAR } as i32))
        }
        (_, gl::FRAMEBUFFER_ATTACHMENT_COMPONENT_TYPE) if attachment == gl::DEPTH_STENCIL_ATTACHMENT => Err(gl::INVALID_OPERATION),
        (_, gl::FRAMEBUFFER_ATTACHMENT_COMPONENT_TYPE) if webgl2 || ctx.enabled_extensions.contains("WEBGL_color_buffer_float")
            || ctx.enabled_extensions.contains("EXT_color_buffer_half_float") => {
            let (f, i) = format.ok_or(gl::INVALID_OPERATION)?;
            Ok(JsValue::from_i32(component_type(f, i) as i32))
        }
        (_, p) if webgl2 => {
            let (f, i) = format.ok_or(gl::INVALID_OPERATION)?;
            bits_value(format_bits(f, i), p).ok_or(gl::INVALID_ENUM)
        }
        _ => Err(gl::INVALID_ENUM),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webgl_fbo_query_format_facts() {
        assert_eq!(format_bits(GpuTextureFormat::Rgba8Unorm, gl::RGB565), [5, 6, 5, 0, 0, 0], "RGB565 sizes");
        assert_eq!(format_bits(GpuTextureFormat::Rg16Float, gl::RG16F), [16, 16, 0, 0, 0, 0], "RG16F sizes");
        assert_eq!(format_bits(GpuTextureFormat::Depth24PlusStencil8, gl::DEPTH24_STENCIL8)[4..], [24, 8], "D24S8 sizes");
        assert_eq!(component_type(GpuTextureFormat::Rgba32Float, gl::RGBA32F), gl::FLOAT, "float component type");
        assert_eq!(component_type(GpuTextureFormat::Rgba8Uint, gl::RGBA8UI), gl::UNSIGNED_INT, "uint component type");
        assert_eq!(component_type(GpuTextureFormat::Depth24Plus, gl::DEPTH_COMPONENT24), gl::UNSIGNED_NORMALIZED, "depth24");
    }
}
