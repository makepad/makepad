//! Prepare a texture upload before changing its GPU storage.

use std::borrow::Cow;
use std::collections::HashSet;

use makepad_js::{vm::Vm, JsValue};
use makepad_web_types::{
    GpuError, GpuTexDataLayout, GpuTextureFormat, GpuTextureWriteDst, GpuUnpack, GpuUnpackColor, GpuUploadChannels,
    VideoTextureUploadDesc,
};

use crate::buffers_draw::slice_array_buffer_source;
use crate::constants as gl;
use crate::pixel_unpack::{
    convert_client_pixels, convert_image_pixels, gpu_texel_bytes, required_client_bytes, ClientRows, UnpackLayout,
};
use crate::state::{GlTexture, WebGlContext};
use crate::texture_ops::{client_pixel_bytes, gl_to_gpu_texture_format, pixel_view_matches, sized_format};
use crate::{DecodedImage, HostSurfaceImage};

fn validate_triple(
    webgl2: bool, extensions: &HashSet<&'static str>, internal: u32, format: u32, ty: u32,
) -> Result<(), u32> {
    use gl::*;
    let ext = |name| !webgl2 && extensions.contains(name);
    let known_format = |f| match f {
        RGBA | RGB | LUMINANCE | ALPHA | LUMINANCE_ALPHA => true,
        RED | RG | RED_INTEGER | RG_INTEGER | RGB_INTEGER | RGBA_INTEGER => webgl2,
        DEPTH_COMPONENT | DEPTH_STENCIL => webgl2 || ext("WEBGL_depth_texture"),
        SRGB | SRGB_ALPHA => ext("EXT_sRGB"),
        _ => false,
    };
    let known_type = match ty {
        UNSIGNED_BYTE | UNSIGNED_SHORT_5_6_5 | UNSIGNED_SHORT_4_4_4_4 | UNSIGNED_SHORT_5_5_5_1 => true,
        FLOAT => webgl2 || ext("OES_texture_float"),
        HALF_FLOAT_OES => ext("OES_texture_half_float"),
        UNSIGNED_SHORT | UNSIGNED_INT | UNSIGNED_INT_24_8 => webgl2 || ext("WEBGL_depth_texture"),
        BYTE | SHORT | INT | HALF_FLOAT | UNSIGNED_INT_10F_11F_11F_REV | UNSIGNED_INT_5_9_9_9_REV
            | UNSIGNED_INT_2_10_10_10_REV | FLOAT_32_UNSIGNED_INT_24_8_REV => webgl2,
        _ => false,
    };
    if !known_format(format) || !known_type { return Err(INVALID_ENUM); }
    if webgl2 {
        if let Some(spec) = sized_format(internal) {
            return if spec.client == format && spec.types.contains(&ty) { Ok(()) } else { Err(INVALID_OPERATION) };
        }
    }
    if crate::compressed_texture::format(internal).is_some_and(|f| extensions.contains(f.extension)) {
        return Err(INVALID_OPERATION);
    }
    // EXT_texture_norm16 internal formats are invalid values until enabled.
    if webgl2 && matches!(internal, 0x822a | 0x822c | 0x8054 | 0x805b | 0x8f98..=0x8f9b) {
        return Err(INVALID_VALUE);
    }
    if !known_format(internal) { return Err(INVALID_ENUM); }
    if internal != format { return Err(INVALID_OPERATION); }
    let valid = match format {
        RGB if ty == UNSIGNED_SHORT_5_6_5 => true,
        RGBA if matches!(ty, UNSIGNED_SHORT_4_4_4_4 | UNSIGNED_SHORT_5_5_5_1) => true,
        RGB | RGBA | LUMINANCE | ALPHA | LUMINANCE_ALPHA =>
            ty == UNSIGNED_BYTE || (!webgl2 && matches!(ty, FLOAT | HALF_FLOAT_OES)),
        SRGB | SRGB_ALPHA => ty == UNSIGNED_BYTE,
        DEPTH_COMPONENT => !webgl2 && matches!(ty, UNSIGNED_SHORT | UNSIGNED_INT),
        DEPTH_STENCIL => !webgl2 && ty == UNSIGNED_INT_24_8,
        _ => false,
    };
    if valid { Ok(()) } else { Err(INVALID_OPERATION) }
}

pub(crate) fn upload_format(
    ctx: &WebGlContext, texture: &GlTexture, level: u32, face: u32, internal: Option<u32>, format: u32, ty: u32,
) -> Result<GpuTextureFormat, u32> {
    let image = texture.image(level, face).map(|i| (i.internal, i.format))
        .or_else(|| texture.empty_images.get(&(level, face)).map(|i| (i.internal, i.format)));
    let gl_internal = internal.or_else(|| image.map(|i| i.0)).ok_or(gl::INVALID_OPERATION)?;
    validate_triple(ctx.is_webgl2, &ctx.enabled_extensions, gl_internal, format, ty)?;
    if !ctx.is_webgl2 && internal.is_none() && ty != texture.upload_types.get(&(level, face)).copied().unwrap_or(gl::UNSIGNED_BYTE) {
        return Err(gl::INVALID_OPERATION);
    }
    match internal {
        Some(_) => gl_to_gpu_texture_format(gl_internal, ty).ok_or(gl::INVALID_ENUM),
        None => image.map(|i| i.1).ok_or(gl::INVALID_OPERATION),
    }
}

fn unpack_layout(ctx: &WebGlContext, is_3d: bool) -> UnpackLayout {
    let ps = ctx.pixel_store;
    let mut layout = UnpackLayout {
        flip_y: ps.unpack_flip_y,
        premultiply_alpha: ps.unpack_premultiply_alpha,
        alignment: ps.unpack_alignment,
        ..Default::default()
    };
    if ctx.is_webgl2 {
        layout.row_length = ps.unpack_row_length;
        layout.skip_pixels = ps.unpack_skip_pixels;
        layout.skip_rows = ps.unpack_skip_rows;
        if is_3d {
            layout.image_height = ps.unpack_image_height;
            layout.skip_images = ps.unpack_skip_images;
        }
    }
    layout
}

/// A host-surface upload the device copies itself.
pub(crate) struct SurfaceUpload {
    source_rect: [u32; 4],
    format: GpuTextureFormat,
    channels: GpuUploadChannels,
    unpack: GpuUnpack,
}

impl SurfaceUpload {
    pub(crate) fn desc(&self, surface: &HostSurfaceImage, dst: GpuTextureWriteDst, dst_size: [u32; 2]) -> VideoTextureUploadDesc {
        VideoTextureUploadDesc {
            source: surface.lease, source_revision: surface.revision, source_rect: self.source_rect,
            origin_clean: surface.origin_clean, dst, dst_size, format: self.format, channels: self.channels,
            unpack: self.unpack,
        }
    }
}

/// The channels a client `format` keeps, for the formats a frame copies into.
fn surface_channels(format: u32) -> Option<GpuUploadChannels> {
    Some(match format {
        gl::RGBA => GpuUploadChannels::Rgba,
        gl::RGB => GpuUploadChannels::Rgb,
        gl::RG => GpuUploadChannels::Rg,
        gl::RED => GpuUploadChannels::Red,
        gl::ALPHA => GpuUploadChannels::Alpha,
        gl::LUMINANCE => GpuUploadChannels::Luminance,
        gl::LUMINANCE_ALPHA => GpuUploadChannels::LuminanceAlpha,
        _ => return None,
    })
}

/// Validates an upload of a host-surface frame as `prepare_upload` validates an image's. `Ok(None)`:
/// the device cannot copy this upload (integer, packed or depth data, a volume), and its pixels
/// must be read instead.
pub(crate) fn prepare_surface(
    ctx: &WebGlContext, surface: &HostSurfaceImage, format: u32, ty: u32, size: [u32; 3], is_3d: bool, dst: GpuTextureFormat,
) -> Result<Option<SurfaceUpload>, u32> {
    if matches!(format, gl::RED_INTEGER | gl::RG_INTEGER | gl::RGB_INTEGER | gl::RGBA_INTEGER) && ty != gl::UNSIGNED_BYTE {
        return Err(gl::INVALID_VALUE);
    }
    let [w, h, d] = size;
    let pixels = Pixels { format, ty, dst, size, unpack: unpack_layout(ctx, is_3d) };
    let (x, y) = pixels.image_origin(surface.width, surface.height)?;
    let channels = surface_channels(format).filter(|_| {
        d == 1 && w > 0 && h > 0 && !dst.is_depth_stencil()
            && matches!(ty, gl::UNSIGNED_BYTE | gl::FLOAT | gl::HALF_FLOAT | gl::HALF_FLOAT_OES)
    });
    let Some(channels) = channels else { return Ok(None) };
    let ps = &ctx.pixel_store;
    let color = match (ps.unpack_colorspace_conversion == gl::NONE, ps.unpack_display_p3) {
        (true, _) => GpuUnpackColor::None,
        (false, true) => GpuUnpackColor::DisplayP3,
        (false, false) => GpuUnpackColor::Srgb,
    };
    Ok(Some(SurfaceUpload {
        source_rect: [x, y as u32, w, h], format: dst, channels,
        unpack: GpuUnpack { flip_y: ps.unpack_flip_y, premultiply_alpha: ps.unpack_premultiply_alpha, color },
    }))
}

pub(crate) struct Upload<'a> {
    pub data: Cow<'a, [u8]>,
    pub layout: GpuTexDataLayout,
}

struct Pixels {
    format: u32,
    ty: u32,
    dst: GpuTextureFormat,
    size: [u32; 3],
    unpack: UnpackLayout,
}

impl Pixels {
    fn layout(&self, stride: u32, rows: u32, offset: u64) -> GpuTexDataLayout {
        let [width, height, depth_or_array_layers] = self.size;
        GpuTexDataLayout {
            offset, bytes_per_row: Some(stride), rows_per_image: Some(rows),
            width, height, depth_or_array_layers, flip_y: false, premultiply_alpha: false,
        }
    }

    fn packed(&self, data: Vec<u8>) -> Result<Upload<'static>, u32> {
        let [w, h, _] = self.size;
        let bytes = gpu_texel_bytes(self.dst).ok_or(gl::INVALID_ENUM)?;
        let stride = w.checked_mul(bytes).ok_or(gl::INVALID_OPERATION)?;
        Ok(Upload { data: Cow::Owned(data), layout: self.layout(stride, h, 0) })
    }

    fn rows_per_image(&self) -> u32 {
        if self.unpack.image_height == 0 { self.size[1] } else { self.unpack.image_height }
    }

    /// The top-left source pixel of the volume, if it lies within an image of this size.
    fn image_origin(&self, width: u32, height: u32) -> Result<(u32, u64), u32> {
        let [w, h, d] = self.size;
        let rows = self.rows_per_image();
        let x = self.unpack.skip_pixels;
        let y = u64::from(self.unpack.skip_rows) + u64::from(self.unpack.skip_images) * u64::from(rows);
        let last_slice_end = u64::from(d.saturating_sub(1)) * u64::from(rows) + u64::from(h);
        if u64::from(x) + u64::from(w) > u64::from(width)
            || y > u64::from(height) || last_slice_end > u64::from(height) - y || rows < h
        {
            return Err(gl::INVALID_OPERATION);
        }
        Ok((x, y))
    }

    fn image(&self, img: DecodedImage) -> Result<Upload<'static>, u32> {
        let [w, h, d] = self.size;
        let rows = self.rows_per_image();
        let (x, y) = self.image_origin(img.width, img.height)?;
        let (flip_y, premultiply) = match img.bitmap {
            Some(premultiplied) => (false, premultiplied),
            None => (self.unpack.flip_y, self.unpack.premultiply_alpha),
        };
        let data = convert_image_pixels(
            &img.pixels, img.width, img.height, x, y as u32, w, h, d, rows,
            flip_y, premultiply, img.bitmap.unwrap_or(false), self.format, self.ty, self.dst,
        )?;
        self.packed(data)
    }

    fn check_client_rect(&self, is_3d: bool) -> Result<(), u32> {
        let [w, h, _] = self.size;
        let row_pixels = if self.unpack.row_length == 0 { w } else { self.unpack.row_length };
        if u64::from(self.unpack.skip_pixels) + u64::from(w) > u64::from(row_pixels)
            || (is_3d && u64::from(self.unpack.skip_rows) + u64::from(h) > u64::from(self.rows_per_image()))
        {
            return Err(gl::INVALID_OPERATION);
        }
        Ok(())
    }

    fn client<'a>(&self, data: Cow<'a, [u8]>) -> Result<Upload<'a>, u32> {
        let [w, h, d] = self.size;
        match convert_client_pixels(&data, self.format, self.ty, w, h, d, &self.unpack, self.dst) {
            Ok(bytes) => self.packed(bytes),
            Err(gl::INVALID_ENUM) => self.raw_client(data),
            Err(code) => Err(code),
        }
    }

    // Packed depth/stencil has no converter encoding. Preserve the client row layout.
    fn raw_client<'a>(&self, data: Cow<'a, [u8]>) -> Result<Upload<'a>, u32> {
        let rows = ClientRows::upload(self.format, self.ty, self.size, &self.unpack).ok_or(gl::INVALID_OPERATION)?;
        if rows.required > data.len() as u64 { return Err(gl::INVALID_OPERATION); }
        let stride = u32::try_from(rows.stride).map_err(|_| gl::INVALID_OPERATION)?;
        Ok(Upload { data, layout: self.layout(stride, self.rows_per_image(), rows.skip) })
    }
}

fn unpack_buffer_offset(offset: f64, ty: u32, needed: u64, buffer_size: u64) -> Result<u64, u32> {
    if !offset.is_finite() || offset < 0.0 { return Err(gl::INVALID_VALUE); }
    if offset >= u64::MAX as f64 { return Err(gl::INVALID_OPERATION); }
    let offset = offset as u64;
    let element_size = u64::from(client_pixel_bytes(gl::RED, ty));
    if offset % element_size != 0 || offset.checked_add(needed).is_none_or(|end| end > buffer_size) {
        return Err(gl::INVALID_OPERATION);
    }
    Ok(offset)
}

pub(crate) enum UploadError {
    Gl(u32),
    Gpu(GpuError),
}

impl From<u32> for UploadError {
    fn from(code: u32) -> Self { Self::Gl(code) }
}

impl From<GpuError> for UploadError {
    fn from(error: GpuError) -> Self { Self::Gpu(error) }
}

impl UploadError {
    pub(crate) fn record(self, ctx: &mut WebGlContext) {
        match self {
            Self::Gl(code) => ctx.record_error(code),
            Self::Gpu(e) => ctx.record_gpu_error(e),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_upload<'a>(
    vm: &'a Vm, ctx: &mut WebGlContext, source: JsValue, src_offset: usize,
    image: Option<DecodedImage>, format: u32, ty: u32, size: [u32; 3],
    is_3d: bool, dst: GpuTextureFormat,
) -> Result<Option<Upload<'a>>, UploadError> {
    let pixels = Pixels { format, ty, dst, size, unpack: unpack_layout(ctx, is_3d) };
    if ctx.pixel_unpack_buffer.is_some() && !source.is_number() {
        return Err(gl::INVALID_OPERATION.into());
    }
    if let Some(mut img) = image {
        if matches!(format, gl::RED_INTEGER | gl::RG_INTEGER | gl::RGB_INTEGER | gl::RGBA_INTEGER) && ty != gl::UNSIGNED_BYTE {
            return Err(gl::INVALID_VALUE.into());
        }
        // An ImageBitmap keeps the colours it was made with.
        if ctx.pixel_store.unpack_display_p3 && ctx.pixel_store.unpack_colorspace_conversion != gl::NONE && img.bitmap.is_none() {
            img.pixels.srgb_to_display_p3();
        }
        return Ok(Some(pixels.image(img)?));
    }
    if source.is_nullish() { return Ok(None); }
    if is_3d && (pixels.unpack.flip_y || pixels.unpack.premultiply_alpha) {
        return Err(gl::INVALID_OPERATION.into());
    }
    let data = if let Some(offset) = source.as_number() {
        // A pack buffer exists in WebGL 2 only, and its bytes are never flipped or premultiplied.
        if !ctx.is_webgl2 || pixels.unpack.flip_y || pixels.unpack.premultiply_alpha {
            return Err(gl::INVALID_OPERATION.into());
        }
        if ctx.pixel_unpack_buffer.is_some_and(|id| ctx.tf_buffer_conflict(id)) { return Err(gl::INVALID_OPERATION.into()); }
        let buffer = ctx.pixel_unpack_buffer.and_then(|id| ctx.buffers.get(&id)).ok_or(gl::INVALID_OPERATION)?;
        pixels.check_client_rect(is_3d)?;
        let [w, h, d] = size;
        let needed = required_client_bytes(format, ty, w, h, d, &pixels.unpack).ok_or(gl::INVALID_OPERATION)?;
        let offset = unpack_buffer_offset(offset, ty, needed, buffer.size)?;
        if needed == 0 { return Ok(None); }
        let gpu_id = buffer.gpu_id.ok_or(gl::INVALID_OPERATION)?;
        Cow::Owned(ctx.device.read_buffer(gpu_id, offset, needed)?)
    } else {
        let info = source.as_obj().and_then(|o| vm.typed_array_info(o)).ok_or(gl::INVALID_OPERATION)?;
        if !pixel_view_matches::<true>(info.kind, ty) { return Err(gl::INVALID_OPERATION.into()); }
        pixels.check_client_rect(is_3d)?;
        Cow::Borrowed(slice_array_buffer_source(vm, source, src_offset, 0).map_err(|_| gl::INVALID_OPERATION)?)
    };
    Ok(Some(pixels.client(data)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gl::*;

    #[test]
    fn raw_depth_stencil_keeps_the_checked_rows_and_upload_view_rules() {
        use makepad_js::object::TypedArrayKind::{Float16, Uint16, Uint32};

        assert!(pixel_view_matches::<true>(Float16, HALF_FLOAT));
        assert!(!pixel_view_matches::<false>(Float16, HALF_FLOAT));
        assert!(pixel_view_matches::<false>(Uint16, HALF_FLOAT));
        assert!(pixel_view_matches::<true>(Uint32, UNSIGNED_INT_24_8));
        assert!(!pixel_view_matches::<false>(Uint32, UNSIGNED_INT_24_8));

        let mut pixels = Pixels {
            format: DEPTH_STENCIL,
            ty: UNSIGNED_INT_24_8,
            dst: GpuTextureFormat::Depth24PlusStencil8,
            size: [2, 2, 2],
            unpack: UnpackLayout {
                alignment: 8, row_length: 3, image_height: 4, skip_images: 1,
                skip_rows: 1, skip_pixels: 1, ..Default::default()
            },
        };
        let raw = |p: &Pixels, len| p.raw_client(Cow::Owned(vec![0; len])).map(|u| u.layout);
        let layout = raw(&pixels, 172).unwrap();
        assert_eq!((layout.offset, layout.bytes_per_row, layout.rows_per_image), (84, Some(16), Some(4)));
        assert_eq!(raw(&pixels, 171).unwrap_err(), INVALID_OPERATION);
        pixels.size = [0, 2, 2];
        let empty = raw(&pixels, 0).unwrap();
        assert_eq!((empty.offset, empty.bytes_per_row, empty.rows_per_image), (0, Some(0), Some(4)));
    }

    #[test]
    fn upload_triples_respect_the_context_and_extensions() {
        let none = HashSet::new();
        let extensions = HashSet::from(["OES_texture_float", "OES_texture_half_float", "WEBGL_depth_texture", "EXT_sRGB"]);
        let gl1 = |i, f, t| validate_triple(false, &none, i, f, t);
        let gl2 = |i, f, t| validate_triple(true, &none, i, f, t);
        let ext = |i, f, t| validate_triple(false, &extensions, i, f, t);
        assert_eq!(gl1(RGB, RGB, UNSIGNED_SHORT_5_6_5), Ok(()), "WebGL 1 packed RGB");
        assert_eq!(gl1(RGBA, RGB, UNSIGNED_BYTE), Err(INVALID_OPERATION), "unsized internal and client formats must agree");
        assert_eq!(gl1(RGB, RGB, FLOAT), Err(INVALID_ENUM), "float extension disabled");
        assert_eq!(ext(RGB, RGB, FLOAT), Ok(()), "float extension enabled");
        assert_eq!(ext(ALPHA, ALPHA, HALF_FLOAT_OES), Ok(()), "half-float alpha");
        assert_eq!(ext(SRGB_ALPHA, SRGB_ALPHA, UNSIGNED_BYTE), Ok(()), "extension sRGB alpha");
        assert_eq!(ext(DEPTH_STENCIL, DEPTH_STENCIL, UNSIGNED_INT_24_8), Ok(()), "extension packed depth/stencil");
        assert_eq!(gl2(RGBA, RGBA, BYTE), Err(INVALID_OPERATION), "signed byte is known but incompatible");
        assert_eq!(gl2(RG16F, RG, FLOAT), Ok(()), "float source for half-float storage");
        assert_eq!(gl2(RGB9_E5, RGB, UNSIGNED_INT_5_9_9_9_REV), Ok(()), "shared-exponent RGB");
        assert_eq!(gl2(RGB5_A1, RGBA, UNSIGNED_INT_2_10_10_10_REV), Ok(()), "packed source for RGB5_A1");
        assert_eq!(gl2(DEPTH24_STENCIL8, DEPTH_STENCIL, UNSIGNED_INT_24_8), Ok(()), "sized depth/stencil");
        assert_eq!(gl2(RGBA8UI, RGBA, UNSIGNED_BYTE), Err(INVALID_OPERATION), "integer storage requires integer format");
        assert_eq!(gl2(RG16F, RG, HALF_FLOAT_OES), Err(INVALID_ENUM), "OES half-float is outside WebGL 2");
        assert_eq!(gl2(RGBA8, RG8, UNSIGNED_BYTE), Err(INVALID_ENUM), "sized format in client format slot");
        let rgtc = HashSet::from([crate::compressed_texture::RGTC]);
        assert_eq!(gl2(COMPRESSED_RG_RGTC2_EXT, RG, UNSIGNED_BYTE), Err(INVALID_ENUM));
        assert_eq!(validate_triple(true, &rgtc, COMPRESSED_RG_RGTC2_EXT, RG, UNSIGNED_BYTE), Err(INVALID_OPERATION));
        assert_eq!(gl2(u32::MAX, RGBA, UNSIGNED_BYTE), Err(INVALID_ENUM), "unknown internal format");
    }

    #[test]
    fn sized_storage_keeps_client_channels_and_packed_types() {
        use crate::texture_ops::is_rgb_no_alpha;
        use GpuTextureFormat::*;

        for (internal, client, gpu, opaque) in [
            (RGB8, RGB, Rgba8Unorm, true),
            (SRGB8, RGB, Rgba8UnormSrgb, true),
            (RGB16I, RGB_INTEGER, Rgba16Sint, true),
            (RGBA16I, RGBA_INTEGER, Rgba16Sint, false),
            (RGB10_A2UI, RGBA_INTEGER, Rgb10a2Uint, false),
            (DEPTH24_STENCIL8, DEPTH_STENCIL, Depth24PlusStencil8, false),
        ] {
            let spec = sized_format(internal).unwrap();
            assert_eq!(spec.client, client);
            assert_eq!(is_rgb_no_alpha(internal), opaque);
            for &ty in spec.types {
                assert_eq!(gl_to_gpu_texture_format(internal, ty), Some(gpu));
                assert_eq!(validate_triple(true, &HashSet::new(), internal, client, ty), Ok(()));
            }
        }
        for internal in [RGB, SRGB, SRGB_ALPHA, LUMINANCE, DEPTH_STENCIL, STENCIL_INDEX8] {
            assert!(sized_format(internal).is_none());
            assert!(gl_to_gpu_texture_format(internal, UNSIGNED_BYTE).is_some());
        }
        assert!(is_rgb_no_alpha(LUMINANCE));
        assert!(!is_rgb_no_alpha(SRGB));
    }

    #[test]
    fn unpack_buffer_offset_checks_alignment_and_full_range() {
        assert_eq!(unpack_buffer_offset(2.0, HALF_FLOAT, 6, 8), Ok(2), "last half-float exactly fits");
        assert_eq!(unpack_buffer_offset(1.0, HALF_FLOAT, 6, 8), Err(INVALID_OPERATION), "unaligned element offset");
        assert_eq!(unpack_buffer_offset(-2.0, HALF_FLOAT, 6, 8), Err(INVALID_VALUE), "negative byte offset");
        assert_eq!(unpack_buffer_offset(4.0, UNSIGNED_INT_24_8, 8, 8), Err(INVALID_OPERATION), "range crosses buffer end");
        assert_eq!(unpack_buffer_offset(8.0, FLOAT, 0, 8), Ok(8), "empty read at buffer end");
        assert_eq!(unpack_buffer_offset(4.0, FLOAT, u64::MAX, u64::MAX), Err(INVALID_OPERATION), "range cannot wrap");
    }

    #[test]
    fn image_volume_uses_skips_and_packs_only_the_selected_pixels() {
        let mut pixels = Pixels {
            format: gl::RED, ty: gl::UNSIGNED_BYTE, dst: GpuTextureFormat::R8Unorm, size: [1, 1, 2],
            unpack: UnpackLayout { skip_pixels: 1, skip_rows: 1, skip_images: 1, image_height: 2, ..Default::default() },
        };
        let img = || DecodedImage {
            width: 2, height: 6, pixels: crate::ExternalPixels::Rgba8((0..12).flat_map(|r| [r, 0, 0, 255]).collect()),
            origin_clean: true, bitmap: None,
        };
        let upload = pixels.image(img()).unwrap();
        assert_eq!(&*upload.data, &[7, 11], "second column of picture rows three and five");
        assert_eq!(upload.layout.bytes_per_row, Some(1), "one R8 texel per output row");
        assert_eq!(upload.layout.rows_per_image, Some(1), "one output row per slice");
        pixels.unpack.skip_rows += 1;
        assert_eq!(pixels.image(img()).err(), Some(gl::INVALID_OPERATION), "last slice overhangs the image");
    }
}
