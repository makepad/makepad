//! `readPixels`: WebGL's format/type rules, the PACK_* layout, clipping to the read
//! framebuffer, the row order of targets stored top row first (the canvas and cube faces) and
//! conversion from the attachment's texels. Pixels outside the framebuffer leave the
//! destination untouched; a bound PIXEL_PACK_BUFFER receives the pixels at a byte offset.

use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue};
use makepad_web_types::{GpuTextureFormat, ReadbackTarget};

use crate::buffers_draw::write_into_array_buffer_view;
use crate::constants as gl;
use crate::pixel_unpack::{
    color_channels, fill_lanes, pack_1010102, u16_le, u32_le, unpack_1010102, unpack_float_magnitude,
    unpack_rg11b10, unpack_rgb9e5, ClientRows,
};
use crate::scalar::components;
use crate::texture_ops::{client_pixel_bytes, pixel_view_matches};
use crate::state::{FboAttachment, WebGlContext};
use crate::{arg, throw_security_error, with_active_ctx, with_ctx_mut};

/// How an attachment's values come back: the format/type pairs readPixels accepts follow it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ReadClass { Normalized, Float, Uint, Sint }

impl ReadClass {
    pub(crate) fn is_integer(self) -> bool {
        matches!(self, Self::Uint | Self::Sint)
    }
}

/// The color image readPixels reads, with the facts its conversion needs.
pub(crate) struct ReadSource {
    pub target: ReadbackTarget,
    pub format: GpuTextureFormat,
    pub internal: u32,
    pub width: u32,
    pub height: u32,
    /// Stored with the top row first (canvas, cube faces): GL's bottom-up rows are reversed.
    pub top_first: bool,
    /// A canvas without alpha always reads A = 1.
    pub opaque: bool,
}

pub(crate) fn read_class(format: GpuTextureFormat, internal: u32) -> ReadClass {
    use GpuTextureFormat::*;
    match format {
        _ if internal == gl::RGB10_A2UI => ReadClass::Uint,
        R8Uint | Rg8Uint | Rgba8Uint | R16Uint | Rg16Uint | Rgba16Uint | R32Uint | Rg32Uint | Rgba32Uint | Rgb10a2Uint => ReadClass::Uint,
        R8Sint | Rg8Sint | Rgba8Sint | R16Sint | Rg16Sint | Rgba16Sint | R32Sint | Rg32Sint | Rgba32Sint => ReadClass::Sint,
        R16Float | Rg16Float | Rgba16Float | R32Float | Rg32Float | Rgba32Float | Rg11b10Ufloat | Rgb9e5Ufloat => ReadClass::Float,
        _ => ReadClass::Normalized,
    }
}

/// The source of the current read framebuffer, or the error readPixels raises for it.
pub(crate) fn read_source(ctx: &WebGlContext) -> Result<ReadSource, u32> {
    let Some(fbo_id) = ctx.read_framebuffer else {
        if ctx.default_read_buffer == gl::NONE { return Err(gl::INVALID_OPERATION); }
        return Ok(ReadSource {
            target: ReadbackTarget::Canvas(ctx.surface_id),
            format: GpuTextureFormat::Rgba8Unorm,
            internal: gl::RGBA8,
            width: ctx.drawing_buffer_width,
            height: ctx.drawing_buffer_height,
            top_first: true,
            opaque: !ctx.options.alpha,
        });
    };
    let fbo = ctx.framebuffers.get(&fbo_id).ok_or(gl::INVALID_FRAMEBUFFER_OPERATION)?;
    if fbo.read_buffer == gl::NONE { return Err(gl::INVALID_OPERATION); }
    let slot = fbo.read_buffer.saturating_sub(gl::COLOR_ATTACHMENT0) as usize;
    match fbo.color.get(slot).copied().flatten().ok_or(gl::INVALID_OPERATION)? {
        FboAttachment::Texture { tex_id, textarget, level, layer } => {
            let t = ctx.textures.get(&tex_id).ok_or(gl::INVALID_OPERATION)?;
            let i = t.image(level, layer).ok_or(gl::INVALID_FRAMEBUFFER_OPERATION)?;
            Ok(ReadSource {
                target: ReadbackTarget::Texture { id: i.id, mip_level: i.mip, array_layer: i.layer },
                format: i.format, internal: i.internal, width: i.width, height: i.height,
                top_first: (gl::TEXTURE_CUBE_MAP_POSITIVE_X..=gl::TEXTURE_CUBE_MAP_NEGATIVE_Z).contains(&textarget),
                opaque: crate::texture_ops::is_rgb_no_alpha(i.internal),
            })
        }
        FboAttachment::Renderbuffer { rbo_id } => {
            let r = ctx.renderbuffers.get(&rbo_id).ok_or(gl::INVALID_OPERATION)?;
            if r.samples > 0 { return Err(gl::INVALID_OPERATION); }
            let id = r.gpu_id.ok_or(gl::INVALID_FRAMEBUFFER_OPERATION)?;
            Ok(ReadSource {
                target: ReadbackTarget::Texture { id, mip_level: 0, array_layer: 0 },
                format: r.format,
                internal: r.gl_internal_format,
                width: r.width,
                height: r.height,
                top_first: false,
                opaque: crate::texture_ops::is_rgb_no_alpha(r.gl_internal_format),
            })
        }
    }
}

fn normalized_type(internal: u32) -> u32 {
    match internal {
        gl::R8_SNORM | gl::RG8_SNORM | gl::RGBA8_SNORM => gl::BYTE,
        _ => gl::UNSIGNED_BYTE,
    }
}

/// IMPLEMENTATION_COLOR_READ_FORMAT/TYPE of the current read framebuffer.
pub(crate) fn implementation_read_pair(ctx: &WebGlContext) -> (u32, u32) {
    let Ok(s) = read_source(ctx) else { return (gl::RGBA, gl::UNSIGNED_BYTE) };
    match read_class(s.format, s.internal) {
        ReadClass::Float => (gl::RGBA, gl::FLOAT),
        ReadClass::Uint => (gl::RGBA_INTEGER, gl::UNSIGNED_INT),
        ReadClass::Sint => (gl::RGBA_INTEGER, gl::INT),
        ReadClass::Normalized => (gl::RGBA, normalized_type(s.internal)),
    }
}

fn format_known(format: u32, webgl2: bool) -> bool {
    matches!(format, gl::ALPHA | gl::RGB | gl::RGBA)
        || (webgl2 && matches!(format, gl::RED | gl::RG | gl::RED_INTEGER | gl::RG_INTEGER | gl::RGB_INTEGER | gl::RGBA_INTEGER))
}

fn type_known(ty: u32, webgl2: bool) -> bool {
    matches!(ty, gl::UNSIGNED_BYTE | gl::UNSIGNED_SHORT_5_6_5 | gl::UNSIGNED_SHORT_4_4_4_4
        | gl::UNSIGNED_SHORT_5_5_5_1 | gl::FLOAT | gl::HALF_FLOAT_OES)
        || (webgl2 && matches!(ty, gl::BYTE | gl::SHORT | gl::UNSIGNED_SHORT | gl::INT | gl::UNSIGNED_INT
            | gl::HALF_FLOAT | gl::UNSIGNED_INT_2_10_10_10_REV | gl::UNSIGNED_INT_10F_11F_11F_REV
            | gl::UNSIGNED_INT_5_9_9_9_REV))
}

/// The pairs this implementation converts to for a source of `class`.
fn pair_allowed(class: ReadClass, internal: u32, format: u32, ty: u32, webgl2: bool) -> bool {
    match class {
        ReadClass::Normalized => (format, ty) == (gl::RGBA, normalized_type(internal))
            || (webgl2 && internal == gl::RGB10_A2 && (format, ty) == (gl::RGBA, gl::UNSIGNED_INT_2_10_10_10_REV)),
        ReadClass::Float => (format, ty) == (gl::RGBA, gl::FLOAT) || (!webgl2 && (format, ty) == (gl::RGBA, gl::UNSIGNED_BYTE)),
        ReadClass::Uint => format == gl::RGBA_INTEGER
            && (ty == gl::UNSIGNED_INT || (internal == gl::RGB10_A2UI && ty == gl::UNSIGNED_INT_2_10_10_10_REV)),
        ReadClass::Sint => (format, ty) == (gl::RGBA_INTEGER, gl::INT),
    }
}

/// Row stride, first byte and total client bytes of a read.
pub(crate) fn pack_layout(
    bpp: u64, width: u32, height: u32, alignment: u32, row_length: u32, skip_pixels: u32, skip_rows: u32,
) -> Result<ClientRows, u32> {
    // A row holds PACK_ROW_LENGTH pixels, or `width` when that is 0; skipped pixels count in it.
    let row_pixels = if row_length > 0 { row_length } else { width };
    if width > 0 && u64::from(skip_pixels) + u64::from(width) > u64::from(row_pixels) {
        return Err(gl::INVALID_OPERATION);
    }
    ClientRows::checked(bpp, [width, height, 1], alignment, row_pixels, height, [skip_pixels, skip_rows, 0])
        .ok_or(gl::INVALID_OPERATION)
}

// Half and packed values widen exactly. Readback canonicalizes NaN payloads.
fn widen(value: f32) -> f64 {
    if value.is_nan() { f64::NAN } else { f64::from(value) }
}

/// One stored texel as RGBA; missing channels read 0 and a missing alpha reads 1.
pub(crate) fn decode(format: GpuTextureFormat, integer_rgb10a2: bool, p: &[u8]) -> [f64; 4] {
    use GpuTextureFormat::*;
    let mut c = [0.0, 0.0, 0.0, 1.0];
    let lanes = &mut c[..color_channels(format)];
    match format {
        R8Unorm | Rg8Unorm | Rgba8Unorm | Rgba8UnormSrgb => fill_lanes(lanes, p, 1, |b| f64::from(b[0]) / 255.0),
        Bgra8Unorm => for (o, i) in c.iter_mut().zip([2, 1, 0, 3]) { *o = f64::from(p[i]) / 255.0 },
        R8Snorm | Rg8Snorm | Rgba8Snorm => fill_lanes(lanes, p, 1, |b| (f64::from(b[0] as i8) / 127.0).max(-1.0)),
        R8Uint | Rg8Uint | Rgba8Uint => fill_lanes(lanes, p, 1, |b| f64::from(b[0])),
        R8Sint | Rg8Sint | Rgba8Sint => fill_lanes(lanes, p, 1, |b| f64::from(b[0] as i8)),
        R16Uint | Rg16Uint | Rgba16Uint => fill_lanes(lanes, p, 2, |b| f64::from(u16_le(b))),
        R16Sint | Rg16Sint | Rgba16Sint => fill_lanes(lanes, p, 2, |b| f64::from(u16_le(b) as i16)),
        R16Float | Rg16Float | Rgba16Float => fill_lanes(lanes, p, 2, |b| {
            let bits = u32::from(u16_le(b));
            let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
            sign * widen(unpack_float_magnitude(bits & 0x7fff, 10))
        }),
        R32Uint | Rg32Uint | Rgba32Uint => fill_lanes(lanes, p, 4, |b| f64::from(u32_le(b))),
        R32Sint | Rg32Sint | Rgba32Sint => fill_lanes(lanes, p, 4, |b| f64::from(u32_le(b) as i32)),
        R32Float | Rg32Float | Rgba32Float => fill_lanes(lanes, p, 4, |b| f64::from(f32::from_bits(u32_le(b)))),
        Rgb10a2Unorm | Rgb10a2Uint => {
            let raw = unpack_1010102(u32_le(p));
            let integer = integer_rgb10a2 || format == Rgb10a2Uint;
            for (i, (o, r)) in c.iter_mut().zip(raw).enumerate() {
                *o = if integer { f64::from(r) } else { f64::from(r) / if i == 3 { 3.0 } else { 1023.0 } };
            }
        }
        Rgb9e5Ufloat => c = unpack_rgb9e5(u32_le(p)).map(f64::from),
        Rg11b10Ufloat => c = unpack_rg11b10(u32_le(p)).map(widen),
        _ => {}
    }
    c
}

fn unorm(c: f64, max: f64) -> u32 { (c.clamp(0.0, 1.0) * max).round() as u32 }

/// Writes one RGBA value as a client pixel of an accepted `format`/`type` pair; `integer` packs
/// UNSIGNED_INT_2_10_10_10_REV from an RGB10_A2UI source's integers rather than unorm values.
fn encode(ty: u32, c: [f64; 4], out: &mut [u8], integer: bool) {
    match ty {
        gl::UNSIGNED_BYTE => for (o, v) in out.iter_mut().zip(c) { *o = unorm(v, 255.0) as u8 },
        gl::BYTE => for (o, v) in out.iter_mut().zip(c) { *o = (v.clamp(-1.0, 1.0) * 127.0).round() as i8 as u8 },
        gl::FLOAT => for (o, v) in out.chunks_exact_mut(4).zip(c) { o.copy_from_slice(&(v as f32).to_le_bytes()) },
        gl::UNSIGNED_INT => for (o, v) in out.chunks_exact_mut(4).zip(c) { o.copy_from_slice(&(v as u32).to_le_bytes()) },
        gl::INT => for (o, v) in out.chunks_exact_mut(4).zip(c) { o.copy_from_slice(&(v as i32).to_le_bytes()) },
        gl::UNSIGNED_INT_2_10_10_10_REV => {
            let lanes = if integer {
                [c[0] as u32 & 0x3ff, c[1] as u32 & 0x3ff, c[2] as u32 & 0x3ff, c[3] as u32 & 3]
            } else {
                [unorm(c[0], 1023.0), unorm(c[1], 1023.0), unorm(c[2], 1023.0), unorm(c[3], 3.0)]
            };
            out.copy_from_slice(&pack_1010102(lanes).to_le_bytes());
        }
        _ => {}
    }
}

/// Where the pixels go: a client view (with its element offset) or a pack buffer byte offset.
enum Dest { View(JsValue, usize), Pack(u64, u64) }

pub(crate) fn gl_read_pixels(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let [x, y, width, height] = components::<i32, 4>(cx, args, 0)?;
    let [format, ty] = components::<u32, 2>(cx, args, 4)?;
    let dst_arg = arg(args, 6);
    let pack_offset = if dst_arg.is_number() { Some(cx.to_number(dst_arg)?) } else { None };
    let dst_offset = match arg(args, 7) {
        v if v.is_undefined() => 0.0,
        v => cx.to_number(v)?,
    };
    if with_ctx_mut(cx, this, |_, ctx| Ok(!ctx.origin_clean))? {
        return Err(throw_security_error(
            cx,
            "Failed to execute 'readPixels' on WebGLRenderingContext: The canvas has been tainted by cross-origin data.",
        ));
    }
    with_active_ctx(cx, this, JsValue::UNDEFINED, |vm, ctx| {
        let pack = ctx.is_webgl2.then_some(ctx.pixel_pack_buffer).flatten();
        let dest = match (pack, pack_offset) {
            (Some(buf), Some(off)) => {
                if !(off >= 0.0 && off.is_finite()) { return Err(gl::INVALID_VALUE); }
                if ctx.tf_buffer_conflict(buf) { return Err(gl::INVALID_OPERATION); }
                Dest::Pack(buf, off as u64)
            }
            (Some(_), None) | (None, Some(_)) => { return Err(gl::INVALID_OPERATION); }
            (None, None) if dst_arg.is_nullish() || !dst_arg.is_object() => {
                return Err(gl::INVALID_VALUE);
            }
            (None, None) => {
                if !(dst_offset >= 0.0 && dst_offset.is_finite()) { return Err(gl::INVALID_VALUE); }
                Dest::View(dst_arg, dst_offset as usize)
            }
        };
        read_into(vm, ctx, (x, y, width, height), format, ty, dest)?;
        Ok(JsValue::UNDEFINED)
    })
}

fn read_into(
    vm: &mut makepad_js::vm::Vm, ctx: &mut WebGlContext, (x, y, width, height): (i32, i32, i32, i32),
    format: u32, ty: u32, dest: Dest,
) -> Result<(), u32> {
    if ctx.check_fbo_status(ctx.read_framebuffer) != gl::FRAMEBUFFER_COMPLETE { return Err(gl::INVALID_FRAMEBUFFER_OPERATION); }
    crate::fbo_rbo::ensure_fbo_initialized(ctx, ctx.read_framebuffer);
    let src = read_source(ctx)?;
    let webgl2 = ctx.is_webgl2;
    if !format_known(format, webgl2) || !type_known(ty, webgl2) { return Err(gl::INVALID_ENUM); }
    let pixel_bytes = u64::from(client_pixel_bytes(format, ty));
    // The destination's capacity in bytes past its offset.
    let capacity = match &dest {
        Dest::View(view, offset) => {
            let obj = view.as_obj().ok_or(gl::INVALID_VALUE)?;
            let info = vm.typed_array_info(obj).ok_or(gl::INVALID_OPERATION)?;
            if !pixel_view_matches::<false>(info.kind, ty) { return Err(gl::INVALID_OPERATION); }
            if *offset > info.len { return Err(gl::INVALID_VALUE); }
            ((info.len - offset) * info.kind.elem_size()) as u64
        }
        Dest::Pack(buf, offset) => {
            // The offset is a whole number of the type's elements.
            let elem = match ty {
                gl::UNSIGNED_BYTE | gl::BYTE => 1,
                gl::FLOAT | gl::INT | gl::UNSIGNED_INT => 4,
                _ if pixel_bytes == 4 => 4,
                _ => 2,
            };
            if offset % elem != 0 { return Err(gl::INVALID_OPERATION); }
            let size = ctx.buffers.get(buf).map_or(0, |b| b.size);
            size.saturating_sub(*offset)
        }
    };
    if width < 0 || height < 0 { return Err(gl::INVALID_VALUE); }
    let ps = &ctx.pixel_store;
    let (row_length, skip_pixels, skip_rows) = if webgl2 { (ps.pack_row_length, ps.pack_skip_pixels, ps.pack_skip_rows) } else { (0, 0, 0) };
    let layout = pack_layout(pixel_bytes, width as u32, height as u32, ps.pack_alignment, row_length, skip_pixels, skip_rows)?;
    if layout.required > capacity { return Err(gl::INVALID_OPERATION); }
    if !pair_allowed(read_class(src.format, src.internal), src.internal, format, ty, webgl2) { return Err(gl::INVALID_OPERATION); }
    if width == 0 || height == 0 { return Ok(()); }
    // Clip to the framebuffer; the rest of the destination keeps its bytes.
    let (fw, fh) = (i64::from(src.width), i64::from(src.height));
    let (x0, x1) = (i64::from(x).max(0), (i64::from(x) + i64::from(width)).min(fw));
    let (y0, y1) = (i64::from(y).max(0), (i64::from(y) + i64::from(height)).min(fh));
    if x1 <= x0 || y1 <= y0 { return Ok(()); }
    let (cw, ch) = ((x1 - x0) as u32, (y1 - y0) as u32);
    let stored_y = if src.top_first { fh - y1 } else { y0 };
    ctx.flush_pending_pass();
    let texels = match ctx.device.readback_texture(src.target, [x0 as u32, stored_y as u32, cw, ch]) {
        Ok(t) => t,
        Err(e) => { ctx.record_gpu_error(e); return Ok(()); }
    };
    let texel_bytes = if matches!(src.target, ReadbackTarget::Canvas(_)) { 4 } else { src.format.bytes_per_pixel().unwrap_or(4) as usize };
    let src_row = cw as usize * texel_bytes;
    if texels.len() < src_row * ch as usize { return Err(gl::INVALID_OPERATION); }
    // Stage the destination range so skipped and clipped bytes are written back unchanged.
    let mut staged = match &dest {
        Dest::View(view, offset) => {
            let elem = view.as_obj().and_then(|o| vm.typed_array_info(o)).map_or(1, |i| i.kind.elem_size());
            let bytes = vm.as_bytes_view(*view).ok_or(gl::INVALID_OPERATION)?;
            let range = offset.checked_mul(elem).and_then(|s| Some(s..s.checked_add(usize::try_from(layout.required).ok()?)?));
            range.and_then(|r| bytes.get(r)).ok_or(gl::INVALID_OPERATION)?.to_vec()
        }
        Dest::Pack(buf, offset) => {
            let gpu = ctx.buffers.get(buf).and_then(|b| b.gpu_id).ok_or(gl::INVALID_OPERATION)?;
            match ctx.device.read_buffer(gpu, *offset, layout.required) {
                Ok(b) => b,
                Err(e) => { ctx.record_gpu_error(e); return Ok(()); }
            }
        }
    };
    if staged.len() < layout.required as usize { return Err(gl::INVALID_OPERATION); }
    let fast = src.format == GpuTextureFormat::Rgba8Unorm && (format, ty) == (gl::RGBA, gl::UNSIGNED_BYTE) && !src.opaque;
    let integer_rgb10a2 = src.internal == gl::RGB10_A2UI;
    let bpp = layout.bpp as usize;
    for gy in y0..y1 {
        let stored_row = if src.top_first { fh - 1 - gy } else { gy } - stored_y;
        let texel_row = &texels[stored_row as usize * src_row..][..src_row];
        let start = (layout.skip + (gy - i64::from(y)) as u64 * layout.stride + (x0 - i64::from(x)) as u64 * layout.bpp) as usize;
        let out_row = &mut staged[start..start + cw as usize * bpp];
        if fast {
            out_row.copy_from_slice(texel_row);
            continue;
        }
        for (t, o) in texel_row.chunks_exact(texel_bytes).zip(out_row.chunks_exact_mut(bpp)) {
            let mut c = decode(src.format, integer_rgb10a2, t);
            if src.opaque { c[3] = 1.0; }
            encode(ty, c, o, integer_rgb10a2);
        }
    }
    match dest {
        Dest::View(view, offset) => write_into_array_buffer_view(vm, view, offset, &staged),
        Dest::Pack(buf, offset) => {
            let Some(gpu) = ctx.buffers.get(&buf).and_then(|b| b.gpu_id) else { return Err(gl::INVALID_OPERATION) };
            if let Err(e) = ctx.device.write_buffer(gpu, offset, &staged) { ctx.record_gpu_error(e); }
            if let Some(shadow) = ctx.buffers.get_mut(&buf).and_then(|b| b.index_shadow.as_mut()) {
                let s = offset as usize;
                if s + staged.len() <= shadow.len() { shadow[s..s + staged.len()].copy_from_slice(&staged); }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readback_preserves_small_float_extremes_and_channel_defaults() {
        let half = [0x8000_u16, 1, 0x7c00, 0x7e01].map(u16::to_le_bytes).concat();
        let [zero, tiny, infinity, nan] = decode(GpuTextureFormat::Rgba16Float, false, &half);
        assert_eq!(zero.to_bits(), (-0.0_f64).to_bits());
        assert_eq!(tiny, 2f64.powi(-24));
        assert_eq!(infinity, f64::INFINITY);
        assert_eq!(nan.to_bits(), f64::NAN.to_bits());
        let packed = 1u32 | (31 << 17) | (993 << 22);
        let [r, g, b, a] = decode(GpuTextureFormat::Rg11b10Ufloat, false, &packed.to_le_bytes());
        assert_eq!([r, g, a], [2f64.powi(-20), f64::INFINITY, 1.0]);
        assert_eq!(b.to_bits(), f64::NAN.to_bits());
        let shared = 511u32 | (1 << 9) | (31 << 27);
        assert_eq!(decode(GpuTextureFormat::Rgb9e5Ufloat, false, &shared.to_le_bytes()), [65408.0, 128.0, 0.0, 1.0]);
        assert_eq!(decode(GpuTextureFormat::R16Sint, false, &[0xff; 8]), [-1.0, 0.0, 0.0, 1.0]);
    }

    #[test]
    fn webgl_read_pixels_pack_layout_and_decoding() {
        // Rows align to PACK_ALIGNMENT; the last row is tight; skips count whole rows and pixels.
        let l = pack_layout(4, 3, 2, 8, 0, 0, 0).unwrap();
        assert_eq!((l.stride, l.skip, l.required), (16, 0, 28), "aligned stride, tight last row");
        let l = pack_layout(3, 2, 2, 4, 4, 1, 1).unwrap();
        assert_eq!((l.stride, l.skip, l.required), (12, 15, 33), "row length with skipped rows and pixels");
        assert_eq!(pack_layout(4, 3, 1, 4, 3, 1, 0), Err(gl::INVALID_OPERATION), "skip pixels past row length");
        assert_eq!(pack_layout(4, 3, 1, 4, 0, 1, 0), Err(gl::INVALID_OPERATION), "skip pixels past an implicit row length");
        assert_eq!(pack_layout(16, u32::MAX, 2, 4, 0, 0, u32::MAX), Err(gl::INVALID_OPERATION), "an overflowing layout");
        assert_eq!(pack_layout(4, 0, 5, 4, 0, 0, 3).unwrap().required, 0, "an empty read needs no bytes");
        // Half floats, small floats and RGB10_A2 decode to their RGBA values.
        assert_eq!(decode(GpuTextureFormat::Rg16Float, false, &[0x00, 0x3c, 0x00, 0xc0]), [1.0, -2.0, 0.0, 1.0], "half floats");
        let v: u32 = 0x3c0 | (0x3c0 << 11) | (0x1e0 << 22); // 1.0 in each R11G11B10F field
        assert_eq!(decode(GpuTextureFormat::Rg11b10Ufloat, false, &v.to_le_bytes()), [1.0, 1.0, 1.0, 1.0], "small floats");
        let packed: u32 = 1023 | (512 << 20) | (3 << 30);
        let mut out = [0u8; 4];
        encode(gl::UNSIGNED_INT_2_10_10_10_REV, decode(GpuTextureFormat::Rgb10a2Unorm, false, &packed.to_le_bytes()), &mut out, false);
        assert_eq!(u32::from_le_bytes(out), packed, "RGB10_A2 round trip");
        // RGB10_A2UI integers pack as integers even when every channel is at most 1.
        encode(gl::UNSIGNED_INT_2_10_10_10_REV, [1.0, 0.0, 1.0, 1.0], &mut out, true);
        assert_eq!(u32::from_le_bytes(out), 1 | (1 << 20) | (1 << 30), "integer RGB10_A2 keeps small integers");
        encode(gl::UNSIGNED_BYTE, decode(GpuTextureFormat::Bgra8Unorm, false, &[10, 20, 30, 40]), &mut out, false);
        assert_eq!(out, [30, 20, 10, 40], "BGRA swizzle");
        encode(gl::BYTE, decode(GpuTextureFormat::Rg8Snorm, false, &[128, 207]), &mut out, false);
        assert_eq!(out.map(|x| x as i8), [-127, -49, 0, 127], "SNORM clamps the negative endpoint and supplies missing channels");
        // Classes pick the accepted pairs.
        assert!(pair_allowed(ReadClass::Float, gl::RGBA32F, gl::RGBA, gl::FLOAT, true), "float reads FLOAT");
        assert!(!pair_allowed(ReadClass::Float, gl::RGBA32F, gl::RGBA, gl::UNSIGNED_BYTE, true), "WebGL2 float refuses bytes");
        assert!(pair_allowed(ReadClass::Uint, gl::RGBA8UI, gl::RGBA_INTEGER, gl::UNSIGNED_INT, true), "uint reads UNSIGNED_INT");
        assert!(!pair_allowed(ReadClass::Normalized, gl::RGBA8, gl::RGB, gl::UNSIGNED_BYTE, true), "RGB is not offered");
        for internal in [gl::R8_SNORM, gl::RG8_SNORM, gl::RGBA8_SNORM] {
            assert!(pair_allowed(ReadClass::Normalized, internal, gl::RGBA, gl::BYTE, true));
            assert!(!pair_allowed(ReadClass::Normalized, internal, gl::RGBA, gl::UNSIGNED_BYTE, true));
        }
    }
}
