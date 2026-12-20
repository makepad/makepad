#![forbid(unsafe_code)]
//! `HTMLImageElement` (`new Image()`, `naturalWidth`/`naturalHeight`, `complete`, `decode()`,
//! `load`/`error` events), `CanvasRenderingContext2D.drawImage()`, `<link>` `load`/`error`
//! (stylesheets & `rel=preload`), `new Option()`, and `HTMLDialogElement` (`show`/`showModal`/`close`).
use crate::picture_src::SourceSize;
use makepad_web_css::layout_props::ObjectFit;
use makepad_web_css::ViewportCtx;
use crate::canvas2d::CanvasSurface;
use crate::charset;
use crate::custom_elements_js::{mutated, set_attr as ce_attr};
use crate::dom_bindings::reserve;
use crate::fetch_js::Capability;
use crate::fetch_worker::DecodedPayload;
use crate::html_controls::{get_bool, get_string, reflected_attrs, set_presence, set_string};
use crate::js_host::{accessor, arg, field, method, node_receiver, node_parts, with_dom_node, host_parts, with_host, HostClass, WebHost};
use crate::session::{console, Events, PageSession};
use crate::tree_build::{layout_id, ImageState, Pictures};
use crate::{ResourceOp, RuntimeEvent};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsException, JsValue};
use makepad_web_css::FastSet;
use makepad_web_dom::{Namespace, NodeId};
use makepad_web_net::Url;
use makepad_web_types::{ImageHandle, Size, SvgHandle};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

#[derive(Default)]
pub(crate) struct MediaState {
    pub responsive_images: HashSet<NodeId>,
    /// The rendered width each `sizes=auto` image last selected its source for.
    pub auto_slots: HashMap<NodeId, SourceSize>,
    /// Connected `<img loading=lazy>` held back until they come near the view.
    pub lazy_images: HashMap<NodeId, Option<(Url, f32)>>,
    /// Set while images select again because the environment changed.
    environment_change: bool,
    /// Images whose pending fetch an environment change started: its failure fires nothing.
    quiet_errors: HashSet<NodeId>,
    /// Image index -> `<img>` nodes waiting for `load` / `error`.
    pub img_waiters: HashMap<usize, Vec<NodeId>>,
    /// Image index -> `<link rel="preload" as="image">` nodes waiting for `load` / `error`.
    pub link_waiters: HashMap<usize, Vec<NodeId>>,
    /// Stylesheet cache key -> `<link rel="stylesheet">` nodes waiting for `load` / `error`.
    pub sheet_waiters: HashMap<String, Vec<NodeId>>,
    /// `<style>` node -> pending `@import` cache keys before firing `load`, and whether
    /// one of its imports already failed.
    pub style_waiters: HashMap<NodeId, (HashSet<String>, bool)>,
    /// `<style>` node -> last notified text content.
    pub style_notified: HashMap<NodeId, std::sync::Arc<str>>,
    /// Image index -> `img.decode()` promise capabilities waiting on decode.
    pub decode_waiters: HashMap<usize, Vec<Capability>>,
    /// NodeId -> image index (retained for detached `new Image()` elements too).
    pub node_image: HashMap<NodeId, usize>,
    /// Tracks `(node, resolved_url)` already scheduled/notified so we fire once per src/href.
    pub notified: HashMap<NodeId, String>,
    /// Queued `(target, event_name)` for already-cached resources (delivered asynchronously).
    pub pending_events: VecDeque<(NodeId, &'static str)>,
    /// `<img>`s a tree mutation touched; their image data updates when the reactions end.
    pub image_updates: Vec<NodeId>,
    /// `HTMLDialogElement` return values and modal open set.
    pub dialog_return_values: HashMap<NodeId, String>,
    pub modal_dialogs: HashSet<NodeId>,
    pub open_popovers: HashSet<NodeId>,
    pub fullscreen_element: Option<NodeId>,
    /// Total cached RGBA bytes in `page.pictures.raster_rgba` and `raster_samples`.
    pub cached_rgba_bytes: usize,
    /// The compressed source and decoded size of each raster picture, by entry, within
    /// `bfcache::RETAINED_ENCODED_BYTES`: what a document restored from the back/forward cache
    /// uploads again, shared with the upload that first carried it.
    pub encoded_images: HashMap<usize, (u32, u32, Arc<Vec<u8>>)>,
    /// Total bytes in `encoded_images`.
    pub encoded_bytes: usize,
    /// Recheck sharing after all source changes of a turn, including swaps.
    pub(crate) released_images: HashSet<usize>,
}

impl MediaState {
    pub(crate) fn top_layer_set(&self) -> Option<crate::dom_adapter::TopLayerSet<'_>> {
        (!self.modal_dialogs.is_empty() || !self.open_popovers.is_empty() || self.fullscreen_element.is_some()).then_some(crate::dom_adapter::TopLayerSet {
            modal: &self.modal_dialogs, popovers: &self.open_popovers, fullscreen: self.fullscreen_element,
        })
    }

    pub(crate) fn in_top_layer(&self, n: NodeId) -> bool {
        self.fullscreen_element == Some(n) || self.modal_dialogs.contains(&n) || self.open_popovers.contains(&n)
    }

    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        for caps in self.decode_waiters.values() {
            for cap in caps {
                cap.trace(tr);
            }
        }
    }

    pub fn pin_nodes(&self, pin: &mut impl FnMut(NodeId)) {
        for nodes in self.img_waiters.values().chain(self.link_waiters.values()).chain(self.sheet_waiters.values()) {
            for &n in nodes { pin(n); }
        }
        for &n in self.style_waiters.keys() { pin(n); }
        for &(n, _) in &self.pending_events { pin(n); }
        for &n in &self.image_updates { pin(n); }
    }

    pub fn prune(&mut self, freed: &FastSet<NodeId>) {
        for nodes in self.img_waiters.values_mut() { nodes.retain(|n| !freed.contains(n)); }
        self.img_waiters.retain(|_, v| !v.is_empty());
        for nodes in self.link_waiters.values_mut() { nodes.retain(|n| !freed.contains(n)); }
        self.link_waiters.retain(|_, v| !v.is_empty());
        for nodes in self.sheet_waiters.values_mut() { nodes.retain(|n| !freed.contains(n)); }
        self.sheet_waiters.retain(|_, v| !v.is_empty());
        self.style_waiters.retain(|n, _| !freed.contains(n));
        self.style_notified.retain(|n, _| !freed.contains(n));
        self.responsive_images.retain(|n| !freed.contains(n));
        self.auto_slots.retain(|n, _| !freed.contains(n));
        self.fullscreen_element = self.fullscreen_element.filter(|n| !freed.contains(n));
        self.lazy_images.retain(|n, _| !freed.contains(n));
        self.quiet_errors.retain(|n| !freed.contains(n));
        self.node_image.retain(|n, &mut idx| {
            if !freed.contains(n) { return true; }
            self.released_images.insert(idx);
            false
        });
        self.notified.retain(|n, _| !freed.contains(n));
        self.pending_events.retain(|(n, _)| !freed.contains(n));
        self.image_updates.retain(|n| !freed.contains(n));
        self.dialog_return_values.retain(|n, _| !freed.contains(n));
        self.modal_dialogs.retain(|n| !freed.contains(n));
        self.open_popovers.retain(|n| !freed.contains(n));
    }

    pub fn has_pending(&self) -> bool {
        !self.pending_events.is_empty()
    }
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    // Global `Image` constructor (`new Image(width, height)`).
    let img_ctor = vm.new_native_fn("Image", 0, new_image_element, true);
    vm.define_value(img_ctor, makepad_js::Atom::PROTOTYPE, JsValue::from_obj(h.bootstrap_root_proto("HTMLImageElement")), makepad_js::PropFlags::NONE);
    field(vm, vm.global, "Image", JsValue::from_obj(img_ctor));

    // Global `Option` constructor (`new Option(text, value, defaultSelected, selected)`).
    let opt_ctor = vm.new_native_fn("Option", 0, new_option_element, true);
    field(vm, vm.global, "Option", JsValue::from_obj(opt_ctor));
    let opt = h.bootstrap_root_proto("HTMLOptionElement");
    accessor(
        vm,
        opt,
        "text",
        Some(|cx, t, _| {
            let (vm, h, n) = node_parts(cx, t)?;
            let raw = h.page.dom.text_content(n);
            let out: String = raw.split_ascii_whitespace().collect::<Vec<_>>().join(" ");
            Ok(vm.new_string(&out))
        }),
        Some(|cx, t, a| {
            let s = cx.to_string(arg(a, 0))?.to_string();
            let (vm, h, n) = node_parts(cx, t)?;
            while let Some(c) = h.page.dom.first_child(n) {
                h.page.dom.detach(c);
                h.detached_roots.insert(c);
            }
            if !s.is_empty() {
                reserve(vm, h, 1)?;
                let txt = h.page.dom.create_text(&s);
                let _ = h.page.dom.append_child(n, txt);
            }
            h.dirty.style = true;
            h.dirty.layout = true;
            Ok(JsValue::UNDEFINED)
        }),
    );
    accessor(
        vm,
        opt,
        "defaultSelected",
        Some(|cx, t, _| {
            let (_, h, n) = node_parts(cx, t)?;
            Ok(JsValue::from_bool(h.page.dom.get_attr(n, "selected").is_some()))
        }),
        Some(|cx, t, a| {
            let on = cx.vm.truthy(arg(a, 0));
            let (_, h, n) = node_parts(cx, t)?;
            if on {
                h.page.dom.set_attr(n, "selected", "");
            } else {
                h.page.dom.remove_attr(n, "selected");
            }
            h.dirty.style = true;
            h.dirty.layout = true;
            Ok(JsValue::UNDEFINED)
        }),
    );

    let img = h.bootstrap_root_proto("HTMLImageElement");
    accessor(vm, img, "naturalWidth", Some(|cx, t, _| img_metric(cx, t, "naturalWidth")), None);
    accessor(vm, img, "naturalHeight", Some(|cx, t, _| img_metric(cx, t, "naturalHeight")), None);
    accessor(vm, img, "width", Some(|cx, t, _| img_metric(cx, t, "width")), Some(|cx, t, a| set_img_dim(cx, t, "width", arg(a, 0))));
    accessor(vm, img, "height", Some(|cx, t, _| img_metric(cx, t, "height")), Some(|cx, t, a| set_img_dim(cx, t, "height", arg(a, 0))));
    accessor(vm, img, "complete", Some(|cx, t, _| img_metric(cx, t, "complete")), None);
    accessor(vm, img, "currentSrc", Some(|cx, t, _| img_metric(cx, t, "currentSrc")), None);
    reflected_attrs!(vm, img, get_string, set_string;
        "alt" => "alt", "crossOrigin" => "crossorigin", "decoding" => "decoding",
        "loading" => "loading", "referrerPolicy" => "referrerpolicy", "srcset" => "srcset", "sizes" => "sizes");
    method(vm, img, "decode", 0, img_decode);
    for proto in [img, h.bootstrap_root_proto("HTMLObjectElement")] {
        reflected_attrs!(vm, proto, get_string, set_string; "useMap" => "usemap");
    }
    reflected_attrs!(vm, h.bootstrap_root_proto("HTMLSourceElement"), get_string, set_string;
        "srcset" => "srcset", "sizes" => "sizes", "media" => "media");

    // CanvasRenderingContext2D.drawImage
    let ctx = h.bootstrap_root_proto("CanvasRenderingContext2D");
    method(vm, ctx, "drawImage", 3, canvas_draw_image);

    reflected_attrs!(vm, h.bootstrap_root_proto("HTMLElement"), get_bool, set_presence; "autofocus" => "autofocus");

    // HTMLDialogElement (`open`, `returnValue`, `show`, `showModal`, `close`)
    let dialog = h.bootstrap_root_proto("HTMLDialogElement");
    accessor(
        vm,
        dialog,
        "open",
        Some(|cx, t, _| get_bool(cx, t, "open")),
        Some(|cx, t, a| {
            let on = cx.vm.truthy(arg(a, 0));
            with_dom_node(cx, t, |_, h, n| {
                ce_attr(h, n, "open", on.then_some(""));
                if !on { h.media.modal_dialogs.remove(&n); }
                Ok(JsValue::UNDEFINED)
            })?;
            mutated(cx, JsValue::UNDEFINED)
        }),
    );
    accessor(
        vm,
        dialog,
        "returnValue",
        Some(|cx, t, _| with_dom_node(cx, t, |vm, h, n| {
            Ok(vm.new_string(h.media.dialog_return_values.get(&n).map_or("", String::as_str)))
        })),
        Some(|cx, t, a| {
            let val = cx.to_string(arg(a, 0))?.to_string();
            let (_, h, n) = node_parts(cx, t)?;
            h.media.dialog_return_values.insert(n, val);
            Ok(JsValue::UNDEFINED)
        }),
    );
    method(vm, dialog, "show", 0, |cx, t, _| dialog_show(cx, t, false));
    method(vm, dialog, "showModal", 0, |cx, t, _| dialog_show(cx, t, true));
    method(vm, dialog, "close", 0, dialog_close);
}

fn new_image_element(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("Image requires new"));
    }
    let new_target = cx.vm.native_new_target;
    let w = if !arg(a, 0).is_undefined() { Some(cx.to_uint32(a[0])?) } else { None };
    let h_dim = if !arg(a, 1).is_undefined() { Some(cx.to_uint32(a[1])?) } else { None };
    let fallback = with_host(cx, |vm, h| Ok(h.proto(vm, "HTMLImageElement")))?;
    let proto = cx.prototype_for_new(new_target, fallback)?;
    let image = with_host(cx, |vm, h| {
        reserve(vm, h, 1)?;
        let n = h.page.dom.create_element(Namespace::Html, "img");
        h.detached_roots.insert(n);
        let doc = crate::frames_nav::caller_doc(vm, h).unwrap_or(h.page.doc);
        h.set_owner(n, doc);
        if let Some(w) = w { h.page.dom.set_attr(n, "width", &w.to_string()); }
        if let Some(hd) = h_dim { h.page.dom.set_attr(n, "height", &hd.to_string()); }
        Ok(h.wrap_node(vm, n))
    })?;
    if proto != fallback {
        cx.vm.set_object_proto(image.as_obj().unwrap(), Some(proto));
    }
    Ok(image)
}

fn new_option_element(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("Option requires new"));
    }
    let text = if arg(a, 0).is_undefined() { String::new() } else { cx.to_string(a[0])?.to_string() };
    let val = if arg(a, 1).is_undefined() { None } else { Some(cx.to_string(a[1])?.to_string()) };
    let default_selected = cx.vm.truthy(arg(a, 2));
    let selected = !arg(a, 3).is_undefined() && cx.vm.truthy(a[3]);
    let (vm, h) = host_parts(cx)?;
    reserve(vm, h, 2)?;
    let n = h.page.dom.create_element(Namespace::Html, "option");
    h.detached_roots.insert(n);
    if !text.is_empty() {
        let t = h.page.dom.create_text(&text);
        let _ = h.page.dom.append_child(n, t);
    }
    if let Some(v) = val { h.page.dom.set_attr(n, "value", &v); }
    if default_selected { h.page.dom.set_attr(n, "selected", ""); }
    if selected || default_selected { h.attrs.option_selected.insert(n, selected || default_selected); }
    Ok(h.wrap_node(vm, n))
}

/// Keep the same bounded pixels for canvas reads and upload while they fit the page's budget.
pub(crate) fn cache_image_rgba(h: &mut WebHost, idx: usize, w: u32, ht: u32, rgba: Arc<Vec<u8>>) -> bool {
    let pictures = &mut h.page.pictures;
    if let Some((_, _, old)) = pictures.raster_rgba.remove(&idx) {
        h.media.cached_rgba_bytes -= old.len();
    }
    if let Some(old) = pictures.raster_samples.remove(&idx) {
        h.media.cached_rgba_bytes -= old.bytes();
    }
    if rgba.len() > h.config.max_canvas_bytes.saturating_sub(h.media.cached_rgba_bytes) { return false; }
    h.media.cached_rgba_bytes += rgba.len();
    pictures.raster_rgba.insert(idx, (w, ht, rgba));
    true
}

pub(crate) fn raster_upload(handle: ImageHandle, width: u32, height: u32, rgba: Arc<Vec<u8>>, encoded: Arc<Vec<u8>>) -> ResourceOp {
    // A larger response cannot travel as a backing in the site protocol.
    if encoded.len() > crate::site_wire::codec::MAX_ENCODED_IMAGE_WIRE_BYTES {
        return ResourceOp::PutImageRgba { handle, width, height, rgba: Arc::unwrap_or_clone(rgba) };
    }
    ResourceOp::PutImageEncoded { handle, width, height, rgba: Some(rgba), encoded, max_dim: width.max(height) }
}

/// Keeps the compressed source of raster entry `idx` while the document's kept sources fit
/// `bfcache::RETAINED_ENCODED_BYTES`. A picture that does not fit keeps the document out of
/// the same-site back/forward cache unless its pixels are kept.
fn retain_encoded(h: &mut WebHost, idx: usize, width: u32, height: u32, encoded: &Arc<Vec<u8>>) {
    if let Some((_, _, old)) = h.media.encoded_images.remove(&idx) { h.media.encoded_bytes -= old.len(); }
    if encoded.is_empty() || encoded.len() > crate::bfcache::RETAINED_ENCODED_BYTES.saturating_sub(h.media.encoded_bytes) { return; }
    h.media.encoded_bytes += encoded.len();
    h.media.encoded_images.insert(idx, (width, height, encoded.clone()));
}

/// An image can be shared by CSS, detached Image objects and several DOM
/// nodes. Keep indices stable for in-flight requests and never reuse handles.
pub(crate) fn release_unused_images(h: &mut WebHost) {
    if h.media.released_images.is_empty() { return; }
    let mut unused = std::mem::take(&mut h.media.released_images);
    let pictures = &mut h.page.pictures;
    for idx in h.media.node_image.values().chain(pictures.images.values()).chain(pictures.background_urls.values()) {
        unused.remove(idx);
    }
    unused.retain(|i| {
        if matches!(pictures.states.get(*i), Some(ImageState::Pending))
            || h.media.decode_waiters.contains_key(i) || h.media.link_waiters.contains_key(i)
        {
            h.media.released_images.insert(*i);
            return false;
        }
        matches!(pictures.states.get(*i), Some(ImageState::Raster { .. }))
    });
    if unused.is_empty() { return; }
    h.page.image_keys.retain(|_, i| !unused.contains(i));
    h.page.image_urls.retain(|_, i| !unused.contains(i));
    for idx in unused {
        let ImageState::Raster { handle, .. } = pictures.states[idx] else { continue };
        pictures.states[idx] = ImageState::Failed;
        h.page.image_meta.remove(&idx);
        pictures.exif.remove(&idx);
        pictures.opaque.remove(&idx);
        if let Some((_, _, rgba)) = pictures.raster_rgba.remove(&idx) { h.media.cached_rgba_bytes -= rgba.len(); }
        if let Some(samples) = pictures.raster_samples.remove(&idx) { h.media.cached_rgba_bytes -= samples.bytes(); }
        if let Some((_, _, encoded)) = h.media.encoded_images.remove(&idx) { h.media.encoded_bytes -= encoded.len(); }
        for handle in std::iter::once(handle).chain(pictures.unoriented.remove(&idx)) {
            h.events_out.push(RuntimeEvent::Resource(ResourceOp::RemoveImage { handle }));
        }
    }
}

/// The state of picture `idx` once `payload` decoded, and the op that hands its pixels (or SVG
/// source) to the renderer under a fresh handle. Raster pixels are also kept for
/// `drawImage()` while they fit the cache.
pub(crate) fn decoded_picture_state(h: &mut WebHost, idx: usize, payload: DecodedPayload) -> (ImageState, Option<ResourceOp>) {
    match payload {
        DecodedPayload::ImageRgba { width, height, intrinsic, encoded, rgba, samples, exif_orientation, opaque } => {
            let handle = ImageHandle(h.worker.handle());
            if !opaque && exif_orientation > 1 {
                h.page.pictures.exif.insert(idx, exif_orientation);
            }
            if opaque { h.page.pictures.opaque.insert(idx); } else { h.page.pictures.opaque.remove(&idx); }
            let rgba = Arc::new(rgba);
            if cache_image_rgba(h, idx, width, height, rgba.clone()) {
                let bytes = samples.bytes();
                if bytes != 0 && bytes <= h.config.max_canvas_bytes.saturating_sub(h.media.cached_rgba_bytes) {
                    h.media.cached_rgba_bytes += bytes;
                    h.page.pictures.raster_samples.insert(idx, samples);
                }
            }
            let state = ImageState::Raster { handle, size: Size::new(intrinsic.0 as f32, intrinsic.1 as f32) };
            let encoded = Arc::new(encoded);
            retain_encoded(h, idx, width, height, &encoded);
            (state, Some(raster_upload(handle, width, height, rgba, encoded)))
        }
        DecodedPayload::Svg { width, height, intrinsic, source } => {
            let handle = SvgHandle(h.worker.handle());
            h.page.pictures.svg_text.insert(idx, source.clone());
            (ImageState::Svg { handle, size: Size::new(width, height), intrinsic }, Some(ResourceOp::PutSvg { handle, source }))
        }
        _ => (ImageState::Failed, None),
    }
}

/// Lays out again what shows picture `idx` once it has its answer: in place, the boxes of
/// this document's elements that show it (`<img>`, `<embed>`, `<object>`, a `<video>`
/// poster), where that is exact; the whole document when a style or another document's
/// element names it, whose users are not listed. Cost: O(pictured elements + CSS images).
pub(crate) fn relayout_picture_users(h: &mut WebHost, idx: usize) {
    // The picture's fetch just ended, and its waiters are told next.
    let failed = matches!(h.page.pictures.states.get(idx), Some(ImageState::Failed));
    if let Some(waiters) = h.media.img_waiters.get_mut(&idx) {
        let quiet = &mut h.media.quiet_errors;
        waiters.retain(|n| !(quiet.remove(n) && failed));
    }
    let doc = h.page.doc;
    let elsewhere = h.page.pictures.background_urls.values().any(|&i| i == idx)
        || h.media.node_image.iter().chain(&h.page.pictures.images).any(|(&n, &i)| i == idx && h.owner_document(n) != doc);
    if elsewhere || h.dirty.layout {
        h.dirty.layout = true;
        return;
    }
    let users: Vec<NodeId> = h.page.pictures.images.iter().filter(|&(_, &i)| i == idx).map(|(&n, _)| n).collect();
    for n in users {
        relayout_picture_box(h, n);
    }
}

/// Lays out again the box of `n`, whose picture changed, in place where that is exact. An
/// element without a box (not shown, not laid out yet, or removed with its tree) takes its
/// picture when it is.
pub(crate) fn relayout_picture_box(h: &mut WebHost, n: NodeId) {
    h.in_view_of(n, |h| {
        if !h.dirty.layout && h.paint_tree.index_of(layout_id(n)).is_some() && !h.dirty.local_layout_roots.contains(&n) {
            h.dirty.local_layout_roots.push(n);
        }
    });
}

fn img_state(h: &WebHost, n: NodeId) -> Option<(usize, ImageState)> {
    let idx = h.page.pictures.images.get(&n).copied().or_else(|| h.media.node_image.get(&n).copied())?;
    Some((idx, *h.page.pictures.states.get(idx)?))
}

/// The size an SVG picture reports (CSS Images default sizing in a 300x150 area). Density
/// corrects only the axes that come from the picture, not the defaults.
fn svg_natural_size(h: &WebHost, n: NodeId, natural: crate::svg_embed_props::SvgNatural) -> Size {
    let contained = natural.ratio.map_or(Size::new(300.0, 150.0), |r| {
        if r > 2.0 { Size::new(300.0, 300.0 / r) } else { Size::new(150.0 * r, 150.0) }
    });
    let size = natural.legacy_size(contained);
    let scaled = h.page.pictures.density_scaled(n, size);
    let derived = natural.ratio.is_some() && (natural.width.is_some() || natural.height.is_some());
    Size::new(
        if natural.width.is_some() || derived { scaled.width } else { size.width },
        if natural.height.is_some() || derived { scaled.height } else { size.height },
    )
}

/// HTML's rules for parsing non-negative integers: leading whitespace and a sign are
/// read, what follows the digits is ignored, and only zero may be negative.
fn non_negative_integer(value: &str) -> Option<u32> {
    let value = value.trim_start_matches(|c| matches!(c, ' ' | '\t' | '\r' | '\n' | '\x0c'));
    let (negative, digits) = match value.as_bytes().first() {
        Some(b'-') => (true, &value[1..]),
        Some(b'+') => (false, &value[1..]),
        _ => (false, value),
    };
    let end = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
    let parsed = digits[..end].parse::<u32>().ok()?;
    (!negative || parsed == 0).then_some(parsed)
}

pub(crate) fn img_metric(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let (vm, h, n) = node_parts(cx, t)?;
    let natural = img_state(h, n).and_then(|(_, st)| match st {
        ImageState::Raster { size, .. } => Some(h.page.pictures.density_scaled(n, size)),
        ImageState::Svg { intrinsic, .. } => Some(svg_natural_size(h, n, intrinsic.natural())),
        ImageState::Pending | ImageState::Failed => None,
    });
    match key {
        "naturalWidth" => Ok(JsValue::number(f64::from(natural.map_or(0.0, |s| s.width)).round())),
        "naturalHeight" => Ok(JsValue::number(f64::from(natural.map_or(0.0, |s| s.height)).round())),
        "complete" => {
            let has_src = selected_image_url(h, n).is_some();
            if !has_src { return Ok(JsValue::TRUE); }
            let done = img_state(h, n).is_some_and(|(_, st)| !matches!(st, ImageState::Pending));
            Ok(JsValue::from_bool(done))
        }
        "currentSrc" => {
            let url = selected_image_url(h, n).map(|u| u.to_string()).unwrap_or_default();
            Ok(vm.new_string(&url))
        }
        "width" | "height" => {
            if h.is_in_active_doc(n) {
                h.ensure_layout_for_js();
                if let Some(b) = h.holder_tree(n).and_then(|tree| tree.find(layout_id(n))) {
                    let v = if key == "width" { b.content_box.width } else { b.content_box.height };
                    return Ok(JsValue::number(f64::from(v).round()));
                }
            }
            if let Some(v) = h.page.dom.get_attr(n, key).and_then(non_negative_integer) {
                return Ok(JsValue::number(f64::from(v)));
            }
            let v = natural.map_or(0.0, |s| if key == "width" { s.width } else { s.height });
            Ok(JsValue::number(f64::from(v).round()))
        }
        _ => Ok(JsValue::UNDEFINED),
    }
}

fn set_img_dim(cx: &mut JsContext, t: JsValue, attr: &str, v: JsValue) -> JsResult<JsValue> {
    let n_val = cx.to_uint32(v)?;
    with_dom_node(cx, t, |_, h, n| {
        ce_attr(h, n, attr, Some(&n_val.to_string()));
        crate::elem_bindings::changed(h, n, attr);
        Ok(JsValue::UNDEFINED)
    })?;
    mutated(cx, JsValue::UNDEFINED)
}

fn img_decode(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let mark = cx.root_mark();
    cap.root(cx);
    let outcome = with_dom_node(cx, t, |vm, h, n| {
        start_held_image(h, n);
        let Some((idx, state)) = img_state(h, n) else {
            return Ok(Some(Err(h.dom_exception(vm, "EncodingError", "Image has no source"))));
        };
        match state {
            ImageState::Raster { .. } | ImageState::Svg { .. } => Ok(Some(Ok(JsValue::UNDEFINED))),
            ImageState::Failed => Ok(Some(Err(h.dom_exception(vm, "EncodingError", "Image failed to decode")))),
            ImageState::Pending => {
                h.media.decode_waiters.entry(idx).or_default().push(cap);
                Ok(None)
            }
        }
    });
    let out = match outcome {
        Ok(Some(res)) => cap.settle(cx, res),
        Ok(None) => Ok(cap.value()),
        Err(e) => cap.settle(cx, Err(e)),
    };
    cx.root_reset(mark);
    out
}

pub(crate) fn selected_image_url(h: &WebHost, n: NodeId) -> Option<Url> {
    selected_image_source(h, n).map(|(url, _)| url)
}

/// The URL an `<img>` selects and that candidate's density.
pub(crate) fn is_svg_image_element(e: &makepad_web_dom::ElementData) -> bool {
    e.ns == Namespace::Svg && e.tag == "image"
}

fn is_svg_image(dom: &makepad_web_dom::Dom, n: NodeId) -> bool {
    dom.element_data(n).is_some_and(is_svg_image_element)
}

/// The URL text an SVG `<image>` names: its `href`, else `xlink:href` (SVG 2 §7.8).
pub(crate) fn svg_image_href(h: &WebHost, n: NodeId) -> Option<String> {
    if !is_svg_image(&h.page.dom, n) { return None; }
    let href = h.svg_href(n)?.trim();
    (!href.is_empty()).then(|| href.to_owned())
}

fn selected_image_source(h: &WebHost, n: NodeId) -> Option<(Url, f32)> {
    let doc = h.owner_document(n);
    let base = if doc == h.page.doc && h.page.generation == Some(h.page.dom.generation()) {
        h.page.base.clone()
    } else { h.document_base(doc) };
    if is_svg_image(&h.page.dom, n) {
        let href = svg_image_href(h, n)?;
        return Url::parse_with_base(&href, &base).ok().map(|url| (url, 1.0));
    }
    crate::picture_src::resolve_img_source(&h.page.dom, n, &base, auto_sizes(h, n), &image_viewport(h, doc))
}

/// The slot `sizes=auto` stands for: `n`'s box as laid out, fitted as `object-fit` draws
/// into it. A connected image with no box keeps the slot it last had.
pub(crate) fn auto_sizes(h: &WebHost, n: NodeId) -> Option<SourceSize> {
    h.page.dom.element_data(n).filter(|e| crate::picture_src::allows_auto_sizes(e))?;
    laid_out_slot(h, n).or_else(|| h.is_in_active_doc(n).then(|| h.media.auto_slots.get(&n).copied())?)
}

fn laid_out_slot(h: &WebHost, n: NodeId) -> Option<SourceSize> {
    let node = h.holder_tree(n)?.find(crate::tree_build::layout_id(n))?;
    let (width, height) = (node.content_box.width, node.content_box.height);
    Some(match node.style.box_style.misc.object_fit {
        ObjectFit::Cover => SourceSize::Fit { cover: true, width, height },
        ObjectFit::Contain | ObjectFit::ScaleDown => SourceSize::Fit { cover: false, width, height },
        ObjectFit::Fill | ObjectFit::None => SourceSize::Width(width),
    })
}

/// After a layout: selects again for the `sizes=auto` images whose slot changed.
/// Costs a lookup per responsive image.
pub(crate) fn refresh_auto_sized_images(h: &mut WebHost) {
    let changed: Vec<(NodeId, SourceSize)> = h.media.responsive_images.iter()
        .filter(|&&n| h.page.dom.element_data(n).is_some_and(crate::picture_src::allows_auto_sizes))
        .filter_map(|&n| Some((n, laid_out_slot(h, n)?)))
        .filter(|(n, slot)| h.media.auto_slots.get(n) != Some(slot))
        .collect();
    for (n, slot) in changed {
        h.media.auto_slots.insert(n, slot);
        image_src_changed(h, n);
    }
}

/// Frame documents are separate DOM roots. Include the selected resources in their load barrier.
pub(crate) fn discover_frame_images(s: &mut PageSession, iframe: NodeId, doc: NodeId, load_id: u64, events: &mut Events) -> bool {
    let dom = &s.host.page.dom;
    if !dom.descendants(doc).any(|n| dom.is_element(n, Namespace::Html, "img") && crate::picture_src::responsive(dom, n)) {
        return crate::frames_nav::discover_frame_images(s, iframe, doc, load_id, events);
    }
    let imgs: Vec<_> = dom.descendants(doc).filter(|&n| dom.is_element(n, Namespace::Html, "img")).collect();
    let mut pending = HashSet::new();
    for img in imgs {
        image_src_changed(&mut s.host, img);
        if let Some((idx, ImageState::Pending)) = img_state(&s.host, img) { pending.insert(idx); }
    }
    let dom = &s.host.page.dom;
    let buttons: Vec<_> = dom.descendants(doc)
        .filter(|&n| dom.element_data(n).is_some_and(crate::svg_embed::is_image_button)).collect();
    for button in buttons {
        crate::frames::load_hinted(&mut s.host, button);
        if let Some((idx, ImageState::Pending)) = img_state(&s.host, button) { pending.insert(idx); }
    }
    if pending.is_empty() { return false; }
    s.host.frames.pending_images.insert(iframe, (load_id, pending));
    s.after_turn(events);
    true
}

pub(crate) fn picture_attr_changed(h: &mut WebHost, n: NodeId, key: &str) {
    let dom = &h.page.dom;
    if is_svg_image(dom, n) {
        if matches!(key, "href" | "crossorigin") { restart_image(h, n); }
        return;
    }
    // Turning eager is no relevant mutation: it resumes the held load.
    if key == "loading" && dom.is_element(n, Namespace::Html, "img") {
        if !crate::lazy_images::is_lazy(h, n) { start_held_image(h, n); }
        return;
    }
    if !matches!(key, "src" | "srcset" | "sizes" | "media" | "type" | "crossorigin" | "referrerpolicy") { return; }
    if dom.is_element(n, Namespace::Html, "img") {
        match key {
            "src" | "srcset" | "sizes" => restart_image(h, n),
            // Fires again only when the CORS or referrer state itself changed.
            "crossorigin" | "referrerpolicy" => image_src_changed(h, n),
            _ => {}
        }
    } else if matches!(key, "srcset" | "sizes" | "media" | "type") {
        for img in images_after_source(dom, n) { restart_image(h, img); }
    }
}

/// The `<img>`s a `<picture>`'s `<source>` applies to: its following siblings.
fn images_after_source(dom: &makepad_web_dom::Dom, source: NodeId) -> Vec<NodeId> {
    let picture = dom.parent(source).filter(|&p| dom.is_element(p, Namespace::Html, "picture"));
    let Some(picture) = picture.filter(|_| dom.is_element(source, Namespace::Html, "source")) else { return Vec::new() };
    dom.children(picture).skip_while(|&c| c != source).filter(|&c| dom.is_element(c, Namespace::Html, "img")).collect()
}

/// Records the images that inserting `n` into, or removing it from, its `<picture>` changes.
pub(crate) fn picture_child_mutated(h: &mut WebHost, n: NodeId) {
    let dom = &h.page.dom;
    // A media element selects among its `<source>` children once the mutation is done.
    let in_media = |p| dom.is_element(p, Namespace::Html, "video") || dom.is_element(p, Namespace::Html, "audio");
    if dom.is_element(n, Namespace::Html, "source") && dom.parent(n).is_some_and(in_media) {
        h.media.image_updates.push(n);
        return;
    }
    // An `<image>` outside any `<svg>` dirties no picture walk: its insertion loads it.
    if is_svg_image(dom, n) {
        h.media.image_updates.push(n);
        return;
    }
    if !dom.parent(n).is_some_and(|p| dom.is_element(p, Namespace::Html, "picture")) { return; }
    if dom.is_element(n, Namespace::Html, "img") {
        h.media.image_updates.push(n);
    } else {
        let imgs = images_after_source(dom, n);
        h.media.image_updates.extend(imgs);
    }
}

pub(crate) fn run_image_updates(h: &mut WebHost) {
    for n in std::mem::take(&mut h.media.image_updates) {
        // A `<picture>` records its images, so a `<source>` here is a media element's.
        if h.page.dom.is_element(n, Namespace::Html, "source") {
            crate::html_media::source_mutated(h, n);
        } else {
            restart_image(h, n);
        }
    }
}

/// HTML "relevant mutations": the element fetches its image again and fires anew, even for
/// the URL it already shows.
fn restart_image(h: &mut WebHost, n: NodeId) {
    if h.media.notified.remove(&n).is_some() {
        h.media.pending_events.retain(|(node, _)| *node != n);
    }
    image_src_changed(h, n);
}

/// The responsive images of the frame document `doc`, after its viewport changed.
pub(crate) fn refresh_frame_images(h: &mut WebHost, doc: NodeId) {
    let imgs: Vec<_> = h.media.responsive_images.iter().copied().filter(|&n| h.owner_document(n) == doc).collect();
    h.media.environment_change = true;
    for img in imgs { image_src_changed(h, img); }
    h.media.environment_change = false;
}

/// The viewport an image of `doc` selects its source for: a frame document's is its own.
fn image_viewport(h: &WebHost, doc: NodeId) -> ViewportCtx {
    let mut vp = h.media_ctx();
    if let Some(iframe) = h.frames.frame_of_doc(doc) {
        let size = h.frame_viewport_size(iframe);
        (vp.width, vp.height, vp.dark_mode) = (size.width, size.height, h.prefers_dark_in(Some(iframe)));
    }
    vp
}

pub(crate) fn refresh_responsive_images(h: &mut WebHost) {
    let imgs: Vec<_> = h.media.responsive_images.iter().copied().collect();
    for img in imgs { image_src_changed(h, img); }
}

pub(crate) fn track_responsive(h: &mut WebHost, n: NodeId) {
    if crate::picture_src::responsive(&h.page.dom, n) {
        h.media.responsive_images.insert(n);
        h.page.traits.viewport = true;
    } else { h.media.responsive_images.remove(&n); }
}

pub(crate) fn image_src_changed(h: &mut WebHost, n: NodeId) {
    track_responsive(h, n);
    let Some((url, density)) = selected_image_source(h, n) else {
        if let Some(idx) = h.media.node_image.remove(&n) { h.media.released_images.insert(idx); }
        h.media.notified.remove(&n);
        h.media.pending_events.retain(|(node, _)| *node != n);
        h.page.pictures.images.remove(&n);
        if !h.media.environment_change && h.page.dom.get_attr(n, "src").is_some_and(|s| !s.trim().is_empty()) {
            h.media.pending_events.push_back((n, "error"));
        }
        relayout_picture_box(h, n);
        return;
    };
    if crate::lazy_images::defer(h, n) {
        // What was selected is what turning eager fetches.
        h.media.lazy_images.insert(n, Some((url, density)));
        return;
    }
    load_image(h, n, url, density);
}

/// Starts held lazy `<img>` `n` now, wherever it is: its `decode()` waits for the picture.
fn start_held_image(h: &mut WebHost, n: NodeId) {
    let Some(held) = h.media.lazy_images.remove(&n) else { return };
    if let Some((url, density)) = held.or_else(|| selected_image_source(h, n)) { load_image(h, n, url, density); }
}

fn load_image(h: &mut WebHost, n: NodeId, url: Url, density: f32) {
    let key = url.to_string();
    let cors = crate::session_ext::CorsSetting::from_attr(h.page.dom.get_attr(n, "crossorigin"));
    let idx = h.request_image_for(h.owner_document(n), url, cors);
    let rescaled = h.page.pictures.densities.get(&n).copied().unwrap_or(1.0) != density;
    if rescaled { h.page.pictures.set_density(n, density); }
    if rescaled || h.media.node_image.get(&n) != Some(&idx) { relayout_picture_box(h, n); }
    if h.is_in_active_doc(n) {
        h.page.pictures.images.insert(n, idx);
    }
    register_img_waiter(h, n, idx, &key);
}

const REFERRER_POLICIES: [&str; 8] = ["no-referrer", "no-referrer-when-downgrade", "origin",
    "origin-when-cross-origin", "same-origin", "strict-origin", "strict-origin-when-cross-origin", "unsafe-url"];

pub(crate) fn register_img_waiter(h: &mut WebHost, n: NodeId, idx: usize, resolved_url: &str) {
    if let Some(old) = h.media.node_image.insert(n, idx).filter(|&old| old != idx) {
        h.media.released_images.insert(old);
    }
    // The request's CORS and referrer states are part of what was asked for.
    let cors = crate::session_ext::CorsSetting::from_attr(h.page.dom.get_attr(n, "crossorigin"));
    let policy = h.page.dom.get_attr(n, "referrerpolicy").map(str::to_ascii_lowercase)
        .filter(|p| REFERRER_POLICIES.contains(&p.as_str())).unwrap_or_default();
    let request = format!("{cors:?} {policy} {resolved_url}");
    if h.media.notified.get(&n).is_some_and(|prev| *prev == request) {
        return;
    }
    if h.media.notified.insert(n, request).is_some() {
        h.media.pending_events.retain(|(node, _)| *node != n);
    }
    match h.page.pictures.states.get(idx).copied() {
        Some(ImageState::Pending) => {
            let list = h.media.img_waiters.entry(idx).or_default();
            if !list.contains(&n) { list.push(n); }
            if h.media.environment_change { h.media.quiet_errors.insert(n); } else { h.media.quiet_errors.remove(&n); }
        }
        Some(ImageState::Raster { .. } | ImageState::Svg { .. }) => {
            h.media.pending_events.push_back((n, "load"));
        }
        Some(ImageState::Failed) => {
            if !h.media.environment_change { h.media.pending_events.push_back((n, "error")); }
        }
        None => {}
    }
}


// ----- CanvasRenderingContext2D.drawImage -----

/// Restores a CORS-same-origin raster's stored pixel order from its decoded, upright pixels.
pub(crate) fn stored_rgba(pictures: &Pictures, idx: usize) -> Option<(u32, u32, Vec<u8>)> {
    let orientation = *pictures.exif.get(&idx)?;
    let (w, h, rgba) = pictures.raster_rgba.get(&idx)?;
    let turn = makepad_image_decode::inverse_exif_orientation(u16::from(orientation));
    let (stored, w, h) = makepad_image_decode::orient_rgba(rgba, *w as usize, *h as usize, turn)?;
    Some((w as u32, h as u32, stored))
}

fn canvas_draw_image(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.len() < 3 {
        return Err(cx.vm.type_error("drawImage requires at least 3 arguments"));
    }
    let dst_node = with_host(cx, |vm, h| h.node(vm, t, HostClass::CanvasContext2d))?;
    let mut nums = [0.0f32; 8];
    let n_coords = match a.len() {
        3 | 4 => 2,
        5..=8 => 4,
        _ => 8,
    };
    for i in 0..n_coords {
        nums[i] = cx.to_number(a[i + 1])? as f32;
        if !nums[i].is_finite() {
            return Ok(JsValue::UNDEFINED);
        }
    }
    // A source with no pixels yet draws nothing; an unusable one throws.
    let source = crate::elem_bindings::image_source(cx, a[0], dst_node)?;
    let (_, h) = host_parts(cx)?;
    let Some(source) = source else { return Ok(JsValue::UNDEFINED); };
    let (sw_u, sh_u) = source.size;
    if sw_u == 0 || sh_u == 0 { return Ok(JsValue::UNDEFINED); }
    let (w, ht) = source.intrinsic;
    // The script's crop coordinates and default destination are in the
    // image's natural space, even with a display-sized backing.
    let (sx, sy, sw, sh, dx, dy, dw, dh) = match n_coords {
        2 => (0.0, 0.0, w, ht, nums[0], nums[1], w, ht),
        4 => (0.0, 0.0, w, ht, nums[0], nums[1], nums[2], nums[3]),
        _ => (nums[0], nums[1], nums[2], nums[3], nums[4], nums[5], nums[6], nums[7]),
    };
    let (x, y) = (sw_u as f32 / w, sh_u as f32 / ht);
    if let Some(surface) = h.canvases.get_mut(&dst_node) {
        // A source the page may not read taints the destination: it can no longer be read back.
        surface.origin_clean &= source.clean;
        CanvasSurface::draw_image_rgba(surface, sw_u, sh_u, &source.pixels, sx*x, sy*y, sw*x, sh*y, dx, dy, dw, dh);
    }
    Ok(JsValue::UNDEFINED)
}

// ----- HTMLDialogElement -----

fn dialog_focus_target(dom: &makepad_web_dom::Dom, dialog: NodeId) -> Option<NodeId> {
    let autofocus = dom.descendants(dialog).find(|&n| {
        n != dialog && dom.element_data(n).is_some_and(|e| e.attr("autofocus").is_some())
    });
    if autofocus.is_some() {
        return autofocus;
    }
    dom.descendants(dialog).find(|&n| {
        n != dialog && dom.element_data(n).is_some_and(|e| {
            e.is_html("button") || e.is_html("input") || e.is_html("select") || e.is_html("textarea")
                || (e.is_html("a") && e.attr("href").is_some())
                || e.attr("tabindex").is_some()
        })
    })
}

fn dialog_show(cx: &mut JsContext, t: JsValue, modal: bool) -> JsResult<JsValue> {
    with_dom_node(cx, t, |vm, h, n| {
        if h.page.dom.has_attr(n, "open") {
            if modal && !h.media.modal_dialogs.contains(&n) {
                return Err(h.dom_exception(vm, "InvalidStateError", "Dialog is already open non-modally"));
            }
            return Ok(JsValue::UNDEFINED);
        }
        if modal && !h.is_in_active_doc(n) {
            return Err(h.dom_exception(vm, "InvalidStateError", "Dialog is not connected"));
        }
        ce_attr(h, n, "open", Some(""));
        if modal { h.dirty.style |= h.media.modal_dialogs.insert(n); }
        if let Some(target) = dialog_focus_target(&h.page.dom, n) {
            crate::hover_fast::clear_focus(h);
            h.input.focus_nav_start = None;
            h.input.carousel.focused_pseudo = None;
            crate::hover_fast::give_focus(h, target);
        }
        Ok(JsValue::UNDEFINED)
    })?;
    mutated(cx, JsValue::UNDEFINED)
}

fn dialog_close(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let rv = if !arg(a, 0).is_undefined() { Some(cx.to_string(a[0])?.to_string()) } else { None };
    let n = node_receiver(cx, t)?;
    close_dialog(cx, n, rv)?;
    Ok(JsValue::UNDEFINED)
}

/// Closes the dialog `n`, if it is open, with the result `rv`.
pub(crate) fn close_dialog(cx: &mut JsContext, n: NodeId, rv: Option<String>) -> JsResult<()> {
    let closed = with_host(cx, |_, h| {
        if !h.page.dom.has_attr(n, "open") {
            return Ok(false);
        }
        if let Some(val) = rv {
            h.media.dialog_return_values.insert(n, val);
        }
        ce_attr(h, n, "open", None);
        h.dirty.style |= h.media.modal_dialogs.remove(&n);
        if h.input.focus.is_some_and(|f| h.page.dom.contains(n, f)) {
            crate::hover_fast::clear_focus(h);
        }
        h.media.pending_events.push_back((n, "close"));
        Ok(true)
    })?;
    if closed { mutated(cx, JsValue::UNDEFINED)?; }
    Ok(())
}


#[allow(dead_code)]
fn _keep_js_exception(_: JsException) {}

#[path = "media_sheets.rs"] mod media_sheets;
pub(crate) use media_sheets::{register_link_preload_image, register_link_stylesheet, register_style_element};
