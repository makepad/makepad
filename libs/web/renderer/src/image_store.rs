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
//! Decoded `<img>` pictures on the GPU are held to a byte budget: the least recently used leave
//! the GPU for their encoded bytes, and a worker decodes them again when a paint asks. No picture
//! decodes on the thread that paints (`image_lru.rs`).
//!
//! A `<video>` picture shown from GPU memory is imported for as long as the page shows it and
//! goes back to its decoder once the GPU completed every frame that could read it
//! through the document's [`SurfaceTable`].
//!
//! `@font-face` files are registered once per `Cx` by content: stores (tabs) that load the same
//! bytes share one face, and the last one to let go unregisters it (`font_dedup.rs`).
#![forbid(unsafe_code)]

#[path = "font_dedup.rs"]
pub(crate) mod font_dedup;
#[path = "image_lru.rs"]
mod lru;
#[cfg(test)]
#[path = "image_store_tests.rs"]
mod lru_tests;

pub use lru::{
    decode_image_bounded, ImageMemoryStats, ImageWorkStats, DEFAULT_COMPRESSED_BUDGET_BYTES, DEFAULT_IMAGE_BUDGET_BYTES,
    DEFAULT_IMAGE_UPLOAD_BYTES,
};
use font_dedup::{acquire_font, flush_unregisters, release_font, FontLease};
use lru::{ImageEntry, ImageLru, ImageWork};

use crate::svg_tier::{classify_svg_tier, SvgRenderTier};
use crate::text_measurer::{choose_families, family_name};
use crate::wt::media::{
    FrameLease, VideoColorMatrix, VideoColorPrimaries, VideoColorRange, VideoColorSpace,
    VideoColorTransfer, VideoFrameBacking, VideoFrameSurface, VideoOrientation, VideoPixelLayout, VideoRotation,
};
use crate::affine::Affine;
use crate::wt::{CanvasHandle, FontSpec, GpuCanvasBacking, GpuCanvasSurface, GpuSurfaceLease, ImageHandle, Rect, SvgHandle, VideoHandle};
use makepad_image_decode::Limits;
use makepad_svg::{parse_svg_with, SvgDocument, SvgParseOptions};
use makepad_widgets::makepad_draw::text::font::FontId;
use crate::surface_table::{FrameSerials, Owned, RetirementStats, SurfaceCounters, SurfacePicture, SurfaceRetirement, SurfaceTable, SurfaceTableStats};
use crate::wt::ExternalSurfaceId;
use makepad_widgets::makepad_platform::video_file::{
    PicturePlane, VideoColor, VideoMatrix, VideoPrimaries, VideoRange, VideoTransfer,
};
use makepad_widgets::*;
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// What one picture from a page may decode to.
pub const IMAGE_LIMITS: Limits = Limits::WEB;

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
    decode_image_bounded(bytes, 0)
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
        && doc.defs.is_empty()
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

/// An upload that replaces every pixel of an existing CPU texture or creates
/// a new one. Video and canvas frames display near their own size, without mips.
fn upload_rgba(cx: &mut Cx, width: u32, height: u32, rgba: &[u8], reuse: Option<&Texture>) -> Result<Texture, String> {
    check_rgba(width as usize, height as usize, rgba.len())?;
    if let Some(texture) = reuse {
        let mut data = Vec::new();
        texture.swap_vec_u32(cx, &mut data);
        data.resize(width as usize * height as usize, 0);
        for (dst, px) in data.iter_mut().zip(rgba.chunks_exact(4)) {
            *dst = u32::from_be_bytes([px[3], px[0], px[1], px[2]]);
        }
        texture.put_back_vec_u32(cx, data, None);
        return Ok(texture.clone());
    }
    let buffer = ImageBuffer::new(rgba, width as usize, height as usize).map_err(|err| err.to_string())?;
    Ok(Texture::new_with_format(cx, TextureFormat::VecBGRAu8_32 {
        width: width as usize, height: height as usize, data: Some(buffer.data), updated: TextureUpdated::Full,
    }))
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

/// The latest unimported frame can replace its predecessor without any GPU
/// commands. Only an actual draw uploads its pixels or imports its slot.
enum CanvasSource {
    Uploaded(WebTexture),
    Pixels { width: u32, height: u32, rgba: Vec<u8> },
    Shared(GpuCanvasSurface),
}

/// An imported 3D canvas picture or a CPU fallback upload. The slot is
/// protected by its broker reader until the last recorded draw has completed.
#[derive(Clone, Debug)]
pub struct WebCanvasFrame {
    pub(crate) image: WebTexture,
    pub(crate) lease: Option<GpuSurfaceLease>,
    pub(crate) import: Option<Weak<Texture>>,
}

/// Native handles can be recycled. A cache entry belongs to a particular
/// allocation of the authenticated swapchain slot, across its frame numbers.
#[derive(Clone, Copy, PartialEq, Eq)]
struct CanvasImport {
    handle: u64,
    size: (u32, u32),
    slot: crate::wt::SurfaceSlotId,
    context: u64,
    process: u64,
    backing: u64,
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
    /// An offscreen frame has no GPU upload or imported texture yet. Keep only the
    /// producer's current backing until a visible draw first asks for it.
    Deferred { backing: VideoFrameBacking },
    /// Tight CPU NV12 uploaded in-place via `Texture::take_vec_u8` / `put_back_vec_u8`.
    TightNv12 { tex: Texture },
    /// Zero-copy GPU biplanar NV12/P010 (`Cx::import_picture_plane(handle, Luma|Chroma)`).
    BiplanarGpu { y: Texture, uv: Texture, full_chroma: bool },
    /// Zero-copy single external video texture (`Cx::import_picture(handle)` on Android).
    ExternalGpu { tex: Texture },
    /// RGBA fallback (`TextureFormat::VecBGRAu8_32`, reuses `DrawWebTexture`).
    Rgba { tex: Texture },
}

fn video_textures(cx: &mut Cx, w: u32, h: u32, layout: VideoPixelLayout, backing: &VideoFrameBacking,
    lease: Option<&FrameLease>, shown: Option<&WebVideoTextures>, counters: &SurfaceCounters) -> Option<(WebVideoTextures, (u32, u32))> {
    Some(match (backing, layout) {
        (VideoFrameBacking::CpuBytes(bytes), VideoPixelLayout::CpuNv12) => {
            let expected = w as usize * Texture::nv12_rows(h) as usize;
            if bytes.len() < expected { return None; }
            let tex = if let Some(WebVideoTextures::TightNv12 { tex }) = shown {
                let mut data = tex.take_vec_u8(cx);
                data.clear();
                data.extend_from_slice(&bytes[..expected]);
                tex.put_back_vec_u8(cx, data, None);
                tex.clone()
            } else {
                Texture::new_nv12(cx, w, h, bytes[..expected].to_vec())
            };
            (WebVideoTextures::TightNv12 { tex }, (w, h))
        }
        (VideoFrameBacking::CpuBytes(bytes), VideoPixelLayout::CpuRgba8) => {
            let reuse = match shown { Some(WebVideoTextures::Rgba { tex }) => Some(tex), _ => None };
            let Ok(tex) = upload_rgba(cx, w, h, bytes, reuse) else { return None };
            (WebVideoTextures::Rgba { tex }, (w, h))
        }
        (VideoFrameBacking::GpuHandle { handle, full_chroma, .. }, VideoPixelLayout::GpuBiplanarNv12 | VideoPixelLayout::GpuBiplanarP010) => {
            let y = cx.import_picture_plane(*handle, PicturePlane::Luma);
            let uv = cx.import_picture_plane(*handle, PicturePlane::Chroma);
            (WebVideoTextures::BiplanarGpu { y, uv, full_chroma: *full_chroma }, (w, h))
        }
        (VideoFrameBacking::GpuHandle { handle, .. }, VideoPixelLayout::GpuExternalVideo) => {
            let tex = cx.import_picture(*handle);
            (WebVideoTextures::ExternalGpu { tex }, (w, h))
        }
        _ => {
            let lease = lease?;
            counters.request_readback();
            let (rw, rh, rgba) = lease.read_rgba8()?;
            let Ok(tex) = upload_rgba(cx, rw, rh, &rgba, None) else { return None };
            (WebVideoTextures::Rgba { tex }, (rw, rh))
        }
    })
}

/// The picture a `<video>` shows now. Its [`FrameLease`] stays in the surface ring until
/// the GPU has completed the submitted frames that can still sample the picture.
#[derive(Clone, Debug)]
pub struct WebVideoFrame {
    pub frame_id: u64,
    /// The size of the stored pixels, which `orientation` turns when they are shown.
    pub width: u32,
    pub height: u32,
    pub orientation: VideoOrientation,
    pub color: VideoColor,
    pub layout: VideoPixelLayout,
    pub textures: WebVideoTextures,
    pub lease: Option<FrameLease>,
}

/// Where to draw a picture's stored pixels so that, turned by `orientation`, they fill `rect`
/// under `xf`: the transform to draw under, and the rect of the unturned picture in it.
pub(crate) fn oriented_placement(orientation: VideoOrientation, xf: Affine, rect: Rect) -> (Affine, Rect) {
    if orientation == VideoOrientation::default() {
        return (xf, rect);
    }
    let (w, h) = (rect.width, rect.height);
    // Where the stored picture's axes and origin land within `rect`.
    let (turn, stored_w, stored_h) = match orientation.rotation {
        VideoRotation::Deg0 => (Affine::IDENTITY, w, h),
        VideoRotation::Deg90 => (Affine { a: 0.0, b: 1.0, c: -1.0, d: 0.0, tx: w, ty: 0.0 }, h, w),
        VideoRotation::Deg180 => (Affine { a: -1.0, b: 0.0, c: 0.0, d: -1.0, tx: w, ty: h }, w, h),
        VideoRotation::Deg270 => (Affine { a: 0.0, b: -1.0, c: 1.0, d: 0.0, tx: 0.0, ty: h }, h, w),
    };
    let mirror = if orientation.mirrored { Affine { a: -1.0, tx: stored_w, ..Affine::IDENTITY } } else { Affine::IDENTITY };
    let place = Affine::translation(rect.x, rect.y).then_inner(&turn).then_inner(&mirror);
    (xf.then_inner(&place), Rect::new(0.0, 0.0, stored_w, stored_h))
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

struct WebFontEntry {
    handle: u64,
    /// The registered face of the file: its default instance, and for a variable-weight face
    /// (`weight_min < weight_max`) its instances at the weights asked for, shared with every
    /// store that loaded the same bytes.
    lease: FontLease,
    family: String,
    weight_min: u16,
    weight_max: u16,
    italic: bool,
}

impl WebFontEntry {
    /// The face to draw `weight` with: a fixed-weight face is itself; a variable one is its
    /// instance at `weight` (clamped to its range) and the text or display optical size.
    fn resolve_id(&self, cx: &mut Cx, weight: u16, opsz_display: bool) -> FontId {
        if self.weight_min == self.weight_max {
            return self.lease.id();
        }
        self.lease.resolve_variant_id(cx, weight.clamp(self.weight_min, self.weight_max), opsz_display)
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
    /// Last change to a font, image or SVG. Live pictures bind independently.
    pub(crate) picture_gen: u64,
    images: HashMap<ImageHandle, ImageEntry>,
    playing: HashMap<ImageHandle, lru::Playback>,
    /// The image budgets (their defaults, not zero) and what `images` holds against them.
    lru: ImageLru,
    /// The decodes and encodes of `images` on workers.
    work: ImageWork,
    surfaces: HashMap<crate::wt::SurfaceId, crate::embedded_surface::EmbeddedSurface>,
    canvases: HashMap<CanvasHandle, CanvasSource>,
    imports: HashMap<CanvasHandle, Vec<(CanvasImport, Rc<Texture>)>>,
    pending_canvases: Option<Box<HashMap<CanvasHandle, GpuCanvasSurface>>>,
    pictures: Option<Box<SurfaceTable<SurfacePicture, Owned>>>,
    svgs: HashMap<SvgHandle, WebSvg>,
    /// `image` lookups that found their picture and that did not, since creation.
    image_lookups: std::cell::Cell<[u64; 2]>,
    /// Pictures uploaded from a worker's decode.
    image_restorations: u64,
    initial_ui_decodes: u64,
    /// Saved `image_budget_bytes` during an active paint frame to prevent intra-frame thrashing.
    saved_frame_budget: Option<usize>,
    frame_depth: u32,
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
        // The new lease is taken before the old one goes: the same bytes keep their face.
        let lease = acquire_font(cx, sfnt_bytes).ok_or("could not register webfont")?;
        let entry = WebFontEntry { handle, lease, family: family_name(family).to_lowercase(), weight_min, weight_max, italic };
        if let Some(old) = self.fonts.iter_mut().find(|f| f.handle == handle) {
            release_font(cx, std::mem::replace(old, entry).lease);
        } else {
            self.fonts.push(entry);
        }
        self.fonts_generation = self.next_generation();
        Ok(())
    }

    pub fn has_fonts(&self) -> bool { !self.fonts.is_empty() }

    pub fn fonts_generation(&self) -> u64 { self.fonts_generation }

    /// Also unregisters the faces other stores dropped without giving them back here.
    pub fn remove_font(&mut self, cx: &mut Cx, handle: u64) -> bool {
        let Some(i) = self.fonts.iter().position(|f| f.handle == handle) else { flush_unregisters(cx); return false };
        release_font(cx, self.fonts.remove(i).lease);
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

    /// Gives every font lease back, unregistering the faces no other store holds (also those
    /// of stores dropped without this), and clears the rest.
    pub fn clear_with_cx(&mut self, cx: &mut Cx) {
        self.clear_gen = self.next_generation();
        if self.has_fonts() {
            self.fonts.clear();
            self.fonts_generation = self.next_generation();
        }
        flush_unregisters(cx);
        self.clear();
    }

    pub fn matching_fonts(&self, spec: &FontSpec) -> Vec<FontId> {
        self.matching_names(&choose_families(&spec.families[..]).names, spec)
    }

    pub(crate) fn matching_names(&self, names: &[String], spec: &FontSpec) -> Vec<FontId> {
        self.matching_faces(names, spec, |_, face| face.lease.id())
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

    fn fresh_generation() -> u64 {
        static GENERATION: AtomicU64 = AtomicU64::new(1);
        GENERATION.fetch_add(1, Ordering::Relaxed)
    }

    fn next_generation(&mut self) -> u64 {
        self.picture_gen = Self::fresh_generation();
        self.picture_gen
    }

    /// Decodes `bytes` and uploads the picture as the texture of `id`, replacing an earlier one.
    /// Returns its size in pixels. On an error the earlier picture, if any, stays. The bytes are
    /// kept within the compressed budget so the picture decodes again after its texture is evicted.
    /// Decodes on the calling thread ([`Self::put_encoded_image_bounded`]).
    pub fn put_encoded_image(&mut self, cx: &mut Cx, id: ImageHandle, bytes: &[u8]) -> Result<(u32, u32), String> {
        self.put_encoded_image_bounded(cx, id, bytes, 0)
    }

    /// Uploads pixels decoded elsewhere (`width * height` RGBA, not premultiplied) as the
    /// texture of `id`, replacing an earlier one. On an error the earlier picture stays. With no
    /// encoded bytes to decode again the picture stays on the GPU; once the store is over its
    /// image budget a worker encodes its pixels, and it can be evicted like the others.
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
        let reuse = match self.canvases.get(&id) {
            Some(CanvasSource::Uploaded(c)) if (c.width, c.height) == (width, height) => Some(&c.texture),
            _ => None,
        };
        let texture = match upload_rgba(cx, width, height, rgba, reuse) {
            Ok(texture) => texture,
            Err(err) => { log!("web canvas {} refused: {err}", id.0); return; }
        };
        if reuse.is_none() || self.pending_canvases.is_some() { self.clear_gpu_canvas(id); }
        let image = WebTexture { texture, width, height, generation: Self::fresh_generation(), flip_y: false };
        self.canvases.insert(id, CanvasSource::Uploaded(image));
    }

    /// Supersede an offscreen canvas without converting its pixels.
    pub fn defer_canvas_rgba(&mut self, id: CanvasHandle, width: u32, height: u32, rgba: Vec<u8>) {
        if let Err(err) = check_rgba(width as usize, height as usize, rgba.len()) {
            log!("web canvas {} refused: {err}", id.0);
            return;
        }
        self.clear_gpu_canvas(id);
        self.canvases.insert(id, CanvasSource::Pixels { width, height, rgba });
    }

    /// Hold only the producer's latest offering until its first visible draw.
    pub fn defer_canvas_gpu(&mut self, id: CanvasHandle, frame: GpuCanvasSurface) {
        let (w, h) = (frame.width as usize, frame.height as usize);
        let valid = match &frame.backing {
            GpuCanvasBacking::CpuRgba8 { pixels, .. } => check_rgba(w, h, pixels.len()),
            GpuCanvasBacking::SharedNative { .. } => IMAGE_LIMITS.checked_pixel_count(w, h).map(|_| ()).map_err(|e| e.to_string()),
        };
        if let Err(err) = valid {
            log!("web canvas {} refused: {err}", id.0);
            return;
        }
        self.clear_gpu_canvas(id);
        self.canvases.insert(id, CanvasSource::Shared(frame));
    }

    /// Reuse native imports only while their allocation still matches and the
    /// previous reader is gone. An unleased handle has no reliable identity.
    fn import_canvas(&mut self, cx: &mut Cx, id: CanvasHandle, handle: u64, size: (u32, u32),
        lease: Option<&GpuSurfaceLease>) -> (Texture, Weak<Texture>) {
        let Some(token) = lease.map(GpuSurfaceLease::token) else {
            self.imports.remove(&id);
            return (cx.import_shared_bgra(handle, size.0, size.1), Weak::new());
        };
        let key = CanvasImport { handle, size, slot: token.slot, context: token.context_id,
            process: token.process_incarnation, backing: token.backing_alloc };
        let imports = self.imports.entry(id).or_default();
        if let Some((_, texture)) = imports.iter().find(|(k, t)| *k == key && t.readers() == 1) {
            return (texture.as_ref().clone(), Rc::downgrade(texture));
        }
        // A replaced swapchain cannot offer its old allocations again.
        imports.retain(|(old, _)| old.slot.surface_id == key.slot.surface_id
            && old.slot.surface_incarnation == key.slot.surface_incarnation
            && old.slot.slot_index != key.slot.slot_index && old.context == key.context
            && old.process == key.process && old.size == key.size);
        let texture = Rc::new(cx.import_shared_bgra(handle, size.0, size.1));
        if imports.len() == GPU_CANVAS_IMPORTS { imports.remove(0); }
        let picture = (texture.as_ref().clone(), Rc::downgrade(&texture));
        imports.push((key, texture));
        picture
    }

    /// Shared native frames are sampled in place. If the consumer is behind,
    /// keep the latest offering for the next display beat without waiting.
    pub fn put_canvas_gpu(&mut self, cx: &mut Cx, id: CanvasHandle, surface: GpuCanvasSurface) -> bool {
        if let Err(err) = IMAGE_LIMITS.checked_pixel_count(surface.width as usize, surface.height as usize) {
            log!("web canvas {} refused: {err}", id.0);
            return false;
        }
        let key = ExternalSurfaceId::Canvas(id);
        if self.pictures.as_mut().is_some_and(|table| !table.admits(cx, key)) {
            self.pending_canvases.get_or_insert_with(Default::default).insert(id, surface);
            return false;
        }
        let GpuCanvasSurface { width, height, backing, lease, .. } = surface;
        let (texture, flip_y, import) = match backing {
            GpuCanvasBacking::CpuRgba8 { pixels, flip_y } => {
                let reuse = self.gpu_canvas(id).filter(|f| f.import.is_none()
                    && (f.image.width, f.image.height) == (width, height)).map(|f| &f.image.texture);
                let texture = match upload_rgba(cx, width, height, &pixels, reuse) {
                    Ok(texture) => texture,
                    Err(err) => { log!("web canvas {} refused: {err}", id.0); return false; }
                };
                self.imports.remove(&id);
                (texture, flip_y, None)
            }
            GpuCanvasBacking::SharedNative { handle, flip_y } => {
                let (texture, import) = self.import_canvas(cx, id, handle, (width, height), lease.as_ref());
                (texture, flip_y, Some(import))
            }
        };
        if let Some(pending) = &mut self.pending_canvases { pending.remove(&id); }
        self.canvases.remove(&id);
        let image = WebTexture { texture, width, height, generation: Self::fresh_generation(), flip_y };
        let table = self.pictures.get_or_insert_with(|| Box::new(SurfaceTable::for_document(cx.global())));
        table.put(key, SurfacePicture::Canvas(WebCanvasFrame { image, lease, import }));
        true
    }

    pub fn retry_canvas_frames(&mut self, cx: &mut Cx) -> Vec<CanvasHandle> {
        let Some(mut pending) = self.pending_canvases.take() else { return Vec::new() };
        let mut changed = Vec::new();
        let ready = pending.extract_if(|&id, _| self.pictures.as_mut()
            .is_none_or(|table| table.admits(cx, ExternalSurfaceId::Canvas(id))));
        for (id, frame) in ready.collect::<Vec<_>>() {
            if self.put_canvas_gpu(cx, id, frame) { changed.push(id); }
        }
        if !pending.is_empty() { self.pending_canvases = Some(pending); }
        changed
    }

    fn clear_gpu_canvas(&mut self, id: CanvasHandle) {
        if let Some(pending) = &mut self.pending_canvases { pending.remove(&id); }
        self.imports.remove(&id);
        if let Some(table) = self.pictures.as_mut() { table.hide(ExternalSurfaceId::Canvas(id)); }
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

    /// A due picture stays with its source while earlier GPU reads are outstanding.
    pub fn video_admits(&mut self, cx: &mut Cx, id: VideoHandle) -> bool {
        self.pictures.as_mut().is_none_or(|table| table.admits(cx, ExternalSurfaceId::Video(id)))
    }

    /// Retire the pictures of every document, including those since closed. The submitted
    /// serial is sampled after the last recording stopped naming a picture, never at draw time.
    pub fn poll_surface_retirement(cx: &mut Cx) -> usize {
        let Some(queue) = cx.get_global_ref::<SurfaceRetirement<SurfacePicture>>() else { return 0 };
        if queue.waiting() == 0 { return 0; }
        queue.clone().poll(FrameSerials::of(cx))
    }

    pub fn surface_retirement_stats(cx: &Cx) -> RetirementStats {
        cx.get_global_ref::<SurfaceRetirement<SurfacePicture>>().map_or_else(RetirementStats::default, SurfaceRetirement::stats)
    }

    pub fn surface_table_stats(&self) -> SurfaceTableStats {
        self.pictures.as_deref().map_or_else(SurfaceTableStats::default, SurfaceTable::stats)
    }

    /// Shows a decoded video frame as the picture of `<video>` `id`: CPU pixels are copied into a
    /// texture of the store's (the same one while the size stays), GPU memory is imported for
    /// this picture alone. The picture shown before, with its [`FrameLease`], goes back to its
    /// decoder at once when no draw sampled it, and otherwise once the GPU completed every
    /// frame that could read it. A stream whose GPU has fallen behind keeps the picture it
    /// shows and takes no new one, which stays its decoder's.
    pub fn put_video_frame(&mut self, cx: &mut Cx, id: VideoHandle, frame: VideoFrameSurface) -> bool {
        self.accept_video_frame(cx, id, frame, false)
    }

    /// Keep a producer's latest frame without issuing GPU commands for hidden ink.
    pub fn defer_video_frame(&mut self, cx: &mut Cx, id: VideoHandle, frame: VideoFrameSurface) -> bool {
        self.accept_video_frame(cx, id, frame, true)
    }

    fn accept_video_frame(&mut self, cx: &mut Cx, id: VideoHandle, frame: VideoFrameSurface, defer: bool) -> bool {
        let key = ExternalSurfaceId::Video(id);
        let table = self.pictures.get_or_insert_with(|| Box::new(SurfaceTable::for_document(cx.global())));
        let (w, h) = (frame.width, frame.height);
        if w == 0 || h == 0 || w as usize > IMAGE_LIMITS.max_dimension || h as usize > IMAGE_LIMITS.max_dimension {
            table.counters().reject_video();
            log!("web video {} rejected an invalid {w}x{h} picture", id.0);
            return false;
        }
        if matches!(table.shown(key), Some(SurfacePicture::Video(cur)) if cur.frame_id == frame.frame_id) {
            return true;
        }
        if !table.admits(cx, key) { return false; }
        let shown = match table.shown(key) {
            Some(SurfacePicture::Video(cur)) if (cur.width, cur.height) == (w, h) => Some(&cur.textures),
            _ => None,
        };
        let defer = defer && match (&frame.backing, frame.layout) {
            (VideoFrameBacking::CpuBytes(bytes), VideoPixelLayout::CpuNv12) =>
                bytes.len() >= w as usize * Texture::nv12_rows(h) as usize,
            (VideoFrameBacking::CpuBytes(bytes), VideoPixelLayout::CpuRgba8) =>
                check_rgba(w as usize, h as usize, bytes.len()).is_ok(),
            (VideoFrameBacking::GpuHandle { .. }, VideoPixelLayout::GpuBiplanarNv12
                | VideoPixelLayout::GpuBiplanarP010 | VideoPixelLayout::GpuExternalVideo) => true,
            _ => false,
        };
        let (textures, (width, height)) = if defer {
            (WebVideoTextures::Deferred { backing: frame.backing }, (w, h))
        } else {
            let Some(upload) = video_textures(cx, w, h, frame.layout, &frame.backing, frame.lease.as_ref(), shown, table.counters()) else {
                table.counters().reject_video();
                log!("web video {} rejected unusable {w}x{h} {:?} picture {}", id.0, frame.layout, frame.frame_id);
                return false;
            };
            upload
        };
        table.counters().video_transfer(&textures);
        table.put(key, SurfacePicture::Video(WebVideoFrame {
            frame_id: frame.frame_id, width, height, orientation: frame.orientation, color: to_video_color(frame.color),
            layout: frame.layout, textures, lease: frame.lease,
        }));
        true
    }

    pub(crate) fn video_for_paint(&mut self, cx: &mut Cx, id: VideoHandle) -> Option<&WebVideoFrame> {
        let (picture, counters) = self.pictures.as_mut()?.shown_mut(ExternalSurfaceId::Video(id))?;
        let SurfacePicture::Video(frame) = picture else { return None };
        if let WebVideoTextures::Deferred { backing } = &frame.textures {
            // Only validated direct imports and uploads are deferred. A paint may not read back a lease.
            let (textures, (w, h)) = video_textures(cx, frame.width, frame.height, frame.layout, backing, None, None, counters)?;
            counters.video_transfer(&textures);
            (frame.textures, frame.width, frame.height) = (textures, w, h);
        }
        Some(frame)
    }

    /// A draw sampled an imported picture. Producer memory stays leased until
    /// no recording can sample it and every prior submission has completed.
    pub(crate) fn surface_drawn(&mut self, id: ExternalSurfaceId) {
        if let Some(table) = self.pictures.as_mut() { table.mark_drawn(id); }
    }

    pub fn remove_video(&mut self, id: VideoHandle) {
        if let Some(table) = self.pictures.as_mut() { table.remove(ExternalSurfaceId::Video(id)); }
    }

    pub fn remove_image(&mut self, id: ImageHandle) {
        self.next_generation();
        self.forget_image(id);
    }

    pub fn remove_canvas(&mut self, id: CanvasHandle) {
        self.next_generation();
        self.canvases.remove(&id);
        self.clear_gpu_canvas(id);
        if let Some(table) = self.pictures.as_mut() { table.remove(ExternalSurfaceId::Canvas(id)); }
    }

    pub fn remove_svg(&mut self, id: SvgHandle) {
        self.next_generation();
        self.svgs.remove(&id);
    }

    /// Drops every picture, as when a page is closed or navigated away from.
    pub fn clear(&mut self) {
        self.next_generation();
        self.forget_images();
        self.surfaces.clear();
        self.canvases.clear();
        self.imports.clear();
        self.pending_canvases = None;
        self.pictures = None;
        self.svgs.clear();
    }

    /// The texture of `id` if it is on the GPU, marked as just used. An evicted picture gives
    /// `None` here; [`Self::ensure_image_for_paint`] asks a worker to decode it again.
    pub fn image(&self, id: ImageHandle) -> Option<&WebTexture> {
        let found = self.images.get(&id).and_then(|entry| {
            let texture = entry.texture()?;
            self.lru.touch(id, entry);
            Some(texture)
        });
        self.lru.trim(&self.images);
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

    /// Decodes this store ran on its own thread since creation: the pictures put with
    /// [`Self::put_encoded_image`], and every decode of a Cx without workers. A paint runs none.
    pub fn initial_ui_decodes(&self) -> u64 { self.initial_ui_decodes }

    /// Pictures a worker decoded that were uploaded since creation: evicted ones drawn again,
    /// and those admitted as encoded bytes.
    pub fn image_restorations(&self) -> u64 {
        self.image_restorations
    }

    /// Defers decoded-image budget eviction until [`Self::end_paint_frame`] so the pictures one
    /// frame draws cannot evict each other within it. What the frame uses stays on the GPU
    /// until the next frame begins.
    pub fn begin_paint_frame(&mut self) {
        if self.frame_depth == 0 {
            self.saved_frame_budget = Some(self.lru.image_budget_bytes);
            self.lru.image_budget_bytes = usize::MAX;
            self.lru.begin_paint();
        }
        self.frame_depth = self.frame_depth.saturating_add(1);
    }

    /// Restores the decoded-image budget and trims excess evictable textures after a paint frame.
    pub fn end_paint_frame(&mut self) {
        self.frame_depth = self.frame_depth.saturating_sub(1);
        if self.frame_depth == 0 {
            if let Some(budget) = self.saved_frame_budget.take() {
                self.apply_image_budget(budget);
            }
        }
    }

    /// The `@font-face` faces the store holds.
    pub fn web_font_count(&self) -> usize {
        self.fonts.len()
    }

    #[cfg(test)]
    pub(crate) fn font_lease(&self, handle: u64) -> Option<&FontLease> {
        self.fonts.iter().find(|f| f.handle == handle).map(|f| &f.lease)
    }

    pub(crate) fn surface_texture(&self, id: crate::wt::SurfaceId) -> Option<(&WebTexture, &crate::wt::DisplayList)> {
        let surface = self.surfaces.get(&id)?;
        Some((surface.texture.as_ref()?, &surface.compositor.committed.as_ref()?.display_list))
    }

    pub(crate) fn has_embedded_surfaces(&self) -> bool { !self.surfaces.is_empty() }

    /// The browser registers each slot before its child may submit frames or resources.
    pub fn register_surface(&mut self, id: crate::wt::SurfaceId) { self.surfaces.entry(id).or_default(); }

    pub fn embedded_resources(&mut self, id: crate::wt::SurfaceId, epoch: u64) -> Option<&mut WebResourceStore> {
        self.surfaces.get_mut(&id)?.update_resources(epoch)
    }

    pub fn commit_surface(&mut self, id: crate::wt::SurfaceId, frame: crate::CompositorFrame) -> bool {
        self.surfaces.get_mut(&id).is_some_and(|slot| slot.commit(frame))
    }

    pub fn surface_compositor(&self, id: crate::wt::SurfaceId) -> Option<&crate::CompositorState> {
        Some(&self.surfaces.get(&id)?.compositor)
    }

    pub fn remove_surface(&mut self, id: crate::wt::SurfaceId) { self.surfaces.remove(&id); }

    pub(crate) fn draw_surfaces(&mut self, cx: &mut Cx2d) {
        for surface in self.surfaces.values_mut() { surface.draw(cx); }
    }

    /// The texture, if a draw has already needed it.
    pub fn canvas(&self, id: CanvasHandle) -> Option<&WebTexture> {
        match self.canvases.get(&id) {
            Some(CanvasSource::Uploaded(image)) => Some(image),
            Some(_) => None,
            None => Some(&self.gpu_canvas(id)?.image),
        }
    }

    pub(crate) fn canvas_for_paint(&mut self, cx: &mut Cx, id: CanvasHandle) -> Option<&WebTexture> {
        match self.canvases.get(&id) {
            Some(CanvasSource::Uploaded(_)) | None => return self.canvas(id),
            _ => {}
        }
        match self.canvases.remove(&id)? {
            CanvasSource::Pixels { width, height, rgba } => self.put_rgba(cx, id, width, height, &rgba),
            CanvasSource::Shared(frame) => { self.put_canvas_gpu(cx, id, frame); }
            CanvasSource::Uploaded(_) => unreachable!(),
        }
        self.canvas(id)
    }

    fn gpu_canvas(&self, id: CanvasHandle) -> Option<&WebCanvasFrame> {
        let SurfacePicture::Canvas(frame) = self.pictures.as_ref()?.shown(ExternalSurfaceId::Canvas(id))? else { return None };
        Some(frame)
    }

    /// The lease of the 3D canvas frame `id` shows now, if it is one.
    pub fn canvas_lease(&self, id: CanvasHandle) -> Option<&GpuSurfaceLease> {
        self.gpu_canvas(id)?.lease.as_ref()
    }

    pub fn video(&self, id: VideoHandle) -> Option<&WebVideoFrame> {
        let SurfacePicture::Video(frame) = self.pictures.as_ref()?.shown(ExternalSurfaceId::Video(id))? else { return None };
        Some(frame)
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
                handle, lease: FontLease::unregistered(handle.into()), family: if handle <= 2 { "shared" } else { "other" }.into(),
                weight_min: 400, weight_max: 400, italic: false,
            });
        }
        let spec = FontSpec { families: FontSpec::families_from_strs(&["shared"]), ..Default::default() };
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
    fn a_turned_video_is_placed_as_its_pixels_are_shown() {
        use VideoRotation::*;
        for rotation in [Deg0, Deg90, Deg180, Deg270] {
            for mirrored in [false, true] {
                let o = VideoOrientation { rotation, mirrored };
                let (w, h) = o.display_size(4, 2);
                let (xf, stored) = oriented_placement(o, Affine::translation(100.0, 0.0), Rect::new(10.0, 20.0, w as f32, h as f32));
                assert_eq!((stored.width, stored.height), (4.0, 2.0), "{o:?}");
                for (x, y) in [(0, 0), (3, 0), (1, 1)] {
                    let (shown_x, shown_y) = o.display_pixel(x, y, 4, 2);
                    let centre = xf.map_point(crate::wt::Point { x: stored.x + x as f32 + 0.5, y: stored.y + y as f32 + 0.5 });
                    assert_eq!((centre.x, centre.y), (110.5 + shown_x as f32, 20.5 + shown_y as f32), "{o:?} pixel {x},{y}");
                }
            }
        }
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
