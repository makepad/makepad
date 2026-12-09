//! The pictures a `DisplayList` names by handle: decoded `<img>` bitmaps and `<canvas>` pixels as
//! GPU textures, and parsed SVG documents.
//!
//! Everything put here comes from a web page, so it is untrusted. Bitmaps are decoded under
//! [`IMAGE_LIMITS`]: a picture whose header asks for more is refused right after the header,
//! before any pixel buffer exists.
//!
//! Every put stamps its entry with a new generation, so a cache built from an entry (the
//! painter's SVG meshes) is keyed by `(handle, generation)` and never draws a replaced picture.
//! Generations are unique in the process: two stores swapped through one surface (two pages)
//! never look alike to such a cache, whatever handles they use.
//!
//! Decoded `<img>` pictures on the GPU are held to a byte budget: those kept with their encoded
//! bytes are evicted least recently used first and decode again when drawn; the others stay until
//! they are removed, replaced or cleared (`image_lru.rs`).
#![forbid(unsafe_code)]

#[path = "image_lru.rs"]
mod lru;
#[cfg(test)]
#[path = "image_store_tests.rs"]
mod lru_tests;

pub use lru::{decode_image_bounded, ImageMemoryStats, DEFAULT_COMPRESSED_BUDGET_BYTES, DEFAULT_IMAGE_BUDGET_BYTES};
use lru::{ImageEntry, ImageLru};

use crate::svg_tier::{classify_svg_tier, SvgRenderTier};
use crate::text_measurer::{choose_families, family_name};
use crate::wt::media::{
    FrameLease, VideoColorMatrix, VideoColorPrimaries, VideoColorRange, VideoColorSpace,
    VideoColorTransfer, VideoFrameBacking, VideoFrameSurface, VideoPixelLayout,
};
use crate::wt::{CanvasHandle, FontSpec, GpuCanvasBacking, GpuCanvasSurface, GpuSurfaceLease, ImageHandle, SvgHandle, VideoHandle};
use makepad_image_decode::{decode_with, Limits};
use makepad_svg::{parse_svg_with, SvgDocument, SvgParseOptions};
use makepad_widgets::makepad_draw::shader::draw_text::{register_font_bytes_with_variations, unregister_font};
use makepad_widgets::makepad_draw::text::font::FontId;
use makepad_widgets::makepad_platform::video_file::{
    PicturePlane, VideoColor, VideoMatrix, VideoPrimaries, VideoRange, VideoTransfer,
};
use makepad_widgets::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// What one picture from a page may decode to.
pub const IMAGE_LIMITS: Limits =
    Limits { max_dimension: 8192, max_decoded_bytes: 64 * 1024 * 1024, max_frames: 512 };

/// A decoded bitmap: `width * height` RGBA pixels, not premultiplied, rows from the top.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Decodes an encoded picture (PNG, JPEG, WebP, GIF, BMP, QOI, ICO; its format read from its
/// bytes) under [`IMAGE_LIMITS`]. An animation gives its first frame. Needs no `Cx`.
pub fn decode_image(bytes: &[u8]) -> Result<DecodedImage, String> {
    let decoded = decode_with(Path::new(""), bytes, &IMAGE_LIMITS).map_err(|err| err.to_string())?;
    let (width, height) = (decoded.width, decoded.height);
    if width == 0 || height == 0 || decoded.frames.is_empty() {
        return Err("image has no pixels".to_string());
    }
    let rgba = decoded.into_first_frame();
    check_rgba(width, height, rgba.len())?;
    Ok(DecodedImage { width: width as u32, height: height as u32, rgba })
}

/// Parses SVG text using spec-conforming SVG 2 web defaults (`<style>`, black default fill,
/// case-insensitive `<svg>` tag). Text without an `<svg` root or with neither content nor a size
/// is refused here.
pub fn parse_svg_document(svg_text: &str) -> Result<SvgDocument, String> {
    if !svg_text.as_bytes().windows(4).any(|w| w.eq_ignore_ascii_case(b"<svg")) {
        return Err("not an SVG document: no <svg> element".to_string());
    }
    let doc = parse_svg_with(svg_text, &SvgParseOptions::web())
        .map_err(|err| format!("SVG parse failed: {err}"))?;
    if doc.nodes.is_empty()
        && doc.root.is_empty()
        && doc.viewbox.is_none()
        && doc.width_len.is_none()
        && doc.height_len.is_none()
    {
        return Err("SVG document has no content and no size".to_string());
    }
    let (width, height) = doc.logical_size();
    if !(width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0) {
        return Err(format!("SVG document has an unusable size {width}x{height}"));
    }
    Ok(doc)
}

fn check_rgba(width: usize, height: usize, len: usize) -> Result<(), String> {
    let pixels = IMAGE_LIMITS.checked_pixel_count(width, height).map_err(|err| err.to_string())?;
    if len != pixels * 4 {
        return Err(format!("{len} bytes of RGBA for {width}x{height} pixels"));
    }
    Ok(())
}

/// Uploads `width * height` RGBA pixels (not premultiplied) as a new texture.
fn upload_image(cx: &mut Cx, width: u32, height: u32, rgba: &[u8]) -> Result<Texture, String> {
    check_rgba(width as usize, height as usize, rgba.len())?;
    let buffer = ImageBuffer::new(rgba, width as usize, height as usize).map_err(|err| err.to_string())?;
    Ok(buffer.into_new_texture(cx))
}

/// A bitmap on the GPU.
#[derive(Clone, Debug)]
pub struct WebTexture {
    pub texture: Texture,
    pub width: u32,
    pub height: u32,
    pub generation: u64,
    /// The rows run from the bottom (a presented WebGL/WebGPU canvas frame).
    pub flip_y: bool,
}

/// The GPU side of a 3D canvas: the shared pictures it imported, by `(handle, width, height)`,
/// and the leases of the last two frames it was shown.
#[derive(Debug, Default)]
struct GpuCanvasFrames {
    imports: Vec<(u64, u32, u32, Texture)>,
    lease: Option<GpuSurfaceLease>,
    prev_lease: Option<GpuSurfaceLease>,
}

/// A swapchain rotates a few pictures; one more covers a resize that is still settling.
const GPU_CANVAS_IMPORTS: usize = 4;

/// A parsed SVG, its classified rendering tier, and its natural size in CSS px.
#[derive(Clone, Debug)]
pub struct WebSvg {
    pub doc: Arc<SvgDocument>,
    pub tier: SvgRenderTier,
    pub width: f32,
    pub height: f32,
    pub generation: u64,
}

/// GPU texture representation of one `<video>` element's current presented frame.
#[derive(Clone, Debug)]
pub enum WebVideoTextures {
    /// Tight CPU NV12 uploaded in-place via `Texture::take_vec_u8` / `put_back_vec_u8`.
    TightNv12 { tex: Texture },
    /// Zero-copy GPU biplanar NV12/P010 (`Cx::import_picture_plane(handle, Luma|Chroma)`).
    BiplanarGpu { y: Texture, uv: Texture, full_chroma: bool },
    /// Zero-copy single external video texture (`Cx::import_picture(handle)` on Android).
    ExternalGpu { tex: Texture },
    /// RGBA fallback (`TextureFormat::VecBGRAu8_32`, reuses `DrawWebTexture`).
    Rgba { tex: Texture },
}

/// Current video frame in [`WebResourceStore`] with a 2-frame [`FrameLease`] ring
/// so an in-flight GPU command buffer reading the previous frame never races with decoder reuse.
#[derive(Clone, Debug)]
pub struct WebVideoFrame {
    pub frame_id: u64,
    pub width: u32,
    pub height: u32,
    pub color: VideoColor,
    pub textures: WebVideoTextures,
    pub lease: Option<FrameLease>,
    pub prev_lease: Option<FrameLease>,
}

fn to_video_color(c: VideoColorSpace) -> VideoColor {
    VideoColor {
        matrix: match c.matrix {
            VideoColorMatrix::Bt709 => VideoMatrix::Bt709,
            VideoColorMatrix::Bt601 => VideoMatrix::Bt601,
            VideoColorMatrix::Bt2020 => VideoMatrix::Bt2020,
        },
        range: match c.range {
            VideoColorRange::Limited => VideoRange::Limited,
            VideoColorRange::Full => VideoRange::Full,
        },
        primaries: match c.primaries {
            VideoColorPrimaries::Bt709 => VideoPrimaries::Bt709,
            VideoColorPrimaries::Smpte170m => VideoPrimaries::Smpte170m,
            VideoColorPrimaries::Bt470bg => VideoPrimaries::Bt470bg,
            VideoColorPrimaries::Bt2020 => VideoPrimaries::Bt2020,
        },
        transfer: match c.transfer {
            VideoColorTransfer::Sdr => VideoTransfer::Sdr,
            VideoColorTransfer::Pq => VideoTransfer::Pq,
            VideoColorTransfer::Hlg => VideoTransfer::Hlg,
        },
    }
}

/// The OpenType optical size axis.
const OPSZ_TAG: u32 = u32::from_be_bytes(*b"opsz");

/// A font ID no other font in the process has: web fonts are in the top half of the ID space.
fn next_web_font_id() -> FontId {
    static NEXT_WEB_FONT_ID: AtomicU64 = AtomicU64::new(1);
    FontId::from(0x8000_0000_0000_0000 | NEXT_WEB_FONT_ID.fetch_add(1, Ordering::Relaxed))
}

struct WebFontEntry {
    handle: u64,
    /// The face at its default instance.
    id: FontId,
    data: HostBuf,
    family: String,
    weight_min: u16,
    weight_max: u16,
    italic: bool,
    /// A variable-weight face (`weight_min < weight_max`) instanced at the weights asked for,
    /// keyed by `(weight, display optical size)`, registered on first use. Every instance
    /// shares `data`.
    variants: RefCell<HashMap<(u16, bool), FontId>>,
}

impl WebFontEntry {
    fn unregister_all(&self, cx: &mut Cx) {
        unregister_font(cx, self.id);
        for &variant in self.variants.borrow().values() {
            unregister_font(cx, variant);
        }
    }

    /// The face to draw `weight` with: a fixed-weight face is itself; a variable one is its
    /// instance at `weight` (clamped to its range) and the text or display optical size.
    fn resolve_id(&self, cx: &mut Cx, weight: u16, opsz_display: bool) -> FontId {
        if self.weight_min == self.weight_max {
            return self.id;
        }
        let key = (weight.clamp(self.weight_min, self.weight_max), opsz_display);
        if let Some(&id) = self.variants.borrow().get(&key) {
            return id;
        }
        let id = next_web_font_id();
        let opsz = if opsz_display { 28.0 } else { 17.0 };
        if register_font_bytes_with_variations(cx, id, self.data.clone(), Some(f32::from(key.0)), vec![(OPSZ_TAG, opsz)]) {
            self.variants.borrow_mut().insert(key, id);
            id
        } else {
            self.id
        }
    }

    fn rank(&self, weight: u16, italic: bool) -> (bool, u8, u16) {
        let w = weight.clamp(self.weight_min, self.weight_max);
        let group = if w == weight {
            0
        } else if weight < 400 {
            if w < weight { 1 } else { 2 }
        } else if weight > 500 {
            if w > weight { 1 } else { 2 }
        } else if (weight..=500).contains(&w) {
            1
        } else if w < weight {
            2
        } else {
            3
        };
        (self.italic != italic, group, w.abs_diff(weight))
    }
}

/// One page's registered fonts, GPU textures and SVG documents.
#[derive(Default)]
pub struct WebResourceStore {
    fonts: Vec<WebFontEntry>,
    fonts_generation: u64,
    clear_gen: u64,
    images: HashMap<ImageHandle, ImageEntry>,
    /// The image budgets (their defaults, not zero) and what `images` holds against them.
    lru: ImageLru,
    canvases: HashMap<CanvasHandle, WebTexture>,
    gpu_canvases: HashMap<CanvasHandle, GpuCanvasFrames>,
    videos: HashMap<VideoHandle, WebVideoFrame>,
    svgs: HashMap<SvgHandle, WebSvg>,
    /// `image` lookups that found their picture and that did not, since creation.
    image_lookups: std::cell::Cell<[u64; 2]>,
}

impl WebResourceStore {
    pub fn new() -> Self {
        Self::default()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn put_font(
        &mut self, cx: &mut Cx, handle: u64, family: &str, weight_min: u16, weight_max: u16,
        italic: bool, _unicode_ranges: Vec<(u32, u32)>, sfnt_bytes: &[u8],
    ) -> Result<(), String> {
        // The runtime uses unicode-range to fetch subsets. The shaper searches their actual cmaps.
        if weight_min > weight_max {
            return Err("invalid webfont weight range".into());
        }
        let id = next_web_font_id();
        let data = HostBuf::from_vec(sfnt_bytes.to_vec());
        if !register_font_bytes_with_variations(cx, id, data.clone(), None, Vec::new()) {
            return Err("could not register webfont".into());
        }
        let entry = WebFontEntry {
            handle, id, data, family: family_name(family).to_lowercase(), weight_min, weight_max, italic,
            variants: RefCell::new(HashMap::new()),
        };
        if let Some(old) = self.fonts.iter_mut().find(|f| f.handle == handle) {
            old.unregister_all(cx);
            *old = entry;
        } else {
            self.fonts.push(entry);
        }
        self.fonts_generation = self.next_generation();
        Ok(())
    }

    pub fn has_fonts(&self) -> bool { !self.fonts.is_empty() }

    pub fn fonts_generation(&self) -> u64 { self.fonts_generation }

    pub fn remove_font(&mut self, cx: &mut Cx, handle: u64) -> bool {
        let Some(i) = self.fonts.iter().position(|f| f.handle == handle) else { return false };
        self.fonts.remove(i).unregister_all(cx);
        self.fonts_generation = self.next_generation();
        true
    }

    /// Listed faces come first in document order. Other faces retain their relative order.
    pub fn set_font_order(&mut self, handles: &[u64]) -> bool {
        let mut positions = HashMap::with_capacity(handles.len());
        for (i, &handle) in handles.iter().enumerate() {
            positions.entry(handle).or_insert(i);
        }
        let position = |f: &WebFontEntry| positions.get(&f.handle).copied().unwrap_or(usize::MAX);
        if self.fonts.iter().map(position).is_sorted() { return false; }
        self.fonts.sort_by_key(position);
        self.fonts_generation = self.next_generation();
        true
    }

    pub(crate) fn clear_generation(&self) -> u64 { self.clear_gen }

    pub fn clear_with_cx(&mut self, cx: &mut Cx) {
        self.clear_gen = self.next_generation();
        if self.has_fonts() {
            for f in self.fonts.drain(..) {
                f.unregister_all(cx);
            }
            self.fonts_generation = self.next_generation();
        }
        self.clear();
    }

    pub fn matching_fonts(&self, spec: &FontSpec) -> Vec<FontId> {
        self.matching_names(&choose_families(&spec.families).names, spec)
    }

    pub(crate) fn matching_names(&self, names: &[String], spec: &FontSpec) -> Vec<FontId> {
        self.matching_faces(names, spec, |_, face| face.id)
    }

    /// Resolved faces and their CSS family slots. Tied subsets share a slot.
    pub(crate) fn matching_names_with_cx(&self, cx: &mut Cx, names: &[String], spec: &FontSpec) -> Vec<(usize, FontId)> {
        let opsz_display = spec.size_px.is_finite() && spec.size_px >= 20.0;
        self.matching_faces(names, spec, |slot, face| (slot, face.resolve_id(cx, spec.weight, opsz_display)))
    }

    /// The best-ranked faces of each family in `names`, latest first.
    fn matching_faces<T>(&self, names: &[String], spec: &FontSpec, mut resolve: impl FnMut(usize, &WebFontEntry) -> T) -> Vec<T> {
        let mut matched = Vec::new();
        if self.has_fonts() {
            for (slot, name) in names.iter().enumerate() {
                let trimmed = family_name(name);
                let lowered = (!trimmed.is_ascii()).then(|| trimmed.to_lowercase());
                let start = matched.len();
                let mut best = None;
                for face in self.fonts.iter().rev().filter(|f| match &lowered {
                    Some(low) => f.family == *low,
                    None => f.family.eq_ignore_ascii_case(trimmed),
                }) {
                    let rank = face.rank(spec.weight, spec.italic);
                    if best.is_none_or(|old| rank < old) {
                        matched.truncate(start);
                        best = Some(rank);
                    }
                    if best == Some(rank) {
                        matched.push(resolve(slot, face));
                    }
                }
            }
        }
        matched
    }

    fn next_generation(&mut self) -> u64 {
        static GENERATION: AtomicU64 = AtomicU64::new(1);
        GENERATION.fetch_add(1, Ordering::Relaxed)
    }

    /// Decodes `bytes` and uploads the picture as the texture of `id`, replacing an earlier one.
    /// Returns its size in pixels. On an error the earlier picture, if any, stays. The bytes are
    /// kept (up to 2 MiB) so the picture decodes again after its texture is evicted.
    pub fn put_encoded_image(&mut self, cx: &mut Cx, id: ImageHandle, bytes: &[u8]) -> Result<(u32, u32), String> {
        self.put_encoded_image_bounded(cx, id, bytes, 0)
    }

    /// Uploads pixels decoded elsewhere (`width * height` RGBA, not premultiplied) as the
    /// texture of `id`, replacing an earlier one. On an error the earlier picture stays. With no
    /// encoded bytes to decode again, the picture is never evicted: it stays on the GPU until it
    /// is removed, replaced or cleared.
    pub fn put_image_rgba(
        &mut self,
        cx: &mut Cx,
        id: ImageHandle,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), String> {
        let texture = upload_image(cx, width, height, rgba)?;
        self.store_image(id, texture, width, height, None, 0);
        Ok(())
    }

    /// Sets the pixels of a canvas: `width * height` RGBA, not premultiplied. A canvas that keeps
    /// its size keeps its texture and only uploads the new pixels. Pixels that do not match the
    /// size, or a size past [`IMAGE_LIMITS`], are logged and leave the canvas as it was.
    pub fn put_rgba(&mut self, cx: &mut Cx, id: CanvasHandle, width: u32, height: u32, rgba: &[u8]) {
        if let Err(err) = check_rgba(width as usize, height as usize, rgba.len()) {
            log!("web canvas {} refused: {err}", id.0);
            return;
        }
        let generation = self.next_generation();
        if let Some(canvas) = self.canvases.get_mut(&id) {
            if canvas.width == width && canvas.height == height {
                let mut data = Vec::new();
                canvas.texture.swap_vec_u32(cx, &mut data);
                let pixels = width as usize * height as usize;
                data.resize(pixels, 0);
                for (dst, px) in data.iter_mut().zip(rgba.chunks_exact(4)) {
                    *dst = ((px[3] as u32) << 24) | ((px[0] as u32) << 16) | ((px[1] as u32) << 8) | (px[2] as u32);
                }
                canvas.texture.put_back_vec_u32(cx, data, None);
                canvas.generation = generation;
                canvas.flip_y = false;
                return;
            }
        }
        let buffer = match ImageBuffer::new(rgba, width as usize, height as usize) {
            Ok(buffer) => buffer,
            Err(err) => {
                log!("web canvas {} refused: {err}", id.0);
                return;
            }
        };
        // A canvas is redrawn often and shown near its own size: no mip chain.
        let texture = Texture::new_with_format(
            cx,
            TextureFormat::VecBGRAu8_32 {
                width: width as usize,
                height: height as usize,
                data: Some(buffer.data),
                updated: TextureUpdated::Full,
            },
        );
        self.canvases.insert(id, WebTexture { texture, width, height, generation, flip_y: false });
    }

    /// Shows a presented WebGL/WebGPU frame as canvas `id`. A shared native frame is imported once
    /// per `(handle, size)` and drawn in place, with nothing copied; a CPU frame uploads as
    /// [`Self::put_rgba`] does. The leases of this frame and the one before it stay held (a
    /// two-frame ring), so the page's swapchain does not reuse a picture a frame may still read.
    pub fn put_canvas_gpu(&mut self, cx: &mut Cx, id: CanvasHandle, surface: GpuCanvasSurface) {
        let GpuCanvasSurface { width, height, backing, lease, .. } = surface;
        if let Err(err) = IMAGE_LIMITS.checked_pixel_count(width as usize, height as usize) {
            log!("web canvas {} refused: {err}", id.0);
            return;
        }
        match backing {
            GpuCanvasBacking::CpuRgba8 { pixels, flip_y } => {
                // An imported picture is not CPU storage: a CPU frame starts a texture of its own.
                if self.gpu_canvases.get_mut(&id).is_some_and(|frames| !std::mem::take(&mut frames.imports).is_empty()) {
                    self.canvases.remove(&id);
                }
                self.put_rgba(cx, id, width, height, &pixels);
                let Some(canvas) = self.canvases.get_mut(&id) else { return };
                canvas.flip_y = flip_y;
            }
            GpuCanvasBacking::SharedNative { handle, flip_y } => {
                let generation = self.next_generation();
                let frames = self.gpu_canvases.entry(id).or_default();
                let found = frames.imports.iter().find(|(h, w, ht, _)| (*h, *w, *ht) == (handle, width, height));
                let texture = match found {
                    Some((.., texture)) => texture.clone(),
                    None => {
                        let texture = cx.import_shared_bgra(handle, width, height);
                        if frames.imports.len() == GPU_CANVAS_IMPORTS {
                            frames.imports.remove(0);
                        }
                        frames.imports.push((handle, width, height, texture.clone()));
                        texture
                    }
                };
                self.canvases.insert(id, WebTexture { texture, width, height, generation, flip_y });
            }
        }
        let frames = self.gpu_canvases.entry(id).or_default();
        frames.prev_lease = std::mem::replace(&mut frames.lease, lease);
    }

    /// Parses `svg_text` as the document of `id`, replacing an earlier one. Returns its natural
    /// size in CSS px. On an error the earlier document, if any, stays.
    pub fn put_svg(&mut self, id: SvgHandle, svg_text: &str) -> Result<(f32, f32), String> {
        let doc = parse_svg_document(svg_text)?;
        let tier = classify_svg_tier(&doc);
        let (width, height) = doc.logical_size();
        let generation = self.next_generation();
        self.svgs.insert(id, WebSvg { doc: Arc::new(doc), tier, width, height, generation });
        Ok((width, height))
    }

    /// Uploads or imports a decoded video frame for `<video>` presentation, maintaining a 2-frame
    /// [`FrameLease`] ring (`lease` + `prev_lease`) so GPU reads never race with decoder DPB reuse.
    pub fn put_video_frame(&mut self, cx: &mut Cx, id: VideoHandle, frame: VideoFrameSurface) {
        if frame.width == 0 || frame.height == 0
            || frame.width as usize > IMAGE_LIMITS.max_dimension
            || frame.height as usize > IMAGE_LIMITS.max_dimension
        {
            return;
        }
        if self.videos.get(&id).is_some_and(|cur| cur.frame_id == frame.frame_id) {
            return;
        }
        let color = to_video_color(frame.color);
        let (w, h) = (frame.width, frame.height);
        // Fast path: in-place upload into an existing CPU texture of identical dimensions.
        match (&frame.backing, frame.layout) {
            (VideoFrameBacking::CpuBytes(bytes), VideoPixelLayout::CpuNv12) => {
                let expected = w as usize * Texture::nv12_rows(h) as usize;
                if bytes.len() < expected { return; }
                if let Some(cur) = self.videos.get_mut(&id) {
                    if cur.width == w && cur.height == h {
                        if let WebVideoTextures::TightNv12 { tex } = &cur.textures {
                            let mut data = tex.take_vec_u8(cx);
                            data.clear();
                            data.extend_from_slice(&bytes[..expected]);
                            tex.put_back_vec_u8(cx, data, None);
                            cur.frame_id = frame.frame_id;
                            cur.color = color;
                            cur.prev_lease = cur.lease.take();
                            cur.lease = frame.lease;
                            return;
                        }
                    }
                }
                let prev_lease = self.videos.remove(&id).and_then(|old| old.lease);
                let tex = Texture::new_nv12(cx, w, h, bytes[..expected].to_vec());
                self.videos.insert(id, WebVideoFrame {
                    frame_id: frame.frame_id, width: w, height: h, color,
                    textures: WebVideoTextures::TightNv12 { tex }, lease: frame.lease, prev_lease,
                });
                return;
            }
            (VideoFrameBacking::CpuBytes(bytes), VideoPixelLayout::CpuRgba8) => {
                if check_rgba(w as usize, h as usize, bytes.len()).is_err() { return; }
                if let Some(cur) = self.videos.get_mut(&id) {
                    if cur.width == w && cur.height == h {
                        if let WebVideoTextures::Rgba { tex } = &cur.textures {
                            let mut data = Vec::new();
                            tex.swap_vec_u32(cx, &mut data);
                            data.resize(w as usize * h as usize, 0);
                            for (dst, px) in data.iter_mut().zip(bytes.chunks_exact(4)) {
                                *dst = ((px[3] as u32) << 24) | ((px[0] as u32) << 16) | ((px[1] as u32) << 8) | (px[2] as u32);
                            }
                            tex.put_back_vec_u32(cx, data, None);
                            cur.frame_id = frame.frame_id;
                            cur.color = color;
                            cur.prev_lease = cur.lease.take();
                            cur.lease = frame.lease;
                            return;
                        }
                    }
                }
                let Ok(buffer) = ImageBuffer::new(bytes, w as usize, h as usize) else { return };
                let prev_lease = self.videos.remove(&id).and_then(|old| old.lease);
                let tex = Texture::new_with_format(cx, TextureFormat::VecBGRAu8_32 {
                    width: w as usize, height: h as usize, data: Some(buffer.data), updated: TextureUpdated::Full,
                });
                self.videos.insert(id, WebVideoFrame {
                    frame_id: frame.frame_id, width: w, height: h, color,
                    textures: WebVideoTextures::Rgba { tex }, lease: frame.lease, prev_lease,
                });
                return;
            }
            (VideoFrameBacking::GpuHandle { handle, full_chroma, .. }, VideoPixelLayout::GpuBiplanarNv12 | VideoPixelLayout::GpuBiplanarP010) => {
                let prev_lease = self.videos.remove(&id).and_then(|old| old.lease);
                let y = cx.import_picture_plane(*handle, PicturePlane::Luma);
                let uv = cx.import_picture_plane(*handle, PicturePlane::Chroma);
                self.videos.insert(id, WebVideoFrame {
                    frame_id: frame.frame_id, width: w, height: h, color,
                    textures: WebVideoTextures::BiplanarGpu { y, uv, full_chroma: *full_chroma },
                    lease: frame.lease, prev_lease,
                });
                return;
            }
            (VideoFrameBacking::GpuHandle { handle, .. }, VideoPixelLayout::GpuExternalVideo) => {
                let prev_lease = self.videos.remove(&id).and_then(|old| old.lease);
                let tex = cx.import_picture(*handle);
                self.videos.insert(id, WebVideoFrame {
                    frame_id: frame.frame_id, width: w, height: h, color,
                    textures: WebVideoTextures::ExternalGpu { tex }, lease: frame.lease, prev_lease,
                });
                return;
            }
            _ => {}
        }
        if let Some((rw, rh, rgba)) = frame.lease.as_ref().and_then(|l| l.read_rgba8()) {
            if check_rgba(rw as usize, rh as usize, rgba.len()).is_ok() {
                if let Ok(buffer) = ImageBuffer::new(&rgba, rw as usize, rh as usize) {
                    let prev_lease = self.videos.remove(&id).and_then(|old| old.lease);
                    let tex = Texture::new_with_format(cx, TextureFormat::VecBGRAu8_32 {
                        width: rw as usize, height: rh as usize, data: Some(buffer.data), updated: TextureUpdated::Full,
                    });
                    self.videos.insert(id, WebVideoFrame {
                        frame_id: frame.frame_id, width: rw, height: rh, color,
                        textures: WebVideoTextures::Rgba { tex }, lease: frame.lease, prev_lease,
                    });
                }
            }
        }
    }

    pub fn remove_video(&mut self, id: VideoHandle) {
        self.videos.remove(&id);
    }

    pub fn remove_image(&mut self, id: ImageHandle) {
        self.forget_image(id);
    }

    pub fn remove_canvas(&mut self, id: CanvasHandle) {
        self.canvases.remove(&id);
        self.gpu_canvases.remove(&id);
    }

    pub fn remove_svg(&mut self, id: SvgHandle) {
        self.svgs.remove(&id);
    }

    /// Drops every picture, as when a page is closed or navigated away from.
    pub fn clear(&mut self) {
        self.images.clear();
        self.lru.released_all();
        self.canvases.clear();
        self.gpu_canvases.clear();
        self.videos.clear();
        self.svgs.clear();
    }

    /// The texture of `id` if it is on the GPU, marked as just used. An evicted picture gives
    /// `None` here; [`Self::ensure_image`] decodes it again.
    pub fn image(&self, id: ImageHandle) -> Option<&WebTexture> {
        let found = self.images.get(&id).and_then(|entry| {
            let texture = entry.texture()?;
            self.lru.touch(entry);
            Some(texture)
        });
        let mut lookups = self.image_lookups.get();
        lookups[usize::from(found.is_none())] += 1;
        self.image_lookups.set(lookups);
        found
    }

    /// Decoded-image lookups since creation (or the last [`Self::shed_background_memory`]): a
    /// hit drew a stored picture, a miss asked for one the store does not hold on the GPU (not
    /// arrived, failed, removed or evicted). `entries` is the pictures on the GPU.
    pub fn image_cache_counter(&self) -> crate::perf_stats::CacheHitCounter {
        let [hits, misses] = self.image_lookups.get();
        crate::perf_stats::CacheHitCounter { hits, misses, entries: self.lru.resident_textures as u32 }
    }

    /// The `@font-face` faces the store holds.
    pub fn web_font_count(&self) -> usize {
        self.fonts.len()
    }

    pub fn canvas(&self, id: CanvasHandle) -> Option<&WebTexture> {
        self.canvases.get(&id)
    }

    /// The lease of the 3D canvas frame `id` shows now, if it is one.
    pub fn canvas_lease(&self, id: CanvasHandle) -> Option<&GpuSurfaceLease> {
        self.gpu_canvases.get(&id).and_then(|frames| frames.lease.as_ref())
    }

    pub fn video(&self, id: VideoHandle) -> Option<&WebVideoFrame> {
        self.videos.get(&id)
    }

    pub fn svg(&self, id: SvgHandle) -> Option<&WebSvg> {
        self.svgs.get(&id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn font_order_breaks_ties_and_only_stamps_changes() {
        let mut store = WebResourceStore::new();
        for handle in [1u64, 2, 3, 4] {
            store.fonts.push(WebFontEntry {
                handle, id: handle.into(), family: if handle <= 2 { "shared" } else { "other" }.into(),
                weight_min: 400, weight_max: 400, italic: false,
                data: HostBuf::from_vec(Vec::new()),
                variants: RefCell::new(HashMap::new()),
            });
        }
        let spec = FontSpec { families: vec!["shared".into()], ..Default::default() };
        assert_eq!(store.matching_fonts(&spec), [2u64.into(), 1u64.into()]);
        let before = store.fonts_generation();
        assert!(store.set_font_order(&[2, 99, 1, 2]));
        assert_eq!(store.matching_fonts(&spec), [1u64.into(), 2u64.into()]);
        assert_eq!(store.fonts.iter().map(|f| f.handle).collect::<Vec<_>>(), [2, 1, 3, 4]);
        let after = store.fonts_generation();
        assert_ne!(before, after);
        assert!(!store.set_font_order(&[99, 2, 2, 1]));
        assert_eq!(store.fonts_generation(), after);
    }

    #[test]
    fn two_stores_never_stamp_alike() {
        let svg = "<svg width='2' height='2'><rect width='2' height='2'/></svg>";
        let (mut a, mut b) = (WebResourceStore::new(), WebResourceStore::new());
        a.put_svg(SvgHandle(1), svg).expect("a valid document");
        b.put_svg(SvgHandle(1), svg).expect("a valid document");
        let stamp = |store: &WebResourceStore| store.svg(SvgHandle(1)).map(|entry| entry.generation);
        assert_ne!(stamp(&a), stamp(&b), "a cache keyed by handle and generation would draw one page's picture on the other");
    }
}
