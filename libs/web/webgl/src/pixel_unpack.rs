//! Unpack WebGL client memory and decoded pictures into the GPU upload format.

use crate::constants as gl;
use crate::texture_ops::client_pixel_bytes;
use makepad_web_types::GpuTextureFormat;

/// Pixel-store state of an upload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UnpackLayout {
    pub flip_y: bool,
    pub premultiply_alpha: bool,
    pub alignment: u32,
    pub row_length: u32,
    pub image_height: u32,
    pub skip_pixels: u32,
    pub skip_rows: u32,
    pub skip_images: u32,
}

impl Default for UnpackLayout {
    fn default() -> Self {
        Self {
            flip_y: false, premultiply_alpha: false, alignment: 4, row_length: 0,
            image_height: 0, skip_pixels: 0, skip_rows: 0, skip_images: 0,
        }
    }
}

/// Byte width of a GPU texel. Combined depth/stencil has no single upload representation.
pub(crate) fn gpu_texel_bytes(dst: GpuTextureFormat) -> Option<u32> {
    use GpuTextureFormat::*;
    match dst {
        Depth24PlusStencil8 | Depth32FloatStencil8 => None,
        _ => dst.bytes_per_pixel(),
    }
}

/// Stored components of plain color formats. Packed formats have separate decoders.
pub(crate) fn color_channels(format: GpuTextureFormat) -> usize {
    use GpuTextureFormat::*;
    match format {
        R8Unorm | R8Snorm | R8Uint | R8Sint | R16Uint | R16Sint | R16Float | R32Uint | R32Sint | R32Float => 1,
        Rg8Unorm | Rg8Snorm | Rg8Uint | Rg8Sint | Rg16Uint | Rg16Sint | Rg16Float | Rg32Uint | Rg32Sint | Rg32Float => 2,
        _ => 4,
    }
}

#[derive(Clone, Copy)]
struct Source {
    format: u32, // Component order, with integer and sRGB aliases resolved.
    ty: u32,
    integer: bool,
    bytes: u32,
}

impl Source {
    fn new(format: u32, ty: u32) -> Option<Self> {
        let bytes = client_pixel_bytes(format, ty);
        let (format, integer) = match format {
            gl::RED_INTEGER => (gl::RED, true),
            gl::RG_INTEGER => (gl::RG, true),
            gl::RGB_INTEGER => (gl::RGB, true),
            gl::RGBA_INTEGER => (gl::RGBA, true),
            gl::SRGB => (gl::RGB, false),
            gl::SRGB_ALPHA => (gl::RGBA, false),
            gl::RED | gl::RG | gl::RGB | gl::RGBA | gl::LUMINANCE | gl::LUMINANCE_ALPHA
                | gl::ALPHA | gl::DEPTH_COMPONENT => (format, false),
            _ => return None,
        };
        let valid = match ty {
            gl::BYTE | gl::UNSIGNED_BYTE => true,
            gl::SHORT | gl::UNSIGNED_SHORT | gl::INT | gl::UNSIGNED_INT => integer || format == gl::DEPTH_COMPONENT,
            gl::HALF_FLOAT | gl::HALF_FLOAT_OES | gl::FLOAT => !integer,
            gl::UNSIGNED_SHORT_5_6_5 | gl::UNSIGNED_INT_10F_11F_11F_REV
                | gl::UNSIGNED_INT_5_9_9_9_REV => !integer && format == gl::RGB,
            gl::UNSIGNED_SHORT_4_4_4_4 | gl::UNSIGNED_SHORT_5_5_5_1 => !integer && format == gl::RGBA,
            gl::UNSIGNED_INT_2_10_10_10_REV => format == gl::RGBA,
            _ => false,
        };
        valid.then_some(Self { format, ty, integer, bytes })
    }

    fn expand<T: Copy>(self, [r, g, b, a]: [T; 4], zero: T, one: T) -> [T; 4] {
        match self.format {
            gl::RED | gl::DEPTH_COMPONENT => [r, zero, zero, one],
            gl::RG => [r, g, zero, one],
            gl::RGB => [r, g, b, one],
            gl::LUMINANCE => [r, r, r, one],
            gl::LUMINANCE_ALPHA => [r, r, r, g],
            gl::ALPHA => [zero, zero, zero, r],
            _ => [r, g, b, a],
        }
    }
}

/// Client memory addressed by a pixel transfer. A nonempty transfer ends
/// after the last row's pixels, excluding that row's padding.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClientRows {
    pub bpp: u64,
    pub skip: u64,
    pub stride: u64,
    pub required: u64,
    image_rows: u64,
    used: u64,
}

impl ClientRows {
    pub(crate) fn checked(
        bpp: u64, [width, height, depth]: [u32; 3], alignment: u32, row_pixels: u32, image_rows: u32,
        [skip_pixels, skip_rows, skip_images]: [u32; 3],
    ) -> Option<Self> {
        // Keep image height in rows: an unused image byte stride can exceed u64 on a 2D upload.
        let image_rows = u64::from(image_rows);
        let align = u64::from(alignment.max(1));
        let stride = u64::from(row_pixels).checked_mul(bpp)?.div_ceil(align).checked_mul(align)?;
        let first_row = u64::from(skip_images) * image_rows + u64::from(skip_rows);
        let skip = first_row.checked_mul(stride)?.checked_add(u64::from(skip_pixels).checked_mul(bpp)?)?;
        let used = u64::from(width).checked_mul(bpp)?;
        let required = if width == 0 || height == 0 || depth == 0 { 0 } else {
            let last_row = u64::from(depth - 1) * image_rows + u64::from(height - 1);
            last_row.checked_mul(stride)?.checked_add(skip)?.checked_add(used)?
        };
        Some(Self { bpp, skip, stride, image_rows, used, required })
    }

    fn unpack(bytes: u32, size: [u32; 3], layout: &UnpackLayout) -> Option<Self> {
        if !matches!(layout.alignment, 1 | 2 | 4 | 8) { return None; }
        let pixels = if layout.row_length == 0 { size[0] } else { layout.row_length };
        let rows = if layout.image_height == 0 { size[1] } else { layout.image_height };
        Self::checked(u64::from(bytes), size, layout.alignment, pixels, rows,
            [layout.skip_pixels, layout.skip_rows, layout.skip_images])
    }

    pub(crate) fn upload(format: u32, ty: u32, size: [u32; 3], layout: &UnpackLayout) -> Option<Self> {
        if size.contains(&0) { return Some(Self::default()); }
        // Combined depth/stencil can be uploaded without converting the client pixels.
        let bytes = match (format, ty) {
            (gl::DEPTH_STENCIL, gl::UNSIGNED_INT_24_8 | gl::FLOAT_32_UNSIGNED_INT_24_8_REV) =>
                client_pixel_bytes(format, ty),
            _ => Source::new(format, ty)?.bytes,
        };
        Self::unpack(bytes, size, layout)
    }
}

/// Required client bytes, including skips and inter-row padding.
pub(crate) fn required_client_bytes(
    format: u32, ty: u32, width: u32, height: u32, depth: u32, layout: &UnpackLayout,
) -> Option<u64> {
    Some(ClientRows::upload(format, ty, [width, height, depth], layout)?.required)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Encoding {
    Unorm8, Bgra8, Snorm8, Integer(usize), Half, Float, Rgb10a2, Rg11b10, Rgb9e5, Depth16, DepthFloat,
}

impl Encoding {
    fn new(dst: GpuTextureFormat, src: Source) -> Result<Self, u32> {
        use GpuTextureFormat::*;
        let encoding = match dst {
            R8Unorm | Rg8Unorm | Rgba8Unorm | Rgba8UnormSrgb => Self::Unorm8,
            Bgra8Unorm => Self::Bgra8,
            R8Snorm | Rg8Snorm | Rgba8Snorm => Self::Snorm8,
            Rgba8Uint if !src.integer && src.format == gl::RGBA && src.ty == gl::UNSIGNED_BYTE => Self::Unorm8,
            R8Uint | R8Sint | Rg8Uint | Rg8Sint | Rgba8Uint | Rgba8Sint => Self::Integer(1),
            R16Uint | R16Sint | Rg16Uint | Rg16Sint | Rgba16Uint | Rgba16Sint => Self::Integer(2),
            R32Uint | R32Sint | Rg32Uint | Rg32Sint | Rgba32Uint | Rgba32Sint => Self::Integer(4),
            R16Float | Rg16Float | Rgba16Float => Self::Half,
            R32Float | Rg32Float | Rgba32Float => Self::Float,
            Rgb10a2Unorm | Rgb10a2Uint => Self::Rgb10a2,
            Rg11b10Ufloat => Self::Rg11b10,
            Rgb9e5Ufloat => Self::Rgb9e5,
            Depth16Unorm => Self::Depth16,
            Depth24Plus | Depth32Float => Self::DepthFloat,
            _ => return Err(gl::INVALID_ENUM),
        };
        let packed_integer = encoding == Self::Rgb10a2 && src.ty == gl::UNSIGNED_INT_2_10_10_10_REV;
        if (src.format == gl::DEPTH_COMPONENT) != matches!(encoding, Self::Depth16 | Self::DepthFloat)
            || (src.integer != matches!(encoding, Self::Integer(_)) && !packed_integer)
        {
            return Err(gl::INVALID_ENUM);
        }
        Ok(encoding)
    }

    fn row_copy(self, src: Source, dst_bytes: u32, premultiply: bool) -> bool {
        if src.bytes != dst_bytes || premultiply || matches!(src.format, gl::ALPHA | gl::LUMINANCE_ALPHA) {
            return false;
        }
        matches!((self, src.ty),
            (Self::Unorm8 | Self::Integer(1), gl::UNSIGNED_BYTE)
            | (Self::Snorm8 | Self::Integer(1), gl::BYTE)
            | (Self::Integer(2), gl::UNSIGNED_SHORT | gl::SHORT)
            | (Self::Integer(4), gl::UNSIGNED_INT | gl::INT)
            | (Self::Float | Self::DepthFloat, gl::FLOAT)
            | (Self::Half, gl::HALF_FLOAT | gl::HALF_FLOAT_OES)
            | (Self::Rgb10a2, gl::UNSIGNED_INT_2_10_10_10_REV)
            | (Self::Rg11b10, gl::UNSIGNED_INT_10F_11F_11F_REV)
            | (Self::Rgb9e5, gl::UNSIGNED_INT_5_9_9_9_REV)
            | (Self::Depth16, gl::UNSIGNED_SHORT))
    }

    fn write_integer(self, out: &mut [u8], rgba: [u32; 4]) {
        if self == Self::Rgb10a2 {
            out.copy_from_slice(&pack_1010102(rgba).to_le_bytes());
        } else if let Self::Integer(size) = self {
            for (dst, lane) in out.chunks_exact_mut(size).zip(rgba) {
                dst.copy_from_slice(&lane.to_le_bytes()[..size]);
            }
        }
    }

    fn write_float(self, out: &mut [u8], mut rgba: [f32; 4]) {
        match self {
            Self::Bgra8 | Self::Unorm8 => {
                if self == Self::Bgra8 { rgba.swap(0, 2); }
                for (dst, c) in out.iter_mut().zip(rgba) { *dst = unorm(c, 255) as u8; }
            }
            Self::Snorm8 => {
                for (dst, c) in out.iter_mut().zip(rgba) {
                    *dst = (c.clamp(-1.0, 1.0) * 127.0).round() as i8 as u8;
                }
            }
            Self::Half => {
                for (dst, c) in out.chunks_exact_mut(2).zip(rgba) {
                    let sign = (c.to_bits() >> 16) as u16 & 0x8000;
                    let half = sign | pack_float_magnitude(c.abs(), 10) as u16;
                    dst.copy_from_slice(&half.to_le_bytes());
                }
            }
            Self::Float | Self::DepthFloat => {
                for (dst, c) in out.chunks_exact_mut(4).zip(rgba) { dst.copy_from_slice(&c.to_le_bytes()); }
            }
            Self::Rgb10a2 => {
                let [r, g, b, a] = rgba;
                let bits = pack_1010102([unorm(r, 1023), unorm(g, 1023), unorm(b, 1023), unorm(a, 3)]);
                out.copy_from_slice(&bits.to_le_bytes());
            }
            Self::Rg11b10 => {
                let pack = |c: f32, m| if c < 0.0 { 0 } else { pack_float_magnitude(c, m) };
                let bits = pack(rgba[0], 6) | (pack(rgba[1], 6) << 11) | (pack(rgba[2], 5) << 22);
                out.copy_from_slice(&bits.to_le_bytes());
            }
            Self::Rgb9e5 => out.copy_from_slice(&pack_rgb9e5([rgba[0], rgba[1], rgba[2]]).to_le_bytes()),
            Self::Depth16 => out.copy_from_slice(&(unorm(rgba[0], 65535) as u16).to_le_bytes()),
            Self::Integer(_) => unreachable!(),
        }
    }
}

fn unorm(c: f32, max: u32) -> u32 { (c.clamp(0.0, 1.0) * max as f32).round() as u32 }

pub(crate) fn u16_le(p: &[u8]) -> u16 { u16::from_le_bytes([p[0], p[1]]) }
pub(crate) fn u32_le(p: &[u8]) -> u32 { u32::from_le_bytes([p[0], p[1], p[2], p[3]]) }

pub(crate) fn pack_1010102([r, g, b, a]: [u32; 4]) -> u32 { r | (g << 10) | (b << 20) | (a << 30) }

/// Three non-negative floats as 9-bit mantissas sharing a 5-bit exponent (bias 15), each
/// clamped to the largest representable value and rounded to nearest.
fn pack_rgb9e5(rgb: [f32; 3]) -> u32 {
    const MAX: f32 = 511.0 / 512.0 * 65536.0;
    let rgb = rgb.map(|c| if c > 0.0 { c.min(MAX) } else { 0.0 });
    let max = rgb[0].max(rgb[1]).max(rgb[2]);
    let mut exp = if max > 0.0 { (max.log2().floor() as i32).max(-16) + 16 } else { 0 };
    let scale = |e: i32| 2f32.powi(e - 24);
    if (max / scale(exp) + 0.5).floor() >= 512.0 { exp += 1; }
    let [r, g, b] = rgb.map(|c| ((c / scale(exp) + 0.5).floor() as u32).min(511));
    r | (g << 9) | (b << 18) | ((exp as u32) << 27)
}

pub(crate) fn unpack_1010102(bits: u32) -> [u32; 4] {
    [bits & 1023, (bits >> 10) & 1023, (bits >> 20) & 1023, bits >> 30]
}

// Binary16 and the unsigned 11/10-bit components share a 5-bit exponent with bias 15.
pub(crate) fn unpack_float_magnitude(bits: u32, mantissa: u32) -> f32 {
    let fraction = bits & ((1 << mantissa) - 1);
    let exponent = bits >> mantissa;
    match exponent {
        0 => fraction as f32 * f32::from_bits((127 - 14 - mantissa) << 23),
        31 => f32::from_bits(0x7f80_0000 | (fraction << (23 - mantissa))),
        _ => f32::from_bits(((exponent + 112) << 23) | (fraction << (23 - mantissa))),
    }
}

pub(crate) fn unpack_rg11b10(v: u32) -> [f32; 4] {
    [
        unpack_float_magnitude(v & 2047, 6),
        unpack_float_magnitude((v >> 11) & 2047, 6),
        unpack_float_magnitude(v >> 22, 5),
        1.0,
    ]
}

pub(crate) fn unpack_rgb9e5(v: u32) -> [f32; 4] {
    let scale = f32::from_bits(((v >> 27) + 127 - 24) << 23);
    [(v & 511) as f32 * scale, ((v >> 9) & 511) as f32 * scale, ((v >> 18) & 511) as f32 * scale, 1.0]
}

fn pack_float_magnitude(value: f32, mantissa: u32) -> u32 {
    let bits = value.to_bits();
    let fraction = bits & 0x7f_ffff;
    let exponent = ((bits >> 23) & 255) as i32 - 112;
    if exponent >= 31 {
        let nan = if value.is_nan() { 1 << (mantissa - 1) } else { 0 };
        return (31 << mantissa) | nan;
    }
    if exponent < -(mantissa as i32) { return 0; }
    let (base, significant, shift) = if exponent <= 0 {
        (0, (1 << 23) | fraction, (1 - exponent) as u32 + 23 - mantissa)
    } else {
        ((exponent as u32) << mantissa, fraction, 23 - mantissa)
    };
    let truncated = base + (significant >> shift);
    let remainder = significant & ((1 << shift) - 1);
    let halfway = 1 << (shift - 1);
    truncated + u32::from(remainder > halfway || (remainder == halfway && truncated & 1 != 0))
}

pub(crate) fn fill_lanes<T>(lanes: &mut [T], pixel: &[u8], size: usize, read: impl Fn(&[u8]) -> T) {
    for (lane, bytes) in lanes.iter_mut().zip(pixel.chunks_exact(size)) { *lane = read(bytes); }
}

fn read_lanes<T: Default + Copy>(pixel: &[u8], size: usize, read: impl Fn(&[u8]) -> T) -> [T; 4] {
    let mut lanes = [T::default(); 4];
    fill_lanes(&mut lanes, pixel, size, read);
    lanes
}

impl Source {
    // Signed components are sign-extended into their u32 bit patterns, including when widened.
    fn integers(self, pixel: &[u8]) -> [u32; 4] {
        let lanes = match self.ty {
            gl::UNSIGNED_BYTE => read_lanes(pixel, 1, |p| u32::from(p[0])),
            gl::BYTE => read_lanes(pixel, 1, |p| p[0] as i8 as u32),
            gl::UNSIGNED_SHORT => read_lanes(pixel, 2, |p| u32::from(u16_le(p))),
            gl::SHORT => read_lanes(pixel, 2, |p| u16_le(p) as i16 as u32),
            gl::INT | gl::UNSIGNED_INT => read_lanes(pixel, 4, u32_le),
            gl::UNSIGNED_INT_2_10_10_10_REV => unpack_1010102(u32_le(pixel)),
            _ => unreachable!(),
        };
        self.expand(lanes, 0, 1)
    }

    fn floats(self, pixel: &[u8]) -> [f32; 4] {
        let lanes = match self.ty {
            gl::UNSIGNED_BYTE => read_lanes(pixel, 1, |p| f32::from(p[0]) / 255.0),
            gl::BYTE => read_lanes(pixel, 1, |p| (f32::from(p[0] as i8) / 127.0).max(-1.0)),
            gl::UNSIGNED_SHORT => read_lanes(pixel, 2, |p| f32::from(u16_le(p)) / 65535.0),
            gl::SHORT => read_lanes(pixel, 2, |p| (f32::from(u16_le(p) as i16) / 32767.0).max(-1.0)),
            gl::UNSIGNED_INT => read_lanes(pixel, 4, |p| (f64::from(u32_le(p)) / f64::from(u32::MAX)) as f32),
            gl::INT => read_lanes(pixel, 4, |p| (f64::from(u32_le(p) as i32) / f64::from(i32::MAX)).max(-1.0) as f32),
            gl::FLOAT => read_lanes(pixel, 4, |p| f32::from_bits(u32_le(p))),
            gl::HALF_FLOAT | gl::HALF_FLOAT_OES => read_lanes(pixel, 2, |p| {
                let bits = u32::from(u16_le(p));
                let magnitude = unpack_float_magnitude(bits & 0x7fff, 10);
                f32::from_bits(((bits & 0x8000) << 16) | magnitude.to_bits())
            }),
            gl::UNSIGNED_SHORT_5_6_5 => {
                let v = u16_le(pixel);
                [(v >> 11) as f32 / 31.0, ((v >> 5) & 63) as f32 / 63.0, (v & 31) as f32 / 31.0, 1.0]
            }
            gl::UNSIGNED_SHORT_4_4_4_4 => {
                let v = u16_le(pixel);
                [v >> 12, (v >> 8) & 15, (v >> 4) & 15, v & 15].map(|c| f32::from(c) / 15.0)
            }
            gl::UNSIGNED_SHORT_5_5_5_1 => {
                let v = u16_le(pixel);
                [(v >> 11) as f32 / 31.0, ((v >> 6) & 31) as f32 / 31.0,
                    ((v >> 1) & 31) as f32 / 31.0, (v & 1) as f32]
            }
            gl::UNSIGNED_INT_2_10_10_10_REV => {
                let [r, g, b, a] = unpack_1010102(u32_le(pixel));
                [r as f32 / 1023.0, g as f32 / 1023.0, b as f32 / 1023.0, a as f32 / 3.0]
            }
            gl::UNSIGNED_INT_10F_11F_11F_REV => unpack_rg11b10(u32_le(pixel)),
            gl::UNSIGNED_INT_5_9_9_9_REV => unpack_rgb9e5(u32_le(pixel)),
            _ => unreachable!(),
        };
        self.expand(lanes, 0.0, 1.0)
    }
}

fn premultiply_integer(rgba: &mut [u32; 4], ty: u32) {
    // Scale by the source type's opaque alpha. Keep all 32 bits of integer precision.
    let (signed, opaque) = match ty {
        gl::BYTE => (true, i8::MAX as u32),
        gl::SHORT => (true, i16::MAX as u32),
        gl::INT => (true, i32::MAX as u32),
        gl::UNSIGNED_BYTE => (false, u8::MAX as u32),
        gl::UNSIGNED_SHORT => (false, u16::MAX as u32),
        gl::UNSIGNED_INT => (false, u32::MAX),
        gl::UNSIGNED_INT_2_10_10_10_REV => (false, 3),
        _ => unreachable!(),
    };
    let alpha = if signed { (rgba[3] as i32).max(0) as u32 } else { rgba[3] };
    for c in &mut rgba[..3] {
        let negative = signed && (*c as i32) < 0;
        let magnitude = if negative { c.wrapping_neg() } else { *c };
        let scaled = ((u64::from(magnitude) * u64::from(alpha) + u64::from(opaque / 2)) / u64::from(opaque)) as u32;
        *c = if negative { scaled.wrapping_neg() } else { scaled };
    }
}

fn output_buffer(width: u32, height: u32, depth: u32, bytes: u32) -> Result<Vec<u8>, u32> {
    let size = (width as usize).checked_mul(height as usize)
        .and_then(|n| n.checked_mul(depth as usize))
        .and_then(|n| n.checked_mul(bytes as usize))
        .filter(|&n| n <= isize::MAX as usize).ok_or(gl::INVALID_OPERATION)?;
    let mut output = Vec::with_capacity(size);
    output.resize(size, 0);
    Ok(output)
}

/// Converts client rows to contiguous GPU texels after the view's own srcOffset.
#[allow(clippy::too_many_arguments)]
pub(crate) fn convert_client_pixels(
    src: &[u8], format: u32, ty: u32, width: u32, height: u32, depth: u32,
    layout: &UnpackLayout, dst: GpuTextureFormat,
) -> Result<Vec<u8>, u32> {
    let source = Source::new(format, ty).ok_or(gl::INVALID_ENUM)?;
    let encoding = Encoding::new(dst, source)?;
    let bytes = gpu_texel_bytes(dst).ok_or(gl::INVALID_ENUM)?;
    if width == 0 || height == 0 || depth == 0 { return Ok(Vec::new()); }
    let rows = ClientRows::unpack(source.bytes, [width, height, depth], layout).ok_or(gl::INVALID_OPERATION)?;
    if rows.required > src.len() as u64 { return Err(gl::INVALID_OPERATION); }
    let mut output = output_buffer(width, height, depth, bytes)?;
    let mut output_rows = output.chunks_exact_mut(width as usize * bytes as usize);
    let premultiply = layout.premultiply_alpha && matches!(source.format, gl::RGBA | gl::LUMINANCE_ALPHA);
    let row_copy = encoding.row_copy(source, bytes, premultiply);
    for z in 0..depth {
        for y in 0..height {
            let y = if layout.flip_y { height - 1 - y } else { y };
            let start = rows.skip + (u64::from(z) * rows.image_rows + u64::from(y)) * rows.stride;
            let row = &src[start as usize..(start + rows.used) as usize];
            let out = output_rows.next().unwrap();
            if row_copy {
                out.copy_from_slice(row);
                continue;
            }
            for (p, target) in row.chunks_exact(source.bytes as usize).zip(out.chunks_exact_mut(bytes as usize)) {
                if encoding == Encoding::Depth16 && ty == gl::UNSIGNED_INT {
                    target.copy_from_slice(&p[2..4]);
                } else if source.integer {
                    let mut rgba = source.integers(p);
                    if premultiply { premultiply_integer(&mut rgba, ty); }
                    encoding.write_integer(target, rgba);
                } else {
                    let mut rgba = source.floats(p);
                    if premultiply {
                        let alpha = rgba[3];
                        for c in &mut rgba[..3] { *c *= alpha; }
                    }
                    encoding.write_float(target, rgba);
                }
            }
        }
    }
    Ok(output)
}

fn quantize_picture(mut rgba: [f32; 4], ty: u32) -> [f32; 4] {
    let maxima = match ty {
        gl::UNSIGNED_SHORT_5_6_5 => [31, 63, 31, 1],
        gl::UNSIGNED_SHORT_4_4_4_4 => [15; 4],
        gl::UNSIGNED_SHORT_5_5_5_1 => [31, 31, 31, 1],
        gl::UNSIGNED_INT_2_10_10_10_REV => [1023, 1023, 1023, 3],
        gl::BYTE => [127; 4], // Picture components are nonnegative.
        gl::SHORT => [32767; 4],
        gl::UNSIGNED_INT_10F_11F_11F_REV => {
            for (c, mantissa) in rgba.iter_mut().zip([6, 6, 5]) {
                *c = unpack_float_magnitude(pack_float_magnitude(*c, mantissa), mantissa);
            }
            return rgba;
        }
        gl::UNSIGNED_INT_5_9_9_9_REV => {
            let max = rgba[0].max(rgba[1]).max(rgba[2]);
            let exponent = (max.to_bits() >> 23).saturating_sub(111);
            let mut step = f32::from_bits((exponent + 127 - 24) << 23);
            if (max / step).round() == 512.0 { step *= 2.0; }
            for c in &mut rgba[..3] { *c = (*c / step).round() * step; }
            return rgba;
        }
        _ => return rgba,
    };
    for (c, max) in rgba.iter_mut().zip(maxima) { *c = unorm(*c, max) as f32 / max as f32; }
    rgba
}

impl Source {
    fn write_picture(self, pixel: [u32; 4], maximum: u32, premultiply: bool, encoding: Encoding, target: &mut [u8]) {
        let [mut r, mut g, mut b, a] = pixel;
        if premultiply {
            let scale = |c| (c * a + maximum / 2) / maximum;
            (r, g, b) = (scale(r), scale(g), scale(b));
        }
        let components = match self.format {
            gl::ALPHA => [a, 0, 0, 0],
            gl::LUMINANCE_ALPHA => [r, a, 0, 0],
            _ => [r, g, b, a],
        };
        if self.integer {
            let components = if maximum > 255 && matches!(self.ty, gl::BYTE | gl::UNSIGNED_BYTE) {
                components.map(|c| (c * 255 + maximum / 2) / maximum)
            } else { components };
            let mut lanes = self.expand(components, 0, 1);
            if self.ty == gl::UNSIGNED_INT_2_10_10_10_REV { lanes[3] = lanes[3].min(3); }
            encoding.write_integer(target, lanes);
        } else {
            let lanes = self.expand(components.map(|c| c as f32 / maximum as f32), 0.0, 1.0);
            encoding.write_float(target, quantize_picture(lanes, self.ty));
        }
    }
}

/// Takes slice rectangles from a top-row-first picture. The flip is in picture coordinates.
#[allow(clippy::too_many_arguments)]
pub(crate) fn convert_image_pixels(
    rgba: &crate::ExternalPixels, img_w: u32, img_h: u32, x: u32, y: u32, width: u32, height: u32, depth: u32,
    rows_per_image: u32, flip_y: bool, premultiply: bool, src_premultiplied: bool,
    format: u32, ty: u32, dst: GpuTextureFormat,
) -> Result<Vec<u8>, u32> {
    let source = Source::new(format, ty).ok_or(gl::INVALID_ENUM)?;
    let encoding = Encoding::new(dst, source)?;
    let bytes = gpu_texel_bytes(dst).ok_or(gl::INVALID_ENUM)?;
    if width == 0 || height == 0 || depth == 0 { return Ok(Vec::new()); }
    if u64::from(img_w) * u64::from(img_h) > (rgba.component_count() / 4) as u64 { return Err(gl::INVALID_OPERATION); }
    let mut output = output_buffer(width, height, depth, bytes)?;
    let columns = width.min(img_w.saturating_sub(x)) as usize;
    if columns == 0 { return Ok(output); }
    let premultiply = premultiply && !src_premultiplied;
    let row_copy = source.format == gl::RGBA && ty == gl::UNSIGNED_BYTE && !premultiply
        && matches!(encoding, Encoding::Unorm8 | Encoding::Integer(1));
    let mut output_rows = output.chunks_exact_mut(width as usize * bytes as usize);
    for z in 0..depth {
        let slice_y = u64::from(y) + u64::from(z) * u64::from(rows_per_image);
        for dy in 0..height {
            let row = slice_y + u64::from(dy);
            let out = output_rows.next().unwrap();
            if row >= u64::from(img_h) { continue; }
            let sy = if flip_y { img_h - 1 - row as u32 } else { row as u32 };
            let start = (sy as usize * img_w as usize + x as usize) * 4;
            let range = start..start + columns * 4;
            match rgba {
                crate::ExternalPixels::Rgba8(data) if row_copy => out[..range.len()].copy_from_slice(&data[range]),
                crate::ExternalPixels::Rgba8(data) => {
                    for (p, dst) in data[range].as_chunks::<4>().0.iter().zip(out.chunks_exact_mut(bytes as usize)) {
                        source.write_picture(p.map(u32::from), 255, premultiply, encoding, dst);
                    }
                }
                crate::ExternalPixels::Rgba16(data) => {
                    for (p, dst) in data[range].as_chunks::<4>().0.iter().zip(out.chunks_exact_mut(bytes as usize)) {
                        source.write_picture(p.map(u32::from), 65535, premultiply, encoding, dst);
                    }
                }
            }
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use GpuTextureFormat::*;

    fn texel(src: &[u8], format: u32, ty: u32, dst: GpuTextureFormat) -> Vec<u8> {
        convert_client_pixels(src, format, ty, 1, 1, 1, &UnpackLayout::default(), dst).unwrap()
    }

    #[test]
    fn rgb_u8_to_rgba8_pads_alpha_and_alignment() {
        let layout = UnpackLayout::default();
        let data = [1,2,3, 4,5,6, 7,8,9, 0xee,0xee,0xee, 10,11,12, 13,14,15, 16,17,18];
        assert_eq!(required_client_bytes(gl::RGB, gl::UNSIGNED_BYTE, 3, 2, 1, &layout), Some(21));
        let out = convert_client_pixels(&data, gl::RGB, gl::UNSIGNED_BYTE, 3, 2, 1, &layout, Rgba8Unorm).unwrap();
        assert_eq!(out, [1,2,3,255, 4,5,6,255, 7,8,9,255, 10,11,12,255, 13,14,15,255, 16,17,18,255]);
    }

    #[test]
    fn luminance_alpha_and_alpha_expand() {
        assert_eq!(texel(&[10,20], gl::LUMINANCE_ALPHA, gl::UNSIGNED_BYTE, Rgba8Unorm), [10,10,10,20]);
        assert_eq!(texel(&[7], gl::ALPHA, gl::UNSIGNED_BYTE, Rgba8Unorm), [0,0,0,7]);
        assert_eq!(texel(&[9], gl::LUMINANCE, gl::UNSIGNED_BYTE, Rgba8Unorm), [9,9,9,255]);
        assert_eq!(texel(&[1,2,3,4], gl::SRGB_ALPHA, gl::UNSIGNED_BYTE, Bgra8Unorm), [3,2,1,4]);
    }

    #[test]
    fn packed_565_4444_5551_expand() {
        for (v, format, ty, expected) in [
            (0xf800u16, gl::RGB, gl::UNSIGNED_SHORT_5_6_5, [255,0,0,255]),
            (0x0f0f, gl::RGBA, gl::UNSIGNED_SHORT_4_4_4_4, [0,255,0,255]),
            (0x0001, gl::RGBA, gl::UNSIGNED_SHORT_5_5_5_1, [0,0,0,255]),
        ] {
            assert_eq!(texel(&v.to_le_bytes(), format, ty, Rgba8Unorm), expected);
        }
    }

    #[test]
    fn rgb_float_to_rgba32f_and_rgba16f() {
        let rgb = [1.0f32, 0.5, 0.25].map(f32::to_le_bytes).concat();
        assert_eq!(texel(&rgb, gl::RGB, gl::FLOAT, Rgba32Float), [1.0f32,0.5,0.25,1.0].map(f32::to_le_bytes).concat());
        assert_eq!(texel(&rgb, gl::RGB, gl::FLOAT, Rgba16Float), [0x00,0x3c, 0x00,0x38, 0x00,0x34, 0x00,0x3c]);
        // Halfway values round to even for both normal and subnormal results.
        for (bits, expected) in [(0x3f80_1000u32, 0x3c00u16), (0x3f80_3000, 0x3c02),
            (0x3300_0000, 0), (0x3300_0001, 1), (0xc780_0000, 0xfc00), (0x7f80_0001, 0x7e00)]
        {
            assert_eq!(texel(&bits.to_le_bytes(), gl::RED, gl::FLOAT, R16Float), expected.to_le_bytes());
        }
        assert_eq!(texel(&[1,0x80], gl::RED, gl::HALF_FLOAT_OES, R32Float), 0xb380_0000u32.to_le_bytes());
    }

    #[test]
    fn flip_y_and_skip_rows_pixels_row_length() {
        let mut layout = UnpackLayout { row_length: 4, skip_rows: 1, skip_pixels: 1, flip_y: true, ..Default::default() };
        let src: Vec<_> = (0u8..48).collect();
        let read = |s: &[u8], d, l: &UnpackLayout| {
            convert_client_pixels(s, gl::RED, gl::UNSIGNED_BYTE, 2, 2, d, l, R8Unorm).unwrap()
        };
        assert_eq!(read(&src[..16], 1, &layout), [9,10,5,6]);
        layout.image_height = 4;
        layout.skip_images = 1;
        assert_eq!(required_client_bytes(gl::RED, gl::UNSIGNED_BYTE, 2, 2, 2, &layout), Some(43));
        assert_eq!(read(&src[..43], 2, &layout), [25,26,21,22, 41,42,37,38]);
    }

    #[test]
    fn premultiply_rgba8() {
        let layout = UnpackLayout { premultiply_alpha: true, ..Default::default() };
        let out = convert_client_pixels(&[200,100,50,128], gl::RGBA, gl::UNSIGNED_BYTE, 1, 1, 1, &layout, Rgba8Unorm);
        assert_eq!(out.unwrap(), [100,50,25,128]);
    }

    #[test]
    fn image_rect_flip_and_formats() {
        let img = crate::ExternalPixels::Rgba8(vec![1,2,3,4, 5,6,7,8, 201,100,50,128, 40,41,42,43]);
        let image = |format, ty, dst| {
            convert_image_pixels(&img, 2,2, 0,0, 2,2,1, 2, true,false,false, format,ty,dst).unwrap()
        };
        assert_eq!(image(gl::RGB, gl::UNSIGNED_BYTE, Rgba8Unorm),
            [201,100,50,255, 40,41,42,255, 1,2,3,255, 5,6,7,255]);
        assert_eq!(image(gl::LUMINANCE, gl::UNSIGNED_BYTE, Rgba8Unorm),
            [201,201,201,255, 40,40,40,255, 1,1,1,255, 5,5,5,255]);
        assert_eq!(image(gl::RED, gl::FLOAT, R32Float), [201.0f32,40.0,1.0,5.0].map(|r| (r / 255.0).to_le_bytes()).concat());
        let clipped = convert_image_pixels(&img, 2,2, 1,0, 2,1,3, 1, true,false,false, gl::RGBA,gl::UNSIGNED_BYTE,Rgba8Unorm);
        assert_eq!(clipped.unwrap(), [40,41,42,43, 0,0,0,0, 5,6,7,8, 0,0,0,0, 0,0,0,0, 0,0,0,0]);
        let packed = convert_image_pixels(&img, 2,2, 0,0, 1,1,1, 1, true,true,false,
            gl::RGB, gl::UNSIGNED_SHORT_5_6_5, Rgba8Unorm);
        assert_eq!(packed.unwrap(), [99,49,25,255]);
    }

    #[test]
    fn short_source_is_invalid_operation() {
        let layout = UnpackLayout::default();
        assert_eq!(convert_client_pixels(&[0; 20], gl::RGB, gl::UNSIGNED_BYTE, 3,2,1, &layout, Rgba8Unorm),
            Err(gl::INVALID_OPERATION));
        assert_eq!(convert_image_pixels(&crate::ExternalPixels::Rgba8(vec![0; 3]), 1,1, 0,0, 1,1,1, 1, false,false,false,
            gl::RGBA,gl::UNSIGNED_BYTE,Rgba8Unorm), Err(gl::INVALID_OPERATION));
        assert_eq!(convert_client_pixels(&[0; 4], gl::DEPTH_STENCIL, gl::UNSIGNED_INT_24_8, 1,1,1,
            &layout, Depth24PlusStencil8), Err(gl::INVALID_ENUM));
        assert_eq!(required_client_bytes(gl::RGBA, gl::FLOAT, u32::MAX,u32::MAX,0, &layout), Some(0));
        assert_eq!(required_client_bytes(gl::RGBA, gl::FLOAT, u32::MAX,u32::MAX,1, &layout), None);
    }

    #[test]
    fn rgb9e5_and_r11g11b10() {
        let shared = (16u32 << 27) | (128 << 9) | 256;
        let expected = (14u32 << 17) | (15 << 6);
        assert_eq!(texel(&shared.to_le_bytes(), gl::RGB, gl::UNSIGNED_INT_5_9_9_9_REV, Rg11b10Ufloat), expected.to_le_bytes());
        assert_eq!(texel(&expected.to_le_bytes(), gl::RGB, gl::UNSIGNED_INT_10F_11F_11F_REV, Rgba32Float),
            [1.0f32,0.5,0.0,1.0].map(f32::to_le_bytes).concat());
        // floats into shared-exponent texels: 1, 0.5, 0 share exponent 16; the largest clamps
        let floats = [1.0f32, 0.5, 0.0].map(f32::to_le_bytes).concat();
        assert_eq!(texel(&floats, gl::RGB, gl::FLOAT, Rgb9e5Ufloat), shared.to_le_bytes());
        let huge = [1.0e9f32, 0.0, 0.0].map(f32::to_le_bytes).concat();
        assert_eq!(texel(&huge, gl::RGB, gl::FLOAT, Rgb9e5Ufloat), ((31u32 << 27) | 511).to_le_bytes());
    }

    #[test]
    fn integer_rgb_to_rgba32ui() {
        let rgb = [1u32,2,3].map(u32::to_le_bytes).concat();
        assert_eq!(texel(&rgb, gl::RGB_INTEGER, gl::UNSIGNED_INT, Rgba32Uint), [1u32,2,3,1].map(u32::to_le_bytes).concat());
        assert_eq!(texel(&[255,128,0], gl::RGB_INTEGER, gl::BYTE, Rgba16Sint), [255,255, 128,255, 0,0, 1,0]);
        assert_eq!(texel(&[255,255,0,128], gl::DEPTH_COMPONENT, gl::UNSIGNED_INT, Depth16Unorm), [0,128]);
        assert_eq!(texel(&[255,255], gl::DEPTH_COMPONENT, gl::UNSIGNED_SHORT, Depth24Plus), 1.0f32.to_le_bytes());
    }
}
