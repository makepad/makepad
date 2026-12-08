#![forbid(unsafe_code)]
//! `HTMLImageElement` (`new Image()`, `naturalWidth`/`naturalHeight`, `complete`, `decode()`,
//! `load`/`error` events), `CanvasRenderingContext2D.drawImage()`, `<link>` `load`/`error`
//! (stylesheets & `rel=preload`), `new Option()`, and `HTMLDialogElement` (`show`/`showModal`/`close`).
use crate::canvas2d::CanvasSurface;
use crate::charset;
use crate::custom_elements_js::{mutated, set_attr as ce_attr};
use crate::dom_bindings::reserve;
use crate::fetch_js::Capability;
use crate::fetch_worker::DecodedPayload;
use crate::js_host::{accessor, arg, field, method, with_host, HostClass, WebHost};
use crate::session::{console, Events, PageSession};
use crate::tree_build::{layout_id, ImageState};
use crate::{ResourceOp, RuntimeEvent};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsException, JsValue};
use makepad_web_dom::{Namespace, NodeId, PseudoState};
use makepad_web_net::Url;
use makepad_web_types::{ImageHandle, Size, SvgHandle};
use std::collections::{HashMap, HashSet, VecDeque};

/// Max total decoded RGBA bytes kept for `ctx.drawImage(img, ...)`.
const MAX_CACHED_IMAGE_RGBA_BYTES: usize = 64 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct MediaState {
    pub responsive_images: HashSet<NodeId>,
    /// Image index -> `<img>` nodes waiting for `load` / `error`.
    pub img_waiters: HashMap<usize, Vec<NodeId>>,
    /// Image index -> `<link rel="preload" as="image">` nodes waiting for `load` / `error`.
    pub link_waiters: HashMap<usize, Vec<NodeId>>,
    /// Stylesheet URL -> `<link rel="stylesheet">` nodes waiting for `load` / `error`.
    pub sheet_waiters: HashMap<String, Vec<NodeId>>,
    /// `<style>` node -> pending `@import` URL keys before firing `load`.
    pub style_waiters: HashMap<NodeId, HashSet<String>>,
    /// `<style>` node -> last notified text content.
    pub style_notified: HashMap<NodeId, String>,
    /// Image index -> `img.decode()` promise capabilities waiting on decode.
    pub decode_waiters: HashMap<usize, Vec<Capability>>,
    /// NodeId -> image index (retained for detached `new Image()` elements too).
    pub node_image: HashMap<NodeId, usize>,
    /// Tracks `(node, resolved_url)` already scheduled/notified so we fire once per src/href.
    pub notified: HashMap<NodeId, String>,
    /// Queued `(target, event_name)` for already-cached resources (delivered asynchronously).
    pub pending_events: VecDeque<(NodeId, &'static str)>,
    /// `HTMLDialogElement` return values and modal open set.
    pub dialog_return_values: HashMap<NodeId, String>,
    pub modal_dialogs: HashSet<NodeId>,
    pub open_popovers: HashSet<NodeId>,
    /// Total cached RGBA bytes in `page.pictures.raster_rgba`.
    pub cached_rgba_bytes: usize,
}

impl MediaState {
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
    }

    pub fn prune(&mut self, freed: &HashSet<NodeId>) {
        for nodes in self.img_waiters.values_mut() { nodes.retain(|n| !freed.contains(n)); }
        self.img_waiters.retain(|_, v| !v.is_empty());
        for nodes in self.link_waiters.values_mut() { nodes.retain(|n| !freed.contains(n)); }
        self.link_waiters.retain(|_, v| !v.is_empty());
        for nodes in self.sheet_waiters.values_mut() { nodes.retain(|n| !freed.contains(n)); }
        self.sheet_waiters.retain(|_, v| !v.is_empty());
        self.style_waiters.retain(|n, _| !freed.contains(n));
        self.style_notified.retain(|n, _| !freed.contains(n));
        self.responsive_images.retain(|n| !freed.contains(n));
        self.node_image.retain(|n, _| !freed.contains(n));
        self.notified.retain(|n, _| !freed.contains(n));
        self.pending_events.retain(|(n, _)| !freed.contains(n));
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
    field(vm, vm.global, "Image", JsValue::from_obj(img_ctor));

    // Global `Option` constructor (`new Option(text, value, defaultSelected, selected)`).
    let opt_ctor = vm.new_native_fn("Option", 0, new_option_element, true);
    field(vm, vm.global, "Option", JsValue::from_obj(opt_ctor));
    let opt = h.protos["HTMLOptionElement"];
    accessor(
        vm,
        opt,
        "text",
        Some(|cx, t, _| {
            with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                let raw = h.page.dom.text_content(n);
                let out: String = raw.split_ascii_whitespace().collect::<Vec<_>>().join(" ");
                Ok(vm.new_string(&out))
            })
        }),
        Some(|cx, t, a| {
            let s = cx.to_string(arg(a, 0))?.to_string();
            with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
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
            })
        }),
    );
    accessor(
        vm,
        opt,
        "defaultSelected",
        Some(|cx, t, _| {
            with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                Ok(JsValue::from_bool(h.page.dom.get_attr(n, "selected").is_some()))
            })
        }),
        Some(|cx, t, a| {
            let on = cx.vm.truthy(arg(a, 0));
            with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                if on {
                    h.page.dom.set_attr(n, "selected", "");
                } else {
                    h.page.dom.remove_attr(n, "selected");
                }
                h.dirty.style = true;
                h.dirty.layout = true;
                Ok(JsValue::UNDEFINED)
            })
        }),
    );

    let img = h.protos["HTMLImageElement"];
    accessor(vm, img, "naturalWidth", Some(|cx, t, _| img_metric(cx, t, "naturalWidth")), None);
    accessor(vm, img, "naturalHeight", Some(|cx, t, _| img_metric(cx, t, "naturalHeight")), None);
    accessor(vm, img, "width", Some(|cx, t, _| img_metric(cx, t, "width")), Some(|cx, t, a| set_img_dim(cx, t, "width", arg(a, 0))));
    accessor(vm, img, "height", Some(|cx, t, _| img_metric(cx, t, "height")), Some(|cx, t, a| set_img_dim(cx, t, "height", arg(a, 0))));
    accessor(vm, img, "complete", Some(|cx, t, _| img_metric(cx, t, "complete")), None);
    accessor(vm, img, "currentSrc", Some(|cx, t, _| img_metric(cx, t, "currentSrc")), None);
    for (prop_name, attr_name) in [
        ("alt", "alt"), ("crossOrigin", "crossorigin"), ("decoding", "decoding"),
        ("loading", "loading"), ("referrerPolicy", "referrerpolicy"), ("srcset", "srcset"), ("sizes", "sizes"),
    ] {
        accessor(
            vm,
            img,
            prop_name,
            Some(match attr_name {
                "alt" => |cx, t, _| str_attr(cx, t, "alt"),
                "crossorigin" => |cx, t, _| str_attr(cx, t, "crossorigin"),
                "decoding" => |cx, t, _| str_attr(cx, t, "decoding"),
                "loading" => |cx, t, _| str_attr(cx, t, "loading"),
                "referrerpolicy" => |cx, t, _| str_attr(cx, t, "referrerpolicy"),
                "srcset" => |cx, t, _| str_attr(cx, t, "srcset"),
                _ => |cx, t, _| str_attr(cx, t, "sizes"),
            }),
            Some(match attr_name {
                "alt" => |cx, t, a| set_str_attr(cx, t, "alt", arg(a, 0)),
                "crossorigin" => |cx, t, a| set_str_attr(cx, t, "crossorigin", arg(a, 0)),
                "decoding" => |cx, t, a| set_str_attr(cx, t, "decoding", arg(a, 0)),
                "loading" => |cx, t, a| set_str_attr(cx, t, "loading", arg(a, 0)),
                "referrerpolicy" => |cx, t, a| set_str_attr(cx, t, "referrerpolicy", arg(a, 0)),
                "srcset" => |cx, t, a| set_str_attr(cx, t, "srcset", arg(a, 0)),
                _ => |cx, t, a| set_str_attr(cx, t, "sizes", arg(a, 0)),
            }),
        );
    }
    method(vm, img, "decode", 0, img_decode);
    let source = h.protos["HTMLSourceElement"];
    macro_rules! source_attr {
        ($name:literal) => {
            accessor(vm, source, $name, Some(|cx,t,_| str_attr(cx,t,$name)),
                Some(|cx,t,a| set_str_attr(cx,t,$name,arg(a,0))));
        };
    }
    source_attr!("srcset");
    source_attr!("sizes");
    source_attr!("media");

    // CanvasRenderingContext2D.drawImage & getContextAttributes
    let ctx = h.protos["CanvasRenderingContext2D"];
    method(vm, ctx, "drawImage", 3, canvas_draw_image);
    method(vm, ctx, "getContextAttributes", 0, |cx, t, _| {
        with_host(cx, |vm, h| {
            h.node(vm, t, HostClass::CanvasContext2d)?;
            let obj = vm.new_object();
            field(vm, obj, "alpha", JsValue::TRUE);
            let cs = vm.new_string("srgb");
            field(vm, obj, "colorSpace", cs);
            field(vm, obj, "desynchronized", JsValue::FALSE);
            field(vm, obj, "willReadFrequently", JsValue::FALSE);
            Ok(JsValue::from_obj(obj))
        })
    });

    // HTMLElement.autofocus reflector
    accessor(
        vm,
        h.protos["HTMLElement"],
        "autofocus",
        Some(|cx, t, _| with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            Ok(JsValue::from_bool(h.page.dom.has_attr(n, "autofocus")))
        })),
        Some(|cx, t, a| {
            let on = cx.vm.truthy(arg(a, 0));
            with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                ce_attr(h, n, "autofocus", on.then_some(""));
                Ok(JsValue::UNDEFINED)
            })?;
            mutated(cx, JsValue::UNDEFINED)
        }),
    );

    // HTMLDialogElement (`open`, `returnValue`, `show`, `showModal`, `close`)
    let dialog = h.protos["HTMLDialogElement"];
    accessor(
        vm,
        dialog,
        "open",
        Some(|cx, t, _| with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            Ok(JsValue::from_bool(h.page.dom.has_attr(n, "open")))
        })),
        Some(|cx, t, a| {
            let on = cx.vm.truthy(arg(a, 0));
            with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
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
        Some(|cx, t, _| with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            Ok(vm.new_string(h.media.dialog_return_values.get(&n).map_or("", String::as_str)))
        })),
        Some(|cx, t, a| {
            let val = cx.to_string(arg(a, 0))?.to_string();
            with_host(cx, |vm, h| {
                let n = h.node(vm, t, HostClass::Node)?;
                h.media.dialog_return_values.insert(n, val);
                Ok(JsValue::UNDEFINED)
            })
        }),
    );
    method(vm, dialog, "show", 0, |cx, t, _| dialog_show(cx, t, false));
    method(vm, dialog, "showModal", 0, |cx, t, _| dialog_show(cx, t, true));
    method(vm, dialog, "close", 0, dialog_close);
}

fn str_attr(cx: &mut JsContext, t: JsValue, attr: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        Ok(vm.new_string(h.page.dom.get_attr(n, attr).unwrap_or("")))
    })
}

fn set_str_attr(cx: &mut JsContext, t: JsValue, attr: &str, v: JsValue) -> JsResult<JsValue> {
    let val = cx.to_string(v)?.to_string();
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        ce_attr(h, n, attr, Some(&val));
        crate::elem_bindings::changed(h, n, attr);
        Ok(JsValue::UNDEFINED)
    })?;
    mutated(cx, JsValue::UNDEFINED)
}

fn new_image_element(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("Image requires new"));
    }
    let w = if !arg(a, 0).is_undefined() { Some(cx.to_uint32(a[0])?) } else { None };
    let h_dim = if !arg(a, 1).is_undefined() { Some(cx.to_uint32(a[1])?) } else { None };
    with_host(cx, |vm, h| {
        reserve(vm, h, 1)?;
        let n = h.page.dom.create_element(Namespace::Html, "img");
        h.detached_roots.insert(n);
        let doc = crate::frames_nav::caller_doc(vm, h).unwrap_or(h.page.doc);
        h.set_owner(n, doc);
        if let Some(w) = w { h.page.dom.set_attr(n, "width", &w.to_string()); }
        if let Some(hd) = h_dim { h.page.dom.set_attr(n, "height", &hd.to_string()); }
        Ok(h.wrap_node(vm, n))
    })
}

fn new_option_element(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("Option requires new"));
    }
    let text = if arg(a, 0).is_undefined() { String::new() } else { cx.to_string(a[0])?.to_string() };
    let val = if arg(a, 1).is_undefined() { None } else { Some(cx.to_string(a[1])?.to_string()) };
    let default_selected = cx.vm.truthy(arg(a, 2));
    let selected = !arg(a, 3).is_undefined() && cx.vm.truthy(a[3]);
    with_host(cx, |vm, h| {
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
    })
}

/// The state of picture `idx` once `payload` decoded, and the op that hands its pixels (or SVG
/// source) to the renderer under a fresh handle. Raster pixels are also kept for
/// `drawImage()` while they fit the cache.
pub(crate) fn decoded_picture_state(h: &mut WebHost, idx: usize, payload: DecodedPayload) -> (ImageState, Option<ResourceOp>) {
    match payload {
        DecodedPayload::ImageRgba { width, height, rgba, exif_orientation } => {
            let handle = ImageHandle(h.worker.handle());
            if exif_orientation > 1 {
                h.page.pictures.exif.insert(idx, exif_orientation);
            }
            if h.media.cached_rgba_bytes.saturating_add(rgba.len()) <= MAX_CACHED_IMAGE_RGBA_BYTES {
                h.media.cached_rgba_bytes += rgba.len();
                h.page.pictures.raster_rgba.insert(idx, (width, height, rgba.clone()));
            }
            let state = ImageState::Raster { handle, size: Size::new(width as f32, height as f32) };
            (state, Some(ResourceOp::PutImageRgba { handle, width, height, rgba }))
        }
        DecodedPayload::Svg { width, height, intrinsic, source } => {
            let handle = SvgHandle(h.worker.handle());
            h.page.pictures.svg_text.insert(idx, source.clone());
            (ImageState::Svg { handle, size: Size::new(width, height), intrinsic }, Some(ResourceOp::PutSvg { handle, source }))
        }
        _ => (ImageState::Failed, None),
    }
}

fn img_state(h: &WebHost, n: NodeId) -> Option<(usize, ImageState)> {
    let idx = h.page.pictures.images.get(&n).copied().or_else(|| h.media.node_image.get(&n).copied())?;
    Some((idx, *h.page.pictures.states.get(idx)?))
}

fn img_metric(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let natural = img_state(h, n).and_then(|(_, st)| match st {
            ImageState::Raster { size, .. } | ImageState::Svg { size, .. } => Some(h.page.pictures.density_scaled(n, size)),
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
                if h.page.dom.is_connected(h.page.doc, n) {
                    h.ensure_layout_for_js();
                    if let Some(b) = h.paint_tree.find(layout_id(n)) {
                        let v = if key == "width" { b.content_box.width } else { b.content_box.height };
                        return Ok(JsValue::number(f64::from(v).round()));
                    }
                }
                if let Some(v) = h.page.dom.get_attr(n, key).and_then(|s| s.trim().parse::<u32>().ok()) {
                    return Ok(JsValue::number(f64::from(v)));
                }
                let v = natural.map_or(0.0, |s| if key == "width" { s.width } else { s.height });
                Ok(JsValue::number(f64::from(v).round()))
            }
            _ => Ok(JsValue::UNDEFINED),
        }
    })
}

fn set_img_dim(cx: &mut JsContext, t: JsValue, attr: &str, v: JsValue) -> JsResult<JsValue> {
    let n_val = cx.to_uint32(v)?;
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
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
    let outcome = with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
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
        Ok(None) => Ok(JsValue::from_obj(cap.promise())),
        Err(e) => cap.settle(cx, Err(e)),
    };
    cx.root_reset(mark);
    out
}

fn selected_image_url(h: &WebHost, n: NodeId) -> Option<Url> {
    selected_image_source(h, n).map(|(url, _)| url)
}

/// The URL an `<img>` selects and that candidate's density.
fn selected_image_source(h: &WebHost, n: NodeId) -> Option<(Url, f32)> {
    let doc = h.owner_document(n);
    let base = if doc == h.page.doc && h.page.generation == Some(h.page.dom.generation()) {
        h.page.base.clone()
    } else { h.document_base(doc) };
    crate::picture_src::resolve_img_source(&h.page.dom, n, &base, &h.media_ctx())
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
    if pending.is_empty() { return false; }
    s.host.frames.pending_images.insert(iframe, (load_id, pending));
    s.after_turn(events);
    true
}

pub(crate) fn picture_attr_changed(h: &mut WebHost, n: NodeId, key: &str) {
    if !matches!(key, "src" | "srcset" | "sizes" | "media" | "type") { return; }
    let dom = &h.page.dom;
    if dom.is_element(n, Namespace::Html, "img") && matches!(key, "src" | "srcset" | "sizes") {
        image_src_changed(h, n);
    } else if dom.is_element(n, Namespace::Html, "source") {
        if let Some(p) = dom.parent(n).filter(|&p| dom.is_element(p, Namespace::Html, "picture")) {
            let imgs: Vec<_> = dom.children(p).skip_while(|&c| c != n)
                .filter(|&c| dom.is_element(c, Namespace::Html, "img")).collect();
            for img in imgs { image_src_changed(h, img); }
        }
    }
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
        h.media.node_image.remove(&n);
        h.media.notified.remove(&n);
        h.media.pending_events.retain(|(node, _)| *node != n);
        h.page.pictures.images.remove(&n);
        if h.page.dom.get_attr(n, "src").is_some_and(|s| !s.trim().is_empty()) {
            h.media.pending_events.push_back((n, "error"));
        }
        h.dirty.layout = true;
        return;
    };
    let key = url.to_string();
    let cors = crate::session_ext::CorsSetting::from_attr(h.page.dom.get_attr(n, "crossorigin"));
    let idx = h.request_image_for(h.owner_document(n), url, cors);
    if h.media.node_image.get(&n) != Some(&idx) {
        h.dirty.layout = true;
        if let Some(f) = h.frames.frame_of_doc(h.owner_document(n)).and_then(|f| h.frames.by_iframe.get_mut(&f)) {
            f.render.dirty_layout = true;
        }
    }
    if h.page.pictures.densities.get(&n).copied().unwrap_or(1.0) != density {
        h.page.pictures.set_density(n, density);
        h.dirty.layout = true;
    }
    if h.is_in_active_doc(n) {
        h.page.pictures.images.insert(n, idx);
    }
    register_img_waiter(h, n, idx, &key);
}

pub(crate) fn register_img_waiter(h: &mut WebHost, n: NodeId, idx: usize, resolved_url: &str) {
    h.media.node_image.insert(n, idx);
    if h.media.notified.get(&n).is_some_and(|prev| prev == resolved_url) {
        return;
    }
    if h.media.notified.insert(n, resolved_url.to_owned()).is_some() {
        h.media.pending_events.retain(|(node, _)| *node != n);
    }
    match h.page.pictures.states.get(idx).copied() {
        Some(ImageState::Pending) => {
            let list = h.media.img_waiters.entry(idx).or_default();
            if !list.contains(&n) { list.push(n); }
        }
        Some(ImageState::Raster { .. } | ImageState::Svg { .. }) => {
            h.media.pending_events.push_back((n, "load"));
        }
        Some(ImageState::Failed) => {
            h.media.pending_events.push_back((n, "error"));
        }
        None => {}
    }
}

pub(crate) fn register_link_preload_image(h: &mut WebHost, n: NodeId, url: Url) {
    let key = url.to_string();
    if h.media.notified.get(&n).is_some_and(|prev| prev == &key) {
        return;
    }
    h.media.notified.insert(n, key);
    let cors = crate::session_ext::CorsSetting::from_attr(h.page.dom.get_attr(n, "crossorigin"));
    let idx = h.request_image_for(h.owner_document(n), url, cors);
    match h.page.pictures.states.get(idx).copied() {
        Some(ImageState::Pending) => {
            let list = h.media.link_waiters.entry(idx).or_default();
            if !list.contains(&n) { list.push(n); }
        }
        Some(ImageState::Raster { .. } | ImageState::Svg { .. }) => {
            h.media.pending_events.push_back((n, "load"));
        }
        Some(ImageState::Failed) => {
            h.media.pending_events.push_back((n, "error"));
        }
        None => {}
    }
}

pub(crate) fn register_link_stylesheet(h: &mut WebHost, n: NodeId, url: &Url) {
    let key = url.to_string();
    if h.media.notified.get(&n).is_some_and(|prev| prev == &key) {
        return;
    }
    h.media.notified.insert(n, key.clone());
    if h.page.sheet_cache.contains_key(&key) {
        h.media.pending_events.push_back((n, "load"));
    } else {
        let list = h.media.sheet_waiters.entry(key).or_default();
        if !list.contains(&n) { list.push(n); }
    }
}

pub(crate) fn register_style_element(h: &mut WebHost, n: NodeId, css: String) {
    if h.media.style_notified.get(&n).is_some_and(|prev| prev == &css) {
        return;
    }
    h.media.style_notified.insert(n, css.clone());
    let sheet = makepad_web_css::parse_stylesheet(&css);
    let mut pending = HashSet::new();
    for import in sheet.imports() {
        if let Ok(url) = Url::parse_with_base(&import.url, &h.page.base) {
            let key = url.to_string();
            if !h.page.sheet_cache.contains_key(&key) {
                pending.insert(key);
            }
        }
    }
    if pending.is_empty() {
        h.media.style_waiters.remove(&n);
        h.media.pending_events.push_back((n, "load"));
    } else {
        h.media.style_waiters.insert(n, pending);
    }
}

// ----- CanvasRenderingContext2D.drawImage -----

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
    with_host(cx, |vm, h| {
        let src_node = h.node(vm, a[0], HostClass::Node)?;
        let src_data: Option<(u32, u32, Vec<u8>)> = if h.page.dom.element_data(src_node).is_some_and(|e| e.is_html("canvas")) {
            if let Some(c) = h.canvases.get(&src_node) {
                Some((c.width, c.height, c.rgba.clone()))
            } else if let Some(read) = crate::gpu_bridge::readback(h, src_node) {
                Some(read)
            } else {
                let (w, ht) = crate::canvas2d::canvas_dimensions(h.page.dom.element_data(src_node).unwrap());
                Some((w, ht, vec![0; w as usize * ht as usize * 4]))
            }
        } else if h.page.dom.element_data(src_node).is_some_and(|e| e.is_html("img")) {
            img_state(h, src_node).and_then(|(idx, _)| h.page.pictures.raster_rgba.get(&idx).cloned())
        } else if h.page.dom.element_data(src_node).is_some_and(|e| e.is_html("video")) {
            h.media_playback.video_frame_rgba(src_node)
        } else {
            return Err(vm.type_error("Unsupported drawImage source"));
        };
        let Some((sw_u, sh_u, rgba)) = src_data else { return Ok(JsValue::UNDEFINED); };
        if sw_u == 0 || sh_u == 0 { return Ok(JsValue::UNDEFINED); }
        let (sx, sy, sw, sh, dx, dy, dw, dh) = match n_coords {
            2 => (0.0, 0.0, sw_u as f32, sh_u as f32, nums[0], nums[1], sw_u as f32, sh_u as f32),
            4 => (0.0, 0.0, sw_u as f32, sh_u as f32, nums[0], nums[1], nums[2], nums[3]),
            _ => (nums[0], nums[1], nums[2], nums[3], nums[4], nums[5], nums[6], nums[7]),
        };
        if let Some(surface) = h.canvases.get_mut(&dst_node) {
            CanvasSurface::draw_image_rgba(surface, sw_u, sh_u, &rgba, sx, sy, sw, sh, dx, dy, dw, dh);
        }
        Ok(JsValue::UNDEFINED)
    })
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
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        if h.page.dom.has_attr(n, "open") {
            if modal && !h.media.modal_dialogs.contains(&n) {
                return Err(h.dom_exception(vm, "InvalidStateError", "Dialog is already open non-modally"));
            }
            return Ok(JsValue::UNDEFINED);
        }
        if modal && !h.page.dom.is_connected(h.page.doc, n) {
            return Err(h.dom_exception(vm, "InvalidStateError", "Dialog is not connected"));
        }
        ce_attr(h, n, "open", Some(""));
        if modal { h.media.modal_dialogs.insert(n); }
        if let Some(target) = dialog_focus_target(&h.page.dom, n) {
            if let Some(old) = h.input.focus {
                h.page.dom.set_pseudo_state(old, PseudoState::FOCUS, false);
            }
            h.input.focus = Some(target);
            h.page.dom.set_pseudo_state(target, PseudoState::FOCUS, true);
            h.dirty.style = true;
        }
        Ok(JsValue::UNDEFINED)
    })?;
    mutated(cx, JsValue::UNDEFINED)
}

fn dialog_close(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let rv = if !arg(a, 0).is_undefined() { Some(cx.to_string(a[0])?.to_string()) } else { None };
    let closed = with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        if !h.page.dom.has_attr(n, "open") {
            return Ok(None);
        }
        if let Some(val) = rv {
            h.media.dialog_return_values.insert(n, val);
        }
        ce_attr(h, n, "open", None);
        h.media.modal_dialogs.remove(&n);
        if h.input.focus.is_some_and(|f| h.page.dom.contains(n, f)) {
            if let Some(old) = h.input.focus.take() {
                h.page.dom.set_pseudo_state(old, PseudoState::FOCUS, false);
                h.dirty.style = true;
            }
        }
        h.media.pending_events.push_back((n, "close"));
        Ok(Some(n))
    })?;
    if closed.is_some() { mutated(cx, JsValue::UNDEFINED)?; }
    Ok(JsValue::UNDEFINED)
}

// ----- PageSession resource arrival & queued media events -----

impl PageSession {
    pub(crate) fn stylesheet_arrived(&mut self, requested_url: Url, result: Result<DecodedPayload, String>, events: &mut Events) {
        self.outstanding = self.outstanding.saturating_sub(1);
        self.pending_stylesheets = self.pending_stylesheets.saturating_sub(1);
        let url_key = requested_url.to_string();
        let ok = match result {
            Ok(DecodedPayload::Bytes { bytes, content_type, final_url, .. }) => {
                let css = charset::decode_css(&bytes, content_type.as_deref());
                self.stats.stylesheets_loaded += 1;
                self.host.page.sheet_cache.insert(url_key.clone(), (css, final_url));
                self.host.page.sheets_changed = true;
                true
            }
            Err(err) => {
                console(events, format!("{requested_url}: {err}"));
                false
            }
            Ok(_) => false,
        };
        let mut waiters = self.host.media.sheet_waiters.remove(&url_key).unwrap_or_default();
        let mut ready_styles = Vec::new();
        for (&snode, pending) in &mut self.host.media.style_waiters {
            if pending.remove(&url_key) && pending.is_empty() {
                ready_styles.push(snode);
            }
        }
        for snode in ready_styles {
            self.host.media.style_waiters.remove(&snode);
            waiters.push(snode);
        }
        let event_name = if ok { "load" } else { "error" };
        let doc = self.document;
        for node in waiters {
            if self.document != doc { break; }
            if self.host.page.dom.node(node).is_some() {
                self.fire(Some(node), event_name, "Event", false, false, Default::default(), events);
            }
        }
    }

    pub(crate) fn image_arrived(&mut self, key: u64, requested_url: Url, result: Result<DecodedPayload, String>, events: &mut Events) {
        self.outstanding = self.outstanding.saturating_sub(1);
        let idx = key as usize;
        let state = match result {
            Ok(payload) => {
                let (state, op) = decoded_picture_state(&mut self.host, idx, payload);
                if let Some(op) = op {
                    events.push(RuntimeEvent::Resource(op));
                    self.stats.images_loaded += 1;
                }
                state
            }
            Err(err) => {
                console(events, format!("{requested_url}: {err}"));
                ImageState::Failed
            }
        };
        if let Some(slot) = self.host.page.pictures.states.get_mut(idx) {
            *slot = state;
            self.host.dirty.layout = true;
        }
        self.host.upload_unoriented_pictures();
        crate::page::fe_image::refresh_fe_images(&mut self.host);
        let ok = !matches!(state, ImageState::Failed);
        let decode_waiters = self.host.media.decode_waiters.remove(&idx).unwrap_or_default();
        if !decode_waiters.is_empty() {
            self.settle_decode_waiters(decode_waiters, ok, events);
        }
        let mut waiters = self.host.media.img_waiters.remove(&idx).unwrap_or_default();
        waiters.retain(|n| self.host.media.node_image.get(n) == Some(&idx));
        if let Some(links) = self.host.media.link_waiters.remove(&idx) {
            waiters.extend(links);
        }
        let event_name = if ok { "load" } else { "error" };
        let doc = self.document;
        for node in waiters {
            if self.document != doc { break; }
            if self.host.page.dom.node(node).is_some() {
                self.fire_node(node, event_name, "Event", false, false, Default::default(), events);
            }
        }
        if self.document == doc {
            crate::frames_nav::frame_image_arrived(self, idx, events);
        }
    }

    fn settle_decode_waiters(&mut self, caps: Vec<Capability>, ok: bool, events: &mut Events) {
        self.set_fuel(self.config.turn_ops_budget);
        let Some(js) = self.js.as_mut() else { return };
        let res = js.with_context(Some(&mut self.host), |cx| {
            let mark = cx.root_mark();
            for cap in &caps { cap.root(cx); }
            let r = (|| {
                for cap in caps {
                    let val = if ok {
                        Ok(JsValue::UNDEFINED)
                    } else {
                        with_host(cx, |vm, h| Err(h.dom_exception(vm, "EncodingError", "Image failed to decode")))
                    };
                    cap.settle(cx, val)?;
                }
                Ok(())
            })();
            cx.root_reset(mark);
            r
        });
        self.record_ops();
        if let Err(e) = res { self.report_error(e); }
        self.microtasks(events);
        self.after_turn(events);
    }

    pub(crate) fn drain_media_events(&mut self, events: &mut Events) {
        let count = self.host.media.pending_events.len();
        let doc = self.document;
        for _ in 0..count {
            if self.document != doc || self.pending.is_some() { break; }
            let Some((node, kind)) = self.host.media.pending_events.pop_front() else { break };
            if self.host.page.dom.node(node).is_some() {
                self.fire_node(node, kind, "Event", false, false, Default::default(), events);
            }
        }
    }
}

#[allow(dead_code)]
fn _keep_js_exception(_: JsException) {}
