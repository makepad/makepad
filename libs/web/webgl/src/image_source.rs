#![forbid(unsafe_code)]

//! Image sources of `texImage2D` / `texSubImage2D` / `texImage3D` / `texSubImage3D`: what the
//! embedder's providers resolve (DOM images, canvases, videos; `ImageBitmap`s through their own
//! hook), else `ImageBitmap`- and `ImageData`-shaped objects read directly (`width`, `height`
//! and RGBA8 pixels in `data`, `_mp_rgba` or `rgba8`; `originClean`).

use makepad_js::error::{JsException, JsResult};
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};

use crate::constants as gl;
use crate::{with_ctx_mut, ExternalImageData, WebGlHostState};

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
    Image(ExternalImageData),
    /// A closed or empty bitmap, or pixels shorter than its size.
    Unusable,
}

/// A resolved image, or `Unusable` when it is closed, empty or shorter than its size. A tainted
/// image stays an image whatever its size, so the upload raises its SecurityError.
fn checked(img: ExternalImageData) -> Pixels {
    let need = (img.width as usize).checked_mul(img.height as usize).and_then(|n| n.checked_mul(4));
    if !img.origin_clean {
        return Pixels::Image(img);
    }
    if img.width == 0 || img.height == 0 || need.is_none_or(|n| img.rgba8.len() < n) {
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
    Ok(checked(ExternalImageData { width, height, rgba8, origin_clean }))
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
            if let Some(img) = p.resolve_image(cx.vm, val)? {
                return Ok(checked(img));
            }
        }
        if let Some(p) = state.image_bitmap_provider.as_mut() {
            if let Some(img) = p.resolve_image_bitmap(cx.vm, val)? {
                return Ok(checked(img));
            }
        }
    }
    image_from_object(cx, val)
}

/// The pixels of an image source for a `tex(Sub)Image*` call of context `this`, `Ok(None)` for
/// other values (buffers, unloaded elements). A closed or empty `ImageBitmap`, or pixels
/// shorter than its size, records INVALID_OPERATION and yields `Err(())`: nothing uploads.
pub(crate) fn external_image(cx: &mut JsContext<'_>, this: JsValue, val: JsValue) -> JsResult<Result<Option<ExternalImageData>, ()>> {
    match resolve(cx, val)? {
        Pixels::NotImage => Ok(Ok(None)),
        Pixels::Image(img) => Ok(Ok(Some(img))),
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
