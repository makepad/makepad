//! WebGL texture format tables, texStorage, compressedTex, copyTex, generateMipmap, texParameter, and pixelStorei.

use std::collections::HashSet;

use makepad_js::error::JsResult;
use makepad_js::object::TypedArrayKind;
use makepad_js::{JsContext, JsValue};
use makepad_web_types::{
    GpuCompareFunction, GpuError, GpuTexDataLayout, GpuTextureAspect, GpuTextureDesc,
    GpuTextureDimension, GpuTextureFormat, GpuTextureUsage, GpuTextureWriteDst,
};

use crate::compressed_texture;
use crate::constants as gl;
use crate::scalar::components;
use crate::params_ext::STENCIL_TEXTURING;
use crate::resources::{GlEnum, Sampling};
use crate::state::WebGlContext;
use crate::{arg, update_ctx, with_active_ctx, ResKind};

pub(crate) struct SizedFormat {
    pub gpu: GpuTextureFormat,
    pub client: u32,
    pub types: &'static [u32],
}

// OpenGL ES 3.0 table 3.2. The internal format fixes both the backing
// texture and the legal client format and types for an upload.
pub(crate) fn sized_format(internal: u32) -> Option<SizedFormat> {
    use gl::*;
    use GpuTextureFormat::*;
    let (gpu, client, types): (GpuTextureFormat, u32, &[u32]) = match internal {
        R8 => (R8Unorm, RED, &[UNSIGNED_BYTE]),
        R8_SNORM => (R8Snorm, RED, &[BYTE]),
        R16F => (R16Float, RED, &[HALF_FLOAT, FLOAT]),
        R32F => (R32Float, RED, &[FLOAT]),
        R8UI => (R8Uint, RED_INTEGER, &[UNSIGNED_BYTE]),
        R8I => (R8Sint, RED_INTEGER, &[BYTE]),
        R16UI => (R16Uint, RED_INTEGER, &[UNSIGNED_SHORT]),
        R16I => (R16Sint, RED_INTEGER, &[SHORT]),
        R32UI => (R32Uint, RED_INTEGER, &[UNSIGNED_INT]),
        R32I => (R32Sint, RED_INTEGER, &[INT]),
        RG8 => (Rg8Unorm, RG, &[UNSIGNED_BYTE]),
        RG8_SNORM => (Rg8Snorm, RG, &[BYTE]),
        RG16F => (Rg16Float, RG, &[HALF_FLOAT, FLOAT]),
        RG32F => (Rg32Float, RG, &[FLOAT]),
        RG8UI => (Rg8Uint, RG_INTEGER, &[UNSIGNED_BYTE]),
        RG8I => (Rg8Sint, RG_INTEGER, &[BYTE]),
        RG16UI => (Rg16Uint, RG_INTEGER, &[UNSIGNED_SHORT]),
        RG16I => (Rg16Sint, RG_INTEGER, &[SHORT]),
        RG32UI => (Rg32Uint, RG_INTEGER, &[UNSIGNED_INT]),
        RG32I => (Rg32Sint, RG_INTEGER, &[INT]),
        RGB8 => (Rgba8Unorm, RGB, &[UNSIGNED_BYTE]),
        SRGB8 => (Rgba8UnormSrgb, RGB, &[UNSIGNED_BYTE]),
        RGB565 => (Rgba8Unorm, RGB, &[UNSIGNED_BYTE, UNSIGNED_SHORT_5_6_5]),
        RGB8_SNORM => (Rgba8Snorm, RGB, &[BYTE]),
        RGB16F => (Rgba16Float, RGB, &[HALF_FLOAT, FLOAT]),
        RGB32F => (Rgba32Float, RGB, &[FLOAT]),
        R11F_G11F_B10F => (Rg11b10Ufloat, RGB, &[UNSIGNED_INT_10F_11F_11F_REV, HALF_FLOAT, FLOAT]),
        RGB9_E5 => (Rgb9e5Ufloat, RGB, &[UNSIGNED_INT_5_9_9_9_REV, HALF_FLOAT, FLOAT]),
        RGB8UI => (Rgba8Uint, RGB_INTEGER, &[UNSIGNED_BYTE]),
        RGB8I => (Rgba8Sint, RGB_INTEGER, &[BYTE]),
        RGB16UI => (Rgba16Uint, RGB_INTEGER, &[UNSIGNED_SHORT]),
        RGB16I => (Rgba16Sint, RGB_INTEGER, &[SHORT]),
        RGB32UI => (Rgba32Uint, RGB_INTEGER, &[UNSIGNED_INT]),
        RGB32I => (Rgba32Sint, RGB_INTEGER, &[INT]),
        RGBA8 => (Rgba8Unorm, RGBA, &[UNSIGNED_BYTE]),
        SRGB8_ALPHA8 => (Rgba8UnormSrgb, RGBA, &[UNSIGNED_BYTE]),
        RGBA4 => (Rgba8Unorm, RGBA, &[UNSIGNED_BYTE, UNSIGNED_SHORT_4_4_4_4]),
        RGB5_A1 => (Rgba8Unorm, RGBA, &[UNSIGNED_BYTE, UNSIGNED_SHORT_5_5_5_1, UNSIGNED_INT_2_10_10_10_REV]),
        RGB10_A2 => (Rgb10a2Unorm, RGBA, &[UNSIGNED_INT_2_10_10_10_REV]),
        RGBA8_SNORM => (Rgba8Snorm, RGBA, &[BYTE]),
        RGBA16F => (Rgba16Float, RGBA, &[HALF_FLOAT, FLOAT]),
        RGBA32F => (Rgba32Float, RGBA, &[FLOAT]),
        RGBA8UI => (Rgba8Uint, RGBA_INTEGER, &[UNSIGNED_BYTE]),
        RGBA8I => (Rgba8Sint, RGBA_INTEGER, &[BYTE]),
        RGBA16UI => (Rgba16Uint, RGBA_INTEGER, &[UNSIGNED_SHORT]),
        RGBA16I => (Rgba16Sint, RGBA_INTEGER, &[SHORT]),
        RGBA32UI => (Rgba32Uint, RGBA_INTEGER, &[UNSIGNED_INT]),
        RGBA32I => (Rgba32Sint, RGBA_INTEGER, &[INT]),
        RGB10_A2UI => (Rgb10a2Uint, RGBA_INTEGER, &[UNSIGNED_INT_2_10_10_10_REV]),
        DEPTH_COMPONENT16 => (Depth16Unorm, DEPTH_COMPONENT, &[UNSIGNED_SHORT, UNSIGNED_INT]),
        DEPTH_COMPONENT24 => (Depth24Plus, DEPTH_COMPONENT, &[UNSIGNED_INT]),
        DEPTH_COMPONENT32F => (Depth32Float, DEPTH_COMPONENT, &[FLOAT]),
        DEPTH24_STENCIL8 => (Depth24PlusStencil8, DEPTH_STENCIL, &[UNSIGNED_INT_24_8]),
        DEPTH32F_STENCIL8 => (Depth32FloatStencil8, DEPTH_STENCIL, &[FLOAT_32_UNSIGNED_INT_24_8_REV]),
        _ => return None,
    };
    Some(SizedFormat { gpu, client, types })
}

pub(crate) fn gl_to_gpu_texture_format(internalformat: u32, ty: u32) -> Option<GpuTextureFormat> {
    use GpuTextureFormat::*;
    match internalformat {
        gl::SRGB | gl::SRGB_ALPHA => Some(Rgba8UnormSrgb),
        gl::DEPTH_STENCIL => Some(Depth24PlusStencil8),
        gl::STENCIL_INDEX8 => Some(Stencil8),
        gl::DEPTH_COMPONENT => Some(match ty { gl::UNSIGNED_SHORT => Depth16Unorm, gl::FLOAT => Depth32Float, _ => Depth24Plus }),
        gl::RED => Some(match ty { gl::FLOAT => R32Float, gl::HALF_FLOAT | gl::HALF_FLOAT_OES => R16Float, _ => R8Unorm }),
        gl::RG => Some(match ty { gl::FLOAT => Rg32Float, gl::HALF_FLOAT | gl::HALF_FLOAT_OES => Rg16Float, _ => Rg8Unorm }),
        gl::RGBA | gl::RGB | gl::LUMINANCE | gl::LUMINANCE_ALPHA | gl::ALPHA => {
            Some(match ty { gl::FLOAT => Rgba32Float, gl::HALF_FLOAT | gl::HALF_FLOAT_OES => Rgba16Float, _ => Rgba8Unorm })
        }
        _ => sized_format(internalformat).map(|f| f.gpu),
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

/// Byte width of a validated client pixel for upload or readback.
pub(crate) fn client_pixel_bytes(format: u32, ty: u32) -> u32 {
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

/// A DataView matches no type. Only uploads accept Float16Array for a half
/// float and Uint32Array for packed depth/stencil.
pub(crate) fn pixel_view_matches<const UPLOAD: bool>(kind: TypedArrayKind, ty: u32) -> bool {
    use TypedArrayKind::*;
    match ty {
        gl::UNSIGNED_BYTE => matches!(kind, Uint8 | Uint8Clamped),
        gl::BYTE => kind == Int8,
        gl::HALF_FLOAT | gl::HALF_FLOAT_OES => kind == Uint16 || (UPLOAD && kind == Float16),
        gl::UNSIGNED_SHORT | gl::UNSIGNED_SHORT_5_6_5 | gl::UNSIGNED_SHORT_4_4_4_4 | gl::UNSIGNED_SHORT_5_5_5_1 => kind == Uint16,
        gl::SHORT => kind == Int16,
        gl::UNSIGNED_INT | gl::UNSIGNED_INT_2_10_10_10_REV | gl::UNSIGNED_INT_10F_11F_11F_REV
            | gl::UNSIGNED_INT_5_9_9_9_REV => kind == Uint32,
        gl::UNSIGNED_INT_24_8 if UPLOAD => kind == Uint32,
        gl::INT => kind == Int32,
        gl::FLOAT => kind == Float32,
        _ => false,
    }
}

pub(crate) fn is_rgb_no_alpha(internal: u32) -> bool {
    matches!(internal, gl::RGB | gl::LUMINANCE)
        || sized_format(internal).is_some_and(|f| matches!(f.client, gl::RGB | gl::RGB_INTEGER))
}

/// The texel an image without data starts with, unless that is all zeros.
pub(crate) fn initial_texel(fmt: GpuTextureFormat, internal: u32) -> Option<Vec<u8>> {
    if let Some(f) = compressed_texture::format(internal) {
        let texel = f.zero_texel();
        return texel.iter().any(|&b| b != 0).then(|| texel[..fmt.bytes_per_pixel().unwrap() as usize].to_vec());
    }
    if !is_rgb_no_alpha(internal) { return None; }
    use GpuTextureFormat::*;
    let texel: &[u8] = match fmt {
        Rgba8Unorm | Rgba8UnormSrgb => &[0, 0, 0, 255],
        Rgba8Snorm => &[0, 0, 0, 127],
        Rgba8Uint | Rgba8Sint => &[0, 0, 0, 1],
        Rgba16Uint | Rgba16Sint => &[0, 0, 0, 0, 0, 0, 1, 0],
        Rgba16Float => &[0, 0, 0, 0, 0, 0, 0x00, 0x3c],
        Rgba32Uint | Rgba32Sint => &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0],
        Rgba32Float => &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x80, 0x3f],
        _ => return None,
    };
    Some(texel.to_vec())
}

pub(crate) fn fill_initial(
    ctx: &mut crate::state::WebGlContext,
    gid: makepad_web_types::GpuTextureId,
    px: &[u8],
    mip_level: u32,
    layer: u32,
    size: [u32; 3],
) -> Result<(), GpuError> {
    let [w, h, d] = size;
    if size.contains(&0) { return Ok(()); }
    let overflow = || GpuError::OutOfMemory("texture initialization size overflow".into());
    let row = w.checked_mul(px.len() as u32).ok_or_else(overflow)?;
    let len = (row as usize).checked_mul(h as usize).and_then(|n| n.checked_mul(d as usize)).ok_or_else(overflow)?;
    let mut data = Vec::new();
    data.try_reserve_exact(len).map_err(|_| GpuError::OutOfMemory("texture initialization allocation failed".into()))?;
    for _ in 0..len / px.len() { data.extend_from_slice(px); }
    ctx.device.write_texture(
        GpuTextureWriteDst { texture: gid, mip_level, origin: [0, 0, layer], aspect: GpuTextureAspect::All },
        &data,
        GpuTexDataLayout {
            offset: 0,
            bytes_per_row: Some(row),
            rows_per_image: Some(h),
            width: w,
            height: h,
            depth_or_array_layers: d,
            flip_y: false,
            premultiply_alpha: false,
        },
    )
}

pub(crate) fn texture_usage_for(ctx: &mut crate::state::WebGlContext, fmt: GpuTextureFormat) -> GpuTextureUsage {
    let mut u = GpuTextureUsage::TEXTURE_BINDING.union(GpuTextureUsage::COPY_DST).union(GpuTextureUsage::COPY_SRC);
    // Textures can predate getExtension. Reserve attachment usage whenever
    // the device accepts the format, independently of the current GL state.
    if !fmt.is_compressed() && (fmt != GpuTextureFormat::Rgb9e5Ufloat
        || ctx.supports_pipeline(crate::pipeline_cache::PipelineProbe::SharedExponent)) {
        u = u.union(GpuTextureUsage::RENDER_ATTACHMENT);
    }
    u
}

pub(crate) fn gl_tex_storage<const VOLUME: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let levels = cx.to_int32(arg(args, 1))?;
    let internal = cx.to_uint32(arg(args, 2))?;
    let [width, height] = components::<i32, 2>(cx, args, 3)?;
    let cube = target == gl::TEXTURE_CUBE_MAP;
    let depth = if VOLUME { cx.to_int32(arg(args, 5))? } else if cube { 6 } else { 1 };
    update_ctx(cx, this, |ctx| {
        let is_3d = target == gl::TEXTURE_3D;
        let array = target == gl::TEXTURE_2D_ARRAY;
        let valid_target = if VOLUME { is_3d || array } else { cube || target == gl::TEXTURE_2D };
        if !valid_target { return ctx.record_error(gl::INVALID_ENUM); }
        if levels <= 0 || width <= 0 || height <= 0 || depth <= 0 {
            return ctx.record_error(gl::INVALID_VALUE);
        }
        let (width, height, depth) = (width as u32, height as u32, depth as u32);
        let compressed = compressed_texture::format(internal).filter(|f| ctx.enabled_extensions.contains(f.extension));
        let format = compressed.map(|f| f.storage).or_else(|| sized_format(internal).map(|f| f.gpu));
        let Some(format) = format else { return ctx.record_error(gl::INVALID_ENUM); };
        if compressed.is_some_and(|f| is_3d || !f.valid_dimensions(width, height)) {
            return ctx.record_error(gl::INVALID_OPERATION);
        }
        if is_3d && format.is_depth_stencil() { return ctx.record_error(gl::INVALID_OPERATION); }
        let limit = if is_3d { ctx.limits.max_texture_dim_3d } else { ctx.limits.max_texture_dim_2d };
        if width > limit || height > limit || (is_3d && depth > limit)
            || (array && depth > ctx.limits.max_texture_array_layers)
        {
            return ctx.record_error(gl::INVALID_VALUE);
        }
        let levels = levels as u32;
        let max_side = if is_3d { width.max(height).max(depth) } else { width.max(height) };
        if levels > u32::BITS - max_side.leading_zeros() { return ctx.record_error(gl::INVALID_OPERATION); }
        let Ok(id) = ctx.bound_texture_for_target(target) else { return ctx.record_error(gl::INVALID_OPERATION); };
        if ctx.textures[&id].immutable { return ctx.record_error(gl::INVALID_OPERATION); }
        let desc = GpuTextureDesc {
            width, height, depth_or_array_layers: depth, mip_level_count: levels, sample_count: 1,
            dimension: if is_3d { GpuTextureDimension::D3 } else { GpuTextureDimension::D2 },
            format, usage: texture_usage_for(ctx, format), is_cubemap: cube, is_array: array, label: None,
        };
        ctx.flush_if_pass_uses_images(id);
        let gpu = match ctx.device.create_texture(desc) {
            Ok(gpu) => gpu,
            Err(error) => return ctx.record_gpu_error(error),
        };
        let t = ctx.textures.get_mut(&id).unwrap();
        t.release_images(ctx.device.as_mut());
        t.set_storage(gpu, format, internal, [width, height, depth], levels);
        t.immutable = true;
        t.define_all();
        t.uninit_ds.clear();
        if format.is_depth_stencil() {
            for level in 0..levels {
                for layer in 0..depth { t.uninit_ds.push((level, layer)); }
            }
        } else if let Some(pixel) = initial_texel(format, internal) {
            for level in 0..levels {
                let layers = if is_3d { (depth >> level).max(1) } else { depth };
                let size = [(width >> level).max(1), (height >> level).max(1), layers];
                if let Err(error) = fill_initial(ctx, gpu, &pixel, level, 0, size) {
                    return ctx.record_gpu_error(error);
                }
            }
        }
    })
}

pub(crate) fn gl_generate_mipmap(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    with_active_ctx(cx, this, JsValue::UNDEFINED, |_, ctx| {
        let tex_id = ctx.bound_texture_for_target(target)?;
        let t = &ctx.textures[&tex_id];
        let base = t.base_image_level();
        let image = t.image(base, 0).ok_or(gl::INVALID_OPERATION)?;
        use crate::read_pixels::read_class;
        if !t.level_complete(base) || t.last_image_level() < base || image.format.is_depth_stencil()
            || read_class(image.format, image.internal).is_integer()
            || compressed_texture::format(image.internal).is_some()
            || (!ctx.is_webgl2 && (matches!(image.internal, gl::SRGB | gl::SRGB_ALPHA) || !image.width.is_power_of_two() || !image.height.is_power_of_two()))
            || (matches!(image.format, GpuTextureFormat::R32Float | GpuTextureFormat::Rg32Float | GpuTextureFormat::Rgba32Float)
                && !ctx.enabled_extensions.contains("OES_texture_float_linear"))
        {
            return Err(gl::INVALID_OPERATION);
        }
        ctx.flush_pending_pass();
        let usage = texture_usage_for(ctx, image.format);
        let generated = ctx.redefine_images(tex_id, |ctx| ctx.textures.get_mut(&tex_id).unwrap().generate_levels(ctx.device.as_mut(), image, usage));
        if let Err(e) = generated {
            ctx.record_gpu_error(e);
        }
        Ok(JsValue::UNDEFINED)
    })
}

enum ParameterTarget {
    Texture { webgl2: bool },
    Sampler,
}

impl Sampling {
    fn set_parameter(
        &mut self, target: ParameterTarget, pname: u32, (integer, float): (i32, f32), extensions: &HashSet<&'static str>,
    ) -> Result<(), u32> {
        let gl2 = !matches!(target, ParameterTarget::Texture { webgl2: false });
        let value = integer as u32;
        let mag = matches!(value, gl::NEAREST | gl::LINEAR);
        let min = mag || matches!(value, gl::NEAREST_MIPMAP_NEAREST | gl::LINEAR_MIPMAP_NEAREST
            | gl::NEAREST_MIPMAP_LINEAR | gl::LINEAR_MIPMAP_LINEAR);
        let wrap = matches!(value, gl::REPEAT | gl::CLAMP_TO_EDGE | gl::MIRRORED_REPEAT)
            || (value == gl::MIRROR_CLAMP_TO_EDGE_EXT && extensions.contains("EXT_texture_mirror_clamp_to_edge"));
        match pname {
            gl::TEXTURE_MIN_FILTER if min => self.min_filter = value,
            gl::TEXTURE_MAG_FILTER if mag => self.mag_filter = value,
            gl::TEXTURE_WRAP_S if wrap => self.wrap[0] = value,
            gl::TEXTURE_WRAP_T if wrap => self.wrap[1] = value,
            gl::TEXTURE_WRAP_R if gl2 && wrap => self.wrap[2] = value,
            gl::TEXTURE_MIN_LOD if gl2 => self.min_lod = float,
            gl::TEXTURE_MAX_LOD if gl2 => self.max_lod = float,
            gl::TEXTURE_COMPARE_MODE if gl2 && matches!(value, gl::NONE | gl::COMPARE_REF_TO_TEXTURE) => self.compare_mode = value,
            gl::TEXTURE_COMPARE_FUNC if gl2 => self.compare_func = GpuCompareFunction::from_gl(value).ok_or(gl::INVALID_ENUM)?,
            gl::TEXTURE_MAX_ANISOTROPY_EXT if extensions.contains("EXT_texture_filter_anisotropic") => {
                if float < 1.0 { return Err(gl::INVALID_VALUE); }
                // A NaN remains NaN on samplers and resolves to the limit on textures.
                self.max_anisotropy = match target {
                    ParameterTarget::Sampler => float.clamp(1.0, 16.0),
                    ParameterTarget::Texture { .. } => float.min(16.0),
                };
            }
            _ => return Err(gl::INVALID_ENUM),
        }
        Ok(())
    }

    fn parameter(&self, pname: u32, gl2: bool, extensions: &HashSet<&'static str>) -> Result<JsValue, u32> {
        let value = match pname {
            gl::TEXTURE_MIN_FILTER => self.min_filter,
            gl::TEXTURE_MAG_FILTER => self.mag_filter,
            gl::TEXTURE_WRAP_S => self.wrap[0],
            gl::TEXTURE_WRAP_T => self.wrap[1],
            gl::TEXTURE_WRAP_R if gl2 => self.wrap[2],
            gl::TEXTURE_MIN_LOD if gl2 => return Ok(JsValue::number(self.min_lod as f64)),
            gl::TEXTURE_MAX_LOD if gl2 => return Ok(JsValue::number(self.max_lod as f64)),
            gl::TEXTURE_COMPARE_MODE if gl2 => self.compare_mode,
            gl::TEXTURE_COMPARE_FUNC if gl2 => self.compare_func.gl(),
            gl::TEXTURE_MAX_ANISOTROPY_EXT if extensions.contains("EXT_texture_filter_anisotropic") => {
                return Ok(JsValue::number(self.max_anisotropy as f64));
            }
            _ => return Err(gl::INVALID_ENUM),
        };
        Ok(JsValue::from_i32(value as i32))
    }
}

fn parameter_value(cx: &mut JsContext<'_>, value: JsValue, float: bool) -> JsResult<(i32, f32)> {
    if float {
        let v = cx.to_number(value)? as f32;
        Ok((v as i32, v))
    } else {
        let v = cx.to_int32(value)?;
        Ok((v, v as f32))
    }
}

pub(crate) fn gl_sampler_parameter<const FLOAT: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let pname = cx.to_uint32(arg(args, 1))?;
    let value = parameter_value(cx, arg(args, 2), FLOAT)?;
    crate::with_resource(cx, this, ResKind::Sampler, arg(args, 0), JsValue::UNDEFINED, |_, _, ctx, id| {
        let sampler = ctx.samplers.get_mut(&id).ok_or(gl::INVALID_OPERATION)?;
        sampler.sampling.set_parameter(ParameterTarget::Sampler, pname, value, &ctx.enabled_extensions)?;
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_get_sampler_parameter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pname = cx.to_uint32(arg(args, 1))?;
    crate::with_resource(cx, this, ResKind::Sampler, arg(args, 0), JsValue::NULL, |_, _, ctx, id| {
        let sampler = ctx.samplers.get(&id).ok_or(gl::INVALID_OPERATION)?;
        sampler.sampling.parameter(pname, true, &ctx.enabled_extensions)
    })
}

fn parameter_texture(ctx: &WebGlContext, target: u32) -> Result<u64, u32> {
    if !matches!(target, gl::TEXTURE_2D | gl::TEXTURE_CUBE_MAP | gl::TEXTURE_3D | gl::TEXTURE_2D_ARRAY) {
        return Err(gl::INVALID_ENUM);
    }
    ctx.bound_texture_for_target(target)
}

pub(crate) fn gl_tex_parameter<const FLOAT: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let [target, pname] = components::<u32, 2>(cx, args, 0)?;
    let (integer, float) = parameter_value(cx, arg(args, 2), FLOAT)?;
    with_active_ctx(cx, this, JsValue::UNDEFINED, |_, ctx| {
        let id = parameter_texture(ctx, target)?;
        let tex = ctx.textures.get_mut(&id).ok_or(gl::INVALID_OPERATION)?;
        let value = integer as u32;
        // A known pname outside its allowed set is INVALID_ENUM. A negative level is INVALID_VALUE.
        match pname {
            gl::TEXTURE_BASE_LEVEL | gl::TEXTURE_MAX_LEVEL if ctx.is_webgl2 && integer < 0 => return Err(gl::INVALID_VALUE),
            gl::TEXTURE_BASE_LEVEL if ctx.is_webgl2 => tex.base_level = value,
            gl::TEXTURE_MAX_LEVEL if ctx.is_webgl2 => tex.max_level = value,
            gl::DEPTH_STENCIL_TEXTURE_MODE_WEBGL if ctx.enabled_extensions.contains(STENCIL_TEXTURING)
                && matches!(value, gl::DEPTH_COMPONENT | gl::STENCIL_INDEX_WEBGL) =>
            {
                tex.stencil_mode = value == gl::STENCIL_INDEX_WEBGL;
            }
            _ => {
                let source = ParameterTarget::Texture { webgl2: ctx.is_webgl2 };
                tex.sampling.set_parameter(source, pname, (integer, float), &ctx.enabled_extensions)?;
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_get_tex_parameter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let [target, pname] = components::<u32, 2>(cx, args, 0)?;
    with_active_ctx(cx, this, JsValue::NULL, |_, ctx| {
        let tex = &ctx.textures[&parameter_texture(ctx, target)?];
        match pname {
            gl::TEXTURE_BASE_LEVEL if ctx.is_webgl2 => Ok(JsValue::from_i32(tex.base_level as i32)),
            gl::TEXTURE_MAX_LEVEL if ctx.is_webgl2 => Ok(JsValue::from_i32(tex.max_level as i32)),
            gl::TEXTURE_IMMUTABLE_FORMAT if ctx.is_webgl2 => Ok(JsValue::from_bool(tex.immutable)),
            gl::TEXTURE_IMMUTABLE_LEVELS if ctx.is_webgl2 => Ok(JsValue::from_i32(if tex.immutable { tex.mip_levels as i32 } else { 0 })),
            gl::DEPTH_STENCIL_TEXTURE_MODE_WEBGL if ctx.enabled_extensions.contains(STENCIL_TEXTURING) => {
                Ok(JsValue::from_i32(if tex.stencil_mode { gl::STENCIL_INDEX_WEBGL } else { gl::DEPTH_COMPONENT } as i32))
            }
            _ => tex.sampling.parameter(pname, ctx.is_webgl2, &ctx.enabled_extensions),
        }
    })
}

pub(crate) fn gl_pixel_storei(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pname = cx.to_uint32(arg(args, 0))?;
    let param_val = arg(args, 1);
    let bool_param = cx.vm.truthy(param_val);
    let int_param = cx.to_int32(param_val)?;
    with_active_ctx(cx, this, JsValue::UNDEFINED, |_, ctx| {
        let ps = &mut ctx.pixel_store;
        match pname {
            gl::UNPACK_FLIP_Y_WEBGL => ps.unpack_flip_y = bool_param,
            gl::UNPACK_PREMULTIPLY_ALPHA_WEBGL => ps.unpack_premultiply_alpha = bool_param,
            _ => {
                let slot = ps.numeric(pname, ctx.is_webgl2).ok_or(gl::INVALID_ENUM)?;
                match pname {
                    gl::UNPACK_ALIGNMENT | gl::PACK_ALIGNMENT if !matches!(int_param, 1 | 2 | 4 | 8) => {
                        return Err(gl::INVALID_VALUE);
                    }
                    gl::UNPACK_COLORSPACE_CONVERSION_WEBGL if !matches!(int_param as u32, gl::NONE | gl::BROWSER_DEFAULT_WEBGL) => {
                        return Err(gl::INVALID_ENUM);
                    }
                    _ if int_param < 0 => return Err(gl::INVALID_VALUE),
                    _ => *slot = int_param as u32,
                }
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}
