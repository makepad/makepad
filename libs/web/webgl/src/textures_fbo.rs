//! WebGL 1 & WebGL 2 texture lifecycle, texImage2D/3D, texSubImage2D/3D, and CORS taint checks.

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};
use makepad_web_types::{
    GpuCommand, GpuDepthStencilAttachment, GpuError, GpuLoadOp, GpuRenderTarget, GpuStoreOp,
    GpuTexDataLayout, GpuTextureAspect, GpuTextureDesc, GpuTextureDimension, GpuTextureFormat,
    GpuTextureId, GpuTextureWriteDst,
};

use crate::image_source::{external_image, HostSurfaceImage, ImageSource};
use crate::constants as gl;
use crate::state::{FboAttachment, GlTexture, WebGlContext, MAX_TEXTURE_UNITS};
use crate::tex_upload::{prepare_surface, prepare_upload, upload_format, SurfaceUpload, Upload, UploadError};
use crate::texture_images::{EmptyImage, TextureImage};
use crate::texture_ops::{cube_face_layer, fill_initial, initial_texel, texture_usage_for};
use crate::{
    arg, throw_security_error, update_ctx, with_ctx_mut,
    ResKind,
};

pub(crate) fn gl_create_texture(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    crate::create_resource(cx, this, ResKind::Texture, |ctx, id, obj| {
        ctx.textures.insert(id, GlTexture::new(obj));
    })
}

pub(crate) fn gl_delete_texture(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    crate::delete_resource(cx, this, args, ResKind::Texture, |ctx, id| {
        if ctx.textures.get(&id).is_some_and(|r| r.deleted) { return; }
        ctx.flush_if_pass_uses_images(id);
        ctx.detach_bound_fbo_resource(|a| matches!(a, FboAttachment::Texture { tex_id, .. } if tex_id == id));
        let attached = ctx.has_fbo_attachment(|a| matches!(a, FboAttachment::Texture { tex_id, .. } if tex_id == id));
        if let Some(tex) = ctx.textures.get_mut(&id) {
            tex.deleted = true;
            if !attached {
                tex.release_images(ctx.device.as_mut());
            }
        }
        for u in &mut ctx.texture_units {
            if u.tex_2d == Some(id) { u.tex_2d = None; }
            if u.tex_cube == Some(id) { u.tex_cube = None; }
            if u.tex_3d == Some(id) { u.tex_3d = None; }
            if u.tex_2d_array == Some(id) { u.tex_2d_array = None; }
        }
    })
}

pub(crate) fn gl_is_texture(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    crate::is_resource(cx, this, args, ResKind::Texture, |ctx, id| {
        ctx.textures.get(&id).is_some_and(|t| !t.deleted && t.target.is_some())
    })
}

pub(crate) fn gl_active_texture(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let unit = cx.to_uint32(arg(args, 0))?;
    update_ctx(cx, this, |ctx| {
        if unit < gl::TEXTURE0 || (unit - gl::TEXTURE0) as usize >= MAX_TEXTURE_UNITS {
            ctx.record_error(gl::INVALID_ENUM);
        } else {
            ctx.active_texture_unit = (unit - gl::TEXTURE0) as usize;
        }
    })
}

pub(crate) fn gl_bind_texture(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let val = arg(args, 1);
    crate::with_binding(cx, this, ResKind::Texture, val, |ctx, handle| {
        let unit = &mut ctx.texture_units[ctx.active_texture_unit];
        let slot = match target {
            gl::TEXTURE_2D => &mut unit.tex_2d,
            gl::TEXTURE_CUBE_MAP => &mut unit.tex_cube,
            gl::TEXTURE_3D if ctx.is_webgl2 => &mut unit.tex_3d,
            gl::TEXTURE_2D_ARRAY if ctx.is_webgl2 => &mut unit.tex_2d_array,
            _ => return Err(gl::INVALID_ENUM),
        };
        if let Some(id) = handle {
            let tex = ctx.textures.get_mut(&id).filter(|t| !t.deleted).ok_or(gl::INVALID_OPERATION)?;
            if *tex.target.get_or_insert(target) != target { return Err(gl::INVALID_OPERATION); }
        }
        *slot = handle;
        Ok(())
    })
}

/// A `tex(Sub)Image` rectangle of a defined level: INVALID_OPERATION for an undefined level,
/// INVALID_VALUE for one past the level's size (`layers` counts the depth of a 3D level, the
/// layers of an array).
fn sub_rect_ok(t: &GlTexture, level: u32, face: u32, off: [i32; 3], size: [u32; 3], is_3d: bool) -> Result<(), u32> {
    let dims = if let Some(empty) = t.empty_images.get(&(level, face)) {
        [empty.size[0], empty.size[1], 1]
    } else {
        let image = t.image(level, face).ok_or(gl::INVALID_OPERATION)?;
        [image.width, image.height, if is_3d { (t.depth_or_layers >> level).max(1) } else { t.depth_or_layers }]
    };
    let fits = (0..3).all(|i| u64::from(off[i] as u32) + u64::from(size[i]) <= u64::from(dims[i]));
    if fits { Ok(()) } else { Err(gl::INVALID_VALUE) }
}

/// Initializes depth/stencil subresources to WebGL's default `(depth = 1.0, stencil = 0)`
/// when `texImage2D`/`texImage3D` allocates or clears with `null` data.
pub(crate) fn clear_depth_stencil_level(
    ctx: &mut WebGlContext,
    texture: GpuTextureId,
    format: GpuTextureFormat,
    mip_level: u32,
    layer_start: u32,
    layer_count: u32,
) -> Result<(), GpuError> {
    if !format.is_depth_stencil() { return Ok(()); }
    for array_layer in layer_start..layer_start + layer_count {
        ctx.device.submit(&[GpuCommand::RenderPass {
            color_attachments: Vec::new(),
            depth_stencil_attachment: Some(GpuDepthStencilAttachment {
                target: GpuRenderTarget::Texture { texture, mip_level, array_layer },
                depth_load_op: format.has_depth().then_some(GpuLoadOp::Clear(1.0)),
                depth_store_op: format.has_depth().then_some(GpuStoreOp::Store),
                depth_read_only: false,
                stencil_load_op: format.has_stencil().then_some(GpuLoadOp::Clear(0)),
                stencil_store_op: format.has_stencil().then_some(GpuStoreOp::Store),
                stencil_read_only: false,
            }),
            commands: Vec::new(),
            label: Some("webgl-tex-ds-init".to_string()),
        }])?;
    }
    Ok(())
}

pub(crate) fn flush_tex_level_init(ctx: &mut WebGlContext, tex_id: u64, level: u32, layer: u32) {
    let Some(t) = ctx.textures.get_mut(&tex_id) else { return; };
    let before = t.uninit_ds.len();
    t.uninit_ds.retain(|&p| p != (level, layer));
    if t.uninit_ds.len() == before { return; }
    let Some(i) = t.image(level, layer) else { return };
    let _ = clear_depth_stencil_level(ctx, i.id, i.format, i.mip, i.layer, 1);
}

pub(crate) fn flush_tex_init(ctx: &mut WebGlContext, tex_id: u64) {
    let Some(t) = ctx.textures.get_mut(&tex_id) else { return; };
    if t.uninit_ds.is_empty() { return; }
    let pending = std::mem::take(&mut t.uninit_ds);
    for (level, layer) in pending {
        if let Some(i) = ctx.textures[&tex_id].image(level, layer) { let _ = clear_depth_stencil_level(ctx, i.id, i.format, i.mip, i.layer, 1); }
    }
}

/// Writes zeros over `size` texels of `dst` (a colour format; depth and stencil levels keep
/// their storage's contents).
fn zero_level(ctx: &mut WebGlContext, format: GpuTextureFormat, dst: GpuTextureWriteDst, size: [u32; 3]) -> Result<(), GpuError> {
    let Some(bpp) = format.bytes_per_pixel().filter(|_| !format.has_depth() && !format.has_stencil()) else { return Ok(()) };
    let [w, h, d] = size;
    let layout = GpuTexDataLayout {
        offset: 0, bytes_per_row: Some(w * bpp), rows_per_image: Some(h),
        width: w, height: h, depth_or_array_layers: d, flip_y: false, premultiply_alpha: false,
    };
    ctx.device.write_texture(dst, &vec![0; w as usize * h as usize * d as usize * bpp as usize], layout)
}

// A bound unpack buffer selects the offset overload. Reject image objects before resolving
// their pixels (or tainting the canvas for an upload that cannot proceed).
fn upload_image(
    cx: &mut JsContext<'_>, this: JsValue, source: JsValue, surface: bool,
) -> JsResult<Result<Option<ImageSource>, ()>> {
    if source.is_nullish() || source.is_number() || cx.vm.as_bytes_view(source).is_some() {
        return Ok(Ok(None));
    }
    let use_image = with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(false); }
        if ctx.pixel_unpack_buffer.is_some() {
            ctx.record_error(gl::INVALID_OPERATION);
            return Ok(false);
        }
        Ok(true)
    })?;
    if use_image { external_image(cx, this, source, surface) } else { Ok(Err(())) }
}

/// The short 2D overloads take dimensions from the source. All other overloads
/// convert the dimensions and optional source offset before resolving the image.
pub(crate) fn gl_tex_image<const VOLUME: bool, const SUB: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let implicit_size = !VOLUME && args.len() == if SUB { 7 } else { 6 };
    if !VOLUME && !implicit_size && args.len() < 9 {
        return Err(cx.vm.type_error("Invalid texture upload argument count"));
    }
    let mut args = args.iter().copied();
    let mut next = || args.next().unwrap_or(JsValue::UNDEFINED);
    let target = cx.to_uint32(next())?;
    let level = cx.to_int32(next())?;
    let internal = if SUB { None } else { Some(cx.to_uint32(next())?) };
    let mut origin = [0; 3];
    let axes = if VOLUME { 3 } else { 2 };
    if SUB {
        for v in &mut origin[..axes] { *v = cx.to_int32(next())?; }
    }
    let mut size = [1; 3];
    if !implicit_size {
        for v in &mut size[..axes] { *v = cx.to_int32(next())?; }
    }
    let border = if SUB || implicit_size { 0 } else { cx.to_int32(next())? };
    let format = cx.to_uint32(next())?;
    let ty = cx.to_uint32(next())?;
    let mut source = next();
    let offset = next();
    let src_offset = if offset.is_undefined() {
        0
    } else {
        let n = cx.to_number(offset)?;
        if !n.is_finite() || n < 0.0 {
            return with_ctx_mut(cx, this, |_, ctx| {
                ctx.record_error(gl::INVALID_VALUE);
                Ok(JsValue::UNDEFINED)
            });
        }
        n as usize
    };
    if !implicit_size { source = crate::buffers_draw::snapshot_shared(cx, source)?; }
    let Ok(mut image) = upload_image(cx, this, source, true)? else { return Ok(JsValue::UNDEFINED); };
    if implicit_size {
        let Some(img) = &image else { return Err(cx.vm.type_error("Expected a TexImageSource")); };
        let (w, h) = img.size();
        size = [w.min(i32::MAX as u32) as i32, h.min(i32::MAX as u32) as i32, 1];
    } else if !VOLUME && image.is_none() && !source.is_nullish() && cx.vm.as_bytes_view(source).is_none()
        && !with_ctx_mut(cx, this, |_, ctx| Ok(ctx.is_webgl2))?
    {
        return Err(cx.vm.type_error("Expected an ArrayBufferView"));
    }

    let request = ImageUpload { target, level, origin, size, border, internal, format, ty, source, src_offset, volume: VOLUME };
    loop {
        // Cross-origin uploads throw without tainting the context. Check the
        // origin again if a pinned surface has to be resolved to CPU pixels.
        if image.as_ref().is_some_and(|img| !img.origin_clean()) {
            let message = if VOLUME {
                "Failed to execute 'texImage3D': Cross-origin image data may not be loaded."
            } else {
                "Failed to execute 'texImage2D' on WebGLRenderingContext: The image element contains cross-origin data, and may not be loaded."
            };
            return Err(throw_security_error(cx, message));
        }
        let outcome = with_ctx_mut(cx, this, |vm, ctx| {
            if ctx.is_lost() { return Ok(Outcome::Done); }
            match request.write(vm, ctx, image) {
                Ok(outcome) => Ok(outcome),
                Err(error) => {
                    error.record(ctx);
                    Ok(Outcome::Done)
                }
            }
        })?;
        if let Outcome::Done = outcome { break; }
        let Ok(pixels) = upload_image(cx, this, source, false)? else { break; };
        image = pixels;
    }
    Ok(JsValue::UNDEFINED)
}

struct ImageUpload {
    target: u32,
    level: i32,
    origin: [i32; 3],
    size: [i32; 3],
    border: i32,
    /// Only a new definition supplies an internal format.
    internal: Option<u32>,
    format: u32,
    ty: u32,
    source: JsValue,
    src_offset: usize,
    /// Both 3D textures and 2D arrays use the volume unpack rules.
    volume: bool,
}

enum Outcome { Done, NeedsPixels }

enum Prepared<'a> {
    Surface(HostSurfaceImage, SurfaceUpload),
    Pixels(Upload<'a>),
}

impl ImageUpload {
    fn write(&self, vm: &Vm, ctx: &mut WebGlContext, image: Option<ImageSource>) -> Result<Outcome, UploadError> {
        let target = self.target;
        let cube = cube_face_layer(target);
        // Array and volume calls check target before dimensions. The planar calls check it after.
        if self.volume && !matches!(target, gl::TEXTURE_3D | gl::TEXTURE_2D_ARRAY) {
            return Err(gl::INVALID_ENUM.into());
        }
        if self.level < 0 || self.border != 0 || self.origin.iter().chain(&self.size).any(|&v| v < 0) {
            return Err(gl::INVALID_VALUE.into());
        }
        if !self.volume && target != gl::TEXTURE_2D && cube.is_none() {
            return Err(gl::INVALID_ENUM.into());
        }
        let id = ctx.bound_texture_for_target(target)
            .map_err(|code| if self.volume { gl::INVALID_OPERATION } else { code })?;
        let level = self.level as u32;
        let face = cube.unwrap_or(0);
        let texture = &ctx.textures[&id];
        let format = upload_format(ctx, texture, level, face, self.internal, self.format, self.ty)?;
        let sub = self.internal.is_none();
        let size = self.size.map(|v| v as u32);
        let [w, h, d] = size;
        if !self.volume && !ctx.is_webgl2 && format.has_depth()
            && (cube.is_some() || level != 0 || sub || !self.source.is_nullish())
        {
            return Err(gl::INVALID_OPERATION.into());
        }
        if !self.volume && !sub && ((cube.is_some() && w != h)
            || (!ctx.is_webgl2 && level > 0 && ((w != 0 && !w.is_power_of_two()) || (h != 0 && !h.is_power_of_two()))))
        {
            return Err(gl::INVALID_VALUE.into());
        }
        let is_3d = target == gl::TEXTURE_3D;
        let limit = if is_3d { ctx.limits.max_texture_dim_3d } else { ctx.limits.max_texture_dim_2d };
        if level >= u32::BITS - limit.leading_zeros() || w > limit >> level || h > limit >> level
            || (self.volume && d > if is_3d { limit >> level } else { ctx.limits.max_texture_array_layers })
        {
            return Err(gl::INVALID_VALUE.into());
        }
        if sub {
            sub_rect_ok(texture, level, face, self.origin, size, is_3d)?;
        } else if texture.immutable {
            return Err(gl::INVALID_OPERATION.into());
        }

        let prepared = match image {
            Some(ImageSource::Surface(surface)) => {
                let Some(upload) = prepare_surface(ctx, &surface, self.format, self.ty, size, self.volume, format)? else {
                    return Ok(Outcome::NeedsPixels);
                };
                Some(Prepared::Surface(surface, upload))
            }
            other => {
                let pixels = if let Some(ImageSource::Pixels(img)) = other { Some(img) } else { None };
                match prepare_upload(
                    vm, ctx, self.source, self.src_offset, pixels, self.format, self.ty, size, self.volume, format,
                )? {
                    Some(upload) => Some(Prepared::Pixels(upload)),
                    None if sub && self.source.is_nullish() => return Err(gl::INVALID_VALUE.into()),
                    None => None,
                }
            }
        };

        if sub { return self.store(ctx, id, level, face, format, prepared); }
        // A surface the device cannot copy defines nothing either: its pixels start over.
        let stored = ctx.redefine_images(id, |ctx| match self.store(ctx, id, level, face, format, prepared) {
            Ok(Outcome::Done) => Ok(()),
            Ok(Outcome::NeedsPixels) => Err(None),
            Err(error) => Err(Some(error)),
        });
        match stored {
            Ok(()) => {}
            Err(None) => return Ok(Outcome::NeedsPixels),
            Err(Some(error)) => return Err(error),
        }
        if !self.volume && !ctx.is_webgl2 {
            let types = &mut ctx.textures.get_mut(&id).unwrap().upload_types;
            if self.ty == gl::UNSIGNED_BYTE && !size.contains(&0) { types.remove(&(level, face)); }
            else { types.insert((level, face), self.ty); }
        }
        Ok(Outcome::Done)
    }

    /// Gives the level its storage and texels.
    fn store(&self, ctx: &mut WebGlContext, id: u64, level: u32, face: u32, format: GpuTextureFormat,
        prepared: Option<Prepared>) -> Result<Outcome, UploadError>
    {
        let is_3d = self.target == gl::TEXTURE_3D;
        let sub = self.internal.is_none();
        let size = self.size.map(|v| v as u32);
        let [w, h, d] = size;
        let mut origin = self.origin.map(|v| v as u32);
        let (texture, mip_level, fresh) = if self.volume {
            let Some((gpu, fresh)) = self.volume_storage(ctx, id, level, size, format)? else {
                return Ok(Outcome::Done);
            };
            (gpu, level, fresh)
        } else {
            let Some((image, fresh)) = self.planar_storage(ctx, id, level, face, [w, h], format)? else {
                return Ok(Outcome::Done);
            };
            origin[2] = image.layer;
            (image.id, image.mip, fresh)
        };
        if size.contains(&0) { return Ok(Outcome::Done); }
        let dst = GpuTextureWriteDst { texture, mip_level, origin, aspect: GpuTextureAspect::All };
        let Some(prepared) = prepared else {
            // A null definition resets the level to zeros. Fresh storage already contains them.
            if let Some(internal) = self.internal {
                if format.is_depth_stencil() && !self.volume {
                    let pending = &mut ctx.textures.get_mut(&id).unwrap().uninit_ds;
                    if !pending.contains(&(level, face)) { pending.push((level, face)); }
                } else if format.is_depth_stencil() && !is_3d {
                    clear_depth_stencil_level(ctx, texture, format, level, 0, d)?;
                } else if let Some(pixel) = initial_texel(format, internal) {
                    fill_initial(ctx, texture, &pixel, mip_level, origin[2], size)?;
                } else if !fresh {
                    zero_level(ctx, format, dst, size)?;
                }
            }
            return Ok(Outcome::Done);
        };

        if sub {
            let pending = &ctx.textures[&id].uninit_ds;
            let needs_clear = if self.volume { !pending.is_empty() } else { pending.contains(&(level, face)) };
            if needs_clear { flush_tex_init(ctx, id); }
        }
        match prepared {
            Prepared::Surface(surface, upload) => {
                match ctx.device.upload_video_texture(upload.desc(&surface, dst, [w, h])) {
                    Err(GpuError::Unsupported(_)) => return Ok(Outcome::NeedsPixels),
                    result => result?,
                }
            }
            Prepared::Pixels(upload) => ctx.device.write_texture(dst, &upload.data, upload.layout)?,
        }
        if !sub {
            let pending = &mut ctx.textures.get_mut(&id).unwrap().uninit_ds;
            pending.retain(|&(lv, layer)| lv != level || (!self.volume && layer != face));
        }
        Ok(Outcome::Done)
    }

    fn planar_storage(
        &self, ctx: &mut WebGlContext, id: u64, level: u32, face: u32, size: [u32; 2], format: GpuTextureFormat,
    ) -> Result<Option<(TextureImage, bool)>, GpuError> {
        let Some(internal) = self.internal else {
            let image = ctx.textures[&id].image(level, face);
            ctx.flush_if_pass_uses_texture(image.map(|i| i.id));
            return Ok(image.map(|i| (i, false)));
        };
        if size.contains(&0) {
            let t = ctx.textures.get_mut(&id).unwrap();
            t.define_empty(level, face, EmptyImage { size, format, internal });
            return Ok(None);
        }
        let usage = texture_usage_for(ctx, format);
        let t = ctx.textures.get_mut(&id).unwrap();
        Ok(Some(t.define_image(ctx.device.as_mut(), level, face, size[0], size[1], format, internal, usage)?))
    }

    fn volume_storage(
        &self, ctx: &mut WebGlContext, id: u64, level: u32, size: [u32; 3], format: GpuTextureFormat,
    ) -> Result<Option<(GpuTextureId, bool)>, GpuError> {
        ctx.flush_if_pass_uses_texture(ctx.textures[&id].gpu_id);
        let t = &ctx.textures[&id];
        let Some(internal) = self.internal else { return Ok(t.gpu_id.map(|gpu| (gpu, false))); };
        let [w, h, d] = size;
        let realloc = !size.contains(&0)
            && (t.gpu_id.is_none() || (level == 0 && (t.width, t.height, t.depth_or_layers, t.format) != (w, h, d, format)));
        if realloc {
            // Infer the level-0 size. Array layers do not shrink.
            let is_3d = self.target == gl::TEXTURE_3D;
            let (width, height, depth) = (w << level, h << level, if is_3d { d << level } else { d });
            let largest = width.max(height).max(if is_3d { depth } else { 1 });
            let mip_level_count = (u32::BITS - largest.leading_zeros()).max(level + 1);
            let desc = GpuTextureDesc {
                width, height, depth_or_array_layers: depth, mip_level_count, sample_count: 1,
                dimension: if is_3d { GpuTextureDimension::D3 } else { GpuTextureDimension::D2 },
                format, usage: texture_usage_for(ctx, format), is_cubemap: false, is_array: !is_3d, label: None,
            };
            let gpu = ctx.device.create_texture(desc)?;
            let t = ctx.textures.get_mut(&id).unwrap();
            t.set_storage(gpu, format, internal, [width, height, depth], mip_level_count);
        }
        let t = ctx.textures.get_mut(&id).unwrap();
        let Some(gpu) = t.gpu_id else { return Ok(None); };
        if level == 0 && !realloc { t.gl_internal_format = internal; }
        t.define(level, 0);
        Ok(Some((gpu, realloc)))
    }
}
