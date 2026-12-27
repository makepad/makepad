//! On-demand composition of GIF, APNG and WebP frames. The frame returned to
//! the caller and the next frame's starting canvas alternate on each advance.
//! Disposal to previous leaves that starting canvas untouched.

use super::*;
use std::io::{BufReader, Cursor};
use std::sync::Arc;
use super::bounded::Scale;
use super::profile::Profile;

enum Source<T: AsRef<[u8]>> {
    Gif(makepad_gif::Decoder<Cursor<T>>),
    Png(PngDecoder<ZCursor<T>>),
    Webp(WebPDecoder<BufReader<Cursor<T>>>),
}

struct Reader<T: AsRef<[u8]>> {
    source: Source<T>,
    canvas: Vec<u8>,
    width: usize,
    height: usize,
}

/// One traversal of an encoded animation, with a bounded output size.
/// The encoded bytes can also back the image cache between traversals.
pub struct Animation {
    reader: Reader<Arc<[u8]>>,
    scale: Scale,
    profile: Option<Profile>,
}

impl Animation {
    pub fn new(data: Arc<[u8]>, max_dim: u32, limits: &Limits) -> Result<Self, ImageError> {
        let profile = Profile::read(&data);
        let reader = Reader::open(data, limits)?;
        let scale = Scale::new(reader.width, reader.height, max_dim, limits)?;
        Ok(Self { reader, scale, profile })
    }

    pub fn dimensions(&self) -> (usize, usize) {
        (self.scale.width, self.scale.height)
    }

    /// Upper bound on decoded RGBA bytes retained between advances. The
    /// caller owns the returned frame. GIF also retains its last patch
    /// and WebP owns its canvas internally.
    pub fn retained_frame_bytes(&self) -> usize {
        let bytes = self.reader.canvas.len();
        match &self.reader.source {
            Source::Gif(decoder) => bytes + decoder.current_frame_info().map_or(0, |f| f.buffer.len()),
            Source::Png(_) => bytes,
            Source::Webp(_) => self.reader.width * self.reader.height * 4,
        }
    }

    /// The next complete straight RGBA frame in sRGB, and its duration in
    /// seconds. Returns None at the end of one traversal.
    pub fn next_frame(&mut self) -> Result<Option<(Vec<u8>, f64)>, ImageError> {
        let Some((mut frame, delay)) = self.reader.advance()? else { return Ok(None) };
        if let Some(profile) = &self.profile {
            profile.convert(&mut frame);
        }
        Ok(Some((self.scale.rgba(frame), delay)))
    }
}

pub(super) fn first(data: &[u8], limits: &Limits) -> Result<Decoded, ImageError> {
    let mut reader = Reader::open(data, limits)?;
    let (frame, _) = reader.advance()?.ok_or(ImageError::EmptyData)?;
    Ok(Decoded::still(frame, reader.width, reader.height))
}

pub(super) fn gif(data: &[u8], limits: &Limits) -> Result<Decoded, ImageError> {
    Reader::gif(data, limits)?.atlas(limits)
}

pub(super) fn png(decoder: PngDecoder<ZCursor<&[u8]>>, limits: &Limits) -> Result<Decoded, ImageError> {
    Reader::png(decoder, limits)?.atlas(limits)
}

pub(super) fn webp(decoder: WebPDecoder<BufReader<Cursor<&[u8]>>>, limits: &Limits) -> Result<Decoded, ImageError> {
    Reader::webp(decoder, limits)?.atlas(limits)
}

impl<T: AsRef<[u8]>> Reader<T> {
    fn open(data: T, limits: &Limits) -> Result<Self, ImageError> {
        match detect_image_format(data.as_ref()) {
            Some("gif") => Self::gif(data, limits),
            Some("png") => {
                let mut decoder = PngDecoder::new_with_options(ZCursor::new(data), png_decoder_options());
                decoder.decode_headers()?;
                Self::png(decoder, limits)
            }
            Some("webp") => {
                let decoder = WebPDecoder::new(BufReader::new(Cursor::new(data))).map_err(ImageError::WebpDecode)?;
                Self::webp(decoder, limits)
            }
            _ => Err(ImageError::UnsupportedFormat),
        }
    }

    fn gif(data: T, limits: &Limits) -> Result<Self, ImageError> {
        let mut options = DecodeOptions::new();
        options.set_color_output(ColorOutput::RGBA);
        let bytes = std::num::NonZeroU64::new(limits.max_decoded_bytes as u64).ok_or(ImageError::EmptyData)?;
        options.set_memory_limit(makepad_gif::MemoryLimit::Bytes(bytes));
        let decoder = options.read_info(Cursor::new(data)).map_err(ImageError::GifDecode)?;
        let (width, height) = (usize::from(decoder.width()), usize::from(decoder.height()));
        let pixels = limits.checked_pixel_count(width, height)?;
        Ok(Self { source: Source::Gif(decoder), width, height, canvas: vec![0; pixels * 4] })
    }

    fn png(decoder: PngDecoder<ZCursor<T>>, limits: &Limits) -> Result<Self, ImageError> {
        if !decoder.is_animated() {
            return Err(ImageError::UnsupportedFormat);
        }
        let (width, height) = decoder.dimensions().ok_or(ImageError::EmptyData)?;
        let pixels = limits.checked_pixel_count(width, height)?;
        Ok(Self { source: Source::Png(decoder), width, height, canvas: vec![0; pixels * 4] })
    }

    fn webp(mut decoder: WebPDecoder<BufReader<Cursor<T>>>, limits: &Limits) -> Result<Self, ImageError> {
        if !decoder.is_animated() || decoder.num_frames() == 0 {
            return Err(ImageError::UnsupportedFormat);
        }
        decoder.set_memory_limit(limits.max_decoded_bytes);
        let (width, height) = decoder.dimensions();
        let (width, height) = (width as usize, height as usize);
        limits.checked_pixel_count(width, height)?;
        decoder.set_background_color([0; 4]).map_err(ImageError::WebpDecode)?;
        decoder.reset_animation();
        // WebPDecoder owns the composition canvas.
        Ok(Self { source: Source::Webp(decoder), width, height, canvas: Vec::new() })
    }

    /// Compatibility path for callers requesting a complete frame atlas.
    fn atlas(mut self, limits: &Limits) -> Result<Decoded, ImageError> {
        let (width, height) = (self.width, self.height);
        let max_frames = limits.max_frames_of(width * height);
        if let Source::Webp(decoder) = &self.source {
            if decoder.num_frames() as usize > max_frames {
                return Err(ImageError::DimensionsTooLarge { width, height });
            }
        }
        let mut frames = Vec::new();
        let mut delays = Vec::new();
        while let Some((rgba, seconds)) = self.advance()? {
            if frames.len() >= max_frames {
                return Err(ImageError::DimensionsTooLarge { width, height });
            }
            frames.push(rgba);
            delays.push(seconds);
        }
        if frames.is_empty() {
            return Err(ImageError::EmptyData);
        }
        Ok(Decoded::frames(frames, delays, width, height))
    }

    fn advance(&mut self) -> Result<Option<(Vec<u8>, f64)>, ImageError> {
        let (width, height) = (self.width, self.height);
        let raw;
        let (left, top, w, h, rgba, blend, dispose, delay) = match &mut self.source {
            Source::Webp(decoder) => {
                let size = decoder.output_buffer_size().ok_or(ImageError::EmptyData)?;
                let mut buf = vec![0; size];
                let ms = match decoder.read_frame(&mut buf) {
                    Ok(ms) => ms,
                    Err(WebpDecodeErrors::NoMoreFrames) => return Ok(None),
                    Err(e) => return Err(ImageError::WebpDecode(e)),
                };
                let rgba = if decoder.has_alpha() { buf } else { rgb_to_rgba(&buf) };
                return Ok(Some((rgba, if ms == 0 { 0.1 } else { f64::from(ms) * 0.001 })));
            }
            Source::Gif(decoder) => {
                let Some(f) = decoder.read_next_frame().map_err(ImageError::GifDecode)? else { return Ok(None) };
                let dispose = match f.dispose {
                    DisposalMethod::Background => DisposeOp::Background,
                    DisposalMethod::Previous => DisposeOp::Previous,
                    _ => DisposeOp::None,
                };
                let delay = if f.delay == 0 { 0.1 } else { f64::from(f.delay) * 0.01 };
                (usize::from(f.left), usize::from(f.top), usize::from(f.width), usize::from(f.height),
                    &f.buffer[..], BlendOp::Over, dispose, delay)
            }
            Source::Png(decoder) => loop {
                if !decoder.more_frames() {
                    return Ok(None);
                }
                decoder.decode_headers()?;
                let f = decoder.frame_info().ok_or(ImageError::EmptyData)?;
                if f.width == 0 || f.height == 0 || f.width > width || f.height > height
                    || f.x_offset > width - f.width || f.y_offset > height - f.height {
                    return Err(ImageError::PngDecode(PngDecodeErrors::GenericStatic("Animation frame outside canvas")));
                }
                let channels = decoder.colorspace().ok_or(ImageError::EmptyData)?.num_components();
                let mut pixels = decoder.decode_raw()?;
                if !f.is_part_of_seq {
                    continue;
                }
                pixels.truncate(f.width * f.height * channels);
                raw = if channels == 4 { pixels } else { to_rgba(&pixels, f.width, f.height)? };
                let denominator = if f.delay_denom == 0 { 100 } else { f.delay_denom };
                break (f.x_offset, f.y_offset, f.width, f.height, &raw[..], f.blend_op, f.dispose_op,
                    f64::from(f.delay_num) / f64::from(denominator));
            },
        };

        if w == 0 || h == 0 || w.checked_mul(h).and_then(|n| n.checked_mul(4)) != Some(rgba.len()) {
            return Err(ImageError::InvalidPixelAlignment(rgba.len()));
        }
        let mut shown = self.canvas.clone();
        let visible = w.min(width.saturating_sub(left));
        if visible > 0 {
            for (y, src) in rgba.chunks_exact(w * 4).take(height.saturating_sub(top)).enumerate() {
                let start = ((top + y) * width + left) * 4;
                let range = start..start + visible * 4;
                let dst = &mut shown[range.clone()];
                match blend {
                    BlendOp::Source => dst.copy_from_slice(&src[..visible * 4]),
                    BlendOp::Over => {
                        for (dst, src) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                            blend_rgba_over(dst, src);
                        }
                    }
                }
                match dispose {
                    DisposeOp::Background => self.canvas[range].fill(0),
                    DisposeOp::None => self.canvas[range].copy_from_slice(dst),
                    DisposeOp::Previous => {}
                }
            }
        }
        Ok(Some((shown, delay)))
    }
}
