//! WebGL 1 & WebGL 2 texture lifecycle, texImage2D/3D, texSubImage2D/3D, and CORS taint checks.

use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue};
use makepad_web_types::{
    GpuTexDataLayout, GpuTextureAspect, GpuTextureDesc, GpuTextureDimension, GpuTextureFormat,
    GpuTextureUsage, GpuTextureWriteDst,
};

use crate::buffers_draw::slice_array_buffer_source;
use crate::image_source::external_image;
use crate::constants as gl;
use crate::state::{GlTexture, MAX_TEXTURE_UNITS};
use crate::texture_ops::{
    calc_row_stride, cube_face_layer, gl_source_bytes_per_pixel, gl_to_gpu_texture_format,
};
use crate::{
    arg, extract_res_handle, make_res_obj, throw_security_error, with_ctx_and_state, with_ctx_mut,
    ExternalImageData, ResKind,
};

pub(crate) fn gl_create_texture(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let id = ctx.alloc_res_id();
        let obj = make_res_obj(vm, state, ResKind::Texture, ctx_id, id);
        state.ctx_mut(ctx_id).unwrap().textures.insert(id, GlTexture::new(Some(obj)));
        Ok(JsValue::from_obj(obj))
    })
}

pub(crate) fn gl_delete_texture(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Texture, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        let Some((c, id)) = handle else { return Ok(JsValue::UNDEFINED); };
        if c != ctx_id { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
        ctx.flush_pending_pass();
        if let Some(tex) = ctx.textures.get_mut(&id) {
            tex.deleted = true;
            if let Some(gid) = tex.gpu_id.take() { ctx.device.destroy_texture(gid); }
        }
        for u in &mut ctx.texture_units {
            if u.tex_2d == Some(id) { u.tex_2d = None; }
            if u.tex_cube == Some(id) { u.tex_cube = None; }
            if u.tex_3d == Some(id) { u.tex_3d = None; }
            if u.tex_2d_array == Some(id) { u.tex_2d_array = None; }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_is_texture(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Texture, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::FALSE); }
        let ok = handle.filter(|(c, _)| *c == ctx_id).and_then(|(_, id)| ctx.textures.get(&id)).is_some_and(|t| !t.deleted && t.target.is_some());
        Ok(JsValue::from_bool(ok))
    })
}

pub(crate) fn gl_active_texture(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let unit = cx.to_uint32(arg(args, 0))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if !ctx.is_lost() {
            if unit < gl::TEXTURE0 || (unit - gl::TEXTURE0) as usize >= MAX_TEXTURE_UNITS {
                ctx.record_error(gl::INVALID_ENUM);
            } else {
                ctx.active_texture_unit = (unit - gl::TEXTURE0) as usize;
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_bind_texture(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let val = arg(args, 1);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = if val.is_nullish() {
            None
        } else {
            match extract_res_handle(vm, state, ResKind::Texture, val) {
                Some((c, id)) if c == ctx_id => Some(id),
                _ => { state.ctx_mut(ctx_id).unwrap().record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
            }
        };
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        let valid_target = matches!(target, gl::TEXTURE_2D | gl::TEXTURE_CUBE_MAP)
            || (ctx.is_webgl2 && matches!(target, gl::TEXTURE_3D | gl::TEXTURE_2D_ARRAY));
        if !valid_target { ctx.record_error(gl::INVALID_ENUM); return Ok(JsValue::UNDEFINED); }
        if let Some(id) = handle {
            let Some(tex) = ctx.textures.get_mut(&id) else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); };
            if tex.deleted { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
            match tex.target {
                Some(prev) if prev != target => { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
                None => tex.target = Some(target),
                _ => {}
            }
        }
        let u = &mut ctx.texture_units[ctx.active_texture_unit];
        match target {
            gl::TEXTURE_2D => u.tex_2d = handle,
            gl::TEXTURE_CUBE_MAP => u.tex_cube = handle,
            gl::TEXTURE_3D => u.tex_3d = handle,
            gl::TEXTURE_2D_ARRAY => u.tex_2d_array = handle,
            _ => {}
        }
        Ok(JsValue::UNDEFINED)
    })
}

#[allow(clippy::too_many_arguments)]
fn upload_texture_2d(
    cx: &mut JsContext<'_>, this: JsValue, target: u32, level: i32, internalformat: u32,
    width: i32, height: i32, border: i32, format: u32, ty: u32,
    src_val: JsValue, src_offset: usize, ext_img: Option<ExternalImageData>,
    is_sub: bool, xoffset: i32, yoffset: i32,
) -> JsResult<JsValue> {
    if let Some(ref img) = ext_img {
        if !img.origin_clean {
            let _ = with_ctx_mut(cx, this, |_, ctx| {
                ctx.origin_clean = false;
                if let Ok(Some(tid)) = ctx.bound_texture_for_target(target) {
                    if let Some(t) = ctx.textures.get_mut(&tid) { t.origin_clean = false; }
                }
                Ok(())
            });
            return Err(throw_security_error(
                cx,
                "Failed to execute 'texImage2D' on WebGLRenderingContext: The image element contains cross-origin data, and may not be loaded.",
            ));
        }
    }

    with_ctx_mut(cx, this, |vm, ctx| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if level < 0 || (!is_sub && border != 0) || width < 0 || height < 0 || xoffset < 0 || yoffset < 0 {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::UNDEFINED);
        }
        let tex_id = match ctx.bound_texture_for_target(target) {
            Ok(Some(id)) => id,
            Ok(None) => { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
            Err(c) => { ctx.record_error(c); return Ok(JsValue::UNDEFINED); }
        };
        let is_cube = cube_face_layer(target).is_some();
        let layer = cube_face_layer(target).unwrap_or(0);
        // An image source uploads the `width` x `height` rect at its origin (the 6/7-argument
        // overloads pass the image's own size); a rect past the image uploads nothing.
        let (w, h) = (width as u32, height as u32);
        if ext_img.as_ref().is_some_and(|img| w > img.width || h > img.height) {
            ctx.record_error(gl::INVALID_OPERATION);
            return Ok(JsValue::UNDEFINED);
        }
        let gpu_fmt = if is_sub {
            ctx.textures.get(&tex_id).map(|t| t.format).unwrap_or(GpuTextureFormat::Rgba8Unorm)
        } else {
            let Some(f) = gl_to_gpu_texture_format(internalformat, format, ty) else {
                ctx.record_error(gl::INVALID_ENUM); return Ok(JsValue::UNDEFINED);
            };
            f
        };
        let max_dim = ctx.limits.max_texture_dim_2d;
        if w > max_dim || h > max_dim { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); }

        ctx.flush_pending_pass();
        if !is_sub {
            let need_realloc = {
                let tex = &ctx.textures[&tex_id];
                if tex.immutable { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
                tex.gpu_id.is_none() || (level == 0 && (tex.width != w || tex.height != h || tex.format != gpu_fmt))
            };
            if need_realloc && w > 0 && h > 0 {
                let base_w = (w << (level as u32)).min(max_dim).max(1);
                let base_h = (h << (level as u32)).min(max_dim).max(1);
                let max_mips = (32 - base_w.max(base_h).leading_zeros()).max((level as u32) + 1);
                let desc = GpuTextureDesc {
                    width: base_w, height: base_h, depth_or_array_layers: if is_cube { 6 } else { 1 },
                    mip_level_count: max_mips, sample_count: 1, dimension: GpuTextureDimension::D2, format: gpu_fmt,
                    usage: GpuTextureUsage::TEXTURE_BINDING.union(GpuTextureUsage::COPY_DST).union(GpuTextureUsage::COPY_SRC).union(GpuTextureUsage::RENDER_ATTACHMENT),
                    is_cubemap: is_cube, label: None,
                };
                match ctx.device.create_texture(desc) {
                    Ok(new_gpu) => {
                        let t = ctx.textures.get_mut(&tex_id).unwrap();
                        if let Some(old) = t.gpu_id.replace(new_gpu) { ctx.device.destroy_texture(old); }
                        t.format = gpu_fmt; t.gl_internal_format = internalformat;
                        t.width = base_w; t.height = base_h; t.depth_or_layers = if is_cube { 6 } else { 1 }; t.mip_levels = max_mips;
                    }
                    Err(e) => { ctx.record_gpu_error(e); return Ok(JsValue::UNDEFINED); }
                }
            }
        }
        let Some(gpu_tex) = ctx.textures.get(&tex_id).and_then(|t| t.gpu_id) else { return Ok(JsValue::UNDEFINED); };
        if w == 0 || h == 0 { return Ok(JsValue::UNDEFINED); }

        let ps = ctx.pixel_store;
        let dst = GpuTextureWriteDst { texture: gpu_tex, mip_level: level as u32, origin: [xoffset as u32, yoffset as u32, layer], aspect: GpuTextureAspect::All };
        if let Some(img) = ext_img {
            let layout = GpuTexDataLayout {
                offset: 0, bytes_per_row: Some(img.width.saturating_mul(4)), rows_per_image: Some(h),
                width: w, height: h, depth_or_array_layers: 1, flip_y: ps.unpack_flip_y, premultiply_alpha: ps.unpack_premultiply_alpha,
            };
            if let Err(e) = ctx.device.write_texture(dst, &img.rgba8, layout) { ctx.record_gpu_error(e); }
        } else if !src_val.is_nullish() && !src_val.is_number() {
            let slice = match slice_array_buffer_source(vm, src_val, src_offset, 0) {
                Ok(s) => s, Err(c) => { ctx.record_error(c); return Ok(JsValue::UNDEFINED); }
            };
            let bpp = gl_source_bytes_per_pixel(format, ty);
            let bpr = calc_row_stride(w, bpp, ps.unpack_alignment, ps.unpack_row_length);
            let skip = (ps.unpack_skip_rows as usize).saturating_mul(bpr as usize).saturating_add((ps.unpack_skip_pixels as usize).saturating_mul(bpp as usize));
            let layout = GpuTexDataLayout {
                offset: 0, bytes_per_row: Some(bpr), rows_per_image: Some(h),
                width: w, height: h, depth_or_array_layers: 1, flip_y: ps.unpack_flip_y, premultiply_alpha: ps.unpack_premultiply_alpha,
            };
            if let Err(e) = ctx.device.write_texture(dst, slice.get(skip..).unwrap_or(&[]), layout) { ctx.record_gpu_error(e); }
        }
        Ok(JsValue::UNDEFINED)
    })
}

/// The size the 6/7-argument `tex(Sub)Image2D` overloads upload: the image's own (clamped
/// into the GLsizei range), zero for a non-image source.
fn image_size(ext: &Option<ExternalImageData>) -> (i32, i32) {
    ext.as_ref().map_or((0, 0), |i| (i.width.min(i32::MAX as u32) as i32, i.height.min(i32::MAX as u32) as i32))
}

pub(crate) fn gl_tex_image_2d(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (target, level, internalformat) = (cx.to_uint32(arg(args, 0))?, cx.to_int32(arg(args, 1))?, cx.to_uint32(arg(args, 2))?);
    if args.len() == 6 {
        let (format, ty, source) = (cx.to_uint32(arg(args, 3))?, cx.to_uint32(arg(args, 4))?, arg(args, 5));
        let Ok(ext) = external_image(cx, this, source)? else { return Ok(JsValue::UNDEFINED) };
        let (w, h) = image_size(&ext);
        return upload_texture_2d(cx, this, target, level, internalformat, w, h, 0, format, ty, source, 0, ext, false, 0, 0);
    }
    let (w, h, border, format, ty, src_val) = (
        cx.to_int32(arg(args, 3))?, cx.to_int32(arg(args, 4))?, cx.to_int32(arg(args, 5))?,
        cx.to_uint32(arg(args, 6))?, cx.to_uint32(arg(args, 7))?, arg(args, 8),
    );
    let src_off = if args.len() >= 10 && !arg(args, 9).is_undefined() { cx.to_uint32(arg(args, 9))? as usize } else { 0 };
    let ext = if !src_val.is_nullish() && !src_val.is_number() && cx.vm.as_bytes_view(src_val).is_none() {
        let Ok(ext) = external_image(cx, this, src_val)? else { return Ok(JsValue::UNDEFINED) };
        ext
    } else { None };
    upload_texture_2d(cx, this, target, level, internalformat, w, h, border, format, ty, src_val, src_off, ext, false, 0, 0)
}

pub(crate) fn gl_tex_sub_image_2d(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (target, level, xoff, yoff) = (cx.to_uint32(arg(args, 0))?, cx.to_int32(arg(args, 1))?, cx.to_int32(arg(args, 2))?, cx.to_int32(arg(args, 3))?);
    if args.len() == 7 {
        let (format, ty, source) = (cx.to_uint32(arg(args, 4))?, cx.to_uint32(arg(args, 5))?, arg(args, 6));
        let Ok(ext) = external_image(cx, this, source)? else { return Ok(JsValue::UNDEFINED) };
        let (w, h) = image_size(&ext);
        return upload_texture_2d(cx, this, target, level, format, w, h, 0, format, ty, source, 0, ext, true, xoff, yoff);
    }
    let (w, h, format, ty, src_val) = (
        cx.to_int32(arg(args, 4))?, cx.to_int32(arg(args, 5))?,
        cx.to_uint32(arg(args, 6))?, cx.to_uint32(arg(args, 7))?, arg(args, 8),
    );
    let src_off = if args.len() >= 10 && !arg(args, 9).is_undefined() { cx.to_uint32(arg(args, 9))? as usize } else { 0 };
    let ext = if !src_val.is_nullish() && !src_val.is_number() && cx.vm.as_bytes_view(src_val).is_none() {
        let Ok(ext) = external_image(cx, this, src_val)? else { return Ok(JsValue::UNDEFINED) };
        ext
    } else { None };
    upload_texture_2d(cx, this, target, level, format, w, h, 0, format, ty, src_val, src_off, ext, true, xoff, yoff)
}

#[allow(clippy::too_many_arguments)]
fn upload_texture_3d(
    cx: &mut JsContext<'_>, this: JsValue, target: u32, level: i32, internalformat: u32,
    xoff: i32, yoff: i32, zoff: i32, width: i32, height: i32, depth: i32, border: i32,
    format: u32, ty: u32, src_val: JsValue, src_off: usize, is_sub: bool,
) -> JsResult<JsValue> {
    let ext = if !src_val.is_nullish() && !src_val.is_number() && cx.vm.as_bytes_view(src_val).is_none() {
        let Ok(ext) = external_image(cx, this, src_val)? else { return Ok(JsValue::UNDEFINED) };
        ext
    } else { None };
    if let Some(ref img) = ext {
        if !img.origin_clean {
            let _ = with_ctx_mut(cx, this, |_, ctx| { ctx.origin_clean = false; Ok(()) });
            return Err(throw_security_error(cx, "Failed to execute 'texImage3D': Cross-origin image data may not be loaded."));
        }
    }
    with_ctx_mut(cx, this, |vm, ctx| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if !matches!(target, gl::TEXTURE_3D | gl::TEXTURE_2D_ARRAY) { ctx.record_error(gl::INVALID_ENUM); return Ok(JsValue::UNDEFINED); }
        if level < 0 || (!is_sub && border != 0) || width < 0 || height < 0 || depth < 0 || xoff < 0 || yoff < 0 || zoff < 0 {
            ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED);
        }
        let Ok(Some(tex_id)) = ctx.bound_texture_for_target(target) else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); };
        let gpu_fmt = if is_sub {
            ctx.textures.get(&tex_id).map(|t| t.format).unwrap_or(GpuTextureFormat::Rgba8Unorm)
        } else {
            let Some(f) = gl_to_gpu_texture_format(internalformat, format, ty) else { ctx.record_error(gl::INVALID_ENUM); return Ok(JsValue::UNDEFINED); };
            f
        };
        let (w, h, d) = (width as u32, height as u32, depth as u32);
        // An image source holds `d` slices of `rows_per_image` rows, `img.width` pixels each.
        let rows_per_image = if ctx.pixel_store.unpack_image_height > 0 { ctx.pixel_store.unpack_image_height } else { h };
        if let Some(img) = &ext {
            let rows = u64::from(d.saturating_sub(1)) * u64::from(rows_per_image) + u64::from(h);
            if w > img.width || rows > u64::from(img.height) || rows_per_image < h {
                ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED);
            }
        }
        ctx.flush_pending_pass();
        if !is_sub && w > 0 && h > 0 && d > 0 {
            let is_3d = target == gl::TEXTURE_3D;
            let max_mips = (32 - w.max(h).max(if is_3d { d } else { 1 }).leading_zeros()).max((level as u32) + 1);
            let desc = GpuTextureDesc {
                width: w, height: h, depth_or_array_layers: d, mip_level_count: max_mips, sample_count: 1,
                dimension: if is_3d { GpuTextureDimension::D3 } else { GpuTextureDimension::D2 }, format: gpu_fmt,
                usage: GpuTextureUsage::TEXTURE_BINDING.union(GpuTextureUsage::COPY_DST).union(GpuTextureUsage::COPY_SRC).union(GpuTextureUsage::RENDER_ATTACHMENT),
                is_cubemap: false, label: None,
            };
            match ctx.device.create_texture(desc) {
                Ok(gid) => {
                    let t = ctx.textures.get_mut(&tex_id).unwrap();
                    if let Some(old) = t.gpu_id.replace(gid) { ctx.device.destroy_texture(old); }
                    t.format = gpu_fmt; t.gl_internal_format = internalformat; t.width = w; t.height = h; t.depth_or_layers = d; t.mip_levels = max_mips;
                }
                Err(e) => { ctx.record_gpu_error(e); return Ok(JsValue::UNDEFINED); }
            }
        }
        let Some(gpu_tex) = ctx.textures.get(&tex_id).and_then(|t| t.gpu_id) else { return Ok(JsValue::UNDEFINED); };
        if w == 0 || h == 0 || d == 0 { return Ok(JsValue::UNDEFINED); }
        let ps = ctx.pixel_store;
        let dst = GpuTextureWriteDst { texture: gpu_tex, mip_level: level as u32, origin: [xoff as u32, yoff as u32, zoff as u32], aspect: GpuTextureAspect::All };
        if let Some(img) = ext {
            let layout = GpuTexDataLayout { offset: 0, bytes_per_row: Some(img.width.saturating_mul(4)), rows_per_image: Some(rows_per_image), width: w, height: h, depth_or_array_layers: d, flip_y: ps.unpack_flip_y, premultiply_alpha: ps.unpack_premultiply_alpha };
            if let Err(e) = ctx.device.write_texture(dst, &img.rgba8, layout) { ctx.record_gpu_error(e); }
        } else if !src_val.is_nullish() && !src_val.is_number() {
            let slice = match slice_array_buffer_source(vm, src_val, src_off, 0) {
                Ok(s) => s, Err(c) => { ctx.record_error(c); return Ok(JsValue::UNDEFINED); }
            };
            let bpr = calc_row_stride(w, gl_source_bytes_per_pixel(format, ty), ps.unpack_alignment, ps.unpack_row_length);
            let layout = GpuTexDataLayout {
                offset: 0, bytes_per_row: Some(bpr),
                rows_per_image: Some(if ps.unpack_image_height > 0 { ps.unpack_image_height } else { h }),
                width: w, height: h, depth_or_array_layers: d, flip_y: ps.unpack_flip_y, premultiply_alpha: ps.unpack_premultiply_alpha,
            };
            if let Err(e) = ctx.device.write_texture(dst, slice, layout) { ctx.record_gpu_error(e); }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_tex_image_3d(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (target, level, internalformat, w, h, d, border, format, ty, src_val) = (
        cx.to_uint32(arg(args, 0))?, cx.to_int32(arg(args, 1))?, cx.to_uint32(arg(args, 2))?,
        cx.to_int32(arg(args, 3))?, cx.to_int32(arg(args, 4))?, cx.to_int32(arg(args, 5))?,
        cx.to_int32(arg(args, 6))?, cx.to_uint32(arg(args, 7))?, cx.to_uint32(arg(args, 8))?, arg(args, 9),
    );
    let src_off = if args.len() >= 11 && !arg(args, 10).is_undefined() { cx.to_uint32(arg(args, 10))? as usize } else { 0 };
    upload_texture_3d(cx, this, target, level, internalformat, 0, 0, 0, w, h, d, border, format, ty, src_val, src_off, false)
}

pub(crate) fn gl_tex_sub_image_3d(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (target, level, xoff, yoff, zoff, w, h, d, format, ty, src_val) = (
        cx.to_uint32(arg(args, 0))?, cx.to_int32(arg(args, 1))?, cx.to_int32(arg(args, 2))?,
        cx.to_int32(arg(args, 3))?, cx.to_int32(arg(args, 4))?, cx.to_int32(arg(args, 5))?,
        cx.to_int32(arg(args, 6))?, cx.to_int32(arg(args, 7))?, cx.to_uint32(arg(args, 8))?,
        cx.to_uint32(arg(args, 9))?, arg(args, 10),
    );
    let src_off = if args.len() >= 12 && !arg(args, 11).is_undefined() { cx.to_uint32(arg(args, 11))? as usize } else { 0 };
    upload_texture_3d(cx, this, target, level, format, xoff, yoff, zoff, w, h, d, 0, format, ty, src_val, src_off, true)
}
