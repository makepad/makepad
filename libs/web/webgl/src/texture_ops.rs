//! WebGL texture format tables, texStorage, compressedTex, copyTex, generateMipmap, texParameter, and pixelStorei.

use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue};
use makepad_web_types::{
    GpuTexDataLayout, GpuTextureAspect, GpuTextureCopyEndpoint, GpuTextureCopyOp, GpuTextureDesc,
    GpuTextureDimension, GpuTextureFormat, GpuTextureUsage, GpuTextureWriteDst,
};

use crate::buffers_draw::slice_array_buffer_source;
use crate::constants as gl;
use crate::{arg, with_ctx_mut};

pub(crate) fn gl_to_gpu_texture_format(internalformat: u32, _format: u32, ty: u32) -> Option<GpuTextureFormat> {
    use GpuTextureFormat::*;
    match internalformat {
        gl::R8 => Some(R8Unorm), gl::R8_SNORM => Some(R8Snorm), gl::R8UI => Some(R8Uint), gl::R8I => Some(R8Sint),
        gl::R16UI => Some(R16Uint), gl::R16I => Some(R16Sint), gl::R16F => Some(R16Float),
        gl::R32UI => Some(R32Uint), gl::R32I => Some(R32Sint), gl::R32F => Some(R32Float),
        gl::RG8 => Some(Rg8Unorm), gl::RG8_SNORM => Some(Rg8Snorm), gl::RG8UI => Some(Rg8Uint), gl::RG8I => Some(Rg8Sint),
        gl::RG16UI => Some(Rg16Uint), gl::RG16I => Some(Rg16Sint), gl::RG16F => Some(Rg16Float),
        gl::RG32UI => Some(Rg32Uint), gl::RG32I => Some(Rg32Sint), gl::RG32F => Some(Rg32Float),
        gl::RGB8 | gl::RGBA8 | gl::RGBA4 | gl::RGB5_A1 | gl::RGB565 => Some(Rgba8Unorm),
        gl::RGB8_SNORM | gl::RGBA8_SNORM => Some(Rgba8Snorm),
        gl::SRGB | gl::SRGB8 | gl::SRGB_ALPHA | gl::SRGB8_ALPHA8 => Some(Rgba8UnormSrgb),
        gl::RGB8UI | gl::RGBA8UI => Some(Rgba8Uint), gl::RGB8I | gl::RGBA8I => Some(Rgba8Sint),
        gl::RGB16UI | gl::RGBA16UI => Some(Rgba16Uint), gl::RGB16I | gl::RGBA16I => Some(Rgba16Sint),
        gl::RGB16F | gl::RGBA16F => Some(Rgba16Float),
        gl::RGB32UI | gl::RGBA32UI => Some(Rgba32Uint), gl::RGB32I | gl::RGBA32I => Some(Rgba32Sint),
        gl::RGB32F | gl::RGBA32F => Some(Rgba32Float),
        gl::R11F_G11F_B10F | gl::RGB9_E5 => Some(Rg11b10Ufloat),
        gl::RGB10_A2 | gl::RGB10_A2UI => Some(Rgb10a2Unorm),
        gl::DEPTH_COMPONENT16 => Some(Depth16Unorm),
        gl::DEPTH_COMPONENT24 => Some(Depth24Plus),
        gl::DEPTH_COMPONENT32F => Some(Depth32Float),
        gl::DEPTH24_STENCIL8 | gl::DEPTH_STENCIL => Some(Depth24PlusStencil8),
        gl::DEPTH32F_STENCIL8 => Some(Depth32FloatStencil8),
        gl::STENCIL_INDEX8 => Some(Stencil8),
        gl::DEPTH_COMPONENT => Some(match ty { gl::UNSIGNED_SHORT => Depth16Unorm, gl::FLOAT => Depth32Float, _ => Depth24Plus }),
        gl::RED => Some(match ty { gl::FLOAT => R32Float, gl::HALF_FLOAT | gl::HALF_FLOAT_OES => R16Float, _ => R8Unorm }),
        gl::RG => Some(match ty { gl::FLOAT => Rg32Float, gl::HALF_FLOAT | gl::HALF_FLOAT_OES => Rg16Float, _ => Rg8Unorm }),
        gl::RGBA | gl::RGB | gl::LUMINANCE | gl::LUMINANCE_ALPHA | gl::ALPHA => {
            Some(match ty { gl::FLOAT => Rgba32Float, gl::HALF_FLOAT | gl::HALF_FLOAT_OES => Rgba16Float, _ => Rgba8Unorm })
        }
        gl::COMPRESSED_RGBA_S3TC_DXT1_EXT => Some(Bc1RgbaUnorm),
        gl::COMPRESSED_RGBA_S3TC_DXT5_EXT => Some(Bc3RgbaUnorm),
        gl::COMPRESSED_RG_RGTC2_EXT => Some(Bc5RgUnorm),
        gl::COMPRESSED_RGBA_BPTC_UNORM_EXT => Some(Bc7RgbaUnorm),
        gl::COMPRESSED_SRGB_ALPHA_BPTC_UNORM_EXT => Some(Bc7RgbaUnormSrgb),
        gl::COMPRESSED_RGBA_ASTC_4X4_KHR => Some(Astc4x4Unorm),
        gl::COMPRESSED_SRGB8_ALPHA8_ASTC_4X4_KHR => Some(Astc4x4UnormSrgb),
        _ => None,
    }
}

pub(crate) fn cube_face_layer(target: u32) -> Option<u32> {
    match target {
        gl::TEXTURE_CUBE_MAP_POSITIVE_X..=gl::TEXTURE_CUBE_MAP_NEGATIVE_Z => {
            Some(target - gl::TEXTURE_CUBE_MAP_POSITIVE_X)
        }
        _ => None,
    }
}

pub(crate) fn gl_source_bytes_per_pixel(format: u32, ty: u32) -> u32 {
    let comps: u32 = match format {
        gl::ALPHA | gl::LUMINANCE | gl::RED | gl::RED_INTEGER | gl::DEPTH_COMPONENT => 1,
        gl::LUMINANCE_ALPHA | gl::RG | gl::RG_INTEGER => 2,
        gl::RGB | gl::RGB_INTEGER | gl::SRGB => 3,
        _ => 4,
    };
    match ty {
        gl::UNSIGNED_SHORT_5_6_5 | gl::UNSIGNED_SHORT_4_4_4_4 | gl::UNSIGNED_SHORT_5_5_5_1 => 2,
        gl::UNSIGNED_INT_2_10_10_10_REV | gl::UNSIGNED_INT_10F_11F_11F_REV | gl::UNSIGNED_INT_5_9_9_9_REV | gl::UNSIGNED_INT_24_8 => 4,
        gl::FLOAT_32_UNSIGNED_INT_24_8_REV => 8,
        gl::BYTE | gl::UNSIGNED_BYTE => comps,
        gl::SHORT | gl::UNSIGNED_SHORT | gl::HALF_FLOAT | gl::HALF_FLOAT_OES => comps * 2,
        gl::INT | gl::UNSIGNED_INT | gl::FLOAT => comps * 4,
        _ => comps,
    }
}

pub(crate) fn calc_row_stride(width: u32, bpp: u32, alignment: u32, row_length: u32) -> u32 {
    let row_px = if row_length > 0 { row_length } else { width };
    let unaligned = row_px.saturating_mul(bpp);
    let align = alignment.max(1);
    unaligned.div_ceil(align) * align
}

pub(crate) fn gl_tex_storage_2d(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (target, levels, internalformat, width, height) = (
        cx.to_uint32(arg(args, 0))?, cx.to_int32(arg(args, 1))?, cx.to_uint32(arg(args, 2))?,
        cx.to_int32(arg(args, 3))?, cx.to_int32(arg(args, 4))?,
    );
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if !matches!(target, gl::TEXTURE_2D | gl::TEXTURE_CUBE_MAP) { ctx.record_error(gl::INVALID_ENUM); return Ok(JsValue::UNDEFINED); }
        if levels <= 0 || width <= 0 || height <= 0 { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); }
        let Some(gpu_fmt) = gl_to_gpu_texture_format(internalformat, gl::RGBA, gl::UNSIGNED_BYTE) else {
            ctx.record_error(gl::INVALID_ENUM); return Ok(JsValue::UNDEFINED);
        };
        let Ok(Some(tex_id)) = ctx.bound_texture_for_target(target) else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); };
        if ctx.textures[&tex_id].immutable { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
        let is_cube = target == gl::TEXTURE_CUBE_MAP;
        let desc = GpuTextureDesc {
            width: width as u32, height: height as u32, depth_or_array_layers: if is_cube { 6 } else { 1 },
            mip_level_count: levels as u32, sample_count: 1, dimension: GpuTextureDimension::D2, format: gpu_fmt,
            usage: GpuTextureUsage::TEXTURE_BINDING.union(GpuTextureUsage::COPY_DST).union(GpuTextureUsage::COPY_SRC).union(GpuTextureUsage::RENDER_ATTACHMENT),
            is_cubemap: is_cube, label: None,
        };
        ctx.flush_pending_pass();
        match ctx.device.create_texture(desc) {
            Ok(gid) => {
                let t = ctx.textures.get_mut(&tex_id).unwrap();
                if let Some(old) = t.gpu_id.replace(gid) { ctx.device.destroy_texture(old); }
                t.format = gpu_fmt; t.gl_internal_format = internalformat; t.width = width as u32;
                t.height = height as u32; t.depth_or_layers = if is_cube { 6 } else { 1 };
                t.mip_levels = levels as u32; t.immutable = true;
            }
            Err(e) => ctx.record_gpu_error(e),
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_tex_storage_3d(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (target, levels, internalformat, width, height, depth) = (
        cx.to_uint32(arg(args, 0))?, cx.to_int32(arg(args, 1))?, cx.to_uint32(arg(args, 2))?,
        cx.to_int32(arg(args, 3))?, cx.to_int32(arg(args, 4))?, cx.to_int32(arg(args, 5))?,
    );
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if !matches!(target, gl::TEXTURE_3D | gl::TEXTURE_2D_ARRAY) { ctx.record_error(gl::INVALID_ENUM); return Ok(JsValue::UNDEFINED); }
        if levels <= 0 || width <= 0 || height <= 0 || depth <= 0 { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); }
        let Some(gpu_fmt) = gl_to_gpu_texture_format(internalformat, gl::RGBA, gl::UNSIGNED_BYTE) else {
            ctx.record_error(gl::INVALID_ENUM); return Ok(JsValue::UNDEFINED);
        };
        let Ok(Some(tex_id)) = ctx.bound_texture_for_target(target) else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); };
        if ctx.textures[&tex_id].immutable { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
        let desc = GpuTextureDesc {
            width: width as u32, height: height as u32, depth_or_array_layers: depth as u32,
            mip_level_count: levels as u32, sample_count: 1,
            dimension: if target == gl::TEXTURE_3D { GpuTextureDimension::D3 } else { GpuTextureDimension::D2 },
            format: gpu_fmt,
            usage: GpuTextureUsage::TEXTURE_BINDING.union(GpuTextureUsage::COPY_DST).union(GpuTextureUsage::COPY_SRC).union(GpuTextureUsage::RENDER_ATTACHMENT),
            is_cubemap: false, label: None,
        };
        ctx.flush_pending_pass();
        match ctx.device.create_texture(desc) {
            Ok(gid) => {
                let t = ctx.textures.get_mut(&tex_id).unwrap();
                if let Some(old) = t.gpu_id.replace(gid) { ctx.device.destroy_texture(old); }
                t.format = gpu_fmt; t.gl_internal_format = internalformat; t.width = width as u32;
                t.height = height as u32; t.depth_or_layers = depth as u32;
                t.mip_levels = levels as u32; t.immutable = true;
            }
            Err(e) => ctx.record_gpu_error(e),
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_compressed_tex_image_2d(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (target, level, internalformat, width, height, border) = (
        cx.to_uint32(arg(args, 0))?, cx.to_int32(arg(args, 1))?, cx.to_uint32(arg(args, 2))?,
        cx.to_int32(arg(args, 3))?, cx.to_int32(arg(args, 4))?, cx.to_int32(arg(args, 5))?,
    );
    let src_val = arg(args, 6);
    let src_off = if args.len() >= 8 && !arg(args, 7).is_undefined() { cx.to_uint32(arg(args, 7))? as usize } else { 0 };
    let src_len = if args.len() >= 9 && !arg(args, 8).is_undefined() { cx.to_uint32(arg(args, 8))? as usize } else { 0 };
    with_ctx_mut(cx, this, |vm, ctx| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if level < 0 || border != 0 || width < 0 || height < 0 { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); }
        let Some(gpu_fmt) = gl_to_gpu_texture_format(internalformat, gl::RGBA, gl::UNSIGNED_BYTE) else {
            ctx.record_error(gl::INVALID_ENUM); return Ok(JsValue::UNDEFINED);
        };
        let Ok(Some(tex_id)) = ctx.bound_texture_for_target(target) else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); };
        let bytes = match slice_array_buffer_source(vm, src_val, src_off, src_len) {
            Ok(s) => s, Err(c) => { ctx.record_error(c); return Ok(JsValue::UNDEFINED); }
        };
        let (w, h) = (width as u32, height as u32);
        if w == 0 || h == 0 { return Ok(JsValue::UNDEFINED); }
        let is_cube = cube_face_layer(target).is_some();
        let layer = cube_face_layer(target).unwrap_or(0);
        ctx.flush_pending_pass();
        if ctx.textures[&tex_id].gpu_id.is_none() || level == 0 {
            let desc = GpuTextureDesc {
                width: w, height: h, depth_or_array_layers: if is_cube { 6 } else { 1 },
                mip_level_count: (level as u32 + 1).max(1), sample_count: 1,
                dimension: GpuTextureDimension::D2, format: gpu_fmt,
                usage: GpuTextureUsage::TEXTURE_BINDING.union(GpuTextureUsage::COPY_DST),
                is_cubemap: is_cube, label: None,
            };
            match ctx.device.create_texture(desc) {
                Ok(gid) => {
                    let t = ctx.textures.get_mut(&tex_id).unwrap();
                    if let Some(old) = t.gpu_id.replace(gid) { ctx.device.destroy_texture(old); }
                    t.format = gpu_fmt; t.gl_internal_format = internalformat; t.width = w; t.height = h;
                }
                Err(e) => { ctx.record_gpu_error(e); return Ok(JsValue::UNDEFINED); }
            }
        }
        if let Some(gid) = ctx.textures[&tex_id].gpu_id {
            let _ = ctx.device.write_texture(
                GpuTextureWriteDst { texture: gid, mip_level: level as u32, origin: [0, 0, layer], aspect: GpuTextureAspect::All },
                bytes,
                GpuTexDataLayout { offset: 0, bytes_per_row: None, rows_per_image: None, width: w, height: h, depth_or_array_layers: 1, flip_y: false, premultiply_alpha: false },
            );
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_compressed_tex_sub_image_2d(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (target, level, xoff, yoff, width, height) = (
        cx.to_uint32(arg(args, 0))?, cx.to_int32(arg(args, 1))?, cx.to_int32(arg(args, 2))?,
        cx.to_int32(arg(args, 3))?, cx.to_int32(arg(args, 4))?, cx.to_int32(arg(args, 5))?,
    );
    let src_val = arg(args, 7);
    let src_off = if args.len() >= 9 && !arg(args, 8).is_undefined() { cx.to_uint32(arg(args, 8))? as usize } else { 0 };
    let src_len = if args.len() >= 10 && !arg(args, 9).is_undefined() { cx.to_uint32(arg(args, 9))? as usize } else { 0 };
    with_ctx_mut(cx, this, |vm, ctx| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if level < 0 || xoff < 0 || yoff < 0 || width < 0 || height < 0 { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); }
        let Ok(Some(tex_id)) = ctx.bound_texture_for_target(target) else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); };
        let bytes = match slice_array_buffer_source(vm, src_val, src_off, src_len) {
            Ok(s) => s, Err(c) => { ctx.record_error(c); return Ok(JsValue::UNDEFINED); }
        };
        if let Some(gid) = ctx.textures[&tex_id].gpu_id {
            ctx.flush_pending_pass();
            let _ = ctx.device.write_texture(
                GpuTextureWriteDst { texture: gid, mip_level: level as u32, origin: [xoff as u32, yoff as u32, cube_face_layer(target).unwrap_or(0)], aspect: GpuTextureAspect::All },
                bytes,
                GpuTexDataLayout { offset: 0, bytes_per_row: None, rows_per_image: None, width: width as u32, height: height as u32, depth_or_array_layers: 1, flip_y: false, premultiply_alpha: false },
            );
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_copy_tex_image_2d(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (target, level, internalformat, width, height, border) = (
        cx.to_uint32(arg(args, 0))?, cx.to_int32(arg(args, 1))?, cx.to_uint32(arg(args, 2))?,
        cx.to_int32(arg(args, 5))?, cx.to_int32(arg(args, 6))?, cx.to_int32(arg(args, 7))?,
    );
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if level < 0 || border != 0 || width < 0 || height < 0 { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); }
        let Some(gpu_fmt) = gl_to_gpu_texture_format(internalformat, gl::RGBA, gl::UNSIGNED_BYTE) else {
            ctx.record_error(gl::INVALID_ENUM); return Ok(JsValue::UNDEFINED);
        };
        let Ok(Some(tex_id)) = ctx.bound_texture_for_target(target) else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); };
        let (w, h) = (width as u32, height as u32);
        if w == 0 || h == 0 { return Ok(JsValue::UNDEFINED); }
        ctx.flush_pending_pass();
        let is_cube = cube_face_layer(target).is_some();
        let desc = GpuTextureDesc {
            width: w, height: h, depth_or_array_layers: if is_cube { 6 } else { 1 },
            mip_level_count: (level as u32 + 1).max(1), sample_count: 1,
            dimension: GpuTextureDimension::D2, format: gpu_fmt,
            usage: GpuTextureUsage::TEXTURE_BINDING.union(GpuTextureUsage::COPY_DST).union(GpuTextureUsage::COPY_SRC).union(GpuTextureUsage::RENDER_ATTACHMENT),
            is_cubemap: is_cube, label: None,
        };
        if let Ok(gid) = ctx.device.create_texture(desc) {
            let t = ctx.textures.get_mut(&tex_id).unwrap();
            if let Some(old) = t.gpu_id.replace(gid) { ctx.device.destroy_texture(old); }
            t.format = gpu_fmt; t.gl_internal_format = internalformat; t.width = w; t.height = h;
            let _ = ctx.device.copy_texture(GpuTextureCopyOp {
                src: GpuTextureCopyEndpoint::Canvas(ctx.surface_id),
                dst: GpuTextureCopyEndpoint::Texture { texture: gid, mip_level: level as u32, origin: [0, 0, cube_face_layer(target).unwrap_or(0)], aspect: GpuTextureAspect::All },
                extent: [w, h, 1], linear_filter: false,
            });
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_copy_tex_sub_image_2d(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (target, level, xoff, yoff, width, height) = (
        cx.to_uint32(arg(args, 0))?, cx.to_int32(arg(args, 1))?, cx.to_int32(arg(args, 2))?,
        cx.to_int32(arg(args, 3))?, cx.to_int32(arg(args, 6))?, cx.to_int32(arg(args, 7))?,
    );
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if level < 0 || xoff < 0 || yoff < 0 || width < 0 || height < 0 { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); }
        let Ok(Some(tex_id)) = ctx.bound_texture_for_target(target) else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); };
        if width > 0 && height > 0 {
            if let Some(gid) = ctx.textures[&tex_id].gpu_id {
                ctx.flush_pending_pass();
                let _ = ctx.device.copy_texture(GpuTextureCopyOp {
                    src: GpuTextureCopyEndpoint::Canvas(ctx.surface_id),
                    dst: GpuTextureCopyEndpoint::Texture { texture: gid, mip_level: level as u32, origin: [xoff as u32, yoff as u32, cube_face_layer(target).unwrap_or(0)], aspect: GpuTextureAspect::All },
                    extent: [width as u32, height as u32, 1], linear_filter: false,
                });
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_copy_tex_sub_image_3d(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (target, level, xoff, yoff, zoff, width, height) = (
        cx.to_uint32(arg(args, 0))?, cx.to_int32(arg(args, 1))?, cx.to_int32(arg(args, 2))?,
        cx.to_int32(arg(args, 3))?, cx.to_int32(arg(args, 4))?, cx.to_int32(arg(args, 7))?, cx.to_int32(arg(args, 8))?,
    );
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if level < 0 || xoff < 0 || yoff < 0 || zoff < 0 || width < 0 || height < 0 { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); }
        let Ok(Some(tex_id)) = ctx.bound_texture_for_target(target) else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); };
        if width > 0 && height > 0 {
            if let Some(gid) = ctx.textures[&tex_id].gpu_id {
                ctx.flush_pending_pass();
                let _ = ctx.device.copy_texture(GpuTextureCopyOp {
                    src: GpuTextureCopyEndpoint::Canvas(ctx.surface_id),
                    dst: GpuTextureCopyEndpoint::Texture { texture: gid, mip_level: level as u32, origin: [xoff as u32, yoff as u32, zoff as u32], aspect: GpuTextureAspect::All },
                    extent: [width as u32, height as u32, 1], linear_filter: false,
                });
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_generate_mipmap(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        let tex_id = match ctx.bound_texture_for_target(target) {
            Ok(Some(id)) => id, Ok(None) => { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
            Err(c) => { ctx.record_error(c); return Ok(JsValue::UNDEFINED); }
        };
        let Some(gid) = ctx.textures.get(&tex_id).and_then(|t| t.gpu_id) else {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED);
        };
        ctx.flush_pending_pass();
        if let Err(e) = ctx.device.generate_mipmaps(gid) { ctx.record_gpu_error(e); }
        Ok(JsValue::UNDEFINED)
    })
}

fn set_tex_param(cx: &mut JsContext<'_>, this: JsValue, target: u32, pname: u32, fval: f32, ival: i32) -> JsResult<JsValue> {
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        let tex_id = match ctx.bound_texture_for_target(target) {
            Ok(Some(id)) => id, Ok(None) => { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
            Err(c) => { ctx.record_error(c); return Ok(JsValue::UNDEFINED); }
        };
        let aniso_ok = ctx.enabled_extensions.contains("EXT_texture_filter_anisotropic");
        let is_gl2 = ctx.is_webgl2;
        let tex = ctx.textures.get_mut(&tex_id).unwrap();
        let uval = ival as u32;
        match pname {
            gl::TEXTURE_MIN_FILTER => tex.min_filter = uval,
            gl::TEXTURE_MAG_FILTER => tex.mag_filter = uval,
            gl::TEXTURE_WRAP_S => tex.wrap_s = uval,
            gl::TEXTURE_WRAP_T => tex.wrap_t = uval,
            gl::TEXTURE_WRAP_R if is_gl2 => tex.wrap_r = uval,
            gl::TEXTURE_BASE_LEVEL if is_gl2 && ival >= 0 => tex.base_level = ival as u32,
            gl::TEXTURE_MAX_LEVEL if is_gl2 && ival >= 0 => tex.max_level = ival as u32,
            gl::TEXTURE_MIN_LOD if is_gl2 => tex.min_lod = fval,
            gl::TEXTURE_MAX_LOD if is_gl2 => tex.max_lod = fval,
            gl::TEXTURE_COMPARE_MODE if is_gl2 => tex.compare_mode = uval,
            gl::TEXTURE_COMPARE_FUNC if is_gl2 => tex.compare_func = uval,
            gl::TEXTURE_MAX_ANISOTROPY_EXT if aniso_ok => {
                if fval < 1.0 { ctx.record_error(gl::INVALID_VALUE); } else { tex.max_anisotropy = fval.min(16.0); }
            }
            _ => ctx.record_error(gl::INVALID_ENUM),
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_tex_parameteri(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (t, p, v) = (cx.to_uint32(arg(args, 0))?, cx.to_uint32(arg(args, 1))?, cx.to_int32(arg(args, 2))?);
    set_tex_param(cx, this, t, p, v as f32, v)
}

pub(crate) fn gl_tex_parameterf(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (t, p, v) = (cx.to_uint32(arg(args, 0))?, cx.to_uint32(arg(args, 1))?, cx.to_number(arg(args, 2))? as f32);
    set_tex_param(cx, this, t, p, v, v as i32)
}

pub(crate) fn gl_get_tex_parameter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (target, pname) = (cx.to_uint32(arg(args, 0))?, cx.to_uint32(arg(args, 1))?);
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let tex_id = match ctx.bound_texture_for_target(target) {
            Ok(Some(id)) => id, Ok(None) => { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL); }
            Err(c) => { ctx.record_error(c); return Ok(JsValue::NULL); }
        };
        let tex = &ctx.textures[&tex_id];
        match pname {
            gl::TEXTURE_MIN_FILTER => Ok(JsValue::from_i32(tex.min_filter as i32)),
            gl::TEXTURE_MAG_FILTER => Ok(JsValue::from_i32(tex.mag_filter as i32)),
            gl::TEXTURE_WRAP_S => Ok(JsValue::from_i32(tex.wrap_s as i32)),
            gl::TEXTURE_WRAP_T => Ok(JsValue::from_i32(tex.wrap_t as i32)),
            gl::TEXTURE_WRAP_R if ctx.is_webgl2 => Ok(JsValue::from_i32(tex.wrap_r as i32)),
            gl::TEXTURE_BASE_LEVEL if ctx.is_webgl2 => Ok(JsValue::from_i32(tex.base_level as i32)),
            gl::TEXTURE_MAX_LEVEL if ctx.is_webgl2 => Ok(JsValue::from_i32(tex.max_level as i32)),
            gl::TEXTURE_MIN_LOD if ctx.is_webgl2 => Ok(JsValue::number(tex.min_lod as f64)),
            gl::TEXTURE_MAX_LOD if ctx.is_webgl2 => Ok(JsValue::number(tex.max_lod as f64)),
            gl::TEXTURE_COMPARE_MODE if ctx.is_webgl2 => Ok(JsValue::from_i32(tex.compare_mode as i32)),
            gl::TEXTURE_COMPARE_FUNC if ctx.is_webgl2 => Ok(JsValue::from_i32(tex.compare_func as i32)),
            gl::TEXTURE_IMMUTABLE_FORMAT if ctx.is_webgl2 => Ok(JsValue::from_bool(tex.immutable)),
            gl::TEXTURE_IMMUTABLE_LEVELS if ctx.is_webgl2 => Ok(JsValue::from_i32(if tex.immutable { tex.mip_levels as i32 } else { 0 })),
            gl::TEXTURE_MAX_ANISOTROPY_EXT if ctx.enabled_extensions.contains("EXT_texture_filter_anisotropic") => {
                Ok(JsValue::number(tex.max_anisotropy as f64))
            }
            _ => { ctx.record_error(gl::INVALID_ENUM); Ok(JsValue::NULL) }
        }
    })
}

pub(crate) fn gl_pixel_storei(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pname = cx.to_uint32(arg(args, 0))?;
    let param_val = arg(args, 1);
    let bool_param = cx.vm.truthy(param_val);
    let int_param = cx.to_int32(param_val)?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        let ps = &mut ctx.pixel_store;
        match pname {
            gl::UNPACK_FLIP_Y_WEBGL => ps.unpack_flip_y = bool_param,
            gl::UNPACK_PREMULTIPLY_ALPHA_WEBGL => ps.unpack_premultiply_alpha = bool_param,
            gl::UNPACK_COLORSPACE_CONVERSION_WEBGL => {
                let u = int_param as u32;
                if matches!(u, gl::NONE | gl::BROWSER_DEFAULT_WEBGL) { ps.unpack_colorspace_conversion = u; }
                else { ctx.record_error(gl::INVALID_ENUM); }
            }
            gl::UNPACK_ALIGNMENT => if matches!(int_param, 1 | 2 | 4 | 8) { ps.unpack_alignment = int_param as u32; } else { ctx.record_error(gl::INVALID_VALUE); },
            gl::PACK_ALIGNMENT => if matches!(int_param, 1 | 2 | 4 | 8) { ps.pack_alignment = int_param as u32; } else { ctx.record_error(gl::INVALID_VALUE); },
            gl::UNPACK_ROW_LENGTH if ctx.is_webgl2 => if int_param < 0 { ctx.record_error(gl::INVALID_VALUE); } else { ps.unpack_row_length = int_param as u32; },
            gl::UNPACK_IMAGE_HEIGHT if ctx.is_webgl2 => if int_param < 0 { ctx.record_error(gl::INVALID_VALUE); } else { ps.unpack_image_height = int_param as u32; },
            gl::UNPACK_SKIP_PIXELS if ctx.is_webgl2 => if int_param < 0 { ctx.record_error(gl::INVALID_VALUE); } else { ps.unpack_skip_pixels = int_param as u32; },
            gl::UNPACK_SKIP_ROWS if ctx.is_webgl2 => if int_param < 0 { ctx.record_error(gl::INVALID_VALUE); } else { ps.unpack_skip_rows = int_param as u32; },
            gl::UNPACK_SKIP_IMAGES if ctx.is_webgl2 => if int_param < 0 { ctx.record_error(gl::INVALID_VALUE); } else { ps.unpack_skip_images = int_param as u32; },
            gl::PACK_ROW_LENGTH if ctx.is_webgl2 => if int_param < 0 { ctx.record_error(gl::INVALID_VALUE); } else { ps.pack_row_length = int_param as u32; },
            gl::PACK_SKIP_PIXELS if ctx.is_webgl2 => if int_param < 0 { ctx.record_error(gl::INVALID_VALUE); } else { ps.pack_skip_pixels = int_param as u32; },
            gl::PACK_SKIP_ROWS if ctx.is_webgl2 => if int_param < 0 { ctx.record_error(gl::INVALID_VALUE); } else { ps.pack_skip_rows = int_param as u32; },
            _ => ctx.record_error(gl::INVALID_ENUM),
        }
        Ok(JsValue::UNDEFINED)
    })
}
