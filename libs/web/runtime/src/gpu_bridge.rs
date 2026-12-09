//! WebGL 1/2 and WebGPU for page script, strictly opt in.
//!
//! Nothing here runs unless `RuntimeConfig::web_gpu_policy` is not `Disabled` and the host gave a
//! `gpu_backend`. Under `PromptPerOrigin` an origin the user has not allowed gets `null` from
//! `getContext`, a `navigator.gpu` whose adapter is `null`, and the chrome hears
//! `PageEvent::Web3dBlocked` once per document and API. An allowed origin gets live contexts
//! (`PageEvent::Web3dActive`); taking the permission back loses them on the next turn
//! (`webglcontextlost`, `device.lost`) and the backend frees the origin's GPU memory.
//!
//! Every turn the dirty 3D canvases present one frame each as `ResourceOp::PutCanvasGpu`: a
//! shared GPU texture the renderer samples in place, or RGBA pixels where sharing is unavailable.
//! `canvas.toDataURL()` and `ctx2d.drawImage(webglCanvas)` read the canvas back.
use crate::js_host::{own, with_host, HostClass, WebHost};
use crate::session::{Events, PageSession};
use crate::{ResourceOp, RuntimeEvent};
use makepad_js::error::JsResult;
use makepad_js::{GcTracer, HostClassId, JsContext, JsValue, ObjId};
use makepad_web_dom::NodeId;
use makepad_web_types::{CanvasHandle, PageEvent, Web3dApi, WebGpuPolicy};
use std::any::{Any, TypeId};
use std::collections::HashMap;
#[cfg(any(feature = "webgl", feature = "webgpu"))]
use std::{cell::RefCell, rc::Rc};

#[cfg(feature = "webgl")]
use makepad_web_webgl::{WebGlContextEventNotice, WebGlContextId, WebGlHostState};
#[cfg(feature = "webgpu")]
use makepad_web_webgpu::{WebGpuHostState, WebGpuPolicyDecision, WebGpuPolicyHook};

/// What the policy, the origin's permission and the build allow one API in a document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Gate {
    /// No 3D at all: `null`, no `navigator.gpu`, nothing told to the chrome.
    Hidden,
    /// Off for this origin until the user allows it: `null`, and the chrome shows its pill.
    Blocked,
    Allowed,
}

struct Canvas3d {
    api: Web3dApi,
    ctx: u64,
    obj: JsValue,
    handle: CanvasHandle,
}

/// A DOM picture handed to `texImage2D` / `copyExternalImageToTexture`, resolved with the
/// document in reach just before the call, for the provider that only sees the JS heap.
/// The wrapper object, its size, RGBA pixels and whether it is origin-clean.
#[cfg(any(feature = "webgl", feature = "webgpu"))]
type Stage = Rc<RefCell<Option<(ObjId, u32, u32, Vec<u8>, bool)>>>;

#[cfg(any(feature = "webgl", feature = "webgpu"))]
fn take_staged(stage: &Stage, val: JsValue) -> Option<(u32, u32, Vec<u8>, bool)> {
    let mut st = stage.borrow_mut();
    if st.as_ref().map(|i| i.0) != Some(val.as_obj()?) { return None; }
    st.take().map(|(_, w, h, px, clean)| (w, h, px, clean))
}

/// The per-document 3D state of a [`WebHost`].
#[derive(Default)]
pub(crate) struct Gpu3d {
    canvases: HashMap<NodeId, Canvas3d>,
    /// `(active, api, origin)` the chrome was already told about in this document.
    noticed: Vec<(bool, Web3dApi, String)>,
    revoked: bool,
    /// The originals of the texture upload methods wrapped to stage DOM pictures.
    originals: Vec<ObjId>,
    #[cfg(feature = "webgl")]
    gl_wrapped: bool,
    #[cfg(any(feature = "webgl", feature = "webgpu"))]
    stage: Stage,
    #[cfg(feature = "webgl")]
    webgl: Option<WebGlHostState>,
    #[cfg(feature = "webgpu")]
    webgpu: Option<WebGpuHostState>,
    #[cfg(feature = "webgpu")]
    gpu_active: Rc<std::cell::Cell<bool>>,
}

impl Gpu3d {
    /// `HostTraceHook::host_extension_mut`: the WebGL and WebGPU crates find their state here.
    pub(crate) fn extension(&mut self, t: TypeId) -> Option<&mut dyn Any> {
        #[cfg(feature = "webgl")]
        if t == TypeId::of::<WebGlHostState>() {
            return self.webgl.as_mut().map(|s| s as &mut dyn Any);
        }
        #[cfg(feature = "webgpu")]
        if t == TypeId::of::<WebGpuHostState>() {
            return self.webgpu.as_mut().map(|s| s as &mut dyn Any);
        }
        let _ = t;
        None
    }

    pub(crate) fn mark_roots(&mut self, tr: &mut GcTracer<'_>) {
        for c in self.canvases.values() { tr.mark_value(c.obj); }
        for &f in &self.originals { tr.mark_obj(f); }
        #[cfg(feature = "webgl")]
        if let Some(s) = &mut self.webgl { s.mark_roots(tr); }
        #[cfg(feature = "webgpu")]
        if let Some(s) = &mut self.webgpu { s.mark_roots(tr); }
    }

    pub(crate) fn trace_object(&mut self, class: HostClassId, id: u64, tr: &mut GcTracer<'_>) {
        #[cfg(feature = "webgl")]
        if let Some(s) = self.webgl.as_mut().filter(|s| s.owns_class(class)) { return s.trace_object(class, id, tr); }
        #[cfg(feature = "webgpu")]
        if let Some(s) = &mut self.webgpu { s.trace_object(class, id, tr); }
        let _ = (class, id, tr);
    }

    pub(crate) fn finalize_object(&mut self, class: HostClassId, id: u64) {
        #[cfg(feature = "webgl")]
        if let Some(s) = self.webgl.as_mut().filter(|s| s.owns_class(class)) { return s.finalize_object(class, id); }
        #[cfg(feature = "webgpu")]
        if let Some(s) = &mut self.webgpu { s.finalize_object(class, id); }
        let _ = (class, id);
    }

    /// The canvas has a WebGL or WebGPU context (so `getContext("2d")` gives `null`).
    pub(crate) fn has_context(&self, n: NodeId) -> bool { self.canvases.contains_key(&n) }

    /// Every WebGL context belongs to a canvas; a WebGPU device may draw to none.
    fn in_use(&self) -> bool {
        #[cfg(feature = "webgpu")]
        if self.webgpu.is_some() { return true; }
        !self.canvases.is_empty()
    }

    fn node_of(&self, api: Web3dApi, ctx: u64) -> Option<(NodeId, CanvasHandle)> {
        let gl = |a: Web3dApi| a != Web3dApi::WebGpu;
        self.canvases.iter().find(|(_, c)| c.ctx == ctx && gl(c.api) == gl(api)).map(|(&n, c)| (n, c.handle))
    }
}

fn compiled(api: Web3dApi) -> bool {
    match api {
        Web3dApi::WebGl1 | Web3dApi::WebGl2 => cfg!(feature = "webgl"),
        Web3dApi::WebGpu => cfg!(feature = "webgpu"),
    }
}

fn secure_context(h: &WebHost) -> bool {
    makepad_web_net::is_potentially_trustworthy(&h.page.url) || h.page.is_file
}

/// Whether `doc` is a secure context: the page is, and so is every frame's own URL on the way
/// up to it (an `about:` document takes its parent's).
fn doc_secure(h: &WebHost, mut doc: NodeId) -> bool {
    if !secure_context(h) { return false; }
    for _ in 0..=crate::frames::MAX_IFRAME_DEPTH + 1 {
        if doc == h.page.doc { return true; }
        let url = h.document_url(doc);
        if !(makepad_web_net::is_potentially_trustworthy(&url) || url.scheme() == "about"
            || (url.scheme() == "file" && h.page.is_file)) { return false; }
        // A document in no frame (one script created) has no ancestors to ask.
        let Some(&iframe) = h.frames.by_doc.get(&doc) else { return true };
        doc = h.page.dom.composed_root(iframe);
    }
    false
}

pub(crate) fn gate(h: &WebHost, api: Web3dApi) -> Gate {
    gate_for(h, api, h.page.doc)
}

/// The gate of `api` for a canvas of `doc`: a frame's origin and secure context decide its own.
fn gate_for(h: &WebHost, api: Web3dApi, doc: NodeId) -> Gate {
    let c = &h.config;
    if c.web_gpu_policy == WebGpuPolicy::Disabled || c.gpu_backend.is_none() || !compiled(api) { return Gate::Hidden; }
    let secure = doc_secure(h, doc);
    if api == Web3dApi::WebGpu && !secure { return Gate::Hidden; }
    let allowed = c.web_gpu_policy == WebGpuPolicy::AllowAll || c.web_3d_permissions.as_ref()
        .is_some_and(|p| p.is_allowed(c.web_gpu_policy, &h.document_origin(doc).to_string(), secure, api));
    if allowed { Gate::Allowed }
    else if api == Web3dApi::WebGpu && c.wire_profile == crate::WireProfile::SafariMacOs { Gate::Hidden }
    else { Gate::Blocked }
}

/// Tells the chrome once per document, API and origin that 3D was blocked or went live, with
/// the origin of the document `doc` that asked (a frame's own): one frame's notice never hides
/// another origin's.
fn notice(h: &mut WebHost, api: Web3dApi, active: bool, doc: NodeId) {
    let origin = h.document_origin(doc).to_string();
    if h.gpu3d.noticed.iter().any(|(a, k, o)| (*a, *k) == (active, api) && *o == origin) { return; }
    h.gpu3d.noticed.push((active, api, origin.clone()));
    h.events_out.push(RuntimeEvent::Page(if active {
        PageEvent::Web3dActive { origin, api }
    } else {
        PageEvent::Web3dBlocked { origin, api }
    }));
}

#[cfg(feature = "webgl")]
fn webgl_state(h: &mut WebHost) -> Option<&mut WebGlHostState> {
    let backend = h.config.gpu_backend.clone()?;
    if h.gpu3d.webgl.is_none() {
        let mut st = WebGlHostState::new(backend, h.page.origin.to_string());
        if h.config.wire_profile == crate::WireProfile::SafariMacOs { st.set_strings(makepad_web_webgl::WebGlStrings::SAFARI_MACOS); }
        st.set_external_image_provider(Some(Box::new(GlImages(h.gpu3d.stage.clone()))));
        h.gpu3d.webgl = Some(st);
    }
    h.gpu3d.webgl.as_mut()
}

#[cfg(feature = "webgl")]
struct GlImages(Stage);

#[cfg(feature = "webgl")]
impl makepad_web_webgl::ExternalImageProvider for GlImages {
    fn resolve_image(&mut self, vm: &mut makepad_js::vm::Vm, val: JsValue)
        -> Result<Option<makepad_web_webgl::ExternalImageData>, makepad_js::JsException> {
        let _ = vm;
        Ok(take_staged(&self.0, val).map(|(width, height, rgba8, origin_clean)|
            makepad_web_webgl::ExternalImageData { width, height, rgba8, origin_clean }))
    }
}

#[cfg(feature = "webgpu")]
struct GpuImages(Stage);

#[cfg(feature = "webgpu")]
impl makepad_web_webgpu::ExternalImageProvider for GpuImages {
    fn resolve_external_image(&mut self, vm: &makepad_js::vm::Vm, source: JsValue) -> Option<makepad_web_webgpu::ExternalImageData> {
        let _ = vm;
        take_staged(&self.0, source).map(|(width, height, rgba8, origin_clean)|
            makepad_web_webgpu::ExternalImageData { width, height, rgba8, origin_clean })
    }
}

/// Re-checks the origin's permission on every `requestAdapter`, so a revoked origin gets `null`.
#[cfg(feature = "webgpu")]
struct AdapterGate {
    policy: WebGpuPolicy,
    store: Option<std::sync::Arc<makepad_web_types::Web3dPermissionStore>>,
    active: Rc<std::cell::Cell<bool>>,
}

#[cfg(feature = "webgpu")]
impl WebGpuPolicyHook for AdapterGate {
    fn check_request_adapter(&mut self, origin: &str, secure: bool) -> WebGpuPolicyDecision {
        let ok = secure && (self.policy == WebGpuPolicy::AllowAll || self.store.as_ref()
            .is_some_and(|s| s.is_allowed(self.policy, origin, secure, Web3dApi::WebGpu)));
        if ok { WebGpuPolicyDecision::Allow } else { WebGpuPolicyDecision::DenySilent }
    }
    fn notify_active(&mut self, _origin: &str) { self.active.set(true); }
}

/// Realm setup: `canvas.toDataURL`, and per the gates the WebGL interfaces, `navigator.gpu`
/// with the WebGPU interfaces, or the blocked `navigator.gpu` whose adapter is `null`.
pub(crate) fn install(cx: &mut JsContext<'_>) -> JsResult<()> {
    let (gl, gpu) = with_host(cx, |vm, h| {
        let el = h.protos["HTMLCanvasElement"];
        crate::js_host::method(vm, el, "toDataURL", 0, to_data_url);
        Ok((gate(h, Web3dApi::WebGl2), gate(h, Web3dApi::WebGpu)))
    })?;
    #[cfg(feature = "webgl")]
    if gl == Gate::Allowed {
        with_host(cx, |vm, h| {
            if let Some(st) = webgl_state(h) { makepad_web_webgl::install_webgl_in_vm(vm, st)?; }
            Ok(())
        })?;
        wrap_gl_uploads(cx)?;
    }
    #[cfg(feature = "webgpu")]
    if gpu == Gate::Allowed {
        let mut st = with_host(cx, |_, h| {
            let backend = h.config.gpu_backend.clone().expect("gated on a backend");
            let mut st = WebGpuHostState::new(backend, h.page.origin.to_string(), secure_context(h));
            st.set_policy_hook(Some(Box::new(AdapterGate {
                policy: h.config.web_gpu_policy, store: h.config.web_3d_permissions.clone(), active: h.gpu3d.gpu_active.clone(),
            })));
            st.set_external_image_provider(Some(Box::new(GpuImages(h.gpu3d.stage.clone()))));
            Ok(st)
        })?;
        makepad_web_webgpu::install_webgpu(cx, &mut st)?;
        with_host(cx, |vm, h| {
            let nav = h.navigator_obj.expect("installed navigator");
            let gpu = own(vm, nav, "gpu");
            let key = vm.atoms.intern("gpu");
            vm.delete_own(nav, key);
            crate::navigator_js::navigator_getter(vm, h, "gpu", gpu);
            h.gpu3d.webgpu = Some(st);
            Ok(())
        })?;
        wrap_uploads(cx, &["GPUQueue"], &["copyExternalImageToTexture"])?;
    }
    if gpu == Gate::Blocked {
        with_host(cx, |vm, h| {
            let blocked = vm.new_object();
            crate::js_host::method(vm, blocked, "requestAdapter", 0, blocked_request_adapter);
            crate::js_host::method(vm, blocked, "getPreferredCanvasFormat", 0, |cx, _, _| Ok(cx.vm.new_string("bgra8unorm")));
            crate::navigator_js::navigator_getter(vm, h, "gpu", JsValue::from_obj(blocked));
            Ok(())
        })?;
    }
    let _ = (gl, gpu);
    Ok(())
}

/// `navigator.gpu.requestAdapter()` of an origin without 3D: tells the chrome, resolves `null`.
fn blocked_request_adapter(cx: &mut JsContext<'_>, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let doc = crate::frames_nav::caller_doc(vm, h).unwrap_or(h.page.doc);
        notice(h, Web3dApi::WebGpu, false, doc);
        Ok(())
    })?;
    let ctor = cx.vm.realm.promise_ctor;
    let resolve = own(cx.vm, ctor, "resolve");
    cx.call(resolve, JsValue::from_obj(ctor), &[JsValue::NULL])
}

/// Wraps the upload methods that take DOM pictures, so the picture is resolved (pixels and
/// whether it is origin-clean) with the document in reach before the original runs.
#[cfg(any(feature = "webgl", feature = "webgpu"))]
fn wrap_uploads(cx: &mut JsContext<'_>, ifaces: &[&str], names: &[&str]) -> JsResult<()> {
    const WRAPPERS: [makepad_js::NativeCallback; 8] = [wrapped::<0>, wrapped::<1>, wrapped::<2>, wrapped::<3>,
        wrapped::<4>, wrapped::<5>, wrapped::<6>, wrapped::<7>];
    with_host(cx, |vm, h| {
        for iface in ifaces {
            let Some(ctor) = own(vm, vm.global, iface).as_obj() else { continue };
            let Some(proto) = own(vm, ctor, "prototype").as_obj() else { continue };
            for name in names {
                let Some(orig) = own(vm, proto, name).as_obj() else { continue };
                let slot = h.gpu3d.originals.len();
                let Some(&wrapper) = WRAPPERS.get(slot) else { continue };
                h.gpu3d.originals.push(orig);
                crate::js_host::method(vm, proto, name, 6, wrapper);
            }
        }
        Ok(())
    })
}

#[cfg(feature = "webgl")]
fn wrap_gl_uploads(cx: &mut JsContext<'_>) -> JsResult<()> {
    if with_host(cx, |_, h| Ok(std::mem::replace(&mut h.gpu3d.gl_wrapped, true)))? { return Ok(()); }
    wrap_uploads(cx, &["WebGLRenderingContext", "WebGL2RenderingContext"],
        &["texImage2D", "texSubImage2D", "texImage3D", "texSubImage3D"])
}

#[cfg(any(feature = "webgl", feature = "webgpu"))]
fn wrapped<const SLOT: usize>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mut sources: Vec<JsValue> = args.to_vec();
    if let Some(&first) = args.first().filter(|v| v.is_object()) {
        let inner = cx.get_named(first, "source")?;
        if inner.is_object() { sources.push(inner); }
    }
    let orig = with_host(cx, |vm, h| {
        for &v in &sources {
            // An `ImageBitmap` (a decoded texture of a GLB, say) or `VideoFrame` hands over its pixels.
            if let (Some(obj), Some((w, ht, px, clean))) = (v.as_obj(), crate::webcodecs_js::bitmap_rgba(vm, h, v)) {
                *h.gpu3d.stage.borrow_mut() = Some((obj, w, ht, px, clean));
                break;
            }
            let Some(n) = h.try_id(vm, v, HostClass::Node).and_then(|id| std::num::NonZeroU32::new(id as u32)).map(NodeId) else { continue };
            let (Some(obj), Some((w, ht, px, clean))) = (v.as_obj(), dom_picture(h, n)) else { continue };
            *h.gpu3d.stage.borrow_mut() = Some((obj, w, ht, px, clean));
            break;
        }
        Ok(h.gpu3d.originals[SLOT])
    })?;
    let result = cx.call(JsValue::from_obj(orig), this, args);
    with_host(cx, |_, h| { *h.gpu3d.stage.borrow_mut() = None; Ok(()) })?;
    result
}

/// The pixels of an `<img>`, `<canvas>` or `<video>`, and whether the page may read them: a
/// picture from another origin is never clean (pictures are fetched without CORS).
#[cfg(any(feature = "webgl", feature = "webgpu"))]
fn dom_picture(h: &mut WebHost, n: NodeId) -> Option<(u32, u32, Vec<u8>, bool)> {
    let data = h.page.dom.element_data(n)?;
    if data.is_html("canvas") {
        if let Some(s) = h.canvases.get(&n) { return Some((s.width, s.height, s.rgba.clone(), s.origin_clean)); }
        let (w, ht) = crate::canvas2d::canvas_dimensions(data);
        let clean = canvas_origin_clean(h, n);
        return readback(h, n).map(|(w, ht, px)| (w, ht, px, clean))
            .or_else(|| Some((w, ht, vec![0; w as usize * ht as usize * 4], true)));
    }
    // The element's own document resolves it (a frame's base and origin, not the page's).
    let doc = h.owner_document(n);
    if data.is_html("img") {
        let idx = h.page.pictures.images.get(&n).copied().or_else(|| h.media.node_image.get(&n).copied())?;
        let (w, ht, px) = h.page.pictures.raster_rgba.get(&idx)?.clone();
        return Some((w, ht, px, picture_clean(h, doc, n, idx)));
    }
    if data.is_html("video") {
        data.attr("src")?;
        let clean = video_clean(h, n);
        return h.media_playback.video_frame_rgba(n).map(|(w, ht, px)| (w, ht, px, clean));
    }
    None
}

/// Whether `<video>` `n`'s frames may be read by its document: the player did not taint them
/// (an answer that left the origin without CORS), and a `src` is of that origin or `data:`/`blob:`.
pub(crate) fn video_clean(h: &WebHost, n: NodeId) -> bool {
    if h.media_playback.players.get(&n).is_some_and(|p| p.taint_flag.load(std::sync::atomic::Ordering::Acquire)) { return false; }
    let doc = h.owner_document(n);
    h.page.dom.element_data(n).and_then(|d| d.attr("src")).is_none_or(|src| {
        makepad_web_net::Url::parse_with_base(src, &h.document_base(doc)).ok()
            .is_some_and(|url| matches!(url.scheme(), "data" | "blob") || url.origin() == h.document_origin(doc))
    })
}

/// Whether `<img>` `n`'s picture `idx` may be read by `doc`: its selected URL (`srcset` as
/// well as `src`) is of that origin or `data:`/`blob:`, or it was fetched in CORS mode
/// (`crossorigin`), whose load fails unless the server allowed it.
pub(crate) fn picture_clean(h: &WebHost, doc: NodeId, n: NodeId, idx: usize) -> bool {
    // An opaque answer (a no-CORS redirect chain that left the origin) never is.
    if h.page.pictures.opaque.contains(&idx) { return false; }
    let cors = h.page.image_meta.get(&idx).is_some_and(|&(_, c)| c != crate::session_ext::CorsSetting::NoCors);
    cors || crate::media_js::selected_image_url(h, n)
        .is_some_and(|u| matches!(u.scheme(), "data" | "blob") || u.origin() == h.document_origin(doc))
}

/// `canvas.getContext("webgl" | "experimental-webgl" | "webgl2" | "webgpu" | other)`.
pub(crate) fn get_context(cx: &mut JsContext<'_>, t: JsValue, kind: &str, attrs: JsValue) -> JsResult<JsValue> {
    let api = match kind {
        "webgl" | "experimental-webgl" => Some(Web3dApi::WebGl1),
        "webgl2" => Some(Web3dApi::WebGl2),
        "webgpu" => Some(Web3dApi::WebGpu),
        _ => None,
    };
    let step = with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let data = h.page.dom.element_data(n).filter(|e| e.is_html("canvas")).ok_or_else(|| vm.type_error("Expected canvas"))?;
        let (w, ht) = crate::canvas2d::canvas_dimensions(data);
        let Some(api) = api else { return Ok(Err(JsValue::NULL)) };
        if h.canvases.contains_key(&n) { return Ok(Err(JsValue::NULL)); }
        if let Some(c) = h.gpu3d.canvases.get(&n) { return Ok(Err(if c.api == api { c.obj } else { JsValue::NULL })); }
        let doc = h.owner_document(n);
        Ok(match gate_for(h, api, doc) {
            Gate::Hidden => Err(JsValue::NULL),
            Gate::Blocked => { notice(h, api, false, doc); Err(JsValue::NULL) }
            Gate::Allowed if h.gpu3d.canvases.len() >= crate::canvas2d::MAX_CANVASES_PER_PAGE => Err(JsValue::NULL),
            Gate::Allowed => Ok((n, w, ht, api)),
        })
    })?;
    let (n, w, ht, api) = match step { Ok(v) => v, Err(v) => return Ok(v) };
    let _ = (n, w, ht, attrs);
    match api {
        #[cfg(feature = "webgl")]
        Web3dApi::WebGl1 | Web3dApi::WebGl2 => {
            let opts = makepad_web_webgl::parse_context_options(cx, attrs)?;
            let made = with_host(cx, |vm, h| {
                let canvas = h.wrap_node(vm, n);
                let Some(st) = webgl_state(h) else { return Ok(None) };
                Ok(match makepad_web_webgl::create_webgl_context(vm, st, canvas, w, ht, api == Web3dApi::WebGl2, opts) {
                    Ok((id, obj)) => { register(h, n, api, id.0, obj); Some(obj) }
                    Err(_) => { h.console(2, format!("{kind}: the GPU could not make a context")); None }
                })
            })?;
            if made.is_some() { wrap_gl_uploads(cx)?; }
            Ok(made.unwrap_or(JsValue::NULL))
        }
        #[cfg(feature = "webgpu")]
        Web3dApi::WebGpu => with_host(cx, |vm, h| {
            let canvas = h.wrap_node(vm, n);
            let Some(st) = h.gpu3d.webgpu.as_mut() else { return Ok(JsValue::NULL) };
            let (id, obj) = st.create_canvas_context_obj(vm, canvas, w, ht);
            register(h, n, api, id, obj);
            Ok(obj)
        }),
        #[allow(unreachable_patterns)]
        _ => Ok(JsValue::NULL),
    }
}

#[cfg(any(feature = "webgl", feature = "webgpu"))]
fn register(h: &mut WebHost, n: NodeId, api: Web3dApi, ctx: u64, obj: JsValue) {
    let handle = CanvasHandle(u64::from(n.0.get()));
    h.gpu3d.canvases.insert(n, Canvas3d { api, ctx, obj, handle });
    h.page.pictures.canvases.insert(n, handle);
    let doc = h.owner_document(n);
    h.mark_layout_dirty_for(doc);
    notice(h, api, true, doc);
}

/// A 3D canvas's `width`/`height` changed: its drawing buffer follows.
pub(crate) fn resize(h: &mut WebHost, n: NodeId, w: u32, ht: u32) {
    let Some(c) = h.gpu3d.canvases.get(&n) else { return };
    let (api, ctx) = (c.api, c.ctx);
    #[cfg(feature = "webgl")]
    if api != Web3dApi::WebGpu {
        if let Some(st) = &mut h.gpu3d.webgl { st.resize_context(WebGlContextId(ctx), w, ht); }
    }
    #[cfg(feature = "webgpu")]
    if api == Web3dApi::WebGpu {
        if let Some(st) = &mut h.gpu3d.webgpu { let _ = st.resize_canvas_context(ctx, w, ht); }
    }
    let _ = (api, ctx, w, ht);
}

/// The RGBA pixels (top row first) of a 3D canvas's drawing buffer.
pub(crate) fn readback(h: &mut WebHost, n: NodeId) -> Option<(u32, u32, Vec<u8>)> {
    let c = h.gpu3d.canvases.get(&n)?;
    let (api, ctx) = (c.api, c.ctx);
    let _ = ctx;
    match api {
        #[cfg(feature = "webgl")]
        Web3dApi::WebGl1 | Web3dApi::WebGl2 => h.gpu3d.webgl.as_mut()?.readback_context_rgba8(WebGlContextId(ctx)).ok(),
        #[cfg(feature = "webgpu")]
        Web3dApi::WebGpu => {
            let (w, ht) = crate::canvas2d::canvas_dimensions(h.page.dom.element_data(n)?);
            let px = h.gpu3d.webgpu.as_mut()?.readback_canvas(ctx, [0, 0, w.max(1), ht.max(1)]).ok()?;
            Some((w.max(1), ht.max(1), px))
        }
        #[allow(unreachable_patterns)]
        _ => None,
    }
}

/// A 2D or WebGL canvas fed a cross-origin picture is tainted: it may no longer be read back.
pub(crate) fn canvas_origin_clean(h: &WebHost, n: NodeId) -> bool {
    if let Some(s) = h.canvases.get(&n) { return s.origin_clean; }
    let Some(c) = h.gpu3d.canvases.get(&n) else { return true };
    let _ = c;
    #[cfg(feature = "webgl")]
    if c.api != Web3dApi::WebGpu {
        return h.gpu3d.webgl.as_ref().is_none_or(|s| s.is_context_origin_clean(WebGlContextId(c.ctx)));
    }
    true
}

/// `HTMLCanvasElement.toDataURL()`: always a PNG; a tainted canvas throws `SecurityError`.
fn to_data_url(cx: &mut JsContext<'_>, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let data = h.page.dom.element_data(n).filter(|e| e.is_html("canvas")).ok_or_else(|| vm.type_error("Expected canvas"))?;
        let (w, ht) = crate::canvas2d::canvas_dimensions(data);
        if w == 0 || ht == 0 { return Ok(vm.new_string("data:,")); }
        if !canvas_origin_clean(h, n) {
            return Err(h.dom_exception(vm, "SecurityError", "Tainted canvases may not be exported."));
        }
        let (w, ht, px) = if let Some(s) = h.canvases.get(&n) {
            (s.width, s.height, s.rgba.clone())
        } else if let Some(read) = readback(h, n) {
            read
        } else {
            (w, ht, vec![0; w as usize * ht as usize * 4])
        };
        let png = encode_png(w, ht, &px);
        let b64 = makepad_base64::base64_encode(&png, &makepad_base64::BASE64_STANDARD);
        Ok(vm.new_string(&format!("data:image/png;base64,{}", String::from_utf8_lossy(&b64))))
    })
}

/// A PNG of `width * height` RGBA pixels: one IDAT of stored (uncompressed) deflate blocks.
pub(crate) fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in bytes {
            crc ^= u32::from(b);
            for _ in 0..8 { crc = if crc & 1 != 0 { 0xEDB8_8320 ^ (crc >> 1) } else { crc >> 1 }; }
        }
        !crc
    }
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let crc = crc32(&out[start..]);
        out.extend_from_slice(&crc.to_be_bytes());
    }
    let row = width as usize * 4;
    let mut raw = Vec::with_capacity((row + 1) * height as usize);
    for y in 0..height as usize {
        raw.push(0);
        let line = rgba.get(y * row..(y + 1) * row);
        raw.extend_from_slice(line.unwrap_or(&[]));
        raw.resize((row + 1) * (y + 1), 0);
    }
    let mut z = vec![0x78, 0x01];
    let blocks = raw.chunks(65_535).collect::<Vec<_>>();
    for (i, block) in blocks.iter().enumerate() {
        z.push(u8::from(i + 1 == blocks.len()));
        let len = block.len() as u16;
        z.extend_from_slice(&len.to_le_bytes());
        z.extend_from_slice(&(!len).to_le_bytes());
        z.extend_from_slice(block);
    }
    if blocks.is_empty() { z.extend_from_slice(&[1, 0, 0, 0xFF, 0xFF]); }
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in &raw { a = (a + u32::from(byte)) % 65_521; b = (b + a) % 65_521; }
    z.extend_from_slice(&((b << 16) | a).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}

impl PageSession {
    /// One turn's 3D work, before the canvases go out: a revoked origin loses its contexts,
    /// context-lost events and `device.lost` are delivered, and each dirty canvas presents.
    pub(crate) fn flush_web_3d(&mut self, events: &mut Events) {
        if !self.host.gpu3d.in_use() { return; }
        if !self.host.gpu3d.revoked {
            let lost = self.host.gpu3d.canvases.values().any(|c| gate(&self.host, c.api) != Gate::Allowed);
            #[cfg(feature = "webgpu")]
            let lost = lost || (self.host.gpu3d.webgpu.is_some() && gate(&self.host, Web3dApi::WebGpu) != Gate::Allowed);
            if lost { self.revoke_web_3d(events); }
        }
        #[cfg(feature = "webgl")]
        let notices = self.host.gpu3d.webgl.as_mut().map(|s| s.poll_events()).unwrap_or_default();
        #[cfg(feature = "webgl")]
        for notice in notices {
            let (ctx, kind, reason) = match notice {
                WebGlContextEventNotice::ContextLost { ctx_id, reason, .. } => (ctx_id, "webglcontextlost", reason),
                WebGlContextEventNotice::ContextRestored { ctx_id, .. } => (ctx_id, "webglcontextrestored", String::new()),
            };
            if let Some((n, _)) = self.host.gpu3d.node_of(Web3dApi::WebGl1, ctx.0) {
                let init = crate::events_extra::EventInit { strings: &[("statusMessage", reason.as_str())], ..Default::default() };
                self.fire(Some(n), kind, "Event", false, true, init, events);
            }
        }
        #[cfg(feature = "webgpu")]
        if self.host.gpu3d.webgpu.is_some() {
            if let Some(js) = &mut self.js {
                let r = js.with_context(Some(&mut self.host), makepad_web_webgpu::poll_devices);
                if let Err(e) = r { self.report_error(e); }
            }
            let doc = self.host.page.doc;
            if self.host.gpu3d.gpu_active.replace(false) { notice(&mut self.host, Web3dApi::WebGpu, true, doc); }
            self.microtasks(events);
        }
        self.present_web_3d(events);
    }

    fn present_web_3d(&mut self, events: &mut Events) {
        let h = &mut self.host;
        #[cfg(not(any(feature = "webgl", feature = "webgpu")))]
        let frames: Vec<(Web3dApi, u64, makepad_web_types::GpuCanvasSurface)> = Vec::new();
        #[cfg(any(feature = "webgl", feature = "webgpu"))]
        let mut frames = Vec::new();
        #[cfg(feature = "webgl")]
        if let Some(st) = &mut h.gpu3d.webgl {
            for (id, res) in st.present_dirty_contexts() {
                match res {
                    Ok(surface) => frames.push((Web3dApi::WebGl1, id.0, surface)),
                    Err(e) => h.events_out.push(RuntimeEvent::Page(PageEvent::Console { level: 2, message: format!("WebGL: {e}") })),
                }
            }
        }
        #[cfg(feature = "webgpu")]
        if let Some(st) = &mut h.gpu3d.webgpu {
            for p in st.present_dirty_canvases() { frames.push((Web3dApi::WebGpu, p.ctx_id, p.surface)); }
        }
        for (api, ctx, surface) in frames {
            let Some((n, handle)) = h.gpu3d.node_of(api, ctx) else { continue };
            // A canvas of an active frame's document draws as well as one of the page's.
            if h.is_in_active_doc(n) {
                events.push(RuntimeEvent::Resource(ResourceOp::PutCanvasGpu { handle, surface }));
            }
        }
    }

    /// The origin's 3D permission is gone: every context of this document is lost now, the
    /// backend frees the origin's GPU memory, and the renderer drops the canvases' frames.
    pub(crate) fn revoke_web_3d(&mut self, events: &mut Events) {
        let reason = "3D graphics were turned off for this site";
        self.host.gpu3d.revoked = true;
        #[cfg(feature = "webgl")]
        if let Some(st) = &mut self.host.gpu3d.webgl { st.lose_all_contexts(reason); }
        #[cfg(feature = "webgpu")]
        if self.host.gpu3d.webgpu.is_some() {
            if let Some(js) = &mut self.js {
                let r = js.with_context(Some(&mut self.host), |cx| makepad_web_webgpu::destroy_origin_devices(cx, reason));
                if let Err(e) = r { self.report_error(e); }
            }
        }
        if let Some(backend) = &self.host.config.gpu_backend { backend.destroy_origin(&self.host.page.origin.to_string()); }
        for c in self.host.gpu3d.canvases.values() {
            events.push(RuntimeEvent::Resource(ResourceOp::RemoveCanvas { handle: c.handle }));
        }
        let _ = reason;
    }
}
