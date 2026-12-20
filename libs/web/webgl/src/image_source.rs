#![forbid(unsafe_code)]

//! Image sources of `texImage2D` / `texSubImage2D` / `texImage3D` / `texSubImage3D`: what the
//! embedder's providers resolve (DOM images, canvases, videos; `ImageBitmap`s through their own
//! hook), else `ImageBitmap`- and `ImageData`-shaped objects read directly (`width`, `height`
//! and RGBA8 pixels in `data`, `_mp_rgba` or `rgba8`; `originClean`).

use makepad_js::error::{JsException, JsResult};
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};
use makepad_web_types::SurfaceLeaseToken;

use crate::constants as gl;
use crate::{with_ctx_mut, ExternalImageData, WebGlHostState};

/// Top-row-first RGBA components at the precision supplied by the decoder.
#[derive(Clone, Debug)]
pub enum ExternalPixels { Rgba8(Vec<u8>), Rgba16(Vec<u16>) }

impl ExternalPixels {
    pub(crate) fn component_count(&self) -> usize {
        match self { Self::Rgba8(p) => p.len(), Self::Rgba16(p) => p.len() }
    }

    /// Re-encodes sRGB colours for the display-p3 primaries; both share one transfer function.
    pub(crate) fn srgb_to_display_p3(&mut self) {
        fn convert<T: Copy + Into<f32>>(pixels: &mut [T], max: f32, store: fn(f32) -> T) {
            let decode = |c: f32| if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) };
            let encode = |c: f32| if c <= 0.0031308 { c * 12.92 } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 };
            for px in pixels.chunks_exact_mut(4) {
                let [r, g, b] = [0, 1, 2].map(|i| decode(px[i].into() / max));
                let p3 = [
                    0.822_462 * r + 0.177_538 * g,
                    0.033_194_2 * r + 0.966_805_8 * g,
                    0.017_082_6 * r + 0.072_397_4 * g + 0.910_52 * b,
                ];
                for (out, c) in px.iter_mut().zip(p3) {
                    *out = store((encode(c) * max).round());
                }
            }
        }
        match self {
            Self::Rgba8(p) => convert(p, 255.0, |c| c as u8),
            Self::Rgba16(p) => convert(p, 65535.0, |c| c as u16),
        }
    }
}

#[derive(Clone, Debug)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub pixels: ExternalPixels,
    pub origin_clean: bool,
    /// An ImageBitmap's stored alpha mode. Other image sources use the context's unpack state.
    pub bitmap: Option<bool>,
}

/// One pinned frame of a host surface, as the device copies it into a texture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostSurfaceImage {
    pub lease: SurfaceLeaseToken,
    /// The source's content revision when the frame was pinned.
    pub revision: u64,
    /// The frame's displayed size.
    pub width: u32,
    pub height: u32,
    /// `false` if the source is cross-origin without CORS approval (triggers `SecurityError`).
    pub origin_clean: bool,
    /// Whether the frame's colour is premultiplied by its alpha.
    pub premultiplied: bool,
}

/// What a DOM source resolves to for an upload.
pub(crate) enum ImageSource {
    Pixels(DecodedImage),
    Surface(HostSurfaceImage),
}

impl ImageSource {
    pub(crate) fn size(&self) -> (u32, u32) {
        match self { Self::Pixels(i) => (i.width, i.height), Self::Surface(s) => (s.width, s.height) }
    }

    pub(crate) fn origin_clean(&self) -> bool {
        match self { Self::Pixels(i) => i.origin_clean, Self::Surface(s) => s.origin_clean }
    }
}

impl From<ExternalImageData> for DecodedImage {
    fn from(img: ExternalImageData) -> Self {
        Self { width: img.width, height: img.height, pixels: ExternalPixels::Rgba8(img.rgba8),
            origin_clean: img.origin_clean, bitmap: img.bitmap }
    }
}

/// Embedder hook resolving `ImageBitmap` objects (decoded pixels behind a host object) for
/// WebGL uploads. `Ok(None)`: not a bitmap. A closed bitmap resolves with zero size.
pub trait ImageBitmapProvider {
    fn resolve_image_bitmap(&mut self, vm: &mut Vm, val: JsValue) -> Result<Option<ExternalImageData>, JsException>;
}

impl<F> ImageBitmapProvider for F
where
    F: FnMut(&mut Vm, JsValue) -> Result<Option<ExternalImageData>, JsException>,
{
    fn resolve_image_bitmap(&mut self, vm: &mut Vm, val: JsValue) -> Result<Option<ExternalImageData>, JsException> {
        self(vm, val)
    }
}

/// Own properties that may hold an image object's RGBA8 pixels, in lookup order.
const PIXEL_KEYS: [&str; 3] = ["data", "_mp_rgba", "rgba8"];

/// What a source object holds.
enum Pixels {
    NotImage,
    Image(DecodedImage),
    /// A closed or empty bitmap, or pixels shorter than its size.
    Unusable,
}

/// A resolved image, or `Unusable` when it is closed, empty or shorter than its size. A tainted
/// image stays an image whatever its size, so the upload raises its SecurityError.
fn checked(img: impl Into<DecodedImage>) -> Pixels {
    let img = img.into();
    let need = (img.width as usize).checked_mul(img.height as usize).and_then(|n| n.checked_mul(4));
    if !img.origin_clean {
        return Pixels::Image(img);
    }
    if (img.bitmap.is_some() && (img.width == 0 || img.height == 0)) || need.is_none_or(|n| img.pixels.component_count() < n) {
        Pixels::Unusable
    } else {
        Pixels::Image(img)
    }
}

/// An `ImageBitmap`/`ImageData`-shaped object: numeric `width` and `height` with RGBA8 bytes
/// under one of [`PIXEL_KEYS`], or (a closed bitmap) a `close` method and zero size.
fn image_from_object(cx: &mut JsContext<'_>, val: JsValue) -> JsResult<Pixels> {
    let (w_val, h_val) = (cx.get_named(val, "width")?, cx.get_named(val, "height")?);
    if !w_val.is_number() || !h_val.is_number() {
        return Ok(Pixels::NotImage);
    }
    let (width, height) = (cx.to_uint32(w_val)?, cx.to_uint32(h_val)?);
    let mut bytes = None;
    let mut has_pixels = false;
    for key in PIXEL_KEYS {
        let v = cx.get_named(val, key)?;
        if v.is_nullish() {
            continue;
        }
        has_pixels = true;
        if let Some(b) = cx.vm.as_bytes_view(v) {
            bytes = Some(b.to_vec());
            break;
        }
    }
    let clean_v = cx.get_named(val, "originClean")?;
    let origin_clean = clean_v.as_bool() != Some(false);
    if !has_pixels {
        let close = cx.get_named(val, "close")?;
        let closed_bitmap = cx.vm.is_callable(close) && (width == 0 || height == 0);
        return Ok(if closed_bitmap { Pixels::Unusable } else { Pixels::NotImage });
    }
    let Some(rgba8) = bytes else { return Ok(Pixels::Unusable) };
    Ok(checked(ExternalImageData { width, height, rgba8, origin_clean, bitmap: None }))
}

fn resolve(cx: &mut JsContext<'_>, val: JsValue) -> JsResult<Pixels> {
    if val.is_nullish() || !val.is_object() {
        return Ok(Pixels::NotImage);
    }
    let state = cx
        .host
        .as_deref_mut()
        .and_then(|h| h.host_extension_mut(std::any::TypeId::of::<WebGlHostState>()))
        .and_then(|a| a.downcast_mut::<WebGlHostState>());
    if let Some(state) = state {
        if let Some(p) = state.external_image_provider.as_mut() {
            if let Some(img) = p.resolve_decoded_image(cx.vm, val)? {
                return Ok(checked(img));
            }
        }
        if let Some(p) = state.image_bitmap_provider.as_mut() {
            if let Some(img) = p.resolve_image_bitmap(cx.vm, val)? {
                return Ok(checked(img));
            }
        }
    }
    if let Some(obj) = val.as_obj() {
        let is_node = cx.vm.host_data(obj).and_then(|(id, _)| cx.vm.host_classes.get(id.0 as usize))
            .is_some_and(|class| class.name == "Node");
        if is_node {
            // An image element awaiting its decoder is a valid TexImageSource with unusable pixels.
            let mut proto = cx.vm.heap.obj(obj).proto();
            while let Some(p) = proto {
                if let Some((makepad_js::object::SlotValue::Data(tag), _)) = cx.vm.get_own(p, makepad_js::Atom::SYM_TO_STRING_TAG) {
                    if tag.as_str_id().is_some_and(|id| matches!(&*cx.vm.heap.str_rc(id),
                        "HTMLImageElement" | "SVGImageElement" | "HTMLCanvasElement" | "HTMLVideoElement")) {
                        return Ok(Pixels::Unusable);
                    }
                }
                proto = cx.vm.heap.obj(p).proto();
            }
        }
    }
    image_from_object(cx, val)
}

/// The pixels of an image source for a `tex(Sub)Image*` call of context `this`, `Ok(None)` for
/// other values (buffers, unloaded elements). A closed or empty `ImageBitmap`, or pixels
/// shorter than its size, records INVALID_OPERATION and yields `Err(())`: nothing uploads.
///
/// With `surface`, a host surface the provider can pin resolves without its pixels.
pub(crate) fn external_image(
    cx: &mut JsContext<'_>, this: JsValue, val: JsValue, surface: bool,
) -> JsResult<Result<Option<ImageSource>, ()>> {
    if surface && val.is_object() {
        let state = cx
            .host
            .as_deref_mut()
            .and_then(|h| h.host_extension_mut(std::any::TypeId::of::<WebGlHostState>()))
            .and_then(|a| a.downcast_mut::<WebGlHostState>());
        if let Some(p) = state.and_then(|s| s.external_image_provider.as_mut()) {
            if let Some(frame) = p.resolve_surface(cx.vm, val)? {
                return Ok(Ok(Some(ImageSource::Surface(frame))));
            }
        }
    }
    match resolve(cx, val)? {
        Pixels::NotImage => Ok(Ok(None)),
        Pixels::Image(img) => Ok(Ok(Some(ImageSource::Pixels(img)))),
        Pixels::Unusable => {
            with_ctx_mut(cx, this, |_, ctx| {
                if !ctx.is_lost() {
                    ctx.record_error(gl::INVALID_OPERATION);
                }
                Ok(())
            })?;
            Ok(Err(()))
        }
    }
}
