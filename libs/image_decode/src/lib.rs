//! Pictures decoded to RGBA: PNG (and animated PNG), JPEG, WebP (and animated WebP), GIF, BMP,
//! QOI, ICO and a subset of intra AVIF. Each still picture is upright as its EXIF says.
//! Animations can be advanced frame by frame or collected with their delays. No platform: the app's drawing (`makepad-draw`'s `ImageBuffer`) and
//! headless tools read pictures through this one decoder.
#![forbid(unsafe_code)]

use makepad_gif::{ColorOutput, DecodeOptions, DisposalMethod};
use makepad_webp::WebPDecoder;
use makepad_zune_bmp::BmpDecoder;
use makepad_zune_jpeg::JpegDecoder;
use makepad_zune_png::makepad_zune_core::bytestream::ZCursor;
use makepad_zune_png::makepad_zune_core::colorspace::ColorSpace;
use makepad_zune_png::makepad_zune_core::options::DecoderOptions;
use makepad_zune_png::{BlendOp, DisposeOp, PngDecoder};
use makepad_zune_qoi::QoiDecoder;
use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};

pub use makepad_gif::DecodingError as GifDecodeErrors;
pub use makepad_webp::DecodingError as WebpDecodeErrors;
pub use makepad_zune_bmp::BmpDecoderErrors;
pub use makepad_zune_jpeg::errors::DecodeErrors as JpgDecodeErrors;
pub use makepad_zune_png::error::PngDecodeErrors;
pub use makepad_zune_qoi::QoiErrors;

mod avif;
mod animation;
pub use animation::Animation;
mod bounded;
pub use bounded::{bound_rgba, decode_bounded, decode_bounded_frame, BoundedFrame, SourceSamples};
mod jpeg_rows;
mod png_rows;
mod profile;
pub use profile::convert_to_srgb;
mod cmyk;
pub use cmyk::{decode_cmyk_jpg, CmykPicture};
mod exif;
pub use exif::*;
mod ico;
pub use ico::decode_ico;

/// The largest side a picture may have, pixels.
pub const MAX_IMAGE_DIMENSION: usize = 16384;
/// Hard upper bound on a decoded image or animation atlas in bytes. Browser
/// textures have a tighter admission limit; native retains the existing 1 GiB
/// cap (the RGBA size of a 16384x16384 image). Other 32-bit targets (e.g.,
/// armv7 Android) get 128 MiB (32 MP): decoding holds a few buffers of up to
/// this size at once, and several 1 GiB ones don't fit in a 32-bit address
/// space, so an oversized image would abort the app instead of failing.
pub const WEB_MAX_IMAGE_DECODED_BYTES: usize = 64 * 1024 * 1024;
pub const NATIVE_32BIT_MAX_IMAGE_DECODED_BYTES: usize = 128 * 1024 * 1024;
pub const NATIVE_MAX_IMAGE_DECODED_BYTES: usize = 1024 * 1024 * 1024;
pub const MAX_IMAGE_DECODED_BYTES: usize = if cfg!(target_arch = "wasm32") {
    WEB_MAX_IMAGE_DECODED_BYTES
} else if cfg!(target_pointer_width = "32") {
    NATIVE_32BIT_MAX_IMAGE_DECODED_BYTES
} else {
    NATIVE_MAX_IMAGE_DECODED_BYTES
};
pub const IMAGE_RGBA_BYTES_PER_PIXEL: usize = 4;
/// Hard upper bound on total pixels in a decoded buffer or animation atlas.
pub const MAX_IMAGE_PIXELS: usize = MAX_IMAGE_DECODED_BYTES / IMAGE_RGBA_BYTES_PER_PIXEL;
/// Hard upper bound on animation frames. Pixel caps alone do not account for
/// per-frame Vec overhead, which matters for malicious tiny-frame animations.
pub const MAX_IMAGE_FRAMES: usize = 4096;

/// What one decode may produce: the largest side, the most decoded bytes (an animation's frames
/// together) and the most frames. [`decode`] uses [`Limits::DEFAULT`]; a caller that wants a
/// tighter cap for some pictures (pictures from another computer, thumbnails) passes its own to
/// [`decode_with`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub max_dimension: usize,
    pub max_decoded_bytes: usize,
    pub max_frames: usize,
}

impl Limits {
    pub const DEFAULT: Limits = Limits { max_dimension: MAX_IMAGE_DIMENSION, max_decoded_bytes: MAX_IMAGE_DECODED_BYTES, max_frames: MAX_IMAGE_FRAMES };
    /// Shared by web page decoding, GPU texture restoration and software paint.
    pub const WEB: Limits = Limits { max_dimension: 8192, max_decoded_bytes: WEB_MAX_IMAGE_DECODED_BYTES, max_frames: 512 };

    fn max_pixels(&self) -> usize {
        self.max_decoded_bytes / IMAGE_RGBA_BYTES_PER_PIXEL
    }

    /// `width * height`, or `DimensionsTooLarge` when a side is 0 or past `max_dimension`, or the
    /// RGBA bytes past `max_decoded_bytes`.
    pub fn checked_pixel_count(&self, width: usize, height: usize) -> Result<usize, ImageError> {
        if width > self.max_dimension || height > self.max_dimension {
            return Err(ImageError::DimensionsTooLarge { width, height });
        }
        checked_pixel_count_with_limit(width, height, self.max_decoded_bytes)
    }

    /// How many frames of `frame_pixels` an animation may have.
    fn max_frames_of(&self, frame_pixels: usize) -> usize {
        (self.max_pixels() / frame_pixels).max(1).min(self.max_frames)
    }
}

#[derive(Debug)]
pub enum ImageError {
    EmptyData,
    InvalidPixelAlignment(usize),
    JpgDecode(JpgDecodeErrors),
    PathNotFound(PathBuf),
    PngDecode(PngDecodeErrors),
    GifDecode(GifDecodeErrors),
    WebpDecode(WebpDecodeErrors),
    BmpDecode(BmpDecoderErrors),
    QoiDecode(QoiErrors),
    QoiEncode(makepad_zune_qoi::QoiEncodeErrors),
    DimensionsTooLarge { width: usize, height: usize },
    DataTooLarge { bytes: usize, limit: usize },
    UnsupportedFormat,
    Http(String),
    Worker(String),
}

impl Error for ImageError {}

impl From<PngDecodeErrors> for ImageError {
    fn from(value: PngDecodeErrors) -> Self {
        Self::PngDecode(value)
    }
}

impl fmt::Display for ImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

/// A decoded picture: its frames as RGBA bytes (not premultiplied, row by row from the top),
/// each `width` x `height`. A still picture has one frame; an animation's frames are composited
/// as browsers show them, each shown for its delay (seconds).
#[derive(Clone, Debug, Default)]
pub struct Decoded {
    pub width: usize,
    pub height: usize,
    pub frames: Vec<Vec<u8>>,
    pub delays: Vec<f64>,
}

impl Decoded {
    fn still(rgba: Vec<u8>, width: usize, height: usize) -> Decoded {
        Decoded { width, height, frames: vec![rgba], delays: Vec::new() }
    }

    /// An animation's frames, or the one picture.
    fn frames(frames: Vec<Vec<u8>>, delays: Vec<f64>, width: usize, height: usize) -> Decoded {
        match frames.len() {
            1 => Decoded { width, height, frames, delays: Vec::new() },
            _ => Decoded { width, height, frames, delays },
        }
    }

    /// The first frame (the picture, when it is still).
    pub fn into_first_frame(mut self) -> Vec<u8> {
        self.frames.swap_remove(0)
    }
}

/// Consume a bounded field of an encoded image.
fn take<'a>(input: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    let (value, rest) = input.split_at_checked(n)?;
    *input = rest;
    Some(value)
}

/// Decode one canonical Huffman code, returning its index in code order.
/// Both JPEG scans and PNG's DEFLATE data transmit code bits MSB first.
fn huffman_index(counts: &[usize], mut bit: impl FnMut() -> Option<usize>) -> Option<usize> {
    let (mut value, mut index) = (0, 0);
    for &count in counts {
        value = value * 2 + bit()?;
        if value < count {
            return Some(index + value);
        }
        value -= count;
        index += count;
    }
    None
}

/// The decoders' own ceiling. A caller's tighter [`Limits`] refuses a picture right after its
/// headers, before any pixel buffer, as `DimensionsTooLarge` in every format.
fn decoder_options() -> DecoderOptions {
    DecoderOptions::default().set_max_width(MAX_IMAGE_DIMENSION).set_max_height(MAX_IMAGE_DIMENSION)
}

fn png_decoder_options() -> DecoderOptions {
    decoder_options().png_set_strip_to_8bit(true)
}

pub fn checked_rgba_byte_len(pixel_count: usize, max_decoded_bytes: usize) -> Option<usize> {
    pixel_count.checked_mul(IMAGE_RGBA_BYTES_PER_PIXEL).filter(|&bytes| bytes <= max_decoded_bytes)
}

/// Validates `width`/`height` against the supplied decoded-byte policy and
/// returns `width * height`, rejecting invalid dimensions before allocation.
pub fn checked_pixel_count_with_limit(width: usize, height: usize, max_decoded_bytes: usize) -> Result<usize, ImageError> {
    if width == 0 || height == 0 || width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
        return Err(ImageError::DimensionsTooLarge { width, height });
    }
    let pixels = width.checked_mul(height).ok_or(ImageError::DimensionsTooLarge { width, height })?;
    checked_rgba_byte_len(pixels, max_decoded_bytes).map(|_| pixels).ok_or(ImageError::DimensionsTooLarge { width, height })
}

pub fn checked_pixel_count(width: usize, height: usize) -> Result<usize, ImageError> {
    checked_pixel_count_with_limit(width, height, MAX_IMAGE_DECODED_BYTES)
}

/// `width` x `height` pixels of one to four bytes each (grey, grey and alpha, RGB, RGBA) as RGBA.
pub fn to_rgba(in_data: &[u8], width: usize, height: usize) -> Result<Vec<u8>, ImageError> {
    let pixels = checked_pixel_count(width, height)?;
    if in_data.len() % pixels != 0 {
        return Err(ImageError::InvalidPixelAlignment(in_data.len()));
    }
    let components = in_data.len() / pixels;
    let mut out = Vec::with_capacity(pixels * 4);
    match components {
        4 => out.extend_from_slice(&in_data[..pixels * 4]),
        3 => in_data.chunks_exact(3).take(pixels).for_each(|p| out.extend_from_slice(&[p[0], p[1], p[2], 0xff])),
        2 => in_data.chunks_exact(2).take(pixels).for_each(|p| out.extend_from_slice(&[p[0], p[0], p[0], p[1]])),
        1 => in_data.iter().take(pixels).for_each(|&v| out.extend_from_slice(&[v, v, v, 0xff])),
        unsupported => return Err(ImageError::InvalidPixelAlignment(unsupported)),
    }
    Ok(out)
}

/// The format `data` starts as: `png`, `jpg`, `webp`, `gif`, `bmp`, `qoi`, `avif` or `ico`.
pub fn detect_image_format(data: &[u8]) -> Option<&'static str> {
    if data.len() >= 8 && &data[0..8] == b"\x89PNG\r\n\x1a\n" {
        Some("png")
    } else if data.len() >= 2 && data[0] == 0xFF && data[1] == 0xD8 {
        Some("jpg")
    } else if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        Some("webp")
    } else if data.len() >= 6 && data[0] == 0x47 && data[1] == 0x49 && data[2] == 0x46 && data[3] == 0x38 && (data[4] == 0x37 || data[4] == 0x39) && data[5] == 0x61 {
        Some("gif")
    } else if data.len() >= 2 && data[0] == 0x42 && data[1] == 0x4D {
        Some("bmp")
    } else if data.len() >= 4 && &data[0..4] == b"qoif" {
        Some("qoi")
    } else if data.len() >= 4 && data[0] == 0 && data[1] == 0 && data[2] == 1 && data[3] == 0 {
        Some("ico")
    } else if data.get(4..8) == Some(b"ftyp") && avif::sniff(data) {
        Some("avif")
    } else {
        None
    }
}

pub fn detect_image_format_from_path_and_data(image_path: &Path, data: &[u8]) -> Option<&'static str> {
    // Prefer magic-byte detection over file extensions so in-memory/binary
    // resources decode correctly even when their synthetic path has no extension.
    if let Some(format) = detect_image_format(data) {
        return Some(format);
    }

    // Keep extension fallback for edge cases where headers are unavailable.
    let ext = image_path.extension().and_then(|s| s.to_str()).map(|s| s.to_lowercase());
    match ext.as_deref() {
        Some("jpg") | Some("jpeg") => Some("jpg"),
        Some("png") => Some("png"),
        Some("webp") => Some("webp"),
        Some("gif") => Some("gif"),
        Some("bmp") => Some("bmp"),
        Some("qoi") => Some("qoi"),
        Some("ico") => Some("ico"),
        Some("avif") => Some("avif"),
        _ => None,
    }
}

/// Decodes a picture of any format read here, its format from its bytes (else `image_path`'s
/// extension), under [`Limits::DEFAULT`].
pub fn decode(image_path: &Path, data: &[u8]) -> Result<Decoded, ImageError> {
    decode_with(image_path, data, &Limits::DEFAULT)
}

/// [`decode`] under the caller's `limits`.
pub fn decode_with(image_path: &Path, data: &[u8], limits: &Limits) -> Result<Decoded, ImageError> {
    if data.len() > limits.max_decoded_bytes {
        return Err(ImageError::DataTooLarge { bytes: data.len(), limit: limits.max_decoded_bytes });
    }
    match detect_image_format_from_path_and_data(image_path, data).ok_or(ImageError::UnsupportedFormat)? {
        "jpg" => decode_jpg(data, limits),
        "png" => decode_png(data, limits),
        "webp" => decode_webp(data, limits),
        "gif" => decode_gif(data, limits),
        "bmp" => decode_bmp(data, limits),
        "qoi" => decode_qoi(data, limits),
        "ico" => decode_ico(data, limits),
        "avif" => avif::decode(data, limits),
        _ => Err(ImageError::UnsupportedFormat),
    }
}

/// A picture's pixels as RGBA bytes, row by row from the top, upright: its width, its height and
/// its pixels. An animation gives its first frame.
pub fn decode_rgba(data: &[u8]) -> Result<(usize, usize, Vec<u8>), ImageError> {
    let decoded = if is_animated_image(data) {
        animation::first(data, &Limits::DEFAULT)?
    } else {
        decode(Path::new(""), data)?
    };
    let (width, height) = (decoded.width, decoded.height);
    Ok((width, height, decoded.into_first_frame()))
}

pub fn decode_png(data: &[u8], limits: &Limits) -> Result<Decoded, ImageError> {
    let cursor = ZCursor::new(data);
    // 16-bit PNGs (e.g. 16-bit HDR PNG screenshots) decode as u16 and fail our u8 path; strip to 8-bit.
    let mut decoder = PngDecoder::new_with_options(cursor, png_decoder_options());
    decoder.decode_headers()?;
    let (width, height) = decoder.dimensions().ok_or(ImageError::PngDecode(PngDecodeErrors::GenericStatic("Failed to get PNG image dimensions")))?;
    limits.checked_pixel_count(width, height)?;

    if decoder.is_animated() {
        return animation::png(decoder, limits);
    }

    // Oriented by the EXIF known once the headers are read, as `image_size_by_data` sees it: an
    // eXIf after the image data (which the full decode also parses) does not turn the picture.
    let exif = decoder.info().and_then(|info| png_header_exif(data, info));
    let image = decoder.decode()?;
    let decoded_data = image.u8().ok_or(ImageError::PngDecode(PngDecodeErrors::GenericStatic("Failed to decode PNG image data as a slice of u8 bytes")))?;
    let still = Decoded::still(to_rgba(&decoded_data, width, height)?, width, height);
    Ok(orient(still, exif.as_deref()))
}

/// A still PNG's pixels at its sixteen bits per channel: its width, its height and its RGBA
/// samples (not premultiplied, row by row from the top, upright as [`decode_png`] turns them).
/// `None` for a PNG of eight bits or fewer per channel and for an animation, without decoding.
pub fn decode_png_rgba16(data: &[u8], limits: &Limits) -> Result<Option<(usize, usize, Vec<u16>)>, ImageError> {
    // The bit depth follows the signature, the IHDR chunk header and its two sizes.
    if data.get(24) != Some(&16) {
        return Ok(None);
    }
    let mut decoder = PngDecoder::new_with_options(ZCursor::new(data), decoder_options());
    decoder.decode_headers()?;
    if decoder.is_animated() {
        return Ok(None);
    }
    let (width, height) = decoder.dimensions().ok_or(ImageError::PngDecode(PngDecodeErrors::GenericStatic("Failed to get PNG image dimensions")))?;
    let pixels = limits.checked_pixel_count(width, height)?;
    if pixels.checked_mul(4 * size_of::<u16>()).is_none_or(|bytes| bytes > limits.max_decoded_bytes) {
        return Err(ImageError::DimensionsTooLarge { width, height });
    }
    let exif = decoder.info().and_then(|info| png_header_exif(data, info));
    let samples = decoder.decode()?.u16().ok_or(ImageError::PngDecode(PngDecodeErrors::GenericStatic("Failed to decode PNG image data as 16-bit samples")))?;
    if samples.len() % pixels != 0 {
        return Err(ImageError::InvalidPixelAlignment(samples.len()));
    }
    let rgba: Vec<u16> = match samples.len() / pixels {
        4 => samples,
        3 => samples.chunks_exact(3).flat_map(|p| [p[0], p[1], p[2], u16::MAX]).collect(),
        2 => samples.chunks_exact(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
        1 => samples.iter().flat_map(|&v| [v, v, v, u16::MAX]).collect(),
        unsupported => return Err(ImageError::InvalidPixelAlignment(unsupported)),
    };
    Ok(Some(match exif.as_deref().and_then(tiff_orientation) {
        Some(orientation @ 2..=8) => {
            let (turned, width, height) = exif::turn_rgba(&rgba, width, height, orientation);
            (width, height, turned)
        }
        _ => (width, height, rgba),
    }))
}

pub fn decode_webp(data: &[u8], limits: &Limits) -> Result<Decoded, ImageError> {
    let cursor = std::io::Cursor::new(data);
    let mut decoder = WebPDecoder::new(std::io::BufReader::new(cursor)).map_err(ImageError::WebpDecode)?;
    decoder.set_memory_limit(limits.max_pixels() * 4);
    let (width, height) = decoder.dimensions();
    let (width, height) = (width as usize, height as usize);
    limits.checked_pixel_count(width, height)?;
    let buf_size = decoder.output_buffer_size().filter(|&len| len <= limits.max_decoded_bytes).ok_or(ImageError::WebpDecode(WebpDecodeErrors::ImageTooLarge))?;

    if !decoder.is_animated() {
        let mut buf = vec![0u8; buf_size];
        decoder.read_image(&mut buf).map_err(ImageError::WebpDecode)?;
        let still = Decoded::still(to_rgba(&buf, width, height)?, width, height);
        let exif = decoder.exif_metadata().ok().flatten();
        return Ok(orient(still, exif.as_deref()));
    }

    animation::webp(decoder, limits)
}

pub fn decode_gif(data: &[u8], limits: &Limits) -> Result<Decoded, ImageError> {
    animation::gif(data, limits)
}

pub fn decode_jpg(data: &[u8], limits: &Limits) -> Result<Decoded, ImageError> {
    let cursor = ZCursor::new(data);
    let mut decoder = JpegDecoder::new_with_options(cursor, decoder_options());
    decoder.decode_headers().map_err(ImageError::JpgDecode)?;
    let (width, height) = decoder.dimensions().ok_or(ImageError::JpgDecode(JpgDecodeErrors::FormatStatic("Failed to decode JPG image dimensions")))?;
    limits.checked_pixel_count(width, height)?;
    if matches!(decoder.input_colorspace(), Some(ColorSpace::CMYK | ColorSpace::YCCK)) {
        if let Some(picture) = decode_cmyk_jpg(data, limits)? {
            return Ok(Decoded::still(picture.srgb8(), picture.width, picture.height));
        }
    }
    // The orientation is the one the headers give, as `image_size_by_data` reads it: an APP1 that
    // comes after the first scan is not the picture's EXIF.
    let exif = decoder.exif().cloned();
    let pixels = decoder.decode().map_err(ImageError::JpgDecode)?;
    let still = Decoded::still(to_rgba(&pixels, width, height)?, width, height);
    Ok(orient(still, exif.as_deref()))
}

pub fn decode_bmp(data: &[u8], limits: &Limits) -> Result<Decoded, ImageError> {
    let cursor = ZCursor::new(data);
    let mut decoder = BmpDecoder::new_with_options(cursor, decoder_options());
    decoder.decode_headers().map_err(ImageError::BmpDecode)?;
    let (width, height) = decoder.dimensions().ok_or(ImageError::BmpDecode(BmpDecoderErrors::GenericStatic("Failed to get BMP image dimensions")))?;
    limits.checked_pixel_count(width, height)?;
    let pixels = decoder.decode().map_err(ImageError::BmpDecode)?;
    Ok(Decoded::still(to_rgba(&pixels, width, height)?, width, height))
}

/// Lossless backing for a straight RGBA surface with no encoded source,
/// including a derived raster whose orientation differs from the original.
pub fn encode_qoi_rgba(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, ImageError> {
    use makepad_zune_qoi::makepad_zune_core::{bit_depth::BitDepth, options::EncoderOptions};
    let (width, height) = (width as usize, height as usize);
    if checked_pixel_count(width, height)? * 4 != rgba.len() {
        return Err(ImageError::InvalidPixelAlignment(rgba.len()));
    }
    let options = EncoderOptions::new(width, height, ColorSpace::RGBA, BitDepth::Eight);
    let mut encoded = Vec::new();
    makepad_zune_qoi::QoiEncoder::new(rgba, options).encode(&mut encoded).map_err(ImageError::QoiEncode)?;
    Ok(encoded)
}

pub fn decode_qoi(data: &[u8], limits: &Limits) -> Result<Decoded, ImageError> {
    let cursor = ZCursor::new(data);
    let mut decoder = QoiDecoder::new_with_options(cursor, decoder_options());
    decoder.decode_headers().map_err(ImageError::QoiDecode)?;
    let (width, height) = decoder.get_dimensions().ok_or(ImageError::QoiDecode(QoiErrors::GenericStatic("Failed to get QOI image dimensions")))?;
    limits.checked_pixel_count(width, height)?;
    let pixels = decoder.decode().map_err(ImageError::QoiDecode)?;
    Ok(Decoded::still(to_rgba(&pixels, width, height)?, width, height))
}

/// Expands tightly-packed RGB pixels to RGBA with full opacity.
fn rgb_to_rgba(rgb: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgb.len() / 3 * 4);
    for px in rgb.chunks_exact(3) {
        out.extend_from_slice(&[px[0], px[1], px[2], 0xFF]);
    }
    out
}

/// Draws the RGBA pixel `src` over the RGBA pixel `dst`, neither of them premultiplied.
fn blend_rgba_over(dst: &mut [u8], src: &[u8]) {
    let src_alpha = u32::from(src[3]);
    if src_alpha == 0xFF {
        dst.copy_from_slice(src);
        return;
    }
    if src_alpha == 0 {
        return;
    }
    let dst_alpha = u32::from(dst[3]) * (0xFF - src_alpha) / 0xFF;
    let out_alpha = src_alpha + dst_alpha;
    for (dst_channel, &src_channel) in dst.iter_mut().zip(src).take(3) {
        let blended = u32::from(src_channel) * src_alpha + u32::from(*dst_channel) * dst_alpha;
        *dst_channel = ((blended + out_alpha / 2) / out_alpha) as u8;
    }
    dst[3] = out_alpha as u8;
}

/// Returns true if `data` is an animated GIF, WebP or PNG, by looking at its headers only.
pub fn is_animated_image(data: &[u8]) -> bool {
    match detect_image_format(data) {
        Some("gif") => gif_has_multiple_frames(data).unwrap_or(false),
        // An animated WebP starts with a VP8X chunk whose flags have the animation bit set.
        Some("webp") => data.get(12..16) == Some(&b"VP8X"[..]) && data.get(20).is_some_and(|flags| flags & 0x02 != 0),
        Some("png") => png_has_multiple_frames(data).unwrap_or(false),
        _ => false,
    }
}

/// Returns whether a GIF has at least two frames, skipping over all the blocks before its second one.
fn gif_has_multiple_frames(data: &[u8]) -> Option<bool> {
    let color_table_len = |flags: u8| if flags & 0x80 != 0 { 3 << ((flags & 0x07) + 1) } else { 0 };
    let skip_sub_blocks = |mut pos: usize| -> Option<usize> {
        loop {
            let len = *data.get(pos)? as usize;
            pos += 1 + len;
            if len == 0 {
                return Some(pos);
            }
        }
    };
    // The header and logical screen descriptor are 13 bytes, followed by an optional global color table.
    let mut pos = 13 + color_table_len(*data.get(10)?);
    let mut num_frames = 0;
    loop {
        match *data.get(pos)? {
            // An extension: its introducer, its label, then its data sub-blocks.
            0x21 => pos = skip_sub_blocks(pos + 2)?,
            // An image descriptor, an optional local color table, the LZW code size, then sub-blocks.
            0x2C => {
                num_frames += 1;
                if num_frames > 1 {
                    return Some(true);
                }
                pos = skip_sub_blocks(pos + 10 + color_table_len(*data.get(pos + 9)?) + 1)?;
            }
            _ => return Some(false),
        }
    }
}

/// Returns whether a PNG has an `acTL` chunk for more than one frame before its image data.
fn png_has_multiple_frames(data: &[u8]) -> Option<bool> {
    let mut pos = 8;
    loop {
        let len = u32::from_be_bytes(data.get(pos..pos + 4)?.try_into().ok()?) as usize;
        match data.get(pos + 4..pos + 8)? {
            b"acTL" => {
                let num_frames = u32::from_be_bytes(data.get(pos + 8..pos + 12)?.try_into().ok()?);
                return Some(num_frames > 1);
            }
            b"IDAT" | b"IEND" => return Some(false),
            _ => pos = pos.checked_add(12)?.checked_add(len)?,
        }
    }
}

fn png_size(data: &[u8]) -> Result<(usize, usize), ImageError> {
    let cursor = ZCursor::new(data);
    let mut decoder = PngDecoder::new_with_options(cursor, png_decoder_options());
    decoder.decode_headers()?;
    let (width, height) = decoder.dimensions().ok_or(ImageError::PngDecode(PngDecodeErrors::GenericStatic("Failed to get PNG image dimensions")))?;
    checked_pixel_count(width, height)?;
    // Animations are never rotated, see `apply_exif_orientation`.
    let exif = if decoder.is_animated() { None } else { decoder.info().and_then(|info| png_header_exif(data, info)) };
    Ok(get_oriented_size((width, height), exif.as_deref()))
}

/// Returns the `(width, height)` in pixels of an encoded image as it's shown (after its EXIF orientation),
/// auto-detecting the format from the data's magic bytes (falling back to the path's extension).
/// Reads only headers for most formats; does not fully decode.
pub fn image_size_by_data(data: &[u8], image_path: &Path) -> Result<(usize, usize), ImageError> {
    let format = detect_image_format_from_path_and_data(image_path, data).ok_or(ImageError::UnsupportedFormat)?;
    match format {
        "jpg" => {
            let cursor = ZCursor::new(data);
            let mut decoder = JpegDecoder::new_with_options(cursor, decoder_options());
            decoder.decode_headers().map_err(ImageError::JpgDecode)?;
            let (width, height) = decoder.dimensions().ok_or(ImageError::JpgDecode(JpgDecodeErrors::FormatStatic("Failed to get JPG image dimensions after decoding headers")))?;
            checked_pixel_count(width, height)?;
            Ok(get_oriented_size((width, height), decoder.exif().map(Vec::as_slice)))
        }
        "png" => png_size(data),
        "webp" => {
            let cursor = std::io::Cursor::new(data);
            let mut decoder = WebPDecoder::new(std::io::BufReader::new(cursor)).map_err(ImageError::WebpDecode)?;
            let (width, height) = decoder.dimensions();
            let (width, height) = (width as usize, height as usize);
            checked_pixel_count(width, height)?;
            let exif = if decoder.is_animated() { None } else { decoder.exif_metadata().ok().flatten() };
            Ok(get_oriented_size((width, height), exif.as_deref()))
        }
        "gif" => {
            let decoder = DecodeOptions::new().read_info(std::io::Cursor::new(data)).map_err(ImageError::GifDecode)?;
            let width = decoder.width() as usize;
            let height = decoder.height() as usize;
            checked_pixel_count(width, height)?;
            Ok((width, height))
        }
        "bmp" => {
            let cursor = ZCursor::new(data);
            let mut decoder = BmpDecoder::new_with_options(cursor, decoder_options());
            decoder.decode_headers().map_err(ImageError::BmpDecode)?;
            let (width, height) = decoder.dimensions().ok_or(ImageError::BmpDecode(BmpDecoderErrors::GenericStatic("Failed to get BMP image dimensions")))?;
            checked_pixel_count(width, height)?;
            Ok((width, height))
        }
        "qoi" => {
            let cursor = ZCursor::new(data);
            let mut decoder = QoiDecoder::new_with_options(cursor, decoder_options());
            decoder.decode_headers().map_err(ImageError::QoiDecode)?;
            let (width, height) = decoder.get_dimensions().ok_or(ImageError::QoiDecode(QoiErrors::GenericStatic("Failed to get QOI image dimensions")))?;
            checked_pixel_count(width, height)?;
            Ok((width, height))
        }
        "ico" => ico::ico_size(data),
        "avif" => avif::dimensions(data),
        _ => Err(ImageError::UnsupportedFormat),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_gif::{Encoder, Frame};

    /// A 2x2 GIF of two frames: black and red, then red and green.
    fn two_frame_gif() -> Vec<u8> {
        let palette = [0x00, 0x00, 0x00, 0xff, 0x00, 0x00, 0x00, 0xff, 0x00];
        let mut data = Vec::new();
        {
            let mut encoder = Encoder::new(&mut data, 2, 2, &palette).unwrap();
            for pixels in [[0u8, 1, 1, 0], [1, 2, 2, 1]] {
                let frame = Frame { width: 2, height: 2, delay: 5, buffer: pixels.to_vec().into(), ..Default::default() };
                encoder.write_frame(&frame).unwrap();
            }
        }
        data
    }

    /// One 32-bit DIB with pixels and an AND mask for a 3-by-2 icon.
    fn dib_ico(directory_height: u8, width: i32, stored_height: i32) -> Vec<u8> {
        let mut dib = 40u32.to_le_bytes().to_vec();
        dib.extend_from_slice(&width.to_le_bytes());
        dib.extend_from_slice(&stored_height.to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes()); // planes
        dib.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        dib.resize(40, 0);
        dib.extend_from_slice(&[0xff; 3 * 2 * 4]);
        dib.extend_from_slice(&[0; 2 * 4]); // each mask row is padded to four bytes

        let mut ico = vec![0, 0, 1, 0, 1, 0]; // one icon directory entry
        ico.extend_from_slice(&[3, directory_height, 0, 0, 1, 0, 32, 0]);
        ico.extend_from_slice(&(dib.len() as u32).to_le_bytes());
        ico.extend_from_slice(&22u32.to_le_bytes()); // immediately after the directory
        ico.extend_from_slice(&dib);
        ico
    }

    #[test]
    fn an_ico_reports_the_size_it_decodes_to() {
        let path = Path::new("");
        for (directory_height, stored_height) in [(2, 4), (1, 4), (2, -4)] {
            let ico = dib_ico(directory_height, 3, stored_height);
            let sniffed = image_size_by_data(&ico, path).expect("read DIB size");
            let decoded = decode(path, &ico).expect("decode DIB");
            assert_eq!((sniffed, (decoded.width, decoded.height)), ((3, 2), (3, 2)), "directory height {directory_height}, DIB height {stored_height}");
        }
        for (width, height) in [(0, 4), (-3, 4), (3, 0), (3, 3), (3, -3)] {
            let ico = dib_ico(2, width, height);
            assert!(matches!(image_size_by_data(&ico, path), Err(ImageError::BmpDecode(_))), "sniff should report a bad DIB header for {width}x{height}");
            assert!(matches!(decode(path, &ico), Err(ImageError::BmpDecode(_))), "decode should report a bad DIB header for {width}x{height}");
        }
    }

    #[test]
    fn an_animation_reads_as_its_first_frame() {
        let gif = two_frame_gif();
        let decoded = decode(Path::new(""), &gif).unwrap();
        assert_eq!((decoded.width, decoded.height, decoded.frames.len()), (2, 2, 2));
        let (w, h, rgba) = decode_rgba(&gif).unwrap();
        assert_eq!((w, h), (2, 2));
        let black = [0x00, 0x00, 0x00, 0xff];
        let red = [0xff, 0x00, 0x00, 0xff];
        assert_eq!(rgba, [black, red, red, black].concat());
    }

    /// One picture each as PNG, JPEG and WebP, its left half red and its right half blue: each
    /// reads at its size with its colours where they are (a JPEG's within its loss, away from
    /// the edge between them).
    #[test]
    fn png_jpeg_and_webp_each_read_with_their_pixels() {
        use makepad_zune_png::makepad_zune_core::{bit_depth::BitDepth, colorspace::ColorSpace, options::EncoderOptions};
        let (w, h) = (32usize, 16usize);
        let rgba: Vec<u8> = (0..w * h).flat_map(|i| if i % w < w / 2 { [200, 30, 40, 255] } else { [30, 60, 210, 255] }).collect();
        let mut png = Vec::new();
        makepad_zune_png::PngEncoder::new(&rgba, EncoderOptions::new(w, h, ColorSpace::RGBA, BitDepth::Eight)).encode(&mut png).unwrap();
        let mut jpeg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpeg, 95).encode(&rgba, w as u16, h as u16, jpeg_encoder::ColorType::Rgba).unwrap();
        let mut webp = Vec::new();
        makepad_webp::WebPEncoder::new(&mut webp).encode(&rgba, w as u32, h as u32, makepad_webp::ColorType::Rgba8).unwrap();
        for (name, bytes, loss) in [("PNG", png, 0u8), ("JPEG", jpeg, 20), ("WebP", webp, 0)] {
            let (dw, dh, got) = decode_rgba(&bytes).unwrap_or_else(|e| panic!("{name}: {e:?}"));
            assert_eq!((dw, dh, got.len()), (w, h, w * h * 4), "{name}");
            for (i, (a, b)) in got.chunks_exact(4).zip(rgba.chunks_exact(4)).enumerate() {
                if loss > 0 && (w / 2 - 4..w / 2 + 4).contains(&(i % w)) {
                    continue;
                }
                assert!((0..3).all(|c| a[c].abs_diff(b[c]) <= loss) && a[3] == 255, "{name} at {}, {}: {a:?} for {b:?}", i % w, i / w);
            }
        }
    }

    /// A 16-bit PNG keeps every sample through `decode_png_rgba16` (RGB gains an opaque alpha, an
    /// early eXIf turns it as it turns the 8-bit decode); an 8-bit PNG answers `None`.
    #[test]
    fn a_sixteen_bit_png_keeps_its_samples() {
        use makepad_zune_png::makepad_zune_core::{bit_depth::BitDepth, colorspace::ColorSpace, options::EncoderOptions};
        let (w, h) = (8usize, 2usize);
        // Ten-bit steps in sixteen-bit samples: an 8-bit decode folds them into two or three values.
        let rgb: Vec<u16> = (0..w * h).flat_map(|i| [i as u16 * 64, 1000 + i as u16, 65535 - i as u16]).collect();
        let bytes: Vec<u8> = rgb.iter().flat_map(|v| v.to_be_bytes()).collect();
        let mut png = Vec::new();
        makepad_zune_png::PngEncoder::new(&bytes, EncoderOptions::new(w, h, ColorSpace::RGB, BitDepth::Sixteen)).encode(&mut png).unwrap();
        let rgba: Vec<u16> = rgb.chunks_exact(3).flat_map(|p| [p[0], p[1], p[2], u16::MAX]).collect();
        assert_eq!(decode_png_rgba16(&png, &Limits::DEFAULT).unwrap(), Some((w, h, rgba.clone())));
        let eight = decode_png(&png, &Limits::DEFAULT).unwrap();
        assert_eq!((eight.width, eight.height, eight.frames[0].len()), (w, h, w * h * 4), "the 8-bit decode still reads it");
        let reds: std::collections::BTreeSet<u8> = eight.frames[0].chunks_exact(4).take(w).map(|p| p[0]).collect();
        assert!(reds.len() < w, "and folds the ten-bit steps: {reds:?}");

        let turned = decode_png_rgba16(&exif::tests::with_exif(&png, 6, false), &Limits::DEFAULT).unwrap().unwrap();
        assert_eq!((turned.0, turned.1), (h, w), "an early eXIf turns the samples");
        assert_eq!(turned.2[(h - 1) * 4..h * 4], rgba[..4], "a quarter turn clockwise moves the first pixel to the end of the first row");

        let oriented = exif::tests::with_exif(&png, 6, false);
        let frame = decode_bounded_frame(&oriented, 4, &Limits { max_decoded_bytes: 32, ..Limits::WEB }, true).unwrap();
        assert_eq!(frame.intrinsic, (2, 8));
        assert_eq!((frame.image.width, frame.image.height), (1, 4));
        // The first sample averages the top-left two by two group without dropping low bits.
        let Some(SourceSamples::Rgba16(values)) = frame.samples else { panic!("missing sixteen-bit samples") };
        assert_eq!(&values[..4], &[288, 1005, 65531, 65535]);
        assert_eq!(decode_bounded(&oriented, 4, &Limits::WEB).unwrap().frames, frame.image.frames);

        let few_bytes = Limits { max_decoded_bytes: w * h * 8 - 1, ..Limits::DEFAULT };
        assert!(matches!(decode_png_rgba16(&png, &few_bytes), Err(ImageError::DimensionsTooLarge { .. })), "a byte limit one short refuses it");
        let mut plain = Vec::new();
        makepad_zune_png::PngEncoder::new(&vec![7u8; w * h * 4], EncoderOptions::new(w, h, ColorSpace::RGBA, BitDepth::Eight)).encode(&mut plain).unwrap();
        assert_eq!(decode_png_rgba16(&plain, &Limits::DEFAULT).unwrap(), None, "an 8-bit PNG has no 16-bit samples");
        assert_eq!(decode_png_rgba16(b"not a picture", &Limits::DEFAULT).unwrap(), None);
    }

    #[test]
    fn decode_with_tighter_limits_refuses_what_decode_accepts() {
        use makepad_zune_png::makepad_zune_core::{bit_depth::BitDepth, colorspace::ColorSpace, options::EncoderOptions};
        let (w, h) = (600usize, 2usize);
        let rgba = vec![90u8; w * h * 4];
        let mut png = Vec::new();
        makepad_zune_png::PngEncoder::new(&rgba, EncoderOptions::new(w, h, ColorSpace::RGBA, BitDepth::Eight)).encode(&mut png).unwrap();
        let decoded = decode(Path::new(""), &png).expect("the default limits take a 600 px wide picture");
        assert_eq!((decoded.width, decoded.height), (w, h));
        let tight = Limits { max_dimension: 512, ..Limits::DEFAULT };
        assert!(matches!(decode_with(Path::new(""), &png, &tight), Err(ImageError::DimensionsTooLarge { width: 600, height: 2 })), "512 px limits refuse it");
        let few_bytes = Limits { max_decoded_bytes: w * h * 4 - 1, ..Limits::DEFAULT };
        assert!(matches!(decode_with(Path::new(""), &png, &few_bytes), Err(ImageError::DimensionsTooLarge { .. })), "a byte limit one short refuses it");
    }

    /// Extended XMP comes in segments of any order. A set is put together when it is whole, and
    /// one that never is costs no more than reading it.
    #[test]
    fn extended_xmp_is_put_together_once_whole() {
        let mut jpeg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpeg, 90).encode(&[128; 8 * 8], 8, 8, jpeg_encoder::ColorType::Luma).unwrap();
        let segment = |guid: u8, total: u32, offset: u32, data: &[u8]| {
            let mut body = b"http://ns.adobe.com/xmp/extension/\0".to_vec();
            body.extend_from_slice(&[guid; 32]);
            body.extend_from_slice(&total.to_be_bytes());
            body.extend_from_slice(&offset.to_be_bytes());
            body.extend_from_slice(data);
            [&[0xff, 0xe1][..], &(body.len() as u16 + 2).to_be_bytes(), &body].concat()
        };
        let read = |segments: &[Vec<u8>]| {
            let data = [&jpeg[..2], &segments.concat(), &jpeg[2..]].concat();
            assert_eq!(image_size_by_data(&data, Path::new("")).unwrap(), (8, 8));
            let mut decoder = JpegDecoder::new(ZCursor::new(&data[..]));
            decoder.decode_headers().unwrap();
            let info = decoder.info().unwrap();
            info.extended_xmp.zip(info.extended_xmp_guid)
        };
        let whole = |data: &[u8], guid: u8| Some((data.to_vec(), vec![guid; 32]));

        assert_eq!(read(&[segment(1, 6, 4, b"ef"), segment(1, 6, 0, b"ab"), segment(1, 6, 2, b"cd")]), whole(b"abcdef", 1));
        assert_eq!(read(&[segment(1, 2, 0, b"ab"), segment(2, 2, 0, b"cd")]), whole(b"cd", 2), "a later whole set replaces the first");
        assert_eq!(read(&[segment(1, 4, 0, b"ab"), segment(1, 4, 0, b"ab")]), None, "an overlap");
        assert_eq!(read(&[segment(1, 4, 0, b"ab"), segment(1, 4, 1, b"bcd")]), None, "more than declared");
        assert_eq!(read(&[segment(1, 4, 0, b"ab"), segment(2, 4, 2, b"cd")]), None, "parts of two sets");
        let again = [segment(1, 4, 0, b"ab"), segment(1, 4, 0, b"ab"), segment(1, 4, 0, b"ab"), segment(1, 4, 2, b"cd")];
        assert_eq!(read(&again), whole(b"abcd", 1), "what overlapped is gone, and a whole set after it is read");

        // Against as many APP1 segments of that length which are no XMP: rereading the set at
        // each marker costs forty times as much and more.
        let never_whole: Vec<_> = (0..20_000).map(|i| segment(1, u32::MAX, i, b"x")).collect();
        let other: Vec<_> = never_whole.iter().map(|s| [&s[..4], &vec![b'?'; s.len() - 4]].concat()).collect();
        let time = |segments: &[Vec<u8>]| {
            let data = [&jpeg[..2], &segments.concat(), &jpeg[2..]].concat();
            (0..3).map(|_| {
                let start = std::time::Instant::now();
                assert_eq!(image_size_by_data(&data, Path::new("")).unwrap(), (8, 8));
                start.elapsed()
            }).min().unwrap()
        };
        let (plain, xmp) = (time(&other), time(&never_whole));
        assert!(xmp < plain * 8 + std::time::Duration::from_millis(20), "{xmp:?} against {plain:?}");
        assert_eq!(read(&never_whole), None);
    }

    #[test]
    fn what_is_not_a_picture_says_so() {
        assert!(matches!(decode_rgba(b"not a picture"), Err(ImageError::UnsupportedFormat)));
    }
}

#[cfg(test)]
mod stream_tests;
