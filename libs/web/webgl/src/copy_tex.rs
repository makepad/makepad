//! `copyTexImage2D`, `copyTexSubImage2D` and `copyTexSubImage3D` from the read framebuffer
//! (an FBO attachment or the canvas). The source rectangle is clipped to the framebuffer: the
//! destination texels it misses keep their contents (`copyTexSubImage*`) or read zero
//! (`copyTexImage2D`, which defines the whole level).
//! A copy between bottom-row-first images of one format is a GPU texture copy; any other copy
//! reads the pixels back, converts them and writes them like an upload.

use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue};
use makepad_web_types::{
    GpuTexDataLayout, GpuTextureAspect, GpuTextureCopyEndpoint, GpuTextureCopyOp,
    GpuTextureFormat, GpuTextureId, GpuTextureWriteDst, ReadbackTarget,
};

use crate::constants as gl;
use crate::scalar::components;
use crate::pixel_unpack::{convert_client_pixels, UnpackLayout};
use crate::read_pixels::{decode, read_class, read_source, ReadClass, ReadSource};
use crate::state::WebGlContext;
use crate::tex_upload::UploadError;
use crate::texture_ops::{cube_face_layer, gl_to_gpu_texture_format, sized_format};
use crate::{arg, with_active_ctx};

/// The color channels an internal format holds, as an RGBA mask (luminance counts as red).
fn channels(internal: u32) -> u8 {
    match (internal, sized_format(internal).map(|f| f.client)) {
        (gl::ALPHA, _) => 0b1000,
        (gl::LUMINANCE | gl::RED, _) | (_, Some(gl::RED | gl::RED_INTEGER)) => 0b0001,
        (gl::LUMINANCE_ALPHA, _) => 0b1001,
        (gl::RG, _) | (_, Some(gl::RG | gl::RG_INTEGER)) => 0b0011,
        (gl::RGB | gl::SRGB, _) | (_, Some(gl::RGB | gl::RGB_INTEGER)) => 0b0111,
        _ => 0b1111,
    }
}

/// Resolve the destination channel mask once per copy, outside the texel loop.
fn select(internal: u32) -> impl Fn([f64; 4]) -> [f64; 4] {
    let opaque = channels(internal) & 0b1000 == 0;
    move |c| match internal {
        gl::LUMINANCE => [c[0], c[0], c[0], 1.0],
        gl::LUMINANCE_ALPHA => [c[0], c[0], c[0], c[3]],
        gl::ALPHA => [0.0, 0.0, 0.0, c[3]],
        _ if opaque => [c[0], c[1], c[2], 1.0],
        _ => c,
    }
}

/// Where a copy lands: the bound texture's level, cube face or layer, and the GL offset.
pub(crate) struct CopyDst { pub tex_id: u64, pub level: u32, pub layer: u32, pub xoff: i32, pub yoff: i32, pub cube: bool }

/// The read source of a copy into `dst_gpu`'s `level`/`layer` of `dst_fmt`/`dst_internal`, or
/// INVALID_OPERATION when the classes differ, the destination needs a channel the source lacks
/// or the source is that same image (a feedback loop).
fn copy_source(ctx: &WebGlContext, dst_gpu: Option<GpuTextureId>, dst_fmt: GpuTextureFormat, dst_internal: u32, level: u32, layer: u32) -> Result<ReadSource, u32> {
    if ctx.check_fbo_status(ctx.read_framebuffer) != gl::FRAMEBUFFER_COMPLETE { return Err(gl::INVALID_FRAMEBUFFER_OPERATION); }
    let src = read_source(ctx)?;
    let src_channels = if src.opaque { 0b0111 } else { channels(src.internal) };
    if read_class(src.format, src.internal) != read_class(dst_fmt, dst_internal) || channels(dst_internal) & !src_channels != 0 {
        return Err(gl::INVALID_OPERATION);
    }
    if let ReadbackTarget::Texture { id, mip_level, array_layer } = src.target {
        if Some(id) == dst_gpu && mip_level == level && array_layer == layer { return Err(gl::INVALID_OPERATION); }
    }
    Ok(src)
}

/// Copies the read framebuffer's `(x, y, w, h)` (GL coordinates) into `dst`.
pub(crate) fn copy_from_read_framebuffer(ctx: &mut WebGlContext, x: i32, y: i32, w: i32, h: i32, dst: CopyDst) -> Result<(), u32> {
    let t = ctx.textures.get(&dst.tex_id).ok_or(gl::INVALID_OPERATION)?;
    let image = t.image(dst.level, dst.layer).ok_or(gl::INVALID_OPERATION)?;
    if image.format.is_depth_stencil() { return Err(gl::INVALID_OPERATION); }
    crate::fbo_rbo::ensure_fbo_initialized(ctx, ctx.read_framebuffer);
    let src = copy_source(ctx, Some(image.id), image.format, image.internal, image.mip, image.layer)?;
    copy_image(ctx, src, (x, y, w, h), dst, image, false).or_else(|e| { e.record(ctx); Ok(()) })
}

/// With `zero_missed` the copy covers the whole level, whose texels the source misses become zero.
/// The level is written in one step, so a refused copy changes none of its texels.
fn copy_image(ctx: &mut WebGlContext, src: ReadSource, (x, y, w, h): (i32, i32, i32, i32),
    dst: CopyDst, image: crate::texture_images::TextureImage, zero_missed: bool) -> Result<(), UploadError> {
    let (dst_gpu, dst_fmt, dst_internal) = (image.id, image.format, image.internal);
    let dst_class = read_class(dst_fmt, dst_internal);
    let src_channels = if src.opaque { 0b0111 } else { channels(src.internal) };
    let (fw, fh) = (i64::from(src.width), i64::from(src.height));
    let (x0, x1) = (i64::from(x).max(0), (i64::from(x) + i64::from(w)).min(fw));
    let (y0, y1) = (i64::from(y).max(0), (i64::from(y) + i64::from(h)).min(fh));
    let texel = dst_fmt.bytes_per_pixel().unwrap_or(4);
    let write = |ctx: &mut WebGlContext, origin, [width, height]: [u32; 2], texels: &[u8]| {
        let layout = GpuTexDataLayout {
            offset: 0, bytes_per_row: Some(width * texel), rows_per_image: Some(height),
            width, height, depth_or_array_layers: 1, flip_y: false, premultiply_alpha: false,
        };
        ctx.device.write_texture(GpuTextureWriteDst { texture: dst_gpu, mip_level: image.mip, origin, aspect: GpuTextureAspect::All }, texels, layout)
    };
    let zeros = || vec![0; image.width as usize * image.height as usize * texel as usize];
    if x1 <= x0 || y1 <= y0 {
        if zero_missed { write(ctx, [0, 0, image.layer], [image.width, image.height], &zeros())?; }
        return Ok(());
    }
    let (cw, ch) = ((x1 - x0) as u32, (y1 - y0) as u32);
    let zero_missed = zero_missed && (cw, ch) != (image.width, image.height);
    let origin = [(i64::from(dst.xoff) + x0 - i64::from(x)) as u32, (i64::from(dst.yoff) + y0 - i64::from(y)) as u32, image.layer];
    let dst_end = GpuTextureCopyEndpoint::Texture { texture: dst_gpu, mip_level: image.mip, origin, aspect: GpuTextureAspect::All };
    ctx.flush_if_pass_uses_texture(Some(dst_gpu));
    if let ReadbackTarget::Texture { id, mip_level, array_layer } = src.target {
        // Same storage, same orientation, and no channel the destination must replace.
        let keeps_values = !matches!(dst_internal, gl::LUMINANCE | gl::LUMINANCE_ALPHA | gl::ALPHA)
            && (channels(dst_internal) & 0b1000 != 0 || src_channels & 0b1000 == 0);
        let distinct_subresources = id != dst_gpu || mip_level != image.mip;
        if !zero_missed && distinct_subresources && !src.top_first && !dst.cube && src.format == dst_fmt && keeps_values {
            ctx.flush_if_pass_uses_texture(Some(id));
            let src_end = GpuTextureCopyEndpoint::Texture { texture: id, mip_level, origin: [x0 as u32, y0 as u32, array_layer], aspect: GpuTextureAspect::All };
            return Ok(ctx.device.copy_texture(GpuTextureCopyOp { src: src_end, dst: dst_end, extent: [cw, ch, 1], linear_filter: false })?);
        }
    }
    ctx.flush_pending_pass();
    let stored_y = if src.top_first { fh - y1 } else { y0 };
    let texels = ctx.device.readback_texture(src.target, [x0 as u32, stored_y as u32, cw, ch])?;
    let texel_bytes = if matches!(src.target, ReadbackTarget::Canvas(_)) { 4 } else { src.format.bytes_per_pixel().unwrap_or(4) as usize };
    let row_bytes = cw as usize * texel_bytes;
    if texels.len() < row_bytes * ch as usize { return Ok(()); }
    // GL rows bottom-up, each texel as four 32-bit values the converter encodes into the target.
    let mut values = Vec::with_capacity(cw as usize * ch as usize * 16);
    let select_channels = select(dst_internal);
    for gy in y0..y1 {
        let stored = (if src.top_first { fh - 1 - gy } else { gy } - stored_y) as usize;
        for t in texels[stored * row_bytes..][..row_bytes].chunks_exact(texel_bytes) {
            let mut c = decode(src.format, src.internal == gl::RGB10_A2UI, t);
            if src.opaque { c[3] = 1.0; }
            for v in select_channels(c) {
                let bytes = match dst_class {
                    ReadClass::Uint => (v as u32).to_le_bytes(),
                    ReadClass::Sint => (v as i32).to_le_bytes(),
                    _ => (v as f32).to_le_bytes(),
                };
                values.extend_from_slice(&bytes);
            }
        }
    }
    let (format, ty) = match dst_class {
        ReadClass::Uint => (gl::RGBA_INTEGER, gl::UNSIGNED_INT),
        ReadClass::Sint => (gl::RGBA_INTEGER, gl::INT),
        _ => (gl::RGBA, gl::FLOAT),
    };
    let packed = convert_client_pixels(&values, format, ty, cw, ch, 1, &UnpackLayout::default(), dst_fmt)?;
    if !zero_missed { return Ok(write(ctx, origin, [cw, ch], &packed)?); }
    let mut level = zeros();
    let (row, level_row) = (cw as usize * texel as usize, image.width as usize * texel as usize);
    let first = origin[1] as usize * level_row + origin[0] as usize * texel as usize;
    for (from, to) in packed.chunks_exact(row).zip(level[first..].chunks_mut(level_row)) { to[..row].copy_from_slice(from); }
    Ok(write(ctx, [0, 0, image.layer], [image.width, image.height], &level)?)
}

fn copy_internal_format_ok(internal: u32, webgl2: bool) -> Result<(), u32> {
    match internal {
        gl::ALPHA | gl::LUMINANCE | gl::LUMINANCE_ALPHA | gl::RGB | gl::RGBA => Ok(()),
        gl::DEPTH_COMPONENT | gl::DEPTH_STENCIL | gl::DEPTH_COMPONENT16 | gl::DEPTH_COMPONENT24 | gl::DEPTH_COMPONENT32F
            | gl::DEPTH24_STENCIL8 | gl::DEPTH32F_STENCIL8 => Err(gl::INVALID_OPERATION),
        _ if webgl2 && gl_to_gpu_texture_format(internal, gl::UNSIGNED_BYTE).is_some_and(|f| f.bytes_per_pixel().is_some()) => Ok(()),
        _ => Err(gl::INVALID_ENUM),
    }
}

pub(crate) fn gl_copy_tex_image_2d(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let level = cx.to_int32(arg(args, 1))?;
    let internal = cx.to_uint32(arg(args, 2))?;
    let [x, y, width, height, border] = components::<i32, 5>(cx, args, 3)?;
    with_active_ctx(cx, this, JsValue::UNDEFINED, |_, ctx| {
        copy_tex_image(ctx, target, level, internal, (x, y, width, height), border)?;
        Ok(JsValue::UNDEFINED)
    })
}

fn copy_tex_image(ctx: &mut WebGlContext, target: u32, level: i32, internal: u32, (x, y, width, height): (i32, i32, i32, i32), border: i32) -> Result<(), u32> {
    if !matches!(target, gl::TEXTURE_2D) && cube_face_layer(target).is_none() { return Err(gl::INVALID_ENUM); }
    copy_internal_format_ok(internal, ctx.is_webgl2)?;
    let cube = cube_face_layer(target).is_some();
    let max_dim = ctx.limits.max_texture_dim_2d;
    if level < 0 || border != 0 || width < 0 || height < 0 || (cube && width != height) { return Err(gl::INVALID_VALUE); }
    if !ctx.is_webgl2 && level > 0 && ((width > 0 && !(width as u32).is_power_of_two())
        || (height > 0 && !(height as u32).is_power_of_two())) { return Err(gl::INVALID_VALUE); }
    if level >= 32 - max_dim.leading_zeros() as i32 || (width as u32) > (max_dim >> level) || (height as u32) > (max_dim >> level) { return Err(gl::INVALID_VALUE); }
    let tex_id = ctx.bound_texture_for_target(target)?;
    if ctx.textures[&tex_id].immutable { return Err(gl::INVALID_OPERATION); }
    // The level's format follows the read buffer's class: a float buffer makes a float texture.
    let ty = match read_source(ctx).map(|s| read_class(s.format, s.internal)) { Ok(ReadClass::Float) => gl::FLOAT, _ => gl::UNSIGNED_BYTE };
    let fmt = gl_to_gpu_texture_format(internal, ty).ok_or(gl::INVALID_ENUM)?;
    let (w, h, level) = (width as u32, height as u32, level as u32);
    let layer = cube_face_layer(target).unwrap_or(0);
    // Every check runs before the level is redefined.
    let old = ctx.textures[&tex_id].image(level, layer);
    let src = copy_source(ctx, old.map(|i| i.id), fmt, internal, old.map_or(level, |i| i.mip), old.map_or(layer, |i| i.layer))?;
    if ctx.is_webgl2 && sized_format(internal).is_some() {
        let src_bits = crate::fbo_query::format_bits(src.format, src.internal);
        let dst_bits = crate::fbo_query::format_bits(fmt, internal);
        let signed_normalized = |f| matches!(f, GpuTextureFormat::R8Snorm | GpuTextureFormat::Rg8Snorm | GpuTextureFormat::Rgba8Snorm);
        if src_bits[..4].iter().zip(&dst_bits[..4]).any(|(s, d)| *d != 0 && s != d)
            || signed_normalized(fmt) != signed_normalized(src.format)
            || (fmt == GpuTextureFormat::Rgba8UnormSrgb) != (src.format == GpuTextureFormat::Rgba8UnormSrgb) {
            return Err(gl::INVALID_OPERATION);
        }
    }
    if w == 0 || h == 0 {
        return ctx.redefine_images(tex_id, |ctx| {
            ctx.textures.get_mut(&tex_id).unwrap().define_empty(level, layer,
                crate::texture_images::EmptyImage { size: [w, h], format: fmt, internal });
            Ok(())
        });
    }
    ctx.flush_pending_pass();
    crate::fbo_rbo::ensure_fbo_initialized(ctx, ctx.read_framebuffer);
    let usage = crate::texture_ops::texture_usage_for(ctx, fmt);
    let copied = ctx.redefine_images(tex_id, |ctx| {
        let (image, fresh) = ctx.textures.get_mut(&tex_id).unwrap().define_image(ctx.device.as_mut(), level, layer, w, h, fmt, internal, usage)?;
        let src = read_source(ctx)?;
        copy_image(ctx, src, (x, y, width, height), CopyDst { tex_id, level, layer, xoff: 0, yoff: 0, cube }, image, !fresh)?;
        ctx.textures.get_mut(&tex_id).unwrap().upload_types.remove(&(level, layer));
        Ok(())
    });
    copied.or_else(|e: UploadError| { e.record(ctx); Ok(()) })
}

/// `copyTexSubImage2D` (`VOLUME == false`) and `copyTexSubImage3D` (`zoff` picks the layer).
pub(crate) fn gl_copy_tex_sub_image<const VOLUME: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let n = usize::from(VOLUME);
    let target = cx.to_uint32(arg(args, 0))?;
    let [level, xoff, yoff] = components::<i32, 3>(cx, args, 1)?;
    let zoff = if VOLUME { cx.to_int32(arg(args, 4))? } else { 0 };
    let [x, y, w, h] = components::<i32, 4>(cx, args, 4 + n)?;
    with_active_ctx(cx, this, JsValue::UNDEFINED, |_, ctx| {
        let valid_target = if VOLUME { matches!(target, gl::TEXTURE_3D | gl::TEXTURE_2D_ARRAY) } else { target == gl::TEXTURE_2D || cube_face_layer(target).is_some() };
        if !valid_target { return Err(gl::INVALID_ENUM); }
        if level < 0 || xoff < 0 || yoff < 0 || zoff < 0 || w < 0 || h < 0 { return Err(gl::INVALID_VALUE); }
        let tex_id = ctx.bound_texture_for_target(target)?;
        let t = &ctx.textures[&tex_id];
        let face = if VOLUME { 0 } else { cube_face_layer(target).unwrap_or(0) };
        let i = t.image(level as u32, face).ok_or(gl::INVALID_OPERATION)?;
        let (lw, lh) = (i.width, i.height);
        let layers = if VOLUME && t.target == Some(gl::TEXTURE_3D) { (t.depth_or_layers >> level).max(1) } else { t.depth_or_layers };
        if (xoff as u64 + w as u64) > u64::from(lw) || (yoff as u64 + h as u64) > u64::from(lh) || (VOLUME && zoff as u32 >= layers) {
            return Err(gl::INVALID_VALUE);
        }
        if w == 0 || h == 0 { return Ok(JsValue::UNDEFINED); }
        let cube = cube_face_layer(target).is_some();
        let layer = if VOLUME { zoff as u32 } else { face };
        copy_from_read_framebuffer(ctx, x, y, w, h, CopyDst { tex_id, level: level as u32, layer, xoff, yoff, cube })?;
        Ok(JsValue::UNDEFINED)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webgl_copy_tex_channel_rules() {
        assert_eq!(channels(gl::LUMINANCE_ALPHA), 0b1001, "luminance-alpha holds red and alpha");
        assert_eq!(channels(gl::RGB8) & !channels(gl::RGBA8), 0, "RGB8 copies from RGBA8");
        assert_ne!(channels(gl::RGBA) & !0b0111, 0, "RGBA needs a source alpha");
        assert_eq!(select(gl::LUMINANCE)([0.5, 0.25, 0.125, 0.0]), [0.5, 0.5, 0.5, 1.0], "luminance replicates red");
        assert_eq!(select(gl::ALPHA)([0.5, 0.25, 0.125, 0.75]), [0.0, 0.0, 0.0, 0.75], "alpha keeps alpha");
        assert_eq!(select(gl::RGB)([0.5, 0.25, 0.125, 0.0]), [0.5, 0.25, 0.125, 1.0], "RGB is opaque");
        assert_eq!(copy_internal_format_ok(gl::DEPTH_COMPONENT16, true), Err(gl::INVALID_OPERATION), "depth copies are refused");
        assert_eq!(copy_internal_format_ok(gl::RGBA8, false), Err(gl::INVALID_ENUM), "sized formats are WebGL 2");
    }
}
