use crate::makepad_platform::*;
// The pictures' decoding is its own crate (no platform), which headless tools read pictures
// through too; this file makes textures of what it decodes.
use makepad_image_decode::{self as decode, checked_pixel_count, checked_pixel_count_with_limit, checked_rgba_byte_len, Decoded, MAX_IMAGE_DECODED_BYTES, MAX_IMAGE_FRAMES};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

pub use makepad_image_decode::{image_size_by_data, is_animated_image, BmpDecoderErrors, GifDecodeErrors, ImageError, JpgDecodeErrors, PngDecodeErrors, QoiErrors, WebpDecodeErrors};

#[derive(Debug, Default, Clone)]
pub struct ImageBuffer {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u32>,
    pub animation: Option<TextureAnimation>,
    /// `Some(n)` when `data` holds the full concatenated mip chain (level 0 first,
    /// highest level `n`) instead of level 0 only. Set by
    /// [`ImageBuffer::prepare_for_texture`].
    max_level: Option<usize>,
    /// The size of the image (or of each animation frame) before it was shrunk, if it was.
    natural_size: Option<(usize, usize)>,
}

/// Alpha-weighted average of up to four `0xAARRGGBB` texels (premultiplying RGB by alpha so
/// transparent texels don't bleed their undefined color into the average).
fn box_average_bgra(samples: &[u32]) -> u32 {
    let (mut b, mut g, mut r, mut a, mut n) = (0u32, 0u32, 0u32, 0u32, 0u32);
    for &p in samples {
        let pa = (p >> 24) & 0xFF;
        b += (p & 0xFF) * pa;
        g += ((p >> 8) & 0xFF) * pa;
        r += ((p >> 16) & 0xFF) * pa;
        a += pa;
        n += 1;
    }
    if a == 0 {
        return 0;
    }
    let out_a = a / n.max(1);
    (out_a << 24) | ((r / a) << 16) | ((g / a) << 8) | (b / a)
}

/// Build a full mip chain (level 0 down to 1x1) for a BGRA-`u32` image via an alpha-weighted
/// 2x2 box filter. Returns the concatenated level data (level 0 first) and the highest mip
/// level index. Only backends that upload the chain level by level read past level 0, so the
/// chain should only be built where [`backend_uploads_cpu_mip_chain`] is true.
fn generate_bgra_mip_chain(width: usize, height: usize, level0: Vec<u32>) -> (Vec<u32>, usize) {
    let mut out = level0;
    let (mut w, mut h) = (width, height);
    let mut level_start = 0usize;
    let mut max_level = 0usize;
    while w > 1 || h > 1 {
        let nw = (w / 2).max(1);
        let nh = (h / 2).max(1);
        let mut next = Vec::with_capacity(nw * nh);
        for y in 0..nh {
            let sy0 = (y * 2).min(h - 1);
            let sy1 = (y * 2 + 1).min(h - 1);
            for x in 0..nw {
                let sx0 = (x * 2).min(w - 1);
                let sx1 = (x * 2 + 1).min(w - 1);
                let at = |sx: usize, sy: usize| out[level_start + sy * w + sx];
                next.push(box_average_bgra(&[
                    at(sx0, sy0),
                    at(sx1, sy0),
                    at(sx0, sy1),
                    at(sx1, sy1),
                ]));
            }
        }
        level_start = out.len();
        out.extend_from_slice(&next);
        w = nw;
        h = nh;
        max_level += 1;
    }
    (out, max_level)
}

/// Highest mip level index for a `width` x `height` image, matching the level count
/// `generate_bgra_mip_chain` emits. Needed even without CPU-built levels: OpenGL sets
/// it as `TEXTURE_MAX_LEVEL` while generating the chain itself on the GPU.
fn mip_chain_max_level(width: usize, height: usize) -> usize {
    width.max(height).max(1).ilog2() as usize
}

/// True when the render backend uploads a CPU-built mip chain level by level: the HAL,
/// the only native path on every platform (it generates no mips for sampled images).
/// WebGL generates them on the GPU from level 0 via `glGenerateMipmap`.
fn backend_uploads_cpu_mip_chain() -> bool {
    !cfg!(target_arch = "wasm32")
}

/// Halves an image's size in both directions, rounding up.
fn halve_size((width, height): (usize, usize)) -> (usize, usize) {
    (width.div_ceil(2), height.div_ceil(2))
}

/// Returns how many times an image that's `natural_size` pixels big can be halved
/// and still have enough pixels to be drawn `drawn_size` pixels big.
fn count_halvings(natural_size: (usize, usize), drawn_size: (usize, usize)) -> usize {
    let mut size = natural_size;
    let mut halvings = 0;
    while size != (1, 1) && halve_size(size).0 >= drawn_size.0 && halve_size(size).1 >= drawn_size.1 {
        size = halve_size(size);
        halvings += 1;
    }
    halvings
}

/// Returns how many pixels an image that's `natural_size` pixels big gets decoded into
/// to be drawn `drawn_size` pixels big: halved as often as it can be, like a mip level.
fn get_decoded_size(natural_size: (usize, usize), drawn_size: (usize, usize)) -> (usize, usize) {
    (0..count_halvings(natural_size, drawn_size)).fold(natural_size, |size, _| halve_size(size))
}

/// Halves the `width` x `height` texels at the start of `src` (whose rows are `stride` texels
/// apart) into a new buffer, averaging each 2x2 block the same way the mip chain does.
fn halve_texels(src: &[u32], stride: usize, (width, height): (usize, usize)) -> Vec<u32> {
    let (half_width, half_height) = halve_size((width, height));
    let mut half = Vec::with_capacity(half_width * half_height);
    for y in 0..half_height {
        let row0 = y * 2 * stride;
        let row1 = (y * 2 + 1).min(height - 1) * stride;
        for x in 0..half_width {
            let (x0, x1) = (x * 2, (x * 2 + 1).min(width - 1));
            half.push(box_average_bgra(&[
                src[row0 + x0],
                src[row0 + x1],
                src[row1 + x0],
                src[row1 + x1],
            ]));
        }
    }
    half
}

/// Returns whether `texture` has enough pixels to be drawn `drawn_size` pixels big,
/// or to be drawn with all of the image's pixels if that's `None`.
pub fn has_enough_pixels(cx: &mut Cx, texture: &Texture, drawn_size: Option<(usize, usize)>) -> bool {
    let Some(natural_size) = texture.natural_size(cx) else {
        return true;
    };
    let Some(drawn_size) = drawn_size else {
        return false;
    };
    let decoded_size = match texture.animation(cx) {
        Some(animation) => (animation.width, animation.height),
        None => texture.get_format(cx).vec_width_height().unwrap_or_default(),
    };
    let needed_size = get_decoded_size(natural_size, drawn_size);
    decoded_size.0 >= needed_size.0 && decoded_size.1 >= needed_size.1
}

/// A decode that's on its way, with enough pixels for an image that's `natural_size` pixels big
/// to be drawn at `drawn_size`, or with all of its pixels if that's `None`.
#[derive(Clone, Copy)]
struct PendingDecode {
    natural_size: (usize, usize),
    drawn_size: Option<(usize, usize)>,
}

impl PendingDecode {
    /// Returns whether this decode will have enough pixels for the image to be drawn at `drawn_size` too.
    fn is_big_enough_for(&self, drawn_size: Option<(usize, usize)>) -> bool {
        match (self.drawn_size, drawn_size) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(own_drawn_size), Some(drawn_size)) => {
                let own_decoded_size = get_decoded_size(self.natural_size, own_drawn_size);
                let decoded_size = get_decoded_size(self.natural_size, drawn_size);
                own_decoded_size.0 >= decoded_size.0 && own_decoded_size.1 >= decoded_size.1
            }
        }
    }
}

const MAX_SVG_SNIFF_BYTES: usize = 4096;

/// Computes an animation atlas's `(total_width, total_height)` for `frame_count`
/// frames of `width`x`height`. Rejects zero-width frames (avoids divide-by-zero)
/// and atlases exceeding the decoded-byte policy (avoids overflow / OOM from a
/// malicious frame count).
fn animation_atlas_layout(
    frame_count: usize,
    width: usize,
    height: usize,
) -> Result<(usize, usize), ImageError> {
    animation_atlas_layout_with_limit(frame_count, width, height, MAX_IMAGE_DECODED_BYTES)
}

fn animation_atlas_layout_with_limit(
    frame_count: usize,
    width: usize,
    height: usize,
    max_decoded_bytes: usize,
) -> Result<(usize, usize), ImageError> {
    checked_pixel_count_with_limit(width, height, max_decoded_bytes)?;
    if frame_count == 0 || frame_count > MAX_IMAGE_FRAMES {
        return Err(ImageError::DimensionsTooLarge { width, height });
    }
    // Use as few rows as the frames fit in, then as few columns as fill those rows,
    // so the atlas (which gets uploaded all at once) is barely bigger than its frames.
    let max_columns = (Cx::max_texture_width() / width).max(1);
    let fits_horizontal = frame_count.div_ceil(frame_count.div_ceil(max_columns));
    let total_width = fits_horizontal * width;
    let rows = frame_count
        .checked_add(fits_horizontal - 1)
        .and_then(|count| count.checked_div(fits_horizontal))
        .ok_or(ImageError::DimensionsTooLarge { width, height })?;
    let total_height = rows
        .checked_mul(height)
        .ok_or(ImageError::DimensionsTooLarge { width, height })?;
    if total_width
        .checked_mul(total_height)
        .and_then(|pixels| checked_rgba_byte_len(pixels, max_decoded_bytes))
        .is_none()
    {
        return Err(ImageError::DimensionsTooLarge {
            width: total_width,
            height: total_height,
        });
    }
    Ok((total_width, total_height))
}

/// `src` (`w` x `h`, four bytes a pixel) brought down to `tw` x `th` by
/// averaging the source pixels under each target pixel, every byte on its
/// own (so any channel order). `tw` and `th` must not exceed `w` and `h`.
pub fn area_downscale(src: &[u32], w: usize, h: usize, tw: usize, th: usize) -> Vec<u32> {
    let mut data = Vec::with_capacity(tw * th);
    for y in 0..th {
        let (y0, y1) = (y * h / th, ((y + 1) * h / th).max(y * h / th + 1));
        for x in 0..tw {
            let (x0, x1) = (x * w / tw, ((x + 1) * w / tw).max(x * w / tw + 1));
            let mut sum = [0u32; 4];
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let p = src[sy * w + sx];
                    for (c, sum) in sum.iter_mut().enumerate() {
                        *sum += (p >> (c * 8)) & 0xff;
                    }
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            data.push((0..4).fold(0u32, |p, c| p | ((sum[c] / n) << (c * 8))));
        }
    }
    data
}

impl ImageBuffer {
    /// This image brought down to `width` x `height` (never up): see
    /// [`area_downscale`].
    pub fn area_downscaled(&self, width: usize, height: usize) -> ImageBuffer {
        let (width, height) = (width.clamp(1, self.width.max(1)), height.clamp(1, self.height.max(1)));
        let data = area_downscale(&self.data, self.width, self.height, width, height);
        // a shrunk copy still lays out at the size of the image it came from
        let natural_size = if (width, height) != (self.width, self.height) {
            self.natural_size.or(Some((self.width, self.height)))
        } else {
            self.natural_size
        };
        ImageBuffer { width, height, data, animation: None, max_level: None, natural_size }
    }

    pub fn new(in_data: &[u8], width: usize, height: usize) -> Result<ImageBuffer, ImageError> {
        let pixels = checked_pixel_count(width, height)?;
        if in_data.len() % pixels != 0 {
            return Err(ImageError::InvalidPixelAlignment(in_data.len()));
        }
        let components = in_data.len() / pixels;
        if !(1..=4).contains(&components) {
            return Err(ImageError::InvalidPixelAlignment(components));
        }
        let mut out = Vec::with_capacity(pixels);
        match components {
            4 => {
                for rgba in in_data.chunks_exact(4).take(pixels) {
                    let r = rgba[0];
                    let g = rgba[1];
                    let b = rgba[2];
                    let a = rgba[3];
                    out.push(
                        ((a as u32) << 24) | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32),
                    );
                }
            }
            3 => {
                for rgb in in_data.chunks_exact(3).take(pixels) {
                    let r = rgb[0];
                    let g = rgb[1];
                    let b = rgb[2];
                    out.push(0xff000000 | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32));
                }
            }
            2 => {
                for ra in in_data.chunks_exact(2).take(pixels) {
                    let r = ra[0];
                    let a = ra[1];
                    out.push(
                        ((a as u32) << 24) | ((r as u32) << 16) | ((r as u32) << 8) | (r as u32),
                    );
                }
            }
            1 => {
                for r in in_data.iter().copied().take(pixels) {
                    out.push(
                        (0xff_u32 << 24) | ((r as u32) << 16) | ((r as u32) << 8) | (r as u32),
                    );
                }
            }
            unsupported => return Err(ImageError::InvalidPixelAlignment(unsupported)),
        }
        Ok(ImageBuffer {
            width,
            height,
            data: out,
            animation: None,
            max_level: None,
            natural_size: None,
        })
    }

    fn prepare_cpu_mip_chain(&mut self) {
        if self.max_level.is_some()
            || self.animation.is_some()
            || self.width == 0
            || self.height == 0
            || self.data.len() < self.width.saturating_mul(self.height)
            || !backend_uploads_cpu_mip_chain()
        {
            return;
        }
        let level0 = std::mem::take(&mut self.data);
        let (data, max_level) = generate_bgra_mip_chain(self.width, self.height, level0);
        self.data = data;
        self.max_level = Some(max_level);
    }

    /// Performs any CPU-side pixel preparation that [`ImageBuffer::into_new_texture`]
    /// would otherwise run on the UI thread (building the concatenated mip chain when
    /// the current configuration uploads CPU-built mips). Idempotent, requires no `Cx`,
    /// and intended for decode workers before handing the buffer to the UI thread.
    pub fn prepare_for_texture(&mut self) {
        if image_cache_use_mipmaps() {
            self.prepare_cpu_mip_chain();
        }
    }

    pub fn into_new_texture(mut self, cx: &mut Cx) -> Texture {
        // Mipmap static images (not animations — frames must not bleed across mip levels) to avoid aliasing when minified.
        let format = if self.animation.is_none() && image_cache_use_mipmaps() {
            self.prepare_for_texture();
            let max_level = self
                .max_level
                .unwrap_or_else(|| mip_chain_max_level(self.width, self.height));
            TextureFormat::VecMipBGRAu8_32 {
                width: self.width,
                height: self.height,
                data: Some(self.data.into()),
                max_level: Some(max_level),
                wrap: TextureWrap::ClampToEdge,
                updated: TextureUpdated::Full,
            }
        } else {
            TextureFormat::VecBGRAu8_32 {
                width: self.width,
                height: self.height,
                data: Some(self.data),
                updated: TextureUpdated::Full,
            }
        };
        let texture = Texture::new_with_format(cx, format);
        texture.set_animation(cx, self.animation);
        texture.set_natural_size(cx, self.natural_size);
        texture
    }

    /// Always upload a mip chain (unlike [`into_new_texture`], which is gated
    /// by `MAKEPAD_IMAGE_MIPMAPS` / OpenGL-only). World / statue albedo uses
    /// this so distant tiling surfaces trilinear-filter instead of sparkling.
    pub fn into_new_mip_texture(self, cx: &mut Cx) -> Texture {
        self.into_new_mip_texture_wrap(cx, TextureWrap::ClampToEdge)
    }

    /// Same as [`into_new_mip_texture`], with REPEAT wrap so UVs outside 0..1
    /// tile. Pair with `sample_repeat` (not `fract(uv)`) so mip LOD
    /// stays valid across wrap seams.
    pub fn into_new_mip_repeat_texture(self, cx: &mut Cx) -> Texture {
        self.into_new_mip_texture_wrap(cx, TextureWrap::Repeat)
    }

    fn into_new_mip_texture_wrap(mut self, cx: &mut Cx, wrap: TextureWrap) -> Texture {
        if self.animation.is_some() {
            return self.into_new_texture(cx);
        }
        self.prepare_cpu_mip_chain();
        let max_level = self
            .max_level
            .unwrap_or_else(|| mip_chain_max_level(self.width, self.height));
        Texture::new_with_format(
            cx,
            TextureFormat::VecMipBGRAu8_32 {
                width: self.width,
                height: self.height,
                data: Some(self.data.into()),
                max_level: Some(max_level),
                wrap,
                updated: TextureUpdated::Full,
            },
        )
    }

    /// A decoded picture as a texture's pixels: its one picture, or its frames in an atlas.
    pub fn from_decoded(decoded: Decoded) -> Result<Self, ImageError> {
        let Decoded { width, height, mut frames, delays } = decoded;
        if frames.len() >= 2 {
            return Self::pack_animation_atlas(frames, delays, width, height);
        }
        let frame = frames.pop().ok_or(ImageError::EmptyData)?;
        Self::new(&frame, width, height)
    }

    pub fn from_png(data: &[u8]) -> Result<Self, ImageError> {
        Self::from_decoded(decode::decode_png(data, &decode::Limits::DEFAULT)?)
    }

    pub fn from_webp(data: &[u8]) -> Result<Self, ImageError> {
        Self::from_decoded(decode::decode_webp(data, &decode::Limits::DEFAULT)?)
    }

    pub fn from_gif(data: &[u8]) -> Result<Self, ImageError> {
        Self::from_decoded(decode::decode_gif(data, &decode::Limits::DEFAULT)?)
    }

    pub fn from_jpg(data: &[u8]) -> Result<Self, ImageError> {
        Self::from_decoded(decode::decode_jpg(data, &decode::Limits::DEFAULT)?)
    }

    pub fn from_bmp(data: &[u8]) -> Result<Self, ImageError> {
        Self::from_decoded(decode::decode_bmp(data, &decode::Limits::DEFAULT)?)
    }

    pub fn from_qoi(data: &[u8]) -> Result<Self, ImageError> {
        Self::from_decoded(decode::decode_qoi(data, &decode::Limits::DEFAULT)?)
    }

    pub fn from_ico(data: &[u8]) -> Result<Self, ImageError> {
        Self::from_decoded(decode::decode_ico(data, &decode::Limits::DEFAULT)?)
    }

    /// Packs multi-frame animation `frames` (each a full-canvas RGBA buffer of
    /// `width`x`height`) into a single horizontal-grid atlas texture carrying the
    /// per-frame `frame_delays` as a [`TextureAnimation`].
    fn pack_animation_atlas(
        frames: Vec<Vec<u8>>,
        frame_delays: Vec<f64>,
        width: usize,
        height: usize,
    ) -> Result<ImageBuffer, ImageError> {
        let (total_width, total_height) = animation_atlas_layout(frames.len(), width, height)?;
        let mut final_buffer = ImageBuffer::default();
        final_buffer.data.resize(total_width * total_height, 0);
        final_buffer.width = total_width;
        final_buffer.height = total_height;
        final_buffer.animation = Some(TextureAnimation {
            width,
            height,
            num_frames: frames.len(),
            frame_delays,
        });
        let mut cx = 0;
        let mut cy = 0;
        for frame in frames {
            for y in 0..height {
                for x in 0..width {
                    let src = (y * width + x) * 4;
                    let r = frame[src];
                    let g = frame[src + 1];
                    let b = frame[src + 2];
                    let a = frame[src + 3];
                    final_buffer.data[(y + cy) * total_width + (x + cx)] =
                        ((a as u32) << 24) | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
                }
            }
            cx += width;
            if cx >= total_width {
                cy += height;
                cx = 0;
            }
        }
        Ok(final_buffer)
    }

    /// Shrinks this image (or each frame of this animation) to as few pixels as it
    /// needs to be drawn `drawn_size` pixels big, by halving it like a mip level.
    fn shrink_to_drawn_size(self, drawn_size: (usize, usize)) -> Result<ImageBuffer, ImageError> {
        let frame_size = self.animation.as_ref()
            .map_or((self.width, self.height), |animation| (animation.width, animation.height));
        let halvings = count_halvings(frame_size, drawn_size);
        if halvings == 0 {
            return Ok(self);
        }
        let shrunk_size = get_decoded_size(frame_size, drawn_size);
        let shrink_frame = |first_texel: usize| {
            let mut texels = halve_texels(&self.data[first_texel..], self.width, frame_size);
            let mut size = halve_size(frame_size);
            for _ in 1..halvings {
                texels = halve_texels(&texels, size.0, size);
                size = halve_size(size);
            }
            texels
        };
        let Some(animation) = &self.animation else {
            return Ok(ImageBuffer {
                width: shrunk_size.0,
                height: shrunk_size.1,
                data: shrink_frame(0),
                animation: None,
                max_level: None,
                natural_size: Some(frame_size),
            });
        };

        // Pack the shrunk frames into a smaller atlas, in the same order.
        let (atlas_width, atlas_height) =
            animation_atlas_layout(animation.num_frames, shrunk_size.0, shrunk_size.1)?;
        let columns = self.width / frame_size.0;
        let shrunk_columns = atlas_width / shrunk_size.0;
        let mut data = vec![0; atlas_width * atlas_height];
        for frame in 0..animation.num_frames {
            let first_texel = (frame / columns) * frame_size.1 * self.width + (frame % columns) * frame_size.0;
            let shrunk_first_texel = (frame / shrunk_columns) * shrunk_size.1 * atlas_width
                + (frame % shrunk_columns) * shrunk_size.0;
            for (y, row) in shrink_frame(first_texel).chunks_exact(shrunk_size.0).enumerate() {
                let start = shrunk_first_texel + y * atlas_width;
                data[start..start + shrunk_size.0].copy_from_slice(row);
            }
        }
        Ok(ImageBuffer {
            width: atlas_width,
            height: atlas_height,
            data,
            animation: Some(TextureAnimation {
                width: shrunk_size.0,
                height: shrunk_size.1,
                ..animation.clone()
            }),
            max_level: None,
            natural_size: Some(frame_size),
        })
    }
}

pub enum ImageCacheEntry {
    Loaded(Texture),
    Loading(usize, usize),
}

#[derive(Debug)]
pub struct AsyncImageLoad {
    pub image_path: PathBuf,
    pub result: RefCell<Option<Result<ImageBuffer, ImageError>>>,
}

/// Maximum encoded size of an SVG document.
pub const MAX_SVG_BYTES: usize = 16 * 1024 * 1024;

/// An SVG file's bytes as the cache holds them.
#[derive(Clone, Debug)]
pub enum SvgFile {
    Reading,
    Ready(Arc<Vec<u8>>),
    Failed,
}

/// A cached SVG read has finished.
#[derive(Debug)]
pub struct AsyncSvgLoad {
    pub path: PathBuf,
}

/// A path the cache knows, as an index into [`ImageMap::slots`]. It's good until its slot is
/// released, and may name another path after that.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ImageKey(u32);

/// Everything the cache holds about one path.
struct ImageSlot {
    path: Arc<Path>,
    entry: Option<ImageCacheEntry>,
    /// What a `Loaded` entry was measured at; `None` until the budget check after its insert.
    bytes: Option<usize>,
    /// The event `entry` was last loaded in (see `ImageCache::evict_loaded_if_oversized`).
    loaded_in: Option<u64>,
    /// The decode that's on its way,
    /// so a request it has enough pixels for just waits for it.
    pending_decode: Option<PendingDecode>,
    /// HTTP requests on their way for it.
    fetches: u32,
    /// The path's SVG read: unset until a worker has answered. The worker holds it weakly, so a
    /// read whose path was evicted has nowhere to answer to.
    svg: Option<Arc<OnceLock<SvgFile>>>,
}

/// The cached images by path. The path is stored once, here: all else the cache keeps about an
/// image is in its slot or names the slot by its key.
#[derive(Default)]
pub struct ImageMap {
    // std's hasher, as paths can be URLs a page or a peer chose
    by_path: HashMap<Arc<Path>, ImageKey>,
    slots: Vec<Option<ImageSlot>>,
    free: Vec<ImageKey>,
    /// Slots that have an `entry`.
    len: usize,
    /// The sum of the slots' `bytes`, so the budget check after each insert costs O(1).
    bytes: usize,
    /// Images evicted while a decode of them was on its way. That decode still gets cached when
    /// it lands (for anything waiting on it), and then evicted when the next decode lands.
    evicted_while_decoding: Vec<ImageKey>,
}

impl ImageMap {
    pub fn get(&self, path: &Path) -> Option<&ImageCacheEntry> {
        self.slot(path)?.entry.as_ref()
    }

    pub fn contains_key(&self, path: &Path) -> bool {
        self.get(path).is_some()
    }

    /// The paths that have an entry, in no particular order.
    pub fn keys(&self) -> impl Iterator<Item = &Path> {
        self.entries().map(|(_, slot, _)| &*slot.path)
    }

    /// How many paths have an entry.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn entries(&self) -> impl Iterator<Item = (ImageKey, &ImageSlot, &ImageCacheEntry)> {
        self.slots.iter().enumerate().filter_map(|(i, slot)| {
            let slot = slot.as_ref()?;
            Some((ImageKey(i as u32), slot, slot.entry.as_ref()?))
        })
    }

    fn slot(&self, path: &Path) -> Option<&ImageSlot> {
        self.at(*self.by_path.get(path)?)
    }

    fn at(&self, key: ImageKey) -> Option<&ImageSlot> {
        self.slots.get(key.0 as usize)?.as_ref()
    }

    fn at_mut(&mut self, key: ImageKey) -> Option<&mut ImageSlot> {
        self.slots.get_mut(key.0 as usize)?.as_mut()
    }

    /// The path's slot, made if the cache doesn't know the path. A slot left with nothing in it
    /// has to be released.
    fn intern(&mut self, path: &Path) -> (ImageKey, &mut ImageSlot) {
        let key = match self.by_path.get(path) {
            Some(key) => *key,
            None => {
                let path: Arc<Path> = path.into();
                let slot = ImageSlot {
                    path: path.clone(), entry: None, bytes: None, loaded_in: None, pending_decode: None, fetches: 0, svg: None,
                };
                let key = match self.free.pop() {
                    Some(key) => {
                        self.slots[key.0 as usize] = Some(slot);
                        key
                    }
                    None => {
                        self.slots.push(Some(slot));
                        ImageKey(self.slots.len() as u32 - 1)
                    }
                };
                self.by_path.insert(path, key);
                key
            }
        };
        let slot = self.slots[key.0 as usize].as_mut().expect("a known path has a slot");
        (key, slot)
    }

    /// Forgets the path once nothing is held about it.
    fn release(&mut self, key: ImageKey) {
        let unused = self.at(key).is_some_and(|slot| {
            slot.entry.is_none() && slot.pending_decode.is_none() && slot.fetches == 0 && slot.svg.is_none()
        });
        if unused && !self.evicted_while_decoding.contains(&key) {
            if let Some(slot) = self.slots[key.0 as usize].take() {
                self.by_path.remove(&slot.path);
                self.free.push(key);
            }
        }
    }

    fn insert(&mut self, path: &Path, entry: ImageCacheEntry) -> ImageKey {
        let (key, slot) = self.intern(path);
        let (replaced, bytes) = (slot.entry.replace(entry).is_some(), slot.bytes.take());
        self.len += usize::from(!replaced);
        self.bytes -= bytes.unwrap_or(0);
        key
    }

    fn remove(&mut self, key: ImageKey) -> Option<ImageCacheEntry> {
        let slot = self.at_mut(key)?;
        let (entry, bytes) = (slot.entry.take()?, slot.bytes.take());
        self.len -= 1;
        self.bytes -= bytes.unwrap_or(0);
        self.release(key);
        Some(entry)
    }

    fn remove_path(&mut self, path: &Path) -> Option<ImageCacheEntry> {
        self.remove(*self.by_path.get(path)?)
    }

    /// Counts a `Loaded` entry as `bytes` big from now on.
    fn measured(&mut self, key: ImageKey, bytes: usize) {
        if let Some(slot) = self.at_mut(key) {
            let before = slot.bytes.replace(bytes).unwrap_or(0);
            self.bytes = self.bytes - before + bytes;
        }
    }

    fn pending_decode(&self, path: &Path) -> Option<PendingDecode> {
        self.slot(path)?.pending_decode
    }

    /// Notes that a decode is on its way. An image that's cached with fewer pixels stays cached
    /// until it lands.
    fn start_decode(&mut self, path: &Path, pending_decode: PendingDecode) {
        let (_, slot) = self.intern(path);
        slot.pending_decode = Some(pending_decode);
        if slot.entry.is_none() {
            let (w, h) = pending_decode.natural_size;
            slot.entry = Some(ImageCacheEntry::Loading(w, h));
            self.len += 1;
        }
    }

    fn end_decode(&mut self, path: &Path) {
        let Some(&key) = self.by_path.get(path) else { return };
        if let Some(slot) = self.at_mut(key) {
            slot.pending_decode = None;
        }
        self.release(key);
    }

    /// The path is wanted again, so it stays cached once its decode lands.
    fn want(&mut self, path: &Path) {
        if self.evicted_while_decoding.is_empty() {
            return;
        }
        let Some(&key) = self.by_path.get(path) else { return };
        self.evicted_while_decoding.retain(|evicted| *evicted != key);
        self.release(key);
    }
}

pub struct ImageCache {
    /// Read-only outside the cache, which counts what goes in and out.
    pub map: ImageMap,
    /// Decodes staged newest-first in front of the runtime pool's light
    /// lane; a re-request of the same path replaces the staged decode.
    pub decode_queue: TaskQueue<PathBuf>,
    /// The image each HTTP request on its way is for.
    pending_http_requests: HashMap<LiveId, ImageKey>,
    /// `Loaded` entries inserted since the last budget check, which measures them. One evicted
    /// since is in here still: its key names no `Loaded` entry, or one that can be measured too.
    unmeasured: Vec<ImageKey>,
}

impl Default for ImageCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ImageCache {
    /// Byte budget for the cached textures before eviction kicks in.
    ///
    /// An entry count is the wrong unit: 512 icons are about 2 MB, while 512
    /// 1080p photos are over 5 GB and 512 24-megapixel photos over 60 GB, so a
    /// count cap sized for icons never fires on a photo grid. 256 MB holds an
    /// icon set or a page of thumbnails and makes a photo grid recycle.
    pub const MAX_BYTES: usize = 256 * 1024 * 1024;

    /// Entry ceiling, a backstop for thousands of tiny images, where the
    /// byte budget alone would let the map grow without bound.
    pub const MAX_ENTRIES: usize = 4096;

    /// Bytes a decoded BGRA texture of `width * height` occupies with its mip
    /// chain: static images are mipmapped on upload (see
    /// [`ImageBuffer::into_new_texture`]), and the chain adds a third.
    pub fn texture_bytes(width: usize, height: usize) -> usize {
        width.saturating_mul(height).saturating_mul(4) / 3 * 4
    }

    /// Bytes a cached texture of `format` occupies: a mipmapped one with its chain
    /// ([`Self::texture_bytes`]), any other (an animation, a build without mipmaps) its BGRA
    /// pixels alone.
    fn format_bytes(format: &TextureFormat) -> usize {
        match format {
            TextureFormat::VecMipBGRAu8_32 { width, height, .. } => Self::texture_bytes(*width, *height),
            format => format.vec_width_height().map_or(0, |(width, height)| width.saturating_mul(height).saturating_mul(4)),
        }
    }

    pub fn new() -> Self {
        Self {
            map: ImageMap::default(),
            decode_queue: TaskQueue::new(Class::Visible, available_parallelism().get().saturating_sub(1).max(1), 1024),
            pending_http_requests: HashMap::new(),
            unmeasured: Vec::new(),
        }
    }

    /// Insert a freshly-loaded texture. The cache's own load paths bound its
    /// size after each insert; measuring the textures needs `Cx`, so the next
    /// budget check measures this one.
    pub fn insert_loaded(&mut self, image_path: PathBuf, texture: Texture) {
        let key = self.map.insert(&image_path, ImageCacheEntry::Loaded(texture));
        self.unmeasured.push(key);
    }

    /// Forget one path, returning the entry it held (`None` if it held none).
    ///
    /// An app that knows it is done with an image — a viewer whose panel just
    /// closed, say — hands it back here rather than waiting for the byte
    /// budget to push it out. Prefer [`evict_image_from_cache`], which also
    /// releases the pixels behind the entry.
    pub fn evict(&mut self, image_path: &Path) -> Option<ImageCacheEntry> {
        let key = *self.map.by_path.get(image_path)?;
        let is_decoding = self.map.at(key).is_some_and(|slot| slot.pending_decode.is_some());
        if is_decoding && !self.map.evicted_while_decoding.contains(&key) {
            self.map.evicted_while_decoding.push(key);
        }
        self.map.remove(key)
    }

    /// Takes an HTTP request that was answered off the image it was for, whose entry goes too.
    /// Returns the image's path, or `None` for a request that isn't the cache's.
    fn end_fetch(&mut self, request_id: &LiveId) -> Option<Arc<Path>> {
        let key = self.pending_http_requests.remove(request_id)?;
        let slot = self.map.at_mut(key)?;
        slot.fetches -= 1;
        let path = slot.path.clone();
        if self.map.remove(key).is_none() {
            self.map.release(key);
        }
        Some(path)
    }

    fn is_oversized(&self) -> bool {
        self.map.bytes > Self::MAX_BYTES || self.map.len() > Self::MAX_ENTRIES
    }

    /// Drop `Loaded` entries, biggest first, once the cache is over its byte
    /// budget or entry ceiling, until it is back under three quarters of
    /// both. Sizes are those the entries were measured at.
    ///
    /// The entries loaded during `event_id`, the current event, are never
    /// evicted: the widget waiting on a decode picks its texture up from the
    /// cache later in the same event, and would find nothing if a later
    /// insert in that event had pushed it out.
    ///
    /// This is safe because widgets keep their own clone of any texture they
    /// are displaying (via `set_texture`), so eviction never affects a
    /// visible image; a later fresh request for an evicted path reloads it.
    /// In-flight `Loading` entries are kept so decode work is not orphaned.
    /// Biggest first because when memory is the problem, dropping a hundred
    /// icons does not help while one 96 MB photo is over the budget.
    fn evict_loaded_if_oversized(&mut self, event_id: u64) {
        if !self.is_oversized() {
            return;
        }
        let mut loaded: Vec<(usize, ImageKey)> = self.map.entries()
            .filter(|(_, slot, _)| slot.loaded_in != Some(event_id))
            .filter_map(|(key, slot, _)| Some((slot.bytes?, key)))
            .collect();
        loaded.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        for (_, key) in loaded {
            if self.map.bytes <= Self::MAX_BYTES * 3 / 4 && self.map.len() <= Self::MAX_ENTRIES * 3 / 4 {
                break;
            }
            self.map.remove(key);
        }
    }
}

/// Bound the image cache by its byte budget and entry ceiling after
/// inserting `inserted` (see [`ImageCache::MAX_BYTES`]). A free function
/// because measuring a texture needs `&mut Cx`, which `cx.get_global`
/// already borrows.
fn evict_image_cache_if_oversized(cx: &mut Cx, inserted: &Path) {
    let event_id = cx.event_id();
    let map = &mut cx.get_global::<ImageCache>().map;
    if let Some(slot) = map.by_path.get(inserted).copied().and_then(|key| map.at_mut(key)) {
        slot.loaded_in = Some(event_id);
    }
    let measure = |cx: &mut Cx, key: ImageKey| {
        let slot = cx.get_global::<ImageCache>().map.at(key);
        let Some(ImageCacheEntry::Loaded(texture)) = slot.and_then(|slot| slot.entry.as_ref()) else { return };
        let texture = texture.clone();
        let bytes = ImageCache::format_bytes(texture.get_format(cx));
        cx.get_global::<ImageCache>().map.measured(key, bytes);
    };
    let mut unmeasured = std::mem::take(&mut cx.get_global::<ImageCache>().unmeasured);
    for key in unmeasured.drain(..) {
        measure(cx, key);
    }
    cx.get_global::<ImageCache>().unmeasured = unmeasured;
    if !cx.get_global::<ImageCache>().is_oversized() {
        return;
    }
    // Over budget by the count: measure the textures as they are now, so one changed behind the
    // cache's back neither shields nor costs anything.
    for i in 0..cx.get_global::<ImageCache>().map.slots.len() {
        measure(cx, ImageKey(i as u32));
    }
    cx.get_global::<ImageCache>().evict_loaded_if_oversized(event_id);
}

pub enum AsyncLoadResult {
    Loading(usize, usize),
    Loaded,
}

fn image_decode_debug_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("MAKEPAD_GLTF_TEX_DEBUG")
            .map(|value| value != "0")
            .unwrap_or(false)
    })
}

#[inline]
fn decode_timing_start() -> Option<f64> {
    if !image_decode_debug_enabled() {
        return None;
    }
    #[cfg(target_arch = "wasm32")]
    {
        None
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        Some(Cx::monotonic_now())
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn headless_mode_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("MAKEPAD_HAL_BACKEND")
            .map(|value| value.eq_ignore_ascii_case("headless"))
            .unwrap_or(false)
    })
}

/// Decodes an image of any format makepad supports into an [`ImageBuffer`],
/// auto-detecting the format from the encoded `data`'s magic bytes.
pub fn decode_image_from_data(data: &[u8]) -> Result<ImageBuffer, ImageError> {
    decode_image_buffer(Path::new(""), data, None)
}

/// Returns true if `data` looks like an SVG document (vs. a raster image).
///
/// SVG is a vector format with no magic bytes, so this sniffs for an `<svg>`
/// root element, optionally preceded by an XML prolog, DOCTYPE, or comment.
pub fn looks_like_svg(data: &[u8]) -> bool {
    let data = &data[..data.len().min(MAX_SVG_SNIFF_BYTES)];
    let data = data.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(data); // strip UTF-8 BOM
    let Ok(text) = std::str::from_utf8(data) else {
        return false;
    };
    let head = text.trim_start();
    head.starts_with("<svg")
        || ((head.starts_with("<?xml")
            || head.starts_with("<!DOCTYPE")
            || head.starts_with("<!--"))
            && text.contains("<svg"))
}

/// Decodes `data` with just enough pixels to be drawn `drawn_size` pixels big,
/// or with all of them if that's `None`.
fn decode_image_buffer(
    image_path: &Path,
    data: &[u8],
    drawn_size: Option<(usize, usize)>,
) -> Result<ImageBuffer, ImageError> {
    let buffer = ImageBuffer::from_decoded(decode::decode(image_path, data)?)?;
    match drawn_size {
        Some(drawn_size) => buffer.shrink_to_drawn_size(drawn_size),
        None => Ok(buffer),
    }
}

fn ensure_image_cache_inner(cx: &mut Cx) {
    if !cx.has_global::<ImageCache>() {
        cx.set_global(ImageCache::new());
        cx.register_async_load_probe("image", pending_image_loads);
    }
}

/// Images still decoding on a worker or being fetched: they draw as their
/// placeholder until the result lands (`Cx::pending_async_loads`).
fn pending_image_loads(cx: &Cx) -> usize {
    cx.get_global_ref::<ImageCache>().map_or(0, |cache| {
        let loading = cache
            .map
            .entries()
            .filter(|(_, _, entry)| matches!(entry, ImageCacheEntry::Loading(..)))
            .count();
        loading.max(cache.pending_http_requests.len())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_gif::{Encoder, Frame};
    use makepad_image_decode::{detect_image_format, detect_image_format_from_path_and_data, get_oriented_size, NATIVE_32BIT_MAX_IMAGE_DECODED_BYTES, NATIVE_MAX_IMAGE_DECODED_BYTES, WEB_MAX_IMAGE_DECODED_BYTES};
    use std::borrow::Cow;

    #[test]
    fn area_downscaling_averages_each_channel_and_never_scales_up() {
        // 4x2: the left half 0x80 in every byte, the right half 0.
        let data = (0..8).map(|i| if i % 4 < 2 { 0x8080_8080 } else { 0 }).collect();
        let image = ImageBuffer { width: 4, height: 2, data, ..Default::default() };
        let small = image.area_downscaled(2, 1);
        assert_eq!((small.width, small.height, small.data.clone()), (2, 1, vec![0x8080_8080, 0]));
        // Four columns into three: unequal columns share the source pixels under them.
        assert_eq!(image.area_downscaled(3, 2).width, 3);
        let same = image.area_downscaled(100, 100);
        assert_eq!((same.width, same.height, same.data), (4, 2, image.data));
    }

    #[test]
    fn web_decoded_image_policy_boundaries() {
        let boundary_pixels = 4096 * 4096;
        assert_eq!(
            checked_pixel_count_with_limit(4096, 4096, WEB_MAX_IMAGE_DECODED_BYTES).unwrap(),
            boundary_pixels
        );
        assert!(checked_rgba_byte_len(
            boundary_pixels + 1,
            WEB_MAX_IMAGE_DECODED_BYTES
        )
        .is_none());
        assert!(checked_rgba_byte_len(usize::MAX, WEB_MAX_IMAGE_DECODED_BYTES).is_none());
        assert_eq!(
            checked_pixel_count_with_limit(2048, 2560, WEB_MAX_IMAGE_DECODED_BYTES).unwrap(),
            2048 * 2560
        );

        assert!(animation_atlas_layout_with_limit(
            16,
            1024,
            1024,
            WEB_MAX_IMAGE_DECODED_BYTES
        )
        .is_ok());
        assert!(animation_atlas_layout_with_limit(
            17,
            1024,
            1024,
            WEB_MAX_IMAGE_DECODED_BYTES
        )
        .is_err());
    }

    #[test]
    #[cfg(all(not(target_arch = "wasm32"), target_pointer_width = "64"))]
    fn native_decoded_image_policy_remains_one_gibibyte() {
        assert_eq!(MAX_IMAGE_DECODED_BYTES, NATIVE_MAX_IMAGE_DECODED_BYTES);
    }

    #[test]
    #[cfg(all(not(target_arch = "wasm32"), target_pointer_width = "32"))]
    fn native_32bit_decoded_image_policy_is_128_mebibytes() {
        assert_eq!(MAX_IMAGE_DECODED_BYTES, NATIVE_32BIT_MAX_IMAGE_DECODED_BYTES);
    }

    #[test]
    fn native_32bit_decoded_image_policy_boundaries() {
        let limit = NATIVE_32BIT_MAX_IMAGE_DECODED_BYTES;
        assert_eq!(
            checked_pixel_count_with_limit(8192, 4096, limit).unwrap(),
            8192 * 4096
        );
        assert!(checked_pixel_count_with_limit(8192, 4097, limit).is_err());
        assert!(checked_pixel_count_with_limit(16384, 16384, limit).is_err());
        assert!(animation_atlas_layout_with_limit(32, 1024, 1024, limit).is_ok());
        assert!(animation_atlas_layout_with_limit(33, 1024, 1024, limit).is_err());
    }

    fn single_frame_gif() -> Vec<u8> {
        let palette = [0x00, 0x00, 0x00, 0xff, 0x00, 0x00];
        let pixels = [0, 1, 1, 0];
        let mut data = Vec::new();
        {
            let mut encoder = Encoder::new(&mut data, 2, 2, &palette).unwrap();
            let mut frame = Frame::default();
            frame.width = 2;
            frame.height = 2;
            frame.buffer = Cow::Borrowed(&pixels);
            encoder.write_frame(&frame).unwrap();
        }
        data
    }

    fn animated_gif() -> Vec<u8> {
        let palette = [
            0x00, 0x00, 0x00, 0xff, 0x00, 0x00, 0x00, 0xff, 0x00, 0x00, 0x00, 0xff,
        ];
        let frames = [[0, 1, 1, 0], [1, 2, 2, 1], [2, 3, 3, 2], [3, 0, 0, 3]];
        let mut data = Vec::new();
        {
            let mut encoder = Encoder::new(&mut data, 2, 2, &palette).unwrap();
            for pixels in frames {
                let mut frame = Frame::default();
                frame.width = 2;
                frame.height = 2;
                frame.delay = 5;
                frame.buffer = Cow::Borrowed(&pixels);
                encoder.write_frame(&frame).unwrap();
            }
        }
        data
    }

    fn zero_delay_gif() -> Vec<u8> {
        let palette = [0x00, 0x00, 0x00, 0xff, 0x00, 0x00];
        let frames = [[0, 1, 1, 0], [1, 0, 0, 1]];
        let mut data = Vec::new();
        {
            let mut encoder = Encoder::new(&mut data, 2, 2, &palette).unwrap();
            for pixels in frames {
                let mut frame = Frame::default();
                frame.width = 2;
                frame.height = 2;
                frame.delay = 0;
                frame.buffer = Cow::Borrowed(&pixels);
                encoder.write_frame(&frame).unwrap();
            }
        }
        data
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffff;
        for byte in bytes {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                let mask = 0u32.wrapping_sub(crc & 1);
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }

    fn adler32(bytes: &[u8]) -> u32 {
        let mut a = 1u32;
        let mut b = 0u32;
        for byte in bytes {
            a = (a + u32::from(*byte)) % 65521;
            b = (b + a) % 65521;
        }
        (b << 16) | a
    }

    fn zlib_stored(bytes: &[u8]) -> Vec<u8> {
        let len = bytes.len() as u16;
        let mut out = vec![0x78, 0x01, 0x01];
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(bytes);
        out.extend_from_slice(&adler32(bytes).to_be_bytes());
        out
    }

    fn push_chunk(png: &mut Vec<u8>, name: &[u8; 4], payload: &[u8]) {
        png.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        png.extend_from_slice(name);
        png.extend_from_slice(payload);
        let mut crc_data = Vec::with_capacity(name.len() + payload.len());
        crc_data.extend_from_slice(name);
        crc_data.extend_from_slice(payload);
        png.extend_from_slice(&crc32(&crc_data).to_be_bytes());
    }

    fn rgba_frame(color: [u8; 4]) -> Vec<u8> {
        let mut data = Vec::new();
        for _ in 0..2 {
            data.push(0);
            data.extend_from_slice(&color);
            data.extend_from_slice(&color);
        }
        data
    }

    fn fctl(seq: u32, delay_num: u16) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&seq.to_be_bytes());
        payload.extend_from_slice(&2u32.to_be_bytes());
        payload.extend_from_slice(&2u32.to_be_bytes());
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(&delay_num.to_be_bytes());
        payload.extend_from_slice(&100u16.to_be_bytes());
        payload.push(0);
        payload.push(0);
        payload
    }

    fn animated_png() -> Vec<u8> {
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&2u32.to_be_bytes());
        ihdr.extend_from_slice(&2u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        push_chunk(&mut png, b"IHDR", &ihdr);

        let mut actl = Vec::new();
        actl.extend_from_slice(&4u32.to_be_bytes());
        actl.extend_from_slice(&0u32.to_be_bytes());
        push_chunk(&mut png, b"acTL", &actl);

        let colors = [
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [255, 255, 0, 255],
        ];
        push_chunk(&mut png, b"fcTL", &fctl(0, 5));
        push_chunk(&mut png, b"IDAT", &zlib_stored(&rgba_frame(colors[0])));
        let mut seq = 1;
        for color in colors.iter().skip(1) {
            push_chunk(&mut png, b"fcTL", &fctl(seq, 5));
            seq += 1;
            let mut fdat = Vec::new();
            fdat.extend_from_slice(&seq.to_be_bytes());
            fdat.extend_from_slice(&zlib_stored(&rgba_frame(*color)));
            push_chunk(&mut png, b"fdAT", &fdat);
            seq += 1;
        }
        push_chunk(&mut png, b"IEND", &[]);
        png
    }

    #[test]
    fn prepare_for_texture_builds_mips_once_and_installs_without_rebuilding() {
        let mut cx = Cx::new(Box::new(|_, _| {}));

        let mut image = ImageBuffer::new(&[0x80u8; 4 * 4 * 4], 4, 4).unwrap();
        image.prepare_for_texture();
        let prepared_len = image.data.len();
        let prepared_ptr = image.data.as_ptr();
        let prepared_max_level = image.max_level;
        image.prepare_for_texture();
        assert_eq!(
            (image.data.len(), image.data.as_ptr(), image.max_level),
            (prepared_len, prepared_ptr, prepared_max_level),
            "prepare_for_texture must be idempotent"
        );
        if image_cache_use_mipmaps() && backend_uploads_cpu_mip_chain() {
            assert_eq!((prepared_len, prepared_max_level), (21, Some(2)));
        } else {
            assert_eq!((prepared_len, prepared_max_level), (16, None));
        }
        let texture = image.into_new_texture(&mut cx);
        match texture.get_format(&mut cx) {
            TextureFormat::VecMipBGRAu8_32 { data: Some(buf), max_level: Some(2), .. }
                if image_cache_use_mipmaps() =>
            {
                assert_eq!((buf.len(), buf.as_slice().as_ptr()), (prepared_len, prepared_ptr));
            }
            TextureFormat::VecBGRAu8_32 { data: Some(buf), .. }
                if !image_cache_use_mipmaps() =>
            {
                assert_eq!((buf.len(), buf.as_ptr()), (prepared_len, prepared_ptr));
            }
            other => panic!("unexpected texture format after prepare_for_texture: {other:?}"),
        }

        // Exercise the CPU mip-chain path unconditionally on every host OS.
        let mut mip_image = ImageBuffer::new(&[0x80u8; 4 * 4 * 4], 4, 4).unwrap();
        mip_image.prepare_cpu_mip_chain();
        if backend_uploads_cpu_mip_chain() {
            assert_eq!((mip_image.data.len(), mip_image.max_level), (21, Some(2)));
        }
        let mip_len = mip_image.data.len();
        let mip_ptr = mip_image.data.as_ptr();
        mip_image.prepare_cpu_mip_chain();
        assert_eq!((mip_image.data.len(), mip_image.data.as_ptr()), (mip_len, mip_ptr));
        let mip_texture = mip_image.into_new_mip_texture(&mut cx);
        match mip_texture.get_format(&mut cx) {
            TextureFormat::VecMipBGRAu8_32 { data: Some(buf), max_level: Some(2), .. } => {
                assert_eq!((buf.len(), buf.as_slice().as_ptr()), (mip_len, mip_ptr));
            }
            other => panic!("unexpected mip texture format: {other:?}"),
        }

        // Animated atlases never build mip chains across frame boundaries.
        let mut anim = ImageBuffer::from_gif(&animated_gif()).unwrap();
        let anim_len = anim.data.len();
        anim.prepare_cpu_mip_chain();
        anim.prepare_for_texture();
        assert_eq!((anim.data.len(), anim.max_level), (anim_len, None));
    }

    #[test]
    fn test_mip_chain_max_level_matches_generated_chain() {
        for (w, h) in [(1, 1), (2, 1), (3, 2), (5, 9), (16, 16), (300, 200)] {
            let (_, max_level) = generate_bgra_mip_chain(w, h, vec![0u32; w * h]);
            assert_eq!(max_level, mip_chain_max_level(w, h), "dims {w}x{h}");
        }
    }

    #[test]
    fn test_mip_chain_is_longer_than_level0() {
        let (data, max_level) = generate_bgra_mip_chain(4, 4, vec![0xFF00_00FFu32; 16]);
        assert_eq!(max_level, 2);
        // 4x4 + 2x2 + 1x1
        assert_eq!(data.len(), 16 + 4 + 1);
    }

    #[test]
    fn evict_removes_one_path_and_leaves_the_rest() {
        // `Loading` entries need no Cx, and eviction is the same map
        // operation either way.
        let mut cache = ImageCache::new();
        for name in ["a.png", "b.png", "c.png"] {
            cache.map.insert(Path::new(name), ImageCacheEntry::Loading(4, 4));
        }
        assert!(cache.evict(Path::new("b.png")).is_some());
        assert_eq!(cache.map.len(), 2);
        assert!(cache.map.contains_key(Path::new("a.png")));
        assert!(cache.map.contains_key(Path::new("c.png")));
        // Evicting the same path twice, or one nobody cached, is not an
        // error — a viewer hands its list back without bookkeeping.
        assert!(cache.evict(Path::new("b.png")).is_none());
        assert!(cache.evict(Path::new("never-loaded.png")).is_none());
        assert_eq!(cache.map.len(), 2);
    }

    #[test]
    fn the_entry_cap_only_bites_past_max_entries() {
        // Nothing is shed until MAX_ENTRIES is exceeded, and then only
        // `Loaded` entries.
        let mut cache = ImageCache::new();
        for i in 0..ImageCache::MAX_ENTRIES {
            cache.map.insert(Path::new(&format!("{i}.png")), ImageCacheEntry::Loading(1, 1));
        }
        cache.evict_loaded_if_oversized(0);
        assert_eq!(cache.map.len(), ImageCache::MAX_ENTRIES);
        // Over the cap, but every entry is an in-flight decode: dropping
        // those would orphan the work, so the map is left alone.
        cache.map.insert(Path::new("one-too-many.png"), ImageCacheEntry::Loading(1, 1));
        cache.evict_loaded_if_oversized(0);
        assert_eq!(cache.map.len(), ImageCache::MAX_ENTRIES + 1);
    }

    /// A square BGRA texture without pixels: its format alone sets what the cache counts.
    fn flat(side: usize) -> TextureFormat {
        TextureFormat::VecBGRAu8_32 { width: side, height: side, data: None, updated: TextureUpdated::Empty }
    }

    /// Caches a texture the way the cache's own load paths do: insert, then the budget check.
    fn cache_texture(cx: &mut Cx, path: &str, format: TextureFormat) {
        let texture = Texture::new_with_format(cx, format);
        cx.get_global::<ImageCache>().insert_loaded(path.into(), texture);
        evict_image_cache_if_oversized(cx, Path::new(path));
    }

    #[test]
    fn the_byte_count_follows_inserts_replacements_and_evictions() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        ensure_image_cache(&mut cx);
        let total = |cx: &mut Cx| cx.get_global::<ImageCache>().map.bytes;
        cache_texture(&mut cx, "flat.png", flat(8));
        cache_texture(&mut cx, "mip.png", TextureFormat::VecMipBGRAu8_32 {
            width: 8, height: 8, data: None, max_level: None, wrap: TextureWrap::ClampToEdge, updated: TextureUpdated::Empty,
        });
        let mip = ImageCache::texture_bytes(8, 8);
        assert_eq!(total(&mut cx), 8 * 8 * 4 + mip, "a mipmapped texture counts its chain, a flat one its pixels");
        cache_texture(&mut cx, "flat.png", flat(16));
        assert_eq!(total(&mut cx), 16 * 16 * 4 + mip, "a bigger decode of a path replaces its count");
        let quiet = Texture::new_with_format(&mut cx, flat(4));
        cx.get_global::<ImageCache>().insert_loaded("quiet.png".into(), quiet);
        cache_texture(&mut cx, "next.png", flat(2));
        assert_eq!(total(&mut cx), 16 * 16 * 4 + mip + 4 * 4 * 4 + 2 * 2 * 4, "an insert no check followed is measured by the next check");
        assert!(evict_image_from_cache(&mut cx, Path::new("flat.png")));
        assert_eq!(total(&mut cx), mip + 4 * 4 * 4 + 2 * 2 * 4, "an evicted texture leaves the count");
    }

    #[test]
    fn the_byte_budget_evicts_biggest_first_by_what_the_map_holds() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        ensure_image_cache(&mut cx);
        // Each insert lands in an event of its own, so only the newest one is spared.
        let next_event = |cx: &mut Cx| {
            for slot in cx.get_global::<ImageCache>().map.slots.iter_mut().flatten() {
                slot.loaded_in = None;
            }
        };
        let cached = |cx: &mut Cx| {
            let cache = cx.get_global::<ImageCache>();
            let mut paths: Vec<PathBuf> = cache.map.keys().map(PathBuf::from).collect();
            paths.sort();
            (paths, cache.map.bytes)
        };
        cache_texture(&mut cx, "a.png", flat(6000));
        next_event(&mut cx);
        cache_texture(&mut cx, "b.png", flat(4000));
        next_event(&mut cx);
        // Shrunk behind the cache's back: its stale count puts the next insert over budget, and
        // measuring the textures finds room for all of them.
        let shrunk = load_image_from_cache(&mut cx, Path::new("a.png")).unwrap();
        *shrunk.get_format(&mut cx) = flat(10);
        cache_texture(&mut cx, "c.png", flat(5000));
        next_event(&mut cx);
        assert_eq!(cached(&mut cx), (vec![PathBuf::from("a.png"), PathBuf::from("b.png"), PathBuf::from("c.png")], 400 + 64_000_000 + 100_000_000));
        // Over budget for real: the biggest older entry goes until three quarters of the budget is left.
        cache_texture(&mut cx, "d.png", flat(5500));
        assert_eq!(cached(&mut cx), (vec![PathBuf::from("a.png"), PathBuf::from("b.png"), PathBuf::from("d.png")], 400 + 64_000_000 + 121_000_000));
    }

    /// Each path is stored once, whatever the cache knows about it, and its slot goes to another
    /// path only when nothing is known about it any more.
    #[test]
    fn a_path_is_stored_once_and_its_slot_is_reused_only_when_free() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        ensure_image_cache(&mut cx);
        let (path, other) = (Path::new("a.png"), Path::new("b.png"));
        let slots = |cx: &mut Cx| {
            let map = &cx.get_global::<ImageCache>().map;
            (map.by_path.len(), map.slots.len(), map.free.len())
        };
        let mut read = None;
        request_svg_file(&mut cx, path, None, |job| read = Some(job));
        cache_texture(&mut cx, "a.png", flat(8));
        cx.get_global::<ImageCache>().map.start_decode(path, PendingDecode { natural_size: (8, 8), drawn_size: None });
        let map = &cx.get_global::<ImageCache>().map;
        assert_eq!(Arc::strong_count(&map.slot(path).unwrap().path), 1 + 1, "the index and the slot share one path");
        assert_eq!(slots(&mut cx), (1, 1, 0));

        // evicted while it decodes: the decode still holds the slot
        assert!(evict_image_from_cache(&mut cx, path));
        assert_eq!((cx.get_global::<ImageCache>().map.len(), cx.get_global::<ImageCache>().map.bytes), (0, 0));
        cache_texture(&mut cx, "b.png", flat(4));
        assert_eq!(slots(&mut cx), (2, 2, 0));
        process_async_image_load(&mut cx, path, Err(ImageError::EmptyData));
        assert_eq!(slots(&mut cx), (2, 2, 0), "the eviction still to be done holds it");
        process_async_image_load(&mut cx, other, Err(ImageError::EmptyData));
        assert_eq!(slots(&mut cx), (1, 2, 1), "nothing is known about it any more");

        // the slot's next path sees nothing of the one before, its late SVG read included
        let next = Path::new("c.svg");
        assert!(matches!(request_svg_file(&mut cx, next, None, |_| ()), SvgFile::Reading));
        assert_eq!(slots(&mut cx), (2, 2, 0));
        read.expect("the read was scheduled")();
        assert!(matches!(svg_file_from_cache(&mut cx, next), Some(SvgFile::Reading)));
        assert!(svg_file_from_cache(&mut cx, path).is_none());
        assert!(load_image_from_cache(&mut cx, other).is_some(), "the other image was never touched");
        assert!(evict_image_from_cache(&mut cx, next) && evict_image_from_cache(&mut cx, other));
        assert_eq!(slots(&mut cx), (0, 2, 2));
    }

    #[test]
    fn a_fetch_that_ends_leaves_nothing_behind() {
        let mut cache = ImageCache::new();
        let url = Path::new("https://example.com/a.png");
        let ids = [LiveId(1), LiveId(2)];
        for id in ids {
            let key = cache.map.insert(url, ImageCacheEntry::Loading(1, 1));
            cache.map.intern(url).1.fetches += 1;
            cache.pending_http_requests.insert(id, key);
            // evicted and asked for again while the first request is on its way
            assert!(cache.evict(url).is_some());
            assert!(cache.map.slot(url).is_some(), "a request on its way holds the slot");
        }
        assert_eq!(cache.end_fetch(&ids[0]).as_deref(), Some(url));
        assert!(cache.end_fetch(&ids[0]).is_none(), "a request is answered once");
        assert_eq!(cache.end_fetch(&ids[1]).as_deref(), Some(url));
        assert!(cache.map.by_path.is_empty() && cache.map.is_empty());
    }

    #[test]
    fn test_detect_image_format_recognises_gif89a() {
        assert_eq!(detect_image_format(b"GIF89a"), Some("gif"));
    }

    #[test]
    fn test_detect_image_format_recognises_gif87a() {
        assert_eq!(detect_image_format(b"GIF87a"), Some("gif"));
    }

    #[test]
    fn test_detect_image_format_still_recognises_png_after_gif_branch() {
        assert_eq!(detect_image_format(b"\x89PNG\r\n\x1a\n"), Some("png"));
    }

    #[test]
    fn test_detect_image_format_from_path_and_data_falls_back_to_gif_extension() {
        assert_eq!(
            detect_image_format_from_path_and_data(Path::new("sticker.gif"), &[]),
            Some("gif")
        );
    }

    #[test]
    fn test_from_gif_decodes_single_frame() {
        let image = ImageBuffer::from_gif(&single_frame_gif()).unwrap();
        assert_eq!(image.width, 2);
        assert_eq!(image.height, 2);
        assert!(image.animation.is_none());
    }

    #[test]
    fn test_from_gif_packs_animated_frames_into_atlas() {
        let image = ImageBuffer::from_gif(&animated_gif()).unwrap();
        let animation = image.animation.as_ref().unwrap();
        assert_eq!(animation.width, 2);
        assert_eq!(animation.height, 2);
        assert_eq!(animation.num_frames, 4);
        assert_eq!(animation.frame_delays.len(), 4);
        assert!(animation
            .frame_delays
            .iter()
            .all(|delay| (*delay - 0.05).abs() < f64::EPSILON));
        // Four frames fit in one row, so the atlas is no wider than that.
        assert_eq!((image.width, image.height), (2 * 4, 2));
    }

    #[test]
    fn test_from_gif_zero_delay_normalised_to_100ms() {
        let image = ImageBuffer::from_gif(&zero_delay_gif()).unwrap();
        let animation = image.animation.as_ref().unwrap();
        assert_eq!(animation.frame_delays, vec![0.1, 0.1]);
    }

    #[test]
    fn test_from_png_animated_reads_frame_delays() {
        let image = ImageBuffer::from_png(&animated_png()).unwrap();
        let animation = image.animation.as_ref().unwrap();
        assert_eq!(animation.num_frames, 4);
        assert_eq!(animation.frame_delays, vec![0.05; 4]);
    }

    #[test]
    fn test_animation_atlas_layout_splits_frames_evenly_across_rows() {
        let max_columns = Cx::max_texture_width() / 10;
        let layout = animation_atlas_layout(max_columns + 2, 10, 10).unwrap();
        assert_eq!(layout, ((max_columns + 2).div_ceil(2) * 10, 2 * 10));
    }

    #[test]
    fn test_is_animated_image() {
        assert!(is_animated_image(&animated_gif()));
        assert!(!is_animated_image(&single_frame_gif()));
        assert!(is_animated_image(&animated_png()));
        let mut webp = b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\0\0\0\0".to_vec();
        assert!(!is_animated_image(&webp));
        webp[20] = 0x02;
        assert!(is_animated_image(&webp));
    }

    #[test]
    fn test_from_gif_rejects_truncated_data() {
        assert!(matches!(
            ImageBuffer::from_gif(&[0x47, 0x49, 0x46, 0x38]),
            Err(ImageError::GifDecode(_))
        ));
    }

    #[test]
    fn test_decode_image_buffer_rejects_random_bytes_as_unsupported() {
        assert!(matches!(
            decode_image_buffer(Path::new("sticker"), &[0; 16], None),
            Err(ImageError::UnsupportedFormat)
        ));
    }

    fn static_png_2x2(color: [u8; 4]) -> Vec<u8> {
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&2u32.to_be_bytes());
        ihdr.extend_from_slice(&2u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        push_chunk(&mut png, b"IHDR", &ihdr);
        push_chunk(&mut png, b"IDAT", &zlib_stored(&rgba_frame(color)));
        push_chunk(&mut png, b"IEND", &[]);
        png
    }

    fn bmp_2x2_24bit(r: u8, g: u8, b: u8) -> Vec<u8> {
        // Two bottom-up BGR rows, each padded to a 4-byte boundary.
        let pixels = [b, g, r, b, g, r, 0, 0, b, g, r, b, g, r, 0, 0];
        let mut info = Vec::new();
        info.extend_from_slice(&40u32.to_le_bytes()); // header size
        info.extend_from_slice(&2i32.to_le_bytes()); // width
        info.extend_from_slice(&2i32.to_le_bytes()); // height
        info.extend_from_slice(&1u16.to_le_bytes()); // planes
        info.extend_from_slice(&24u16.to_le_bytes()); // bpp
        info.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
        info.extend_from_slice(&(pixels.len() as u32).to_le_bytes()); // image size
        info.extend_from_slice(&[0u8; 16]); // ppm x/y, clr used/important
        let offset = 14 + info.len();
        let file_size = offset + pixels.len();
        let mut bmp = Vec::new();
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&(file_size as u32).to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes()); // reserved
        bmp.extend_from_slice(&(offset as u32).to_le_bytes());
        bmp.extend_from_slice(&info);
        bmp.extend_from_slice(&pixels);
        bmp
    }

    fn qoi_solid_2x2(r: u8, g: u8, b: u8) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(b"qoif");
        data.extend_from_slice(&2u32.to_be_bytes()); // width
        data.extend_from_slice(&2u32.to_be_bytes()); // height
        data.push(4); // channels (RGBA)
        data.push(0); // colorspace (sRGB)
        data.extend_from_slice(&[0xFE, r, g, b]); // QOI_OP_RGB, alpha stays 255
        data.push(0xC0 | 2); // QOI_OP_RUN covering the remaining 3 pixels
        data.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]); // end marker
        data
    }

    fn ico_dib_2x2_32bit(r: u8, g: u8, b: u8) -> Vec<u8> {
        let mut dib = Vec::new();
        dib.extend_from_slice(&40u32.to_le_bytes()); // header size
        dib.extend_from_slice(&2i32.to_le_bytes()); // width
        dib.extend_from_slice(&4i32.to_le_bytes()); // doubled height (color rows + AND mask)
        dib.extend_from_slice(&1u16.to_le_bytes()); // planes
        dib.extend_from_slice(&32u16.to_le_bytes()); // bpp
        dib.extend_from_slice(&[0u8; 24]); // compression, sizes, ppm, clr counts
        for _ in 0..4 {
            dib.extend_from_slice(&[b, g, r, 255]); // XOR bitmap, BGRA
        }
        dib.extend_from_slice(&[0u8; 8]); // AND mask, fully opaque
        dib
    }

    fn ico_wrap(payload: &[u8], width: u8, height: u8, bit_count: u16) -> Vec<u8> {
        let mut ico = Vec::new();
        ico.extend_from_slice(&0u16.to_le_bytes()); // reserved
        ico.extend_from_slice(&1u16.to_le_bytes()); // type = icon
        ico.extend_from_slice(&1u16.to_le_bytes()); // count
        ico.push(width);
        ico.push(height);
        ico.push(0); // color count
        ico.push(0); // reserved
        ico.extend_from_slice(&1u16.to_le_bytes()); // planes
        ico.extend_from_slice(&bit_count.to_le_bytes());
        ico.extend_from_slice(&(payload.len() as u32).to_le_bytes()); // bytes in resource
        ico.extend_from_slice(&22u32.to_le_bytes()); // offset (6 + 16)
        ico.extend_from_slice(payload);
        ico
    }

    #[test]
    fn test_detect_image_format_recognises_bmp_qoi_ico() {
        assert_eq!(detect_image_format(b"BM\x00\x00"), Some("bmp"));
        assert_eq!(detect_image_format(b"qoif"), Some("qoi"));
        assert_eq!(detect_image_format(&[0, 0, 1, 0]), Some("ico"));
    }

    #[test]
    fn test_from_bmp_decodes_24bit_in_rgb_order() {
        let image = ImageBuffer::from_bmp(&bmp_2x2_24bit(10, 20, 30)).unwrap();
        assert_eq!((image.width, image.height), (2, 2));
        assert_eq!(image.data, vec![0xFF0A_141E; 4]);
    }

    #[test]
    fn test_from_qoi_decodes_solid() {
        let image = ImageBuffer::from_qoi(&qoi_solid_2x2(10, 20, 30)).unwrap();
        assert_eq!((image.width, image.height), (2, 2));
        assert_eq!(image.data, vec![0xFF0A_141E; 4]);
    }

    #[test]
    fn test_from_ico_decodes_embedded_png() {
        let ico = ico_wrap(&static_png_2x2([10, 20, 30, 255]), 2, 2, 32);
        let image = ImageBuffer::from_ico(&ico).unwrap();
        assert_eq!((image.width, image.height), (2, 2));
        assert_eq!(image.data[0] & 0x00FF_FFFF, 0x000A_141E);
    }

    #[test]
    fn test_from_ico_decodes_embedded_bmp_dib() {
        let ico = ico_wrap(&ico_dib_2x2_32bit(10, 20, 30), 2, 2, 32);
        let image = ImageBuffer::from_ico(&ico).unwrap();
        assert_eq!((image.width, image.height), (2, 2));
        assert_eq!(image.data[0] & 0x00FF_FFFF, 0x000A_141E);
    }

    #[test]
    fn test_decode_image_buffer_dispatches_new_formats() {
        for data in [
            bmp_2x2_24bit(10, 20, 30),
            qoi_solid_2x2(10, 20, 30),
            ico_wrap(&ico_dib_2x2_32bit(10, 20, 30), 2, 2, 32),
        ] {
            let image = decode_image_buffer(Path::new("img"), &data, None).unwrap();
            assert_eq!((image.width, image.height), (2, 2));
        }
    }

    #[test]
    fn test_decode_image_from_data_auto_detects_without_path() {
        for data in [
            bmp_2x2_24bit(10, 20, 30),
            qoi_solid_2x2(10, 20, 30),
            ico_wrap(&static_png_2x2([10, 20, 30, 255]), 2, 2, 32),
        ] {
            let image = decode_image_from_data(&data).unwrap();
            assert_eq!((image.width, image.height), (2, 2));
        }
        assert!(matches!(
            decode_image_from_data(&[0; 16]),
            Err(ImageError::UnsupportedFormat)
        ));
    }

    #[test]
    fn decoded_size_halves_while_it_still_has_enough_pixels() {
        assert_eq!(get_decoded_size((4032, 3024), (800, 600)), (1008, 756));
        assert_eq!(get_decoded_size((4032, 3024), (1009, 600)), (2016, 1512));
        assert_eq!(get_decoded_size((400, 300), (800, 600)), (400, 300));
        // Odd sizes round up, so no pixel row or column gets dropped.
        assert_eq!(get_decoded_size((5, 3), (1, 1)), (1, 1));
        assert_eq!(get_decoded_size((5, 3), (2, 2)), (3, 2));
        assert_eq!(get_decoded_size((1, 1), (1, 1)), (1, 1));
    }

    #[test]
    fn shrinking_averages_by_alpha_and_keeps_the_natural_size() {
        let red = [255, 0, 0, 255];
        let blue = [0, 0, 255, 255];
        let clear = [0, 0, 0, 0];
        let rows = [[red, red, blue, blue], [red, red, blue, blue], [clear, red, clear, clear]];
        let data: Vec<u8> = rows.iter().flatten().flatten().copied().collect();
        let image = ImageBuffer::new(&data, 4, 3).unwrap().shrink_to_drawn_size((2, 2)).unwrap();
        assert_eq!((image.width, image.height, image.natural_size), (2, 2, Some((4, 3))));
        // A transparent pixel lowers the alpha but doesn't darken the color.
        assert_eq!(image.data, vec![0xffff0000, 0xff0000ff, 0x7fff0000, 0x00000000]);

        let image = ImageBuffer::new(&data, 4, 3).unwrap().shrink_to_drawn_size((3, 3)).unwrap();
        assert_eq!((image.width, image.height, image.natural_size), (4, 3, None));
    }

    #[test]
    fn shrinking_an_animation_shrinks_each_frame() {
        let image = decode_image_buffer(Path::new("a.gif"), &animated_gif(), Some((1, 1))).unwrap();
        let animation = image.animation.as_ref().unwrap();
        assert_eq!((animation.width, animation.height, animation.num_frames), (1, 1, 4));
        assert_eq!(animation.frame_delays, vec![0.05; 4]);
        assert_eq!(image.natural_size, Some((2, 2)));
        assert_eq!((image.width, image.height), (4, 1));
        // Each frame's one pixel averages two pixels of one color and two of the next one.
        assert_eq!(image.data, vec![0xff7f0000, 0xff7f7f00, 0xff007f7f, 0xff00007f]);
    }

    #[test]
    fn a_pending_decode_covers_requests_that_decode_to_the_same_size() {
        let pending_decode = PendingDecode { natural_size: (4032, 3024), drawn_size: Some((1000, 700)) };
        assert!(pending_decode.is_big_enough_for(Some((1005, 755))));
        assert!(!pending_decode.is_big_enough_for(Some((1009, 757))));
        assert!(!pending_decode.is_big_enough_for(None));
        let pending_decode = PendingDecode { natural_size: (4032, 3024), drawn_size: None };
        assert!(pending_decode.is_big_enough_for(Some((4000, 3000))));
        assert!(pending_decode.is_big_enough_for(None));
    }

    #[test]
    fn oriented_size_swaps_for_turning_exif_orientations() {
        let exif = |orientation: u8| {
            let mut tiff = b"II\x2a\0\x08\0\0\0\x01\0".to_vec();
            tiff.extend_from_slice(&[0x12, 0x01, 0x03, 0x00, 0x01, 0x00, 0x00, 0x00, orientation, 0, 0, 0]);
            tiff
        };
        assert_eq!(get_oriented_size((4, 3), Some(&exif(6))), (3, 4));
        assert_eq!(get_oriented_size((4, 3), Some(&exif(8))), (3, 4));
        assert_eq!(get_oriented_size((4, 3), Some(&exif(3))), (4, 3));
        assert_eq!(get_oriented_size((4, 3), None), (4, 3));
    }

    #[test]
    fn only_a_decode_with_enough_pixels_counts_as_cached() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        ensure_image_cache(&mut cx);
        let is_loaded = |result: Option<AsyncLoadResult>| matches!(result, Some(AsyncLoadResult::Loaded));
        let loading_size = |result: Option<AsyncLoadResult>| match result {
            Some(AsyncLoadResult::Loading(w, h)) => Some((w, h)),
            _ => None,
        };

        // An image that's still being fetched gets all of its pixels.
        let fetched = Path::new("https://example.com/photo.png");
        cx.get_global::<ImageCache>().map.insert(fetched, ImageCacheEntry::Loading(1, 1));
        assert_eq!(loading_size(get_cached_load_result(&mut cx, fetched, None)), Some((1, 1)));

        let path = Path::new("photo.png");
        let mut shrunk = ImageBuffer::new(&[0; 2 * 2 * 4], 2, 2).unwrap();
        shrunk.natural_size = Some((8, 8));
        let texture = shrunk.into_new_texture(&mut cx);
        cx.get_global::<ImageCache>().insert_loaded(path.into(), texture);
        assert!(is_loaded(get_cached_load_result(&mut cx, path, Some((2, 2)))));
        assert!(get_cached_load_result(&mut cx, path, Some((3, 3))).is_none());
        assert!(get_cached_load_result(&mut cx, path, None).is_none());

        // A request that a decode on its way covers waits for it.
        cx.get_global::<ImageCache>()
            .map
            .start_decode(path, PendingDecode { natural_size: (8, 8), drawn_size: Some((4, 4)) });
        assert_eq!(loading_size(get_cached_load_result(&mut cx, path, Some((3, 3)))), Some((8, 8)));
        assert!(get_cached_load_result(&mut cx, path, Some((5, 5))).is_none());
    }

    #[test]
    fn a_decoder_that_panics_refuses_its_picture() {
        let refused = read_and_decode::<[u8]>(Path::new("peer.png"), || panic!("a decoder that panics"), None);
        assert!(matches!(refused, Err(ImageError::Worker(ref why)) if why == "decoder panicked"),
            "a panic while decoding answers the picture with an error: {:?}", refused.as_ref().err());
    }

    #[cfg(unix)]
    #[test]
    fn a_read_within_a_root_follows_links_only_inside_it() {
        use std::os::unix::fs::symlink;
        let top = std::env::temp_dir().join(format!("image-within-{}", std::process::id()));
        let (root, outside) = (top.join("root"), top.join("outside"));
        std::fs::create_dir_all(root.join("pics")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("x.png"), b"out").unwrap();
        std::fs::write(root.join("a.png"), b"abc").unwrap();
        std::fs::write(root.join("pics/a.png"), b"abc").unwrap();
        symlink("pics/a.png", root.join("in.png")).unwrap();
        symlink(root.join("pics/a.png"), root.join("abs.png")).unwrap();
        symlink("in.png", root.join("chain.png")).unwrap();
        symlink("../outside/x.png", root.join("out.png")).unwrap();
        symlink(outside.join("x.png"), root.join("out-abs.png")).unwrap();
        symlink(&outside, root.join("dir")).unwrap();
        symlink("../../outside/x.png", root.join("pics/up.png")).unwrap();
        symlink("loop-b", root.join("loop-a")).unwrap();
        symlink("loop-a", root.join("loop-b")).unwrap();

        for readable in ["a.png", "in.png", "abs.png", "chain.png"] {
            assert_eq!(read_image_file_within(&root, &root.join(readable)).ok().as_deref(), Some(&b"abc"[..]),
                "{readable} stays inside the root and reads");
        }
        for (refused, why) in [
            ("out.png", "a relative link out of the root"),
            ("out-abs.png", "an absolute link out of the root"),
            ("dir/x.png", "a folder link out of the root"),
            ("pics/up.png", "a link that climbs out below the root"),
            ("loop-a", "a link loop"),
            ("missing.png", "a missing file"),
        ] {
            let path = root.join(refused);
            assert!(matches!(read_image_file_within(&root, &path), Err(ImageError::PathNotFound(ref p)) if *p == path),
                "{why} is refused as not found");
        }
        for (path, why) in [(root.clone(), "the root itself"), (outside.join("x.png"), "a path not under the root")] {
            assert!(matches!(read_image_file_within(&root, &path), Err(ImageError::PathNotFound(_))),
                "{why} is refused as not found");
        }
        std::fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn background_file_loads_read_only_regular_files() {
        let dir = std::env::temp_dir().join(format!("background-images-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("picture.png");
        for invalid in [&dir, &path] {
            assert!(matches!(read_image_file(invalid), Err(ImageError::PathNotFound(ref p)) if p == invalid),
                "a directory or missing file is refused before reading");
        }
        std::fs::write(&path, b"abc").unwrap();
        assert_eq!(read_image_file(&path).unwrap(), b"abc", "a regular file is read");
        std::fs::write(&path, static_png_2x2([1, 2, 3, 255])).unwrap();

        let mut cx = Cx::new(Box::new(|_, _| {}));
        ensure_image_cache(&mut cx);
        let mut thumbnail = ImageBuffer::new(&[0; 4], 1, 1).unwrap();
        thumbnail.natural_size = Some((2, 2));
        let texture = thumbnail.into_new_texture(&mut cx);
        cx.get_global::<ImageCache>().insert_loaded(path.clone(), texture);
        assert!(matches!(load_image_file_in_background(&mut cx, &path), Ok(AsyncLoadResult::Loading(1, 1))),
            "a background read starts with unknown dimensions");
        let cached = load_image_from_cache(&mut cx, &path).expect("the smaller texture stays visible");
        assert_eq!(cached.get_format(&mut cx).vec_width_height(), Some((1, 1)), "the thumbnail survives the request");
        assert!(is_decoding_image(&mut cx, &path, None), "the full-size request is pending");
        assert!(evict_image_from_cache(&mut cx, &path), "the pending image can be evicted");
        let decoded = || ImageBuffer::new(&[0; 16], 2, 2).unwrap();
        process_async_image_load(&mut cx, &path, Ok(decoded()));
        assert!(load_image_from_cache(&mut cx, &path).is_some(), "waiters can take the completed image");
        process_async_image_load(&mut cx, &dir.join("next.png"), Ok(decoded()));
        assert!(load_image_from_cache(&mut cx, &path).is_none(), "the pending eviction takes effect");

        // Capture the first read so the second request always precedes its completion.
        let svg = dir.join("missing.svg");
        for _ in 0..2 {
            assert!(svg_file_from_cache(&mut cx, &svg).is_none(), "an SVG never requested has no cached state");
        }
        let mut read = None;
        assert!(matches!(request_svg_file(&mut cx, &svg, None, |job| read = Some(job)), SvgFile::Reading),
            "the first SVG request schedules its read: the lookups started none");
        assert!(matches!(svg_file_from_cache(&mut cx, &svg), Some(SvgFile::Reading)), "the lookup sees the read in flight");
        assert!(matches!(load_svg_file_in_background(&mut cx, &svg), SvgFile::Reading),
            "another caller shares the outstanding SVG read");
        read.expect("one SVG read was scheduled")();
        assert!(matches!(svg_file_from_cache(&mut cx, &svg), Some(SvgFile::Failed)), "a missing file's read is cached as failed");
        std::fs::write(&svg, b"<svg/>").unwrap();
        assert!(matches!(load_svg_file_in_background(&mut cx, &svg), SvgFile::Failed),
            "the failed read remains cached even after the file appears");
        evict_image_from_cache(&mut cx, &svg);
        assert!(svg_file_from_cache(&mut cx, &svg).is_none(), "an evicted SVG has no cached state");
        assert!(matches!(request_svg_file(&mut cx, &svg, None, |job| job()), SvgFile::Ready(bytes) if **bytes == *b"<svg/>"),
            "evicting a failed SVG permits a fresh read");
        assert!(matches!(svg_file_from_cache(&mut cx, &svg), Some(SvgFile::Ready(bytes)) if **bytes == *b"<svg/>"),
            "a read file is cached ready with its bytes");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_image_evicted_while_decoding_goes_once_its_decode_lands() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        ensure_image_cache(&mut cx);
        let (path, other_path) = (Path::new("photo.png"), Path::new("other.png"));
        let decoded = || ImageBuffer::new(&[0; 2 * 2 * 4], 2, 2).unwrap();
        for path in [path, other_path] {
            cx.get_global::<ImageCache>().map.start_decode(path, PendingDecode { natural_size: (2, 2), drawn_size: None });
        }
        assert!(evict_image_from_cache(&mut cx, path));
        // Its decode still lands in the cache, for anything that's waiting on it.
        process_async_image_load(&mut cx, path, Ok(decoded()));
        assert!(load_image_from_cache(&mut cx, path).is_some());
        process_async_image_load(&mut cx, other_path, Ok(decoded()));
        assert!(load_image_from_cache(&mut cx, path).is_none());
        assert!(load_image_from_cache(&mut cx, other_path).is_some());
    }

    #[test]
    fn a_cached_image_with_more_pixels_is_kept() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        ensure_image_cache(&mut cx);
        let path = Path::new("photo.png");
        let shrunk = |pixels: usize| {
            let mut image = ImageBuffer::new(&vec![0; pixels * pixels * 4], pixels, pixels).unwrap();
            image.natural_size = Some((8, 8));
            image
        };
        let cached_size = |cx: &mut Cx| {
            load_image_from_cache(cx, path).and_then(|texture| texture.get_format(cx).vec_width_height())
        };
        cx.get_global::<ImageCache>()
            .map
            .start_decode(path, PendingDecode { natural_size: (8, 8), drawn_size: Some((4, 4)) });
        process_async_image_load(&mut cx, path, Ok(shrunk(2)));
        assert_eq!(cached_size(&mut cx), Some((2, 2)));
        // A bigger decode is still on its way.
        assert!(is_decoding_image(&mut cx, path, Some((4, 4))));

        process_async_image_load(&mut cx, path, Ok(shrunk(4)));
        assert_eq!(cached_size(&mut cx), Some((4, 4)));
        assert!(!is_decoding_image(&mut cx, path, Some((4, 4))));
        let texture = load_image_from_cache(&mut cx, path).unwrap();
        assert!(has_enough_pixels(&mut cx, &texture, Some((4, 4))));
        assert!(!has_enough_pixels(&mut cx, &texture, Some((5, 5))));
        assert!(!has_enough_pixels(&mut cx, &texture, None));

        // One with fewer pixels that lands later doesn't replace it.
        process_async_image_load(&mut cx, path, Ok(shrunk(2)));
        assert_eq!(cached_size(&mut cx), Some((4, 4)));
        // A failed decode doesn't throw the cached one out either.
        process_async_image_load(&mut cx, path, Err(ImageError::EmptyData));
        assert_eq!(cached_size(&mut cx), Some((4, 4)));
    }
}

/// A decode job's work, off the UI thread: read the file, decode it, build its mip chain.
///
/// A decoder that panics (a bug a malformed file reaches) refuses the picture like any other
/// malformed file: the job still answers, so the image leaves its loading state instead of waiting
/// for an answer that never comes. The pool that runs the job would catch the panic too, but
/// after it, nothing would be posted.
fn read_and_decode<D>(
    image_path: &Path,
    read: impl FnOnce() -> Result<Arc<D>, ImageError>,
    drawn_size: Option<(usize, usize)>,
) -> Result<ImageBuffer, ImageError>
where
    D: AsRef<[u8]> + ?Sized,
{
    let decode = || {
        read().and_then(|data| {
            let bytes = (*data).as_ref();
            if image_decode_debug_enabled() {
                log!("ImageCache: decode_start key={} bytes={}", image_path.display(), bytes.len());
            }
            let mut buffer = decode_image_buffer(image_path, bytes, drawn_size)?;
            // Build the mip chain before the UI thread commits the texture.
            buffer.prepare_for_texture();
            Ok(buffer)
        })
    };
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(decode)).unwrap_or_else(|_| {
        error!("ImageCache: the decoder panicked on {}; the picture is refused", image_path.display());
        Err(ImageError::Worker("decoder panicked".into()))
    })
}

fn spawn_decode_job<D>(
    cx: &mut Cx,
    image_path: PathBuf,
    read: impl FnOnce() -> Result<Arc<D>, ImageError> + Send + 'static,
    drawn_size: Option<(usize, usize)>,
)
where
    D: AsRef<[u8]> + Send + Sync + ?Sized + 'static,
{
    ensure_image_cache_inner(cx);
    #[cfg(not(all(target_arch = "wasm32", not(target_feature = "atomics"))))]
    let task_key = image_path.clone();
    let job = move || {
        let start = decode_timing_start();
        let result = read_and_decode(&image_path, read, drawn_size);
        if image_decode_debug_enabled() {
            let status = match &result {
                Ok(buffer) => format!("ok {}x{}", buffer.width, buffer.height),
                Err(err) => format!("err {err}"),
            };
            if let Some(start) = start {
                log!(
                    "ImageCache: decode_done key={} elapsed_ms={:.1} {}",
                    image_path.display(), (Cx::monotonic_now() - start) * 1000.0, status
                );
            } else {
                log!("ImageCache: decode_done key={} {}", image_path.display(), status);
            }
        }
        Cx::post_action(AsyncImageLoad {
            image_path,
            result: RefCell::new(Some(result)),
        });
    };
    #[cfg(not(all(target_arch = "wasm32", not(target_feature = "atomics"))))]
    {
        let pool = cx.task_pool();
        let queue = &mut cx.get_global::<ImageCache>().decode_queue;
        queue.set_in_flight_limit(pool.worker_count());
        if let Err(error) = queue.push(&pool, task_key.clone(), true, QueueOrder::Lifo, job) {
            Cx::post_action(AsyncImageLoad {
                image_path: task_key,
                result: RefCell::new(Some(Err(ImageError::Worker(error.to_string())))),
            });
        }
    }
    #[cfg(all(target_arch = "wasm32", not(target_feature = "atomics")))]
    {
        // A non-threaded wasm build has an explicit serial path for this pure
        // CPU decode.
        job();
    }
}

pub fn ensure_image_cache(cx: &mut Cx) {
    ensure_image_cache_inner(cx);
}

pub fn process_async_image_load(
    cx: &mut Cx,
    image_path: &Path,
    result: Result<ImageBuffer, ImageError>,
) {
    ensure_image_cache_inner(cx);
    // A finished decode frees a slot: hand the next staged one over.
    let pool = cx.task_pool();
    cx.get_global::<ImageCache>().decode_queue.pump(&pool);
    // Images that were evicted while they were decoding go now if their decode has landed.
    let cache = cx.get_global::<ImageCache>();
    let ImageMap { evicted_while_decoding, slots, .. } = &mut cache.map;
    let mut landed_paths = Vec::new();
    evicted_while_decoding.retain(|key| {
        let Some(slot) = &slots[key.0 as usize] else { return false };
        if slot.pending_decode.is_none() {
            landed_paths.push((*key, slot.path.clone()));
        }
        slot.pending_decode.is_some()
    });
    for (key, path) in landed_paths {
        evict_image_from_cache(cx, &path);
        cx.get_global::<ImageCache>().map.release(key);
    }
    if let Ok(data) = result {
        let width = data.width;
        let height = data.height;
        let cached_texture = load_image_from_cache(cx, image_path);
        // A smaller decode that lands after a bigger one doesn't replace it.
        let cached_size = cached_texture.as_ref().and_then(|texture| texture.get_format(cx).vec_width_height());
        let texture = match cached_texture {
            Some(cached_texture) if cached_size.is_some_and(|(w, h)| w * h >= width * height) => cached_texture,
            _ => {
                let upload_start = decode_timing_start();
                let texture = data.into_new_texture(cx);
                if image_decode_debug_enabled() {
                    if let Some(upload_start) = upload_start {
                        log!(
                            "ImageCache: gpu_commit key={} elapsed_ms={:.1} size={}x{}",
                            image_path.display(),
                            (Cx::monotonic_now() - upload_start) * 1000.0,
                            width,
                            height
                        );
                    } else {
                        log!(
                            "ImageCache: gpu_commit key={} size={}x{}",
                            image_path.display(),
                            width,
                            height
                        );
                    }
                }
                cx.get_global::<ImageCache>()
                    .insert_loaded(image_path.into(), texture.clone());
                texture
            }
        };
        // It's done decoding, unless a decode with more pixels is still on its way.
        let pending_decode = cx.get_global::<ImageCache>().map.pending_decode(image_path);
        if pending_decode.is_some_and(|pending_decode| has_enough_pixels(cx, &texture, pending_decode.drawn_size)) {
            cx.get_global::<ImageCache>().map.end_decode(image_path);
        }
        evict_image_cache_if_oversized(cx, image_path);
    } else {
        if image_decode_debug_enabled() {
            log!(
                "ImageCache: gpu_commit key={} skipped (decode error)",
                image_path.display()
            );
        }
        let cache = cx.get_global::<ImageCache>();
        cache.map.end_decode(image_path);
        // An image that's already decoded (with fewer pixels) stays cached.
        if matches!(cache.map.get(image_path), Some(ImageCacheEntry::Loading(..))) {
            cache.map.remove_path(image_path);
        }
    }
}

/// Hand one path's decoded image back: the cache forgets it AND the pixels
/// behind it are released. True when there was something to evict.
///
/// Dropping the cache's `Texture` handle alone is not enough. A `Texture` is a
/// refcounted slot in `Cx`'s texture pool; when the last handle goes the slot
/// joins the free list, but the `CxTexture` in it — pixel buffer and all —
/// stays put until some later allocation happens to reuse that slot. The
/// decoded buffer is the expensive half (a 24-megapixel photo is 96 MB of it,
/// kept as the upload source for the life of the slot), so this drops it
/// outright and lets the freed slot be reused for the rest.
///
/// Call it only for a path the caller loaded and no longer shows: a widget
/// still displaying that image holds its own clone of the `Texture`, which
/// would survive here with nothing left to re-upload from.
///
/// "Released" means released to the allocator, which is not the same as
/// released to the OS: on macOS a freed 96 MB block goes into libmalloc's
/// large cache and `ps rss` does not move (a plain `vec![0u32; 24_000_000]`
/// x5, touched then dropped, leaves RSS exactly where it was). What changes
/// is what the process is still *holding*: the next decode reuses those
/// pages instead of asking for more, so a viewer dialing through a folder
/// stops climbing.
///
/// Its GPU copy is released too, unless something else still has a handle to it.
pub fn evict_image_from_cache(cx: &mut Cx, image_path: &Path) -> bool {
    if !cx.has_global::<ImageCache>() {
        return false;
    }
    let cache = cx.get_global::<ImageCache>();
    let Some(&key) = cache.map.by_path.get(image_path) else { return false };
    let had_svg = cache.map.at_mut(key).is_some_and(|slot| slot.svg.take().is_some());
    let Some(entry) = cache.evict(image_path) else {
        cache.map.release(key);
        return had_svg;
    };
    if let ImageCacheEntry::Loaded(texture) = entry {
        let is_last_handle = texture.readers() == 1;
        // The decoded pixels; the slot itself goes when `texture` drops.
        match texture.get_format(cx) {
            // Pixels that something showing them still has to upload are kept.
            TextureFormat::VecBGRAu8_32 { data, updated, .. }
                if is_last_handle || updated.is_empty() =>
            {
                *data = None;
            }
            TextureFormat::VecMipBGRAu8_32 { data, updated, .. }
                if is_last_handle || updated.is_empty() =>
            {
                *data = None;
            }
            _ => {}
        }
        if is_last_handle {
            texture.release(cx);
        }
    }
    true
}

pub fn load_image_from_cache(cx: &mut Cx, image_path: &Path) -> Option<Texture> {
    ensure_image_cache_inner(cx);
    match cx.get_global::<ImageCache>().map.get(image_path) {
        Some(ImageCacheEntry::Loaded(texture)) => Some(texture.clone()),
        _ => None,
    }
}

/// The cached state of an SVG file's read, if one was ever requested for `path`. Starts no
/// read and changes nothing: `None` for a path that was never requested or was evicted.
pub fn svg_file_from_cache(cx: &mut Cx, path: &Path) -> Option<SvgFile> {
    ensure_image_cache_inner(cx);
    cx.get_global::<ImageCache>().map.slot(path)?.svg.as_deref().map(svg_read_state)
}

fn svg_read_state(read: &OnceLock<SvgFile>) -> SvgFile {
    read.get().cloned().unwrap_or(SvgFile::Reading)
}

/// Reads a regular image file up to the encoded image byte limit.
pub fn read_image_file(image_path: &Path) -> Result<Vec<u8>, ImageError> {
    read_image_file_with_limit(image_path, MAX_IMAGE_DECODED_BYTES, None)
}

/// Like [`read_image_file`], but only if `path` stays inside `root` with every link below the
/// root followed. A link that leaves the root is never read; the refusal is `PathNotFound`, the
/// same as a missing file. The root is taken as given and not resolved.
pub fn read_image_file_within(root: &Path, path: &Path) -> Result<Vec<u8>, ImageError> {
    read_image_file_with_limit(path, MAX_IMAGE_DECODED_BYTES, Some(root))
}

/// `path` with every link below `root` followed, when each step stays inside `root`; the root
/// itself gives `None`. Reads only entries inside `root`, never a link's target outside it.
/// A relative link target holding a `Prefix` or `RootDir` component gives `None`: on Windows
/// `\x` and `C:x` are relative but leave the folder.
fn path_within(root: &Path, path: &Path) -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::path::Component;
    fn push_rest(todo: &mut Vec<OsString>, rest: &Path) -> Option<()> {
        let names: Vec<OsString> = rest.components().map(|c| match c {
            Component::CurDir => Some(OsString::from(".")),
            Component::ParentDir => Some(OsString::from("..")),
            Component::Normal(name) => Some(name.to_os_string()),
            Component::Prefix(_) | Component::RootDir => None,
        }).collect::<Option<_>>()?;
        todo.extend(names.into_iter().rev());
        Some(())
    }
    let mut done = root.to_path_buf();
    let mut todo = Vec::new();
    push_rest(&mut todo, path.strip_prefix(root).ok()?)?;
    let mut hops = 0;
    while let Some(name) = todo.pop() {
        if name == "." {
            continue;
        }
        if name == ".." {
            done.pop();
            if !done.starts_with(root) {
                return None;
            }
            continue;
        }
        let next = done.join(&name);
        if !std::fs::symlink_metadata(&next).ok()?.file_type().is_symlink() {
            done = next;
            continue;
        }
        hops += 1;
        if hops > 40 {
            return None;
        }
        let target = std::fs::read_link(&next).ok()?;
        if target.is_absolute() {
            let rest = target.strip_prefix(root).ok()?;
            done = root.to_path_buf();
            push_rest(&mut todo, rest)?;
        } else {
            push_rest(&mut todo, &target)?;
        }
    }
    (done != root).then_some(done)
}

fn read_image_file_with_limit(image_path: &Path, limit: usize, root: Option<&Path>) -> Result<Vec<u8>, ImageError> {
    let missing = || ImageError::PathNotFound(image_path.into());
    let resolved;
    let image_path = match root {
        Some(root) => {
            resolved = path_within(root, image_path).ok_or_else(missing)?;
            resolved.as_path()
        }
        None => image_path,
    };
    if !std::fs::metadata(image_path).map_err(|_| missing())?.is_file() {
        return Err(missing());
    }
    let file = std::fs::File::open(image_path).map_err(|_| missing())?;
    let metadata = file.metadata().map_err(|_| missing())?;
    if !metadata.is_file() {
        return Err(missing());
    }
    if metadata.len() > limit as u64 {
        return Err(ImageError::DataTooLarge {
            bytes: usize::try_from(metadata.len()).unwrap_or(usize::MAX),
            limit,
        });
    }
    let mut data = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut data).map_err(|_| missing())?;
    if data.len() > limit {
        return Err(ImageError::DataTooLarge { bytes: data.len(), limit });
    }
    Ok(data)
}

fn read_images_in_place() -> bool {
    #[cfg(target_arch = "wasm32")]
    { true }
    #[cfg(not(target_arch = "wasm32"))]
    { headless_mode_enabled() }
}

pub fn load_image_from_data_async<D>(
    cx: &mut Cx,
    image_path: &Path,
    data: Arc<D>,
) -> Result<AsyncLoadResult, ImageError>
where
    D: AsRef<[u8]> + Send + Sync + ?Sized + 'static,
{
    load_image_from_data_async_at_size(cx, image_path, data, None)
}

/// Like [`load_image_from_data_async`], but decodes the image with just enough pixels to be drawn
/// `drawn_size` pixels big (or all of them if `None`), unless it's cached or decoding with that many.
pub fn load_image_from_data_async_at_size<D>(
    cx: &mut Cx,
    image_path: &Path,
    data: Arc<D>,
    drawn_size: Option<(usize, usize)>,
) -> Result<AsyncLoadResult, ImageError>
where
    D: AsRef<[u8]> + Send + Sync + ?Sized + 'static,
{
    ensure_image_cache_inner(cx);
    cx.get_global::<ImageCache>().map.want(image_path);
    if let Some(result) = get_cached_load_result(cx, image_path, drawn_size) {
        return Ok(result);
    }
    let bytes: &[u8] = (*data).as_ref();
    // Decode it once with enough pixels for both this and the decode that's on its way.
    let pending_drawn_size = cx.get_global::<ImageCache>()
        .map
        .pending_decode(image_path)
        .and_then(|pending_decode| pending_decode.drawn_size);
    let drawn_size = match (pending_drawn_size, drawn_size) {
        (Some(pending_drawn_size), Some(drawn_size)) => Some((
            pending_drawn_size.0.max(drawn_size.0),
            pending_drawn_size.1.max(drawn_size.1),
        )),
        _ => drawn_size,
    };
    if bytes.len() > MAX_IMAGE_DECODED_BYTES {
        return Err(ImageError::DataTooLarge {
            bytes: bytes.len(),
            limit: MAX_IMAGE_DECODED_BYTES,
        });
    }

    // On wasm, decode synchronously on the UI thread since thread pools
    // are not reliably available. Also decode synchronously for HAL headless
    // logic runs so image state is ready in their first bounded turn.
    if read_images_in_place() {
        let image = decode_image_buffer(image_path, bytes, drawn_size)?;
        let texture = image.into_new_texture(cx);
        cx.get_global::<ImageCache>()
            .insert_loaded(image_path.into(), texture);
        evict_image_cache_if_oversized(cx, image_path);
        return Ok(AsyncLoadResult::Loaded);
    }

    let (w, h) = image_size_by_data(bytes, image_path)?;
    if image_decode_debug_enabled() {
        log!(
            "ImageCache: queue_decode key={} bytes={} size={}x{}",
            image_path.display(),
            bytes.len(),
            w,
            h
        );
    }
    cx.get_global::<ImageCache>().map.start_decode(image_path, PendingDecode { natural_size: (w, h), drawn_size });
    spawn_decode_job(cx, image_path.to_path_buf(), move || Ok(data), drawn_size);
    Ok(AsyncLoadResult::Loading(w, h))
}

/// Returns how loading the image at `image_path` with enough pixels to be drawn at `drawn_size`
/// (or with all of them if `None`) goes if the cache already has it or is getting it.
fn get_cached_load_result(cx: &mut Cx, image_path: &Path, drawn_size: Option<(usize, usize)>) -> Option<AsyncLoadResult> {
    let cache = cx.get_global::<ImageCache>();
    let pending_decode = cache.map.pending_decode(image_path);
    let cached_texture = match cache.map.get(image_path) {
        Some(ImageCacheEntry::Loaded(texture)) => Some(texture.clone()),
        // It's still being fetched, so it'll be decoded with all of its pixels.
        Some(ImageCacheEntry::Loading(w, h)) if pending_decode.is_none() => {
            return Some(AsyncLoadResult::Loading(*w, *h));
        }
        _ => None,
    };
    if cached_texture.is_some_and(|texture| has_enough_pixels(cx, &texture, drawn_size)) {
        return Some(AsyncLoadResult::Loaded);
    }
    // A decode with enough pixels that's on its way just needs waiting for.
    let (w, h) = pending_decode
        .filter(|pending_decode| pending_decode.is_big_enough_for(drawn_size))?
        .natural_size;
    Some(AsyncLoadResult::Loading(w, h))
}

/// Returns whether the image at `image_path` is being decoded with enough pixels
/// to be drawn `drawn_size` pixels big, or with all of them if that's `None`.
pub fn is_decoding_image(cx: &mut Cx, image_path: &Path, drawn_size: Option<(usize, usize)>) -> bool {
    cx.has_global::<ImageCache>()
        && cx.get_global::<ImageCache>().map.pending_decode(image_path)
            .is_some_and(|pending_decode| pending_decode.is_big_enough_for(drawn_size))
}

/// Reads and decodes a file on a worker. Its pending size is unknown until the
/// decode lands. Headless and wasm read and decode in place.
pub fn load_image_file_in_background(cx: &mut Cx, image_path: &Path) -> Result<AsyncLoadResult, ImageError> {
    load_image_file_in_background_root(cx, image_path, None)
}

/// Like [`load_image_file_in_background`], but the worker reads the file only if it stays inside
/// `root` with links followed ([`read_image_file_within`]). The cache key is the path as given.
pub fn load_image_file_in_background_within(cx: &mut Cx, image_path: &Path, root: &Path) -> Result<AsyncLoadResult, ImageError> {
    load_image_file_in_background_root(cx, image_path, Some(root))
}

fn load_image_file_in_background_root(cx: &mut Cx, image_path: &Path, root: Option<&Path>) -> Result<AsyncLoadResult, ImageError> {
    ensure_image_cache_inner(cx);
    cx.get_global::<ImageCache>().map.want(image_path);
    if let Some(result) = get_cached_load_result(cx, image_path, None) {
        return Ok(result);
    }
    if read_images_in_place() {
        return load_image_from_data_async(
            cx, image_path, Arc::new(read_image_file_with_limit(image_path, MAX_IMAGE_DECODED_BYTES, root)?));
    }
    cx.get_global::<ImageCache>().map.start_decode(image_path, PendingDecode { natural_size: (1, 1), drawn_size: None });
    let path = image_path.to_owned();
    let root = root.map(Path::to_owned);
    spawn_decode_job(cx, image_path.into(), move || {
        read_image_file_with_limit(&path, MAX_IMAGE_DECODED_BYTES, root.as_deref()).map(Arc::new)
    }, None);
    Ok(AsyncLoadResult::Loading(1, 1))
}

/// Shares a single SVG read per path. Its bytes or failure stay cached until eviction.
/// Headless and wasm read in place.
pub fn load_svg_file_in_background(cx: &mut Cx, path: &Path) -> SvgFile {
    load_svg_file_in_background_root(cx, path, None)
}

/// Like [`load_svg_file_in_background`], but the worker reads the file only if it stays inside
/// `root` with links followed ([`read_image_file_within`]).
pub fn load_svg_file_in_background_within(cx: &mut Cx, path: &Path, root: &Path) -> SvgFile {
    load_svg_file_in_background_root(cx, path, Some(root))
}

fn load_svg_file_in_background_root(cx: &mut Cx, path: &Path, root: Option<&Path>) -> SvgFile {
    if read_images_in_place() {
        return request_svg_file(cx, path, root, |read| read());
    }
    let pool = cx.task_pool();
    let mut closed = false;
    let state = request_svg_file(cx, path, root, |read| match pool.submit(Class::Visible, read) {
        Ok(task) => task.detach(),
        Err(_) => closed = true,
    });
    if closed {
        if let Some(read) = cx.get_global::<ImageCache>().map.slot(path).and_then(|slot| slot.svg.as_ref()) {
            let _ = read.set(SvgFile::Failed);
        }
        return SvgFile::Failed;
    }
    state
}

fn request_svg_file(cx: &mut Cx, path: &Path, root: Option<&Path>, schedule: impl FnOnce(Box<dyn FnOnce() + Send>)) -> SvgFile {
    ensure_image_cache_inner(cx);
    let (_, slot) = cx.get_global::<ImageCache>().map.intern(path);
    if let Some(read) = &slot.svg {
        return svg_read_state(read);
    }
    let read = Arc::new(OnceLock::new());
    let answer = Arc::downgrade(&read);
    slot.svg = Some(read.clone());
    let worker_path = path.to_owned();
    let worker_root = root.map(Path::to_owned);
    schedule(Box::new(move || {
        let state = match read_image_file_with_limit(&worker_path, MAX_SVG_BYTES, worker_root.as_deref()) {
            Ok(bytes) => SvgFile::Ready(Arc::new(bytes)),
            Err(_) => SvgFile::Failed,
        };
        // evicted meanwhile: nobody waits for this read, and another may be on its way
        let Some(read) = answer.upgrade() else { return };
        let _ = read.set(state);
        Cx::post_action(AsyncSvgLoad { path: worker_path });
    }));
    svg_read_state(&read)
}

pub fn load_image_file_by_path_async(
    cx: &mut Cx,
    image_path: &Path,
) -> Result<AsyncLoadResult, ImageError> {
    ensure_image_cache_inner(cx);
    cx.get_global::<ImageCache>().map.want(image_path);
    if let Some(result) = get_cached_load_result(cx, image_path, None) {
        return Ok(result);
    }
    let data = read_image_file(image_path)?;
    load_image_from_data_async(cx, image_path, Arc::new(data))
}

pub fn load_image_http_by_url_async(cx: &mut Cx, url: &str) -> Result<AsyncLoadResult, ImageError> {
    ensure_image_cache_inner(cx);
    let image_path = PathBuf::from(url);
    cx.get_global::<ImageCache>().map.want(&image_path);
    if let Some(result) = get_cached_load_result(cx, &image_path, None) {
        return Ok(result);
    }

    let request_id = LiveId::unique();
    let cache = cx.get_global::<ImageCache>();
    let key = cache.map.insert(&image_path, ImageCacheEntry::Loading(1, 1));
    if let Some(slot) = cache.map.at_mut(key) {
        slot.fetches += 1;
    }
    cache.pending_http_requests.insert(request_id, key);
    cx.http_request(
        request_id,
        HttpRequest::new(url.to_string(), HttpMethod::GET),
    );
    Ok(AsyncLoadResult::Loading(1, 1))
}

pub fn handle_image_cache_network_responses(cx: &mut Cx, e: &NetworkResponsesEvent) {
    if !cx.has_global::<ImageCache>() {
        return;
    }

    let mut decode_queue = Vec::<(Arc<Path>, Arc<Vec<u8>>)>::with_capacity(e.len());

    {
        let cache = cx.get_global::<ImageCache>();
        for response in e {
            match response {
                NetworkResponse::HttpError { request_id, error } => {
                    let Some(image_path) = cache.end_fetch(request_id) else {
                        continue;
                    };
                    error!(
                        "image http request failed for {:?}: {}",
                        image_path, error.message
                    );
                }
                NetworkResponse::HttpResponse {
                    request_id,
                    response,
                }
                | NetworkResponse::HttpStreamComplete {
                    request_id,
                    response,
                } => {
                    let Some(image_path) = cache.end_fetch(request_id) else {
                        continue;
                    };
                    if !(200..300).contains(&response.status_code) {
                        continue;
                    }
                    if let Some(body) = &response.body {
                        if body.len() > MAX_IMAGE_DECODED_BYTES {
                            error!(
                                "image http response too large for {:?}: {} bytes",
                                image_path,
                                body.len()
                            );
                            continue;
                        }
                        decode_queue.push((image_path, Arc::new(body.to_vec())));
                    }
                }
                NetworkResponse::HttpProgress { .. }
                | NetworkResponse::HttpStreamChunk { .. }
                | NetworkResponse::WsOpened { .. }
                | NetworkResponse::WsMessage { .. }
                | NetworkResponse::WsClosed { .. }
                | NetworkResponse::WsError { .. } => {}
            }
        }
    }

    for (image_path, data) in decode_queue {
        let _ = load_image_from_data_async(cx, &image_path, data);
    }
}

pub trait ImageCacheImpl {
    fn get_texture(&self, id: usize) -> &Option<Texture>;
    fn set_texture(&mut self, texture: Option<Texture>, id: usize);

    fn lazy_create_image_cache(&mut self, cx: &mut Cx) {
        ensure_image_cache(cx);
    }

    fn load_png_from_data(
        &mut self,
        cx: &mut Cx,
        data: &[u8],
        id: usize,
    ) -> Result<(), ImageError> {
        let image = ImageBuffer::from_png(data)?;
        self.set_texture(Some(image.into_new_texture(cx)), id);
        Ok(())
    }

    fn load_jpg_from_data(
        &mut self,
        cx: &mut Cx,
        data: &[u8],
        id: usize,
    ) -> Result<(), ImageError> {
        let image = ImageBuffer::from_jpg(data)?;
        self.set_texture(Some(image.into_new_texture(cx)), id);
        Ok(())
    }

    fn load_bmp_from_data(
        &mut self,
        cx: &mut Cx,
        data: &[u8],
        id: usize,
    ) -> Result<(), ImageError> {
        let image = ImageBuffer::from_bmp(data)?;
        self.set_texture(Some(image.into_new_texture(cx)), id);
        Ok(())
    }

    fn load_qoi_from_data(
        &mut self,
        cx: &mut Cx,
        data: &[u8],
        id: usize,
    ) -> Result<(), ImageError> {
        let image = ImageBuffer::from_qoi(data)?;
        self.set_texture(Some(image.into_new_texture(cx)), id);
        Ok(())
    }

    fn load_ico_from_data(
        &mut self,
        cx: &mut Cx,
        data: &[u8],
        id: usize,
    ) -> Result<(), ImageError> {
        let image = ImageBuffer::from_ico(data)?;
        self.set_texture(Some(image.into_new_texture(cx)), id);
        Ok(())
    }

    fn load_gif_from_data(
        &mut self,
        cx: &mut Cx,
        data: &[u8],
        id: usize,
    ) -> Result<(), ImageError> {
        let image = ImageBuffer::from_gif(data)?;
        self.set_texture(Some(image.into_new_texture(cx)), id);
        Ok(())
    }

    fn load_webp_from_data(
        &mut self,
        cx: &mut Cx,
        data: &[u8],
        id: usize,
    ) -> Result<(), ImageError> {
        let image = ImageBuffer::from_webp(data)?;
        self.set_texture(Some(image.into_new_texture(cx)), id);
        Ok(())
    }

    fn load_image_from_data(
        &mut self,
        cx: &mut Cx,
        data: &[u8],
        id: usize,
    ) -> Result<(), ImageError> {
        let image = decode_image_from_data(data)?;
        self.set_texture(Some(image.into_new_texture(cx)), id);
        Ok(())
    }

    fn process_async_image_load(
        &mut self,
        cx: &mut Cx,
        image_path: &Path,
        result: Result<ImageBuffer, ImageError>,
    ) -> bool {
        process_async_image_load(cx, image_path, result);
        false
    }

    fn load_image_from_cache(&mut self, cx: &mut Cx, image_path: &Path, id: usize) -> bool {
        if let Some(texture) = load_image_from_cache(cx, image_path) {
            self.set_texture(Some(texture), id);
            true
        } else {
            false
        }
    }

    fn load_image_from_data_async_impl<D>(
        &mut self,
        cx: &mut Cx,
        image_path: &Path,
        data: Arc<D>,
        id: usize,
    ) -> Result<AsyncLoadResult, ImageError>
    where
        D: AsRef<[u8]> + Send + Sync + ?Sized + 'static,
        Self: Sized,
    {
        let result = load_image_from_data_async(cx, image_path, data)?;
        if matches!(result, AsyncLoadResult::Loaded) {
            let _ = self.load_image_from_cache(cx, image_path, id);
        }
        Ok(result)
    }

    fn load_image_file_by_path_async_impl(
        &mut self,
        cx: &mut Cx,
        image_path: &Path,
        id: usize,
    ) -> Result<AsyncLoadResult, ImageError> {
        let result = load_image_file_by_path_async(cx, image_path)?;
        if matches!(result, AsyncLoadResult::Loaded) {
            let _ = self.load_image_from_cache(cx, image_path, id);
        }
        Ok(result)
    }

    fn load_image_file_in_background_impl(
        &mut self,
        cx: &mut Cx,
        image_path: &Path,
        id: usize,
    ) -> Result<AsyncLoadResult, ImageError> {
        let result = load_image_file_in_background(cx, image_path)?;
        if matches!(result, AsyncLoadResult::Loaded) {
            let _ = self.load_image_from_cache(cx, image_path, id);
        }
        Ok(result)
    }

    /// Like `load_image_file_in_background_impl`, but the file is read only inside `root`.
    fn load_image_file_in_background_within_impl(
        &mut self,
        cx: &mut Cx,
        image_path: &Path,
        root: &Path,
        id: usize,
    ) -> Result<AsyncLoadResult, ImageError> {
        let result = load_image_file_in_background_within(cx, image_path, root)?;
        if matches!(result, AsyncLoadResult::Loaded) {
            let _ = self.load_image_from_cache(cx, image_path, id);
        }
        Ok(result)
    }

    fn load_image_http_by_url_async_impl(
        &mut self,
        cx: &mut Cx,
        url: &str,
        id: usize,
    ) -> Result<AsyncLoadResult, ImageError> {
        let result = load_image_http_by_url_async(cx, url)?;
        if matches!(result, AsyncLoadResult::Loaded) {
            let image_path = PathBuf::from(url);
            let _ = self.load_image_from_cache(cx, &image_path, id);
        }
        Ok(result)
    }

    fn load_image_file_by_path_and_data(
        &mut self,
        cx: &mut Cx,
        data: &[u8],
        id: usize,
        image_path: &Path,
    ) -> Result<(), ImageError> {
        let image = decode_image_buffer(image_path, data, None)?;
        let texture = image.into_new_texture(cx);
        ensure_image_cache(cx);
        cx.get_global::<ImageCache>()
            .insert_loaded(image_path.into(), texture.clone());
        evict_image_cache_if_oversized(cx, image_path);
        self.set_texture(Some(texture), id);
        Ok(())
    }

    fn load_image_file_by_path(
        &mut self,
        cx: &mut Cx,
        image_path: &Path,
        id: usize,
    ) -> Result<(), ImageError> {
        if let Some(texture) = load_image_from_cache(cx, image_path).filter(|texture| has_enough_pixels(cx, texture, None)) {
            self.set_texture(Some(texture), id);
            return Ok(());
        }
        let data = read_image_file(image_path)?;
        self.load_image_file_by_path_and_data(cx, &data, id, image_path)
    }

    fn load_image_dep_by_path(
        &mut self,
        cx: &mut Cx,
        image_path: &str,
        id: usize,
    ) -> Result<(), ImageError> {
        let p_image_path = Path::new(image_path);
        if let Some(texture) = load_image_from_cache(cx, p_image_path).filter(|texture| has_enough_pixels(cx, texture, None)) {
            self.set_texture(Some(texture), id);
            return Ok(());
        }
        match cx.take_dependency(image_path) {
            Ok(data) => self.load_image_file_by_path_and_data(cx, &data, id, p_image_path),
            Err(_) => Err(ImageError::PathNotFound(image_path.into())),
        }
    }
}
