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

use crate::text_measurer::{choose_families, family_name};
use crate::wt::{CanvasHandle, FontSpec, ImageHandle, SvgHandle};
use makepad_image_decode::{decode_with, Limits};
use makepad_svg::{parse_svg, SvgDocument};
use makepad_widgets::makepad_draw::shader::draw_text::{register_font_bytes_with_variations, unregister_font};
use makepad_widgets::makepad_draw::text::font::FontId;
use makepad_widgets::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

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

/// Parses SVG text. The parser itself never fails (garbage parses to an empty document), so text
/// without an `<svg` root, or whose root has neither content nor a size, is refused here.
pub fn parse_svg_document(svg_text: &str) -> Result<SvgDocument, String> {
    if !svg_text.contains("<svg") {
        return Err("not an SVG document: no <svg> element".to_string());
    }
    let doc = parse_svg(svg_text);
    if doc.root.is_empty() && doc.viewbox.is_none() && doc.width.is_none() {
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

/// A bitmap on the GPU.
#[derive(Clone, Debug)]
pub struct WebTexture {
    pub texture: Texture,
    pub width: u32,
    pub height: u32,
    pub generation: u64,
}

/// A parsed SVG and its natural size in CSS px.
#[derive(Clone, Debug)]
pub struct WebSvg {
    pub doc: Rc<SvgDocument>,
    pub width: f32,
    pub height: f32,
    pub generation: u64,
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
    images: HashMap<ImageHandle, WebTexture>,
    canvases: HashMap<CanvasHandle, WebTexture>,
    svgs: HashMap<SvgHandle, WebSvg>,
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

    pub fn clear_with_cx(&mut self, cx: &mut Cx) {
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
        self.matching_faces(names, spec, |face| face.id)
    }

    /// [`Self::matching_names`], with a variable-weight face instanced at the weight and
    /// optical size `spec` asks for.
    pub(crate) fn matching_names_with_cx(&self, cx: &mut Cx, names: &[String], spec: &FontSpec) -> Vec<FontId> {
        let opsz_display = spec.size_px.is_finite() && spec.size_px >= 20.0;
        self.matching_faces(names, spec, |face| face.resolve_id(cx, spec.weight, opsz_display))
    }

    /// The best-ranked faces of each family in `names`, latest first, as `id_of` names them.
    fn matching_faces(&self, names: &[String], spec: &FontSpec, mut id_of: impl FnMut(&WebFontEntry) -> FontId) -> Vec<FontId> {
        let mut matched = Vec::new();
        if self.has_fonts() {
            for name in names {
                let family = family_name(name).to_lowercase();
                let start = matched.len();
                let mut best = None;
                for face in self.fonts.iter().rev().filter(|f| f.family == family) {
                    let rank = face.rank(spec.weight, spec.italic);
                    if best.is_none_or(|old| rank < old) {
                        matched.truncate(start);
                        best = Some(rank);
                    }
                    if best == Some(rank) {
                        matched.push(id_of(face));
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
    /// Returns its size in pixels. On an error the earlier picture, if any, stays.
    pub fn put_encoded_image(&mut self, cx: &mut Cx, id: ImageHandle, bytes: &[u8]) -> Result<(u32, u32), String> {
        let image = decode_image(bytes)?;
        self.put_image_rgba(cx, id, image.width, image.height, &image.rgba)?;
        Ok((image.width, image.height))
    }

    /// Uploads pixels decoded elsewhere (`width * height` RGBA, not premultiplied) as the
    /// texture of `id`, replacing an earlier one. On an error the earlier picture stays.
    pub fn put_image_rgba(
        &mut self,
        cx: &mut Cx,
        id: ImageHandle,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), String> {
        check_rgba(width as usize, height as usize, rgba.len())?;
        let buffer = ImageBuffer::new(rgba, width as usize, height as usize).map_err(|err| err.to_string())?;
        let texture = buffer.into_new_texture(cx);
        let generation = self.next_generation();
        self.images.insert(id, WebTexture { texture, width, height, generation });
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
        let buffer = match ImageBuffer::new(rgba, width as usize, height as usize) {
            Ok(buffer) => buffer,
            Err(err) => {
                log!("web canvas {} refused: {err}", id.0);
                return;
            }
        };
        let generation = self.next_generation();
        if let Some(canvas) = self.canvases.get_mut(&id) {
            if canvas.width == width && canvas.height == height {
                canvas.texture.put_back_vec_u32(cx, buffer.data, None);
                canvas.generation = generation;
                return;
            }
        }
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
        self.canvases.insert(id, WebTexture { texture, width, height, generation });
    }

    /// Parses `svg_text` as the document of `id`, replacing an earlier one. Returns its natural
    /// size in CSS px. On an error the earlier document, if any, stays.
    pub fn put_svg(&mut self, id: SvgHandle, svg_text: &str) -> Result<(f32, f32), String> {
        let doc = parse_svg_document(svg_text)?;
        let (width, height) = doc.logical_size();
        let generation = self.next_generation();
        self.svgs.insert(id, WebSvg { doc: Rc::new(doc), width, height, generation });
        Ok((width, height))
    }

    pub fn remove_image(&mut self, id: ImageHandle) {
        self.images.remove(&id);
    }

    pub fn remove_canvas(&mut self, id: CanvasHandle) {
        self.canvases.remove(&id);
    }

    pub fn remove_svg(&mut self, id: SvgHandle) {
        self.svgs.remove(&id);
    }

    /// Drops every picture, as when a page is closed or navigated away from.
    pub fn clear(&mut self) {
        self.images.clear();
        self.canvases.clear();
        self.svgs.clear();
    }

    pub fn image(&self, id: ImageHandle) -> Option<&WebTexture> {
        self.images.get(&id)
    }

    pub fn canvas(&self, id: CanvasHandle) -> Option<&WebTexture> {
        self.canvases.get(&id)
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
