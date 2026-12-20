//! An alpha-weighted area filter shared by still and animated images. Streaming
//! formats send spans of matching pixels directly to the filter. Its scratch
//! space is two rows of the destination regardless of the natural dimensions.

use super::*;

#[derive(Clone, Copy)]
pub(super) struct Scale {
    pub width: usize,
    pub height: usize,
    source_width: usize,
    source_height: usize,
}

impl Scale {
    pub fn new(w: usize, h: usize, max_dim: u32, limits: &Limits) -> Result<Self, ImageError> {
        // Validate the source independently of the smaller output allocation.
        if max_dim == 0 && (w > limits.max_dimension || h > limits.max_dimension) {
            return Err(ImageError::DimensionsTooLarge { width: w, height: h });
        }
        checked_pixel_count_with_limit(w, h, NATIVE_MAX_IMAGE_DECODED_BYTES)?;
        let long = w.max(h);
        let short = |n: usize| ((n * w.min(h) + long / 2) / long).max(1);
        let mut hi = long.min(limits.max_dimension);
        if max_dim != 0 {
            hi = hi.min(max_dim as usize);
        }
        let mut lo = 0;
        let budget = limits.max_pixels().min(MAX_IMAGE_PIXELS);
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            if mid * short(mid) > budget {
                hi = mid - 1;
            } else {
                lo = mid;
            }
        }
        let (width, height) = if w >= h { (lo, short(lo)) } else { (short(lo), lo) };
        limits.checked_pixel_count(width, height)?;
        Ok(Self { width, height, source_width: w, source_height: h })
    }

    fn unchanged(self) -> bool {
        self.width == self.source_width && self.height == self.source_height
    }

    pub fn rgba(self, pixels: Vec<u8>) -> Vec<u8> {
        if self.unchanged() {
            return pixels;
        }
        let mut filter = Filter::new(self);
        for px in pixels.chunks_exact(4) {
            filter.span(1, [px[0], px[1], px[2], px[3]]);
        }
        filter.rgba
    }
}

pub(super) struct Filter<T = u8> {
    size: Scale,
    // Source coordinates in units of destination pixels. An output pixel
    // spans source_width by source_height such units.
    x: usize,
    y: usize,
    line: Vec<[u64; 4]>,
    sums: Vec<[u64; 4]>,
    rgba: Vec<T>,
}

impl<T: Into<u64> + TryFrom<u64> + Copy> Filter<T> {
    pub fn new(size: Scale) -> Self {
        Self {
            size, x: 0, y: 0,
            line: vec![[0; 4]; size.width],
            sums: vec![[0; 4]; size.width],
            rgba: Vec::with_capacity(size.width * size.height * 4),
        }
    }

    pub fn span(&mut self, len: usize, px: [T; 4]) {
        let [r, g, b, a]: [u64; 4] = px.map(Into::into);
        let mut units = self.size.width * len;
        while units > 0 {
            let col = self.x / self.size.source_width;
            let weight = units.min((col + 1) * self.size.source_width - self.x);
            let alpha = a * weight as u64;
            let line = &mut self.line[col];
            line[0] += r * alpha;
            line[1] += g * alpha;
            line[2] += b * alpha;
            line[3] += alpha;
            self.x += weight;
            units -= weight;
            if self.x == self.size.width * self.size.source_width {
                self.finish_line();
                self.x = 0;
            }
        }
    }

    fn finish_line(&mut self) {
        let mut units = self.size.height;
        while units > 0 {
            let weight = units.min(self.size.source_height - self.y);
            for (dst, src) in self.sums.iter_mut().zip(&self.line) {
                for (sum, &part) in dst.iter_mut().zip(src) {
                    *sum += part * weight as u64;
                }
            }
            units -= weight;
            self.y += weight;
            if self.y == self.size.source_height {
                let total = (self.size.source_width * self.size.source_height) as u64;
                for &[r, g, b, a] in &self.sums {
                    // A weighted mean stays within the input sample range.
                    let sample = |v| T::try_from(v).ok().expect("bounded sample");
                    let color = |c: u64| sample((c + a / 2) / a.max(1));
                    self.rgba.extend_from_slice(&[color(r), color(g), color(b), sample((a + total / 2) / total)]);
                }
                self.y = 0;
                self.sums.fill([0; 4]);
            }
        }
        self.line.fill([0; 4]);
    }

    pub fn samples(self) -> Vec<T> { self.rgba }
}

impl Filter<u8> {
    pub fn finish(self) -> Decoded {
        Decoded::still(self.rgba, self.size.width, self.size.height)
    }
}

/// Apply the same output policy as [`decode_bounded`] to predecoded sRGB
/// samples, reusing the supplied allocation when the dimensions already fit.
pub fn bound_rgba(width: u32, height: u32, rgba: Vec<u8>, max_dim: u32, limits: &Limits) -> Result<Decoded, ImageError> {
    let (width, height) = (width as usize, height as usize);
    let scale = Scale::new(width, height, max_dim, limits)?;
    if rgba.len() != width * height * 4 {
        return Err(ImageError::InvalidPixelAlignment(rgba.len()));
    }
    Ok(Decoded::still(scale.rgba(rgba), scale.width, scale.height))
}

/// Decode just the first composited frame in sRGB. `max_dim` bounds the
/// longest side (0 means the supplied limits alone). QOI runs, baseline JPEG
/// MCU rows and standard PNG scanlines can be filtered without allocating a
/// natural-size picture.
pub fn decode_bounded(data: &[u8], max_dim: u32, limits: &Limits) -> Result<Decoded, ImageError> {
    Ok(decode_bounded_frame(data, max_dim, limits, false)?.image)
}

/// A display-sized first frame and its original layout dimensions, both upright.
pub struct BoundedFrame {
    pub image: Decoded,
    pub intrinsic: (usize, usize),
    pub samples: Option<SourceSamples>,
}

/// Optional samples at the display size for wide-gamut surfaces.
pub enum SourceSamples {
    /// PNG samples before colour conversion. Eight-bit inputs expand to the full range.
    Rgba16(Vec<u16>),
    /// Extended linear sRGB from a CMYK profile, before clipping for the display.
    Cmyk(CmykPicture),
}

/// Like [`decode_bounded`], but also return the intrinsic size and optionally
/// preserve source samples for wide-gamut surfaces under the same byte limit.
pub fn decode_bounded_frame(data: &[u8], max_dim: u32, limits: &Limits, keep_samples: bool) -> Result<BoundedFrame, ImageError> {
    let format = detect_image_format(data).ok_or(ImageError::UnsupportedFormat)?;
    let streamed = match format {
        "jpg" => jpeg_rows::downscale(data, max_dim, limits, keep_samples)?,
        "png" => png_rows::downscale(data, max_dim, limits, keep_samples)?,
        "bmp" => bmp(data, max_dim, limits)?,
        "qoi" => {
            let mut decoder = QoiDecoder::new_with_options(ZCursor::new(data), decoder_options());
            decoder.decode_headers().map_err(ImageError::QoiDecode)?;
            let (width, height) = decoder.get_dimensions().ok_or(ImageError::EmptyData)?;
            let size = Scale::new(width, height, max_dim, limits)?;
            if size.unchanged() { None } else {
                Some(BoundedFrame { image: qoi(data, size)?, intrinsic: (width, height), samples: None })
            }
        }
        _ => None,
    };
    if let Some(image) = streamed {
        return Ok(image);
    }
    let mut image = if is_animated_image(data) || format == "gif" {
        animation::first(data, limits)?
    } else {
        decode_with(Path::new(""), data, limits)?
    };
    let intrinsic = (image.width, image.height);
    let pixels = image.frames.first_mut().ok_or(ImageError::EmptyData)?;
    let source_rgba16 = if keep_samples && format == "png" && pixels.len() <= limits.max_decoded_bytes / 2 {
        let size = Scale::new(intrinsic.0, intrinsic.1, max_dim, limits)?;
        let samples = decode_png_rgba16(data, limits).ok().flatten()
            .filter(|(w, h, rgba)| (*w, *h) == intrinsic && rgba.len() == pixels.len())
            .map(|(_, _, rgba)| rgba)
            .unwrap_or_else(|| pixels.iter().map(|&v| u16::from(v) * 257).collect());
        Some(if size.unchanged() { samples } else {
            let mut filter = Filter::new(size);
            for p in samples.chunks_exact(4) { filter.span(1, [p[0], p[1], p[2], p[3]]); }
            filter.samples()
        })
    } else { None };
    convert_to_srgb(data, pixels);
    let image = bound_rgba(image.width as u32, image.height as u32, image.into_first_frame(), max_dim, limits)?;
    Ok(BoundedFrame { image, intrinsic, samples: source_rgba16.map(SourceSamples::Rgba16) })
}

/// BMP stores uncompressed colour rows on four-byte boundaries, normally
/// bottom-up. Check the entire pixel extent before allocating the output.
fn bmp(data: &[u8], max_dim: u32, limits: &Limits) -> Result<Option<BoundedFrame>, ImageError> {
    let Some(header) = data.get(..54) else { return Ok(None) };
    if header[14..18] != 40u32.to_le_bytes() || header[26..28] != [1, 0] || header[30..34] != [0; 4] {
        return Ok(None);
    }
    let bpp = match &header[28..30] {
        [24, 0] => 3,
        [32, 0] => 4,
        _ => return Ok(None),
    };
    let offset = u32::from_le_bytes(header[10..14].try_into().unwrap()) as usize;
    let width = u32::from_le_bytes(header[18..22].try_into().unwrap()) as usize;
    let stored_height = i32::from_le_bytes(header[22..26].try_into().unwrap());
    let height = stored_height.unsigned_abs() as usize;
    let size = Scale::new(width, height, max_dim, limits)?;
    let stride = (width * bpp).next_multiple_of(4);
    let bad = || ImageError::BmpDecode(BmpDecoderErrors::GenericStatic("BMP pixel data is truncated"));
    let pixels = data.get(offset..).and_then(|b| b.get(..height * stride)).filter(|_| offset >= 54).ok_or_else(bad)?;
    if size.unchanged() {
        return Ok(None);
    }
    let mut filter = Filter::new(size);
    for y in 0..height {
        let start = (if stored_height < 0 { y } else { height - y - 1 }) * stride;
        for pixel in pixels[start..start + width * bpp].chunks_exact(bpp) {
            filter.span(1, [pixel[2], pixel[1], pixel[0], 255]);
        }
    }
    Ok(Some(BoundedFrame { image: filter.finish(), intrinsic: (width, height), samples: None }))
}

/// Feed QOI's run-length, indexed and differential codes to the filter as
/// spans. Never expand a run past the pixel count in the header.
fn qoi(data: &[u8], size: Scale) -> Result<Decoded, ImageError> {
    let bad = || ImageError::QoiDecode(QoiErrors::GenericStatic("Invalid QOI stream"));
    let mut stream = data.get(14..).and_then(|b| b.strip_suffix(&[0, 0, 0, 0, 0, 0, 0, 1])).ok_or_else(bad)?.iter();
    let mut byte = || stream.next().copied().ok_or_else(bad);
    let mut table = [[0u8; 4]; 64];
    let mut px = [0u8, 0, 0, 255];
    let mut remaining = size.source_width * size.source_height;
    let mut filter = Filter::new(size);
    while remaining > 0 {
        let mut count = 1;
        match byte()? {
            0xff => px = [byte()?, byte()?, byte()?, byte()?],
            0xfe => px = [byte()?, byte()?, byte()?, px[3]],
            index @ 0..=63 => px = table[index as usize],
            code @ 64..=127 => {
                for (c, shift) in px.iter_mut().zip([4, 2, 0]) {
                    *c = c.wrapping_add((code >> shift) & 3).wrapping_sub(2);
                }
            }
            code @ 128..=191 => {
                let dg = (code & 63).wrapping_sub(32);
                let extra = byte()?;
                px[0] = px[0].wrapping_add(dg).wrapping_add(extra >> 4).wrapping_sub(8);
                px[1] = px[1].wrapping_add(dg);
                px[2] = px[2].wrapping_add(dg).wrapping_add(extra & 15).wrapping_sub(8);
            }
            run => count = usize::from(run & 63) + 1,
        }
        remaining = remaining.checked_sub(count).ok_or_else(bad)?;
        let [r, g, b, a] = px.map(usize::from);
        table[(r * 3 + g * 5 + b * 7 + a * 11) % 64] = px;
        filter.span(count, px);
    }
    if stream.next().is_some() {
        return Err(bad());
    }
    Ok(filter.finish())
}
