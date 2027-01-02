#![forbid(unsafe_code)]

//! Pure-Rust WebGL 1 & WebGL 2 engine and `makepad-js` host bindings
//! decoupled from HAL/shader crates via `makepad_web_types::{GpuBackend, GpuDevice}`.

pub mod constants;

mod astc;
mod bc6h;
mod blit_clear;
mod blit_pass;
mod buffers_draw;
mod compressed_texture;
mod copy_tex;
mod etc2;
mod fbo_query;
mod fbo_rbo;
mod gl_state_ops;
mod image_source;
mod js_bindings;
mod params_ext;
mod pipeline_cache;
mod pipeline_pass;
mod pixel_unpack;
mod pvrtc;
mod read_pixels;
mod resources;
mod scalar;
mod shaders_uniforms;
mod state;
mod texture_ops;
mod texture_sampling;
mod texture_images;
mod tex_upload;
mod textures_fbo;
mod transform_feedback;
mod feedback_capture;
mod ubo_sync;
mod uniform_upload;
mod vao_attribs;

use std::any::TypeId;
use std::collections::HashMap;
use std::sync::Arc;

use makepad_js::error::JsResult;
use makepad_js::object::SlotValue;
use makepad_js::vm::Vm;
use makepad_js::{
    Atom, GcTracer, HostClassId, JsContext, JsException, JsValue, NativeCallback,
    ObjId, PropFlags, RealmId,
};
use makepad_web_types::{GpuBackend, GpuCanvasSurface, GpuError, GpuLoadOp, HandleSlab, ReadbackTarget, Web3dApi};

use crate::state::WebGlContext;
pub use image_source::{DecodedImage, ExternalPixels, HostSurfaceImage, ImageBitmapProvider};

/// Opaque identifier of a live WebGL context managed by [`WebGlHostState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WebGlContextId(pub u64);

/// WebGL `powerPreference` context creation hint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WebGlPowerPreference {
    #[default]
    Default,
    HighPerformance,
    LowPower,
}

impl WebGlPowerPreference {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::HighPerformance => "high-performance",
            Self::LowPower => "low-power",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "high-performance" => Self::HighPerformance,
            "low-power" => Self::LowPower,
            _ => Self::Default,
        }
    }
}

/// Context creation attributes parsed from `canvas.getContext("webgl"|"webgl2", attrs)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebGlContextOptions {
    pub alpha: bool,
    pub depth: bool,
    pub stencil: bool,
    pub antialias: bool,
    pub premultiplied_alpha: bool,
    pub preserve_drawing_buffer: bool,
    pub power_preference: WebGlPowerPreference,
    pub fail_if_major_performance_caveat: bool,
    pub desynchronized: bool,
}

impl Default for WebGlContextOptions {
    fn default() -> Self {
        Self {
            alpha: true,
            depth: true,
            stencil: false,
            antialias: true,
            premultiplied_alpha: true,
            preserve_drawing_buffer: false,
            power_preference: WebGlPowerPreference::Default,
            fail_if_major_performance_caveat: false,
            desynchronized: false,
        }
    }
}

/// Decoded RGBA8 pixel data for a DOM image/canvas/video passed to `texImage2D`/`texSubImage2D`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalImageData {
    pub width: u32,
    pub height: u32,
    pub rgba8: Vec<u8>,
    /// `false` if the source is cross-origin without CORS approval (triggers `SecurityError` / taint).
    pub origin_clean: bool,
    /// `Some(premultiplied)` for an `ImageBitmap`: its pixels upload as stored, ignoring
    /// UNPACK_FLIP_Y_WEBGL and UNPACK_PREMULTIPLY_ALPHA_WEBGL. `None` for other sources.
    pub bitmap: Option<bool>,
}

/// Embedder hook allowing `libs/web/runtime` (or tests) to plug DOM `HTMLImageElement`,
/// `HTMLCanvasElement`, `HTMLVideoElement`, and `ImageBitmap` sources into `texImage2D`
/// without circular crate dependencies.
pub trait ExternalImageProvider {
    fn resolve_image(&mut self, _vm: &mut Vm, _val: JsValue) -> Result<Option<ExternalImageData>, JsException> { Ok(None) }
    /// Return the decoder's original samples when the source has more than eight bits per component.
    fn resolve_decoded_image(&mut self, vm: &mut Vm, val: JsValue) -> Result<Option<DecodedImage>, JsException> {
        Ok(self.resolve_image(vm, val)?.map(Into::into))
    }
    /// Pin the current frame of a host surface (a video, a canvas) without reading its pixels,
    /// so the device can copy it into the texture. `Ok(None)`: not a host surface, or the
    /// frame cannot be pinned; the upload then resolves pixels through `resolve_decoded_image`.
    fn resolve_surface(&mut self, _vm: &mut Vm, _val: JsValue) -> Result<Option<HostSurfaceImage>, JsException> { Ok(None) }
}

/// Event emitted by WebGL contexts so the runtime can dispatch DOM `WebGLContextEvent`s.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebGlContextEventNotice {
    ContextLost { ctx_id: WebGlContextId, canvas_obj: JsValue, reason: String },
    ContextRestored { ctx_id: WebGlContextId, canvas_obj: JsValue },
    /// Why the GPU refused a context's work (a pipeline that failed to build, a shader the
    /// device rejected), once per distinct reason: the GL error alone does not say.
    Diagnostic { ctx_id: WebGlContextId, message: String },
}

// The same resource kind selects a host class and its prototype in each realm.
macro_rules! resource_kinds {
    ($($kind:ident => $name:literal,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(crate) enum ResKind {
            $($kind,)*
        }

        impl ResKind {
            const NAMES: &'static [&'static str] = &[$($name,)*];
            const COUNT: usize = Self::NAMES.len();
        }
    };
}

resource_kinds! {
    Buffer => "WebGLBuffer",
    Framebuffer => "WebGLFramebuffer",
    Program => "WebGLProgram",
    Renderbuffer => "WebGLRenderbuffer",
    Shader => "WebGLShader",
    Texture => "WebGLTexture",
    UniformLocation => "WebGLUniformLocation",
    Query => "WebGLQuery",
    Sampler => "WebGLSampler",
    Sync => "WebGLSync",
    TransformFeedback => "WebGLTransformFeedback",
    Vao => "WebGLVertexArrayObject",
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct WebGlClasses {
    pub context1: HostClassId,
    pub context2: HostClassId,
    resources: [HostClassId; ResKind::COUNT],
    pub extension: HostClassId,
    pub active_info: HostClassId,
    pub shader_precision_format: HostClassId,
}

impl Default for WebGlClasses {
    fn default() -> Self {
        let missing = HostClassId(u32::MAX);
        Self {
            context1: missing,
            context2: missing,
            resources: [missing; ResKind::COUNT],
            extension: missing,
            active_info: missing,
            shader_precision_format: missing,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct WebGlProtos {
    pub context1: ObjId,
    pub context2: ObjId,
    resources: [ObjId; ResKind::COUNT],
    pub active_info: ObjId,
    pub shader_precision_format: ObjId,
    pub context_event: ObjId,
}

impl WebGlProtos {
    fn all_mut(&mut self) -> impl Iterator<Item = &mut ObjId> {
        let (common, webgl2) = self.resources.split_at_mut(ResKind::Query as usize);
        [&mut self.context1, &mut self.context2].into_iter()
            .chain(common)
            .chain([&mut self.active_info, &mut self.shader_precision_format, &mut self.context_event])
            .chain(webgl2)
    }
}

impl Default for WebGlProtos {
    fn default() -> Self {
        Self {
            context1: ObjId::NONE,
            context2: ObjId::NONE,
            resources: [ObjId::NONE; ResKind::COUNT],
            active_info: ObjId::NONE,
            shader_precision_format: ObjId::NONE,
            context_event: ObjId::NONE,
        }
    }
}

/// Strings returned by WebGL for an embedder's privacy profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebGlStrings {
    pub vendor: &'static str, pub renderer: &'static str,
    pub unmasked_vendor: &'static str, pub unmasked_renderer: &'static str,
    pub version_1: &'static str, pub version_2: &'static str,
    pub glsl_1: &'static str, pub glsl_2: &'static str,
}

/// The Chromium profile: the strings must agree with the user agent, never name the real device.
impl Default for WebGlStrings {
    fn default() -> Self { Self::CHROMIUM_MACOS }
}

impl WebGlStrings {
    /// One device for every Mac: the base Apple silicon chip, as the profile's core count says.
    pub const CHROMIUM_MACOS: Self = Self {
        vendor: "WebKit", renderer: "WebKit WebGL", unmasked_vendor: "Google Inc. (Apple)",
        unmasked_renderer: "ANGLE (Apple, ANGLE Metal Renderer: Apple M1, Unspecified Version)",
        version_1: "WebGL 1.0 (OpenGL ES 2.0 Chromium)", version_2: "WebGL 2.0 (OpenGL ES 3.0 Chromium)",
        glsl_1: "WebGL GLSL ES 1.0 (OpenGL ES GLSL ES 1.0 Chromium)",
        glsl_2: "WebGL GLSL ES 3.00 (OpenGL ES GLSL ES 3.0 Chromium)",
    };
    pub const SAFARI_MACOS: Self = Self {
        vendor: "WebKit", renderer: "WebKit WebGL", unmasked_vendor: "Apple Inc.", unmasked_renderer: "Apple GPU",
        version_1: "WebGL 1.0", version_2: "WebGL 2.0", glsl_1: "WebGL GLSL ES 1.00", glsl_2: "WebGL GLSL ES 3.00",
    };
}

/// Realm and class data are independent of the context being operated on.
/// Callbacks can check handles and use the same context borrow throughout.
#[derive(Default)]
pub(crate) struct WebGlBindings {
    classes: WebGlClasses,
    protos: WebGlProtos,
    /// The prototypes of each child window's realm; `protos` are the page's.
    realm_protos: HashMap<RealmId, WebGlProtos>,
    /// Each extension's prototype per realm, made at its first `getExtension`.
    extension_protos: HashMap<(RealmId, &'static str), ObjId>,
}

impl WebGlBindings {
    /// The prototypes of the current realm.
    fn protos(&self, vm: &Vm) -> &WebGlProtos {
        self.realm_protos.get(&vm.current_realm()).unwrap_or(&self.protos)
    }
}

/// Per-document WebGL host subsystem stored on the embedder and accessed via
/// `HostTraceHook::host_extension_mut`.
pub struct WebGlHostState {
    strings: WebGlStrings,
    pub(crate) backend: Arc<dyn GpuBackend>,
    pub(crate) origin: String,
    pub(crate) installed: bool,
    bindings: WebGlBindings,
    next_ctx_id: u64,
    pub(crate) contexts: HashMap<WebGlContextId, WebGlContext>,
    pub(crate) external_image_provider: Option<Box<dyn ExternalImageProvider>>,
    pub(crate) image_bitmap_provider: Option<Box<dyn ImageBitmapProvider>>,
    pub(crate) pending_events: Vec<WebGlContextEventNotice>,
}

impl WebGlHostState {
    pub fn set_strings(&mut self, strings: WebGlStrings) { self.strings = strings; }

    pub fn new(backend: Arc<dyn GpuBackend>, origin: String) -> Self {
        Self {
            strings: WebGlStrings::default(),
            backend,
            origin,
            installed: false,
            bindings: WebGlBindings::default(),
            next_ctx_id: 1,
            contexts: HashMap::new(),
            external_image_provider: None,
            image_bitmap_provider: None,
            pending_events: Vec::new(),
        }
    }

    /// Registers a child window's realm, whose objects take its own prototypes:
    /// `cloned` maps a page prototype to that realm's copy.
    pub fn install_realm(&mut self, realm: RealmId, cloned: impl Fn(ObjId) -> Option<ObjId>) {
        if !self.installed {
            return;
        }
        let mut protos = self.bindings.protos;
        for p in protos.all_mut() {
            *p = cloned(*p).unwrap_or(*p);
        }
        self.bindings.realm_protos.insert(realm, protos);
    }

    pub fn backend(&self) -> &Arc<dyn GpuBackend> {
        &self.backend
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    pub fn set_external_image_provider(&mut self, provider: Option<Box<dyn ExternalImageProvider>>) {
        self.external_image_provider = provider;
    }

    /// Sets the hook resolving `ImageBitmap` objects for texture uploads; consulted after the
    /// external image provider, before reading bitmap-shaped objects directly.
    pub fn set_image_bitmap_provider(&mut self, provider: Option<Box<dyn ImageBitmapProvider>>) {
        self.image_bitmap_provider = provider;
    }

    pub fn owns_class(&self, class_id: HostClassId) -> bool {
        if !self.installed {
            return false;
        }
        let c = &self.bindings.classes;
        c.resources.contains(&class_id)
            || [c.context1, c.context2, c.extension, c.active_info, c.shader_precision_format].contains(&class_id)
    }

    pub fn context_id_for_js_obj(&self, vm: &Vm, val: JsValue) -> Option<WebGlContextId> {
        let obj = val.as_obj()?;
        let (class_id, data_id) = vm.host_data(obj)?;
        (class_id == self.bindings.classes.context1 || class_id == self.bindings.classes.context2)
            .then_some(WebGlContextId(data_id))
    }

    pub fn resize_context(&mut self, ctx_id: WebGlContextId, width: u32, height: u32) {
        if let Some(ctx) = self.contexts.get_mut(&ctx_id) {
            ctx.resize(width, height);
        }
    }

    /// `OffscreenCanvas.transferToImageBitmap()` took the frame: the drawing buffer starts again
    /// as a new one (colour 0, depth 1, stencil 0, origin-clean), whatever the page's clear
    /// values, scissor and write masks.
    pub fn clear_drawing_buffer(&mut self, ctx_id: WebGlContextId) {
        let Some(ctx) = self.contexts.get_mut(&ctx_id) else { return };
        if ctx.is_lost() { return; }
        ctx.flush_pending_pass();
        let mut pass = state::PendingRenderPass::for_target(None, &ctx.canvas_target());
        for a in &mut pass.color_attachments { a.load_op = GpuLoadOp::Clear([0.0; 4]); }
        if let Some(ds) = pass.depth_stencil_attachment.as_mut() {
            ds.depth_load_op = ds.depth_load_op.map(|_| GpuLoadOp::Clear(1.0));
            ds.stencil_load_op = ds.stencil_load_op.map(|_| GpuLoadOp::Clear(0));
        }
        ctx.pending_pass = Some(pass);
        ctx.flush_pending_pass();
        (ctx.origin_clean, ctx.dirty) = (true, true);
    }

    pub fn is_context_origin_clean(&self, ctx_id: WebGlContextId) -> bool {
        self.contexts.get(&ctx_id).is_none_or(|c| c.origin_clean)
    }

    pub fn mark_context_tainted(&mut self, ctx_id: WebGlContextId) {
        if let Some(ctx) = self.contexts.get_mut(&ctx_id) {
            ctx.origin_clean = false;
        }
    }

    pub fn present_context(&mut self, ctx_id: WebGlContextId) -> Result<Option<GpuCanvasSurface>, GpuError> {
        let Some(ctx) = self.contexts.get_mut(&ctx_id) else {
            return Ok(None);
        };
        if ctx.is_lost() || !ctx.dirty {
            return Ok(None);
        }
        ctx.flush_pending_pass();
        let surf = ctx.device.present_canvas(ctx.surface_id)?;
        ctx.dirty = false;
        Ok(Some(surf))
    }

    pub fn present_dirty_contexts(&mut self) -> Vec<(WebGlContextId, Result<GpuCanvasSurface, GpuError>)> {
        self.present_dirty_contexts_if(|_| true)
    }

    pub fn present_dirty_contexts_if(
        &mut self,
        mut should_present: impl FnMut(WebGlContextId) -> bool,
    ) -> Vec<(WebGlContextId, Result<GpuCanvasSurface, GpuError>)> {
        let ids: Vec<WebGlContextId> = self
            .contexts
            .iter()
            .filter_map(|(&id, ctx)| {
                if ctx.dirty && !ctx.context_lost && should_present(id) { Some(id) } else { None }
            })
            .collect();
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            match self.present_context(id) {
                Ok(Some(surf)) => out.push((id, Ok(surf))),
                Ok(None) | Err(GpuError::QuotaExceeded(_)) => {}
                Err(e) => out.push((id, Err(e))),
            }
        }
        out
    }

    /// Straight-alpha pixels for DOM image consumers and canvas serialization.
    pub fn readback_context_rgba8(&mut self, ctx_id: WebGlContextId) -> Result<(u32, u32, Vec<u8>), GpuError> {
        let Some(ctx) = self.contexts.get_mut(&ctx_id) else {
            return Err(GpuError::Validation("unknown WebGL context".to_string()));
        };
        if ctx.is_lost() {
            return Err(GpuError::ContextLost("WebGL context is lost".to_string()));
        }
        ctx.flush_pending_pass();
        let w = ctx.drawing_buffer_width.max(1);
        let h = ctx.drawing_buffer_height.max(1);
        let mut pixels = ctx.device.readback_texture(ReadbackTarget::Canvas(ctx.surface_id), [0, 0, w, h])?;
        if !ctx.options.alpha {
            for px in pixels.chunks_exact_mut(4) { px[3] = 255; }
        } else if ctx.options.premultiplied_alpha {
            for px in pixels.chunks_exact_mut(4) {
                let a = u32::from(px[3]);
                if a == 255 { continue; }
                for c in &mut px[..3] {
                    *c = if a == 0 { 0 } else { ((u32::from(*c) * 255 + a / 2) / a).min(255) as u8 };
                }
            }
        }
        Ok((w, h, pixels))
    }

    pub fn lose_all_contexts(&mut self, reason: &str) {
        for ctx in self.contexts.values_mut() {
            ctx.mark_lost(reason, false);
        }
    }

    /// The host calls this after dispatching the cancelable webglcontextlost event.
    pub fn finish_context_lost_event(&mut self, id: WebGlContextId, default_prevented: bool) {
        if let Some(ctx) = self.contexts.get_mut(&id) {
            if ctx.context_lost && ctx.restore_state == state::RestoreState::AwaitingEvent {
                ctx.restore_state = if default_prevented { state::RestoreState::Allowed } else { state::RestoreState::Denied };
            }
        }
    }

    pub fn poll_events(&mut self) -> Vec<WebGlContextEventNotice> {
        for ctx in self.contexts.values_mut() {
            ctx.turn_id = ctx.turn_id.wrapping_add(1);
            if ctx.context_lost && ctx.restore_state == state::RestoreState::Requested {
                match ctx.restore(self.backend.as_ref(), &self.origin) {
                    Ok(notice) => self.pending_events.push(notice),
                    Err(_) => {
                        ctx.restore_state = state::RestoreState::Allowed;
                        ctx.record_extension_error(constants::INVALID_OPERATION);
                    }
                }
            }
            if !ctx.context_lost { ubo_sync::poll_sync_completions(ctx); }
            ctx.sync_device_lost();
            let ctx_id = ctx.id;
            self.pending_events.extend(ctx.gpu_diagnostics.drain(..).map(|message| WebGlContextEventNotice::Diagnostic { ctx_id, message }));
            if let Some(reason) = ctx.lost_reason.take() {
                self.pending_events.push(WebGlContextEventNotice::ContextLost { ctx_id: ctx.id, canvas_obj: ctx.canvas_obj, reason });
            }
        }
        std::mem::take(&mut self.pending_events)
    }

    pub fn destroy_context(&mut self, ctx_id: WebGlContextId) {
        if let Some(mut ctx) = self.contexts.remove(&ctx_id) {
            ctx.pending_pass = None;
            ctx.device.destroy_canvas_surface(ctx.surface_id);
        }
    }

    pub fn mark_roots(&mut self, tracer: &mut GcTracer<'_>) {
        if !self.installed {
            return;
        }
        for mut p in std::iter::once(self.bindings.protos).chain(self.bindings.realm_protos.values().copied()) {
            for &mut obj in p.all_mut() {
                if obj != ObjId::NONE {
                    tracer.mark_obj(obj);
                }
            }
        }
        for &proto in self.bindings.extension_protos.values() { tracer.mark_obj(proto); }
        for ctx in self.contexts.values() {
            tracer.mark_value(ctx.canvas_obj);
            tracer.mark_obj(ctx.js_obj);
            for &ext in ctx.extension_objs.values() {
                tracer.mark_obj(ext);
            }
            // Bindings retain the JavaScript wrapper so queries return the same object.
            let buffer_obj = |id: Option<u64>| ctx.buffers.get(&id?)?.js_obj;
            let mut mark = |obj: Option<ObjId>| if let Some(obj) = obj { tracer.mark_obj(obj); };
            for id in [ctx.array_buffer, ctx.uniform_buffer, ctx.copy_read_buffer, ctx.copy_write_buffer,
                ctx.pixel_pack_buffer, ctx.pixel_unpack_buffer, ctx.transform_feedback_buffer] { mark(buffer_obj(id)); }
            for b in &ctx.indexed_uniform_buffers { mark(buffer_obj(b.buffer)); }
            for vao in std::iter::once(&ctx.default_vao).chain(ctx.vaos.values()) {
                mark(buffer_obj(vao.element_array_buffer));
                for a in &vao.attribs { mark(buffer_obj(a.buffer)); }
                mark(vao.js_obj);
            }
            for tf in std::iter::once(&ctx.default_tf).chain(ctx.transform_feedbacks.values()) {
                for b in &tf.bindings { mark(buffer_obj(b.buffer)); }
                mark(tf.js_obj);
            }
            for q in ctx.queries.values() { mark(q.js_obj); }
            for t in ctx.textures.values() { tracer.mark_obj(t.js_obj); }
            for sampler in ctx.samplers.values() { tracer.mark_obj(sampler.js_obj); }
            for r in ctx.renderbuffers.values() { tracer.mark_obj(r.js_obj); }
            for f in ctx.framebuffers.values() { tracer.mark_obj(f.js_obj); }
            for s in ctx.shaders.values() { tracer.mark_obj(s.js_obj); }
            for pr in ctx.programs.values() { tracer.mark_obj(pr.js_obj); }
        }
        for ev in &self.pending_events {
            match ev {
                WebGlContextEventNotice::ContextLost { canvas_obj, .. }
                | WebGlContextEventNotice::ContextRestored { canvas_obj, .. } => {
                    tracer.mark_value(*canvas_obj);
                }
                WebGlContextEventNotice::Diagnostic { .. } => {}
            }
        }
    }

    pub fn trace_object(&mut self, _class_id: HostClassId, _data_id: u64, _tracer: &mut GcTracer<'_>) {}

    pub fn finalize_object(&mut self, class_id: HostClassId, data_id: u64) {
        let resources = &self.bindings.classes.resources;
        let (context, resource) = unpack_handle(data_id);
        // Only the object names a location, and pages may ask for one every frame.
        if class_id == resources[ResKind::UniformLocation as usize] {
            if let Some(ctx) = self.contexts.get_mut(&context) { ctx.uniform_locations.remove(&resource); }
            return;
        }
        if class_id != resources[ResKind::Buffer as usize] { return; }
        let Some(ctx) = self.contexts.get_mut(&context) else { return };
        if let Some(buffer) = ctx.buffers.remove(&resource) {
            if let Some(id) = buffer.gpu_id {
                ctx.flush_if_pass_uses_buffer(Some(id));
                ctx.device.destroy_buffer(id);
            }
        }
    }
}

/// Parse a JS `WebGLContextAttributes` object into [`WebGlContextOptions`].
pub fn parse_context_options(cx: &mut JsContext<'_>, val: JsValue) -> Result<WebGlContextOptions, JsException> {
    let mut opts = WebGlContextOptions::default();
    if val.is_nullish() || !val.is_object() {
        return Ok(opts);
    }
    let read_bool = |cx: &mut JsContext<'_>, key: &str, default: bool| -> JsResult<bool> {
        let v = cx.get_named(val, key)?;
        Ok(if v.is_undefined() { default } else { cx.vm.truthy(v) })
    };
    // Web IDL reads a dictionary's members in lexicographic order.
    opts.alpha = read_bool(cx, "alpha", opts.alpha)?;
    opts.antialias = read_bool(cx, "antialias", opts.antialias)?;
    opts.depth = read_bool(cx, "depth", opts.depth)?;
    opts.desynchronized = read_bool(cx, "desynchronized", opts.desynchronized)?;
    opts.fail_if_major_performance_caveat =
        read_bool(cx, "failIfMajorPerformanceCaveat", opts.fail_if_major_performance_caveat)?;
    let pp = cx.get_named(val, "powerPreference")?;
    if !pp.is_undefined() {
        opts.power_preference = WebGlPowerPreference::parse(&cx.to_string(pp)?);
    }
    opts.premultiplied_alpha = read_bool(cx, "premultipliedAlpha", opts.premultiplied_alpha)?;
    opts.preserve_drawing_buffer = read_bool(cx, "preserveDrawingBuffer", opts.preserve_drawing_buffer)?;
    opts.stencil = read_bool(cx, "stencil", opts.stencil)?;
    Ok(opts)
}

/// Install WebGL 1 & WebGL 2 constructors, prototypes, constants, and methods into the JS realm.
pub fn install_webgl(cx: &mut JsContext<'_>, state: &mut WebGlHostState) -> Result<(), JsException> {
    install_webgl_in_vm(cx.vm, state)
}

/// Same as [`install_webgl`], taking `&mut Vm` directly so embedders inside native callbacks
/// (`with_host(cx, |vm, host| ...)`) can install WebGL without borrowing `cx.host` twice.
pub fn install_webgl_in_vm(vm: &mut Vm, state: &mut WebGlHostState) -> Result<(), JsException> {
    if state.installed {
        return Ok(());
    }
    state.bindings.classes = WebGlClasses {
        context1: vm.register_host_class("WebGLRenderingContext"),
        context2: vm.register_host_class("WebGL2RenderingContext"),
        resources: std::array::from_fn(|i| vm.register_host_class(ResKind::NAMES[i])),
        extension: vm.register_host_class("WebGLExtension"),
        active_info: vm.register_host_class("WebGLActiveInfo"),
        shader_precision_format: vm.register_host_class("WebGLShaderPrecisionFormat"),
    };

    let mut ifaces: Vec<(ObjId, ObjId)> = Vec::new();
    let mut def_iface = |vm: &mut Vm, name: &str, ctor_fn: NativeCallback| -> (ObjId, ObjId) {
        let proto = vm.alloc_ordinary(Some(vm.realm.object_proto));
        let ctor = vm.new_native_fn(name, 0, ctor_fn, true);
        vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
        vm.define_tag(proto, name);
        ifaces.push((proto, ctor));
        let key = vm.atoms.intern(name);
        vm.define_value(vm.global, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
        (proto, ctor)
    };

    let (p1, c1) = def_iface(vm, "WebGLRenderingContext", illegal_ctor);
    let (p2, c2) = def_iface(vm, "WebGL2RenderingContext", illegal_ctor);
    js_bindings::install_context_attributes(vm, p1);
    js_bindings::install_context_attributes(vm, p2);
    constants::install_constants(vm, p1, c1, false);
    constants::install_constants(vm, p2, c2, true);
    js_bindings::install_context_methods(vm, p1, false);
    js_bindings::install_context_methods(vm, p2, true);
    constants::install_drawing_buffer_formats(vm, p1, c1);

    let mut protos = WebGlProtos { context1: p1, context2: p2, ..Default::default() };
    for (i, &name) in ResKind::NAMES.iter().enumerate() {
        // These globals follow the common resources and precede the WebGL 2 types.
        if i == ResKind::Query as usize {
            protos.active_info = def_iface(vm, "WebGLActiveInfo", illegal_ctor).0;
            protos.shader_precision_format = def_iface(vm, "WebGLShaderPrecisionFormat", illegal_ctor).0;
            protos.context_event = def_iface(vm, "WebGLContextEvent", js_bindings::context_event_ctor).0;
        }
        protos.resources[i] = def_iface(vm, name, illegal_ctor).0;
    }
    state.bindings.protos = protos;
    js_bindings::install_reflection_attributes(vm, protos);
    for (proto, ctor) in ifaces {
        vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    }
    // `WebGLContextEvent` is an `Event` where the realm has one.
    if let Some(event) = data_object(vm, vm.global, "Event") {
        if let Some(base) = data_object(vm, event, "prototype") {
            vm.set_object_proto(protos.context_event, Some(base));
            if let Some(ctor) = data_object(vm, protos.context_event, "constructor") {
                vm.set_object_proto(ctor, Some(event));
            }
        }
    }
    state.installed = true;
    Ok(())
}

/// Create a live WebGL 1 or WebGL 2 context bound to `canvas_obj`.
pub fn create_webgl_context(
    vm: &mut Vm,
    state: &mut WebGlHostState,
    canvas_obj: JsValue,
    width: u32,
    height: u32,
    is_webgl2: bool,
    options: WebGlContextOptions,
) -> Result<(WebGlContextId, JsValue), JsException> {
    if !state.installed {
        install_webgl_in_vm(vm, state)?;
    }
    if state.next_ctx_id >= MAX_CONTEXT_ID { return Err(vm.type_error("Too many WebGL contexts")); }
    let api = if is_webgl2 { Web3dApi::WebGl2 } else { Web3dApi::WebGl1 };
    let device = state
        .backend
        .create_device(&state.origin, api)
        .map_err(|e| vm.type_error(&e.to_string()))?;
    // Registration can evict an older device. Release its attachments before reserving
    // this canvas's drawing buffer. poll_events delivers the saved loss notice.
    for existing in state.contexts.values_mut() { existing.sync_device_lost(); }
    let ctx_id = WebGlContextId(state.next_ctx_id);
    state.next_ctx_id += 1;

    let protos = state.bindings.protos(vm);
    let proto = if is_webgl2 { protos.context2 } else { protos.context1 };
    let class_id = if is_webgl2 { state.bindings.classes.context2 } else { state.bindings.classes.context1 };
    let js_obj = vm.alloc_host_object(Some(proto), class_id, ctx_id.0, Vec::new());

    let ctx = WebGlContext::new(
        ctx_id,
        is_webgl2,
        options,
        canvas_obj,
        js_obj,
        width,
        height,
        device,
        state.strings,
        || {
            let Some(victim) = state.contexts.values_mut().filter(|c| !c.context_lost).min_by_key(|c| c.id.0) else { return false; };
            victim.mark_lost("Origin GPU memory exhausted while creating a drawing buffer", false);
            true
        },
    )
    .map_err(|e| vm.type_error(&e.to_string()))?;

    state.contexts.insert(ctx_id, ctx);
    Ok((ctx_id, JsValue::from_obj(js_obj)))
}

// --- Internal JS & Handle Helpers ---

/// The object in data property `name` of `obj`, read without running script.
fn data_object(vm: &mut Vm, obj: ObjId, name: &str) -> Option<ObjId> {
    let key = vm.atoms.intern(name);
    match vm.get_own(obj, key)? {
        (SlotValue::Data(v), _) => v.as_obj(),
        _ => None,
    }
}

fn illegal_ctor(cx: &mut JsContext<'_>, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    Err(cx.vm.type_error("Illegal constructor"))
}

pub(crate) fn arg(args: &[JsValue], i: usize) -> JsValue {
    args.get(i).copied().unwrap_or(JsValue::UNDEFINED)
}

pub(crate) fn define_method(vm: &mut Vm, proto: ObjId, name: &str, len: u16, cb: NativeCallback) {
    let f = vm.new_native_fn(name, len, cb, false);
    let key = vm.atoms.intern(name);
    vm.define_value(proto, key, JsValue::from_obj(f), PropFlags::DEFAULT);
}

pub(crate) fn define_accessor(
    vm: &mut Vm,
    proto: ObjId,
    name: &str,
    get: Option<NativeCallback>,
    set: Option<NativeCallback>,
) {
    let key = vm.atoms.intern(name);
    let flags = PropFlags(PropFlags::ENUMERABLE | PropFlags::CONFIGURABLE);
    if let Some(g) = get {
        let f = vm.new_native_fn(&format!("get {name}"), 0, g, false);
        vm.define_accessor(proto, key, f, true, flags);
    }
    if let Some(s) = set {
        let f = vm.new_native_fn(&format!("set {name}"), 1, s, false);
        vm.define_accessor(proto, key, f, false, flags);
    }
}

pub(crate) fn define_const(vm: &mut Vm, obj: ObjId, name: &str, val: u32) {
    let key = vm.atoms.intern(name);
    vm.define_value(obj, key, JsValue::number(val as f64), PropFlags(PropFlags::ENUMERABLE));
}

/// A resource object's data: its handle below, its context's id above.
const HANDLE_BITS: u32 = HandleSlab::<()>::HANDLE_BITS;
/// Contexts get ids below this, so an id always fits above a handle.
const MAX_CONTEXT_ID: u64 = 1 << (u64::BITS - HANDLE_BITS);

fn pack_handle(ctx_id: WebGlContextId, res_id: u64) -> u64 {
    ctx_id.0 << HANDLE_BITS | res_id
}

fn unpack_handle(data_id: u64) -> (WebGlContextId, u64) {
    (WebGlContextId(data_id >> HANDLE_BITS), data_id & ((1 << HANDLE_BITS) - 1))
}

/// WebGL constructors still return typed, inert handles during context loss.
pub(crate) fn lost_resource(vm: &mut Vm, bindings: &WebGlBindings, kind: ResKind, ctx: &WebGlContext) -> JsValue {
    JsValue::from_obj(make_res_obj(vm, bindings, kind, ctx.id, state::INERT_HANDLE))
}

pub(crate) fn make_res_obj(
    vm: &mut Vm,
    bindings: &WebGlBindings,
    kind: ResKind,
    ctx_id: WebGlContextId,
    res_id: u64,
) -> ObjId {
    let class_id = bindings.classes.resources[kind as usize];
    let proto = bindings.protos(vm).resources[kind as usize];
    vm.alloc_host_object(Some(proto), class_id, pack_handle(ctx_id, res_id), Vec::new())
}

pub(crate) fn extract_res_handle(
    vm: &Vm,
    bindings: &WebGlBindings,
    kind: ResKind,
    val: JsValue,
) -> Option<(WebGlContextId, u64)> {
    let obj = val.as_obj()?;
    let expected = bindings.classes.resources[kind as usize];
    let (class_id, data_id) = vm.host_data(obj)?;
    (class_id == expected).then(|| unpack_handle(data_id))
}

pub(crate) fn require_res_handle(
    vm: &mut Vm,
    bindings: &WebGlBindings,
    kind: ResKind,
    val: JsValue,
) -> Result<(WebGlContextId, u64), JsException> {
    extract_res_handle(vm, bindings, kind, val).ok_or_else(|| vm.type_error("Invalid WebGL object argument"))
}

pub(crate) fn opt_res_handle(
    vm: &mut Vm,
    bindings: &WebGlBindings,
    kind: ResKind,
    val: JsValue,
) -> Result<Option<(WebGlContextId, u64)>, JsException> {
    if val.is_nullish() {
        return Ok(None);
    }
    require_res_handle(vm, bindings, kind, val).map(Some)
}

/// Required object arguments throw on the wrong brand. GL failures instead
/// return the method's own sentinel and put the error on the context.
pub(crate) fn with_resource(
    cx: &mut JsContext<'_>, this: JsValue, kind: ResKind, value: JsValue, fallback: JsValue,
    action: impl FnOnce(&mut Vm, &WebGlBindings, &mut WebGlContext, u64) -> Result<JsValue, u32>,
) -> JsResult<JsValue> {
    with_bindings(cx, this, |vm, bindings, ctx| {
        let (owner, id) = require_res_handle(vm, bindings, kind, value)?;
        if ctx.is_lost() { return Ok(fallback); }
        let result = if owner == ctx.id {
            action(vm, bindings, ctx, id)
        } else {
            Err(constants::INVALID_OPERATION)
        };
        Ok(gl_value(ctx, result, fallback))
    })
}

/// Allocate a typed handle even on a lost context, but give only live handles backing state.
pub(crate) fn create_resource(
    cx: &mut JsContext<'_>, this: JsValue, kind: ResKind,
    insert: impl FnOnce(&mut WebGlContext, u64, ObjId),
) -> JsResult<JsValue> {
    with_bindings(cx, this, |vm, bindings, ctx| {
        let lost = ctx.is_lost();
        let id = ctx.reserve(kind);
        let obj = make_res_obj(vm, bindings, kind, ctx.id, id);
        if !lost {
            insert(ctx, id, obj);
        }
        Ok(JsValue::from_obj(obj))
    })
}

/// Check the WebIDL object type even during context loss. Foreign handles are
/// treated differently by queries, deletion and binding.
pub(crate) fn with_optional_resource(
    cx: &mut JsContext<'_>, this: JsValue, kind: ResKind, value: JsValue,
    action: impl FnOnce(&Vm, &mut WebGlContext, Option<(WebGlContextId, u64)>) -> Result<JsValue, u32>,
) -> JsResult<JsValue> {
    with_bindings(cx, this, |vm, bindings, ctx| {
        let handle = opt_res_handle(vm, bindings, kind, value)?;
        let result = action(vm, ctx, handle);
        Ok(gl_value(ctx, result, JsValue::UNDEFINED))
    })
}

pub(crate) fn is_resource(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], kind: ResKind,
    is_live: impl FnOnce(&WebGlContext, u64) -> bool,
) -> JsResult<JsValue> {
    with_optional_resource(cx, this, kind, arg(args, 0), |_, ctx, handle| {
        let live = !ctx.is_lost() && handle.is_some_and(|(owner, id)| owner == ctx.id && is_live(ctx, id));
        Ok(JsValue::from_bool(live))
    })
}

pub(crate) fn delete_resource(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], kind: ResKind,
    delete: impl FnOnce(&mut WebGlContext, u64),
) -> JsResult<JsValue> {
    with_optional_resource(cx, this, kind, arg(args, 0), |_, ctx, handle| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if let Some((owner, id)) = handle {
            if owner != ctx.id { return Err(constants::INVALID_OPERATION); }
            delete(ctx, id);
        }
        Ok(JsValue::UNDEFINED)
    })
}

/// A null binding clears the slot. Reject a foreign object before target validation.
pub(crate) fn with_binding(
    cx: &mut JsContext<'_>, this: JsValue, kind: ResKind, value: JsValue,
    bind: impl FnOnce(&mut WebGlContext, Option<u64>) -> Result<(), u32>,
) -> JsResult<JsValue> {
    with_optional_resource(cx, this, kind, value, |_, ctx, handle| {
        if handle.is_some_and(|(owner, _)| owner != ctx.id) {
            return Err(constants::INVALID_OPERATION);
        }
        if !ctx.is_lost() {
            bind(ctx, handle.map(|(_, id)| id))?;
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn webgl_host<'a>(cx: &'a mut JsContext<'_>) -> JsResult<(&'a mut Vm, &'a mut WebGlHostState)> {
    let Some(host) = cx.host.as_deref_mut() else {
        return Err(cx.vm.type_error("No active WebGL host"));
    };
    let Some(state) = host
        .host_extension_mut(TypeId::of::<WebGlHostState>())
        .and_then(|a| a.downcast_mut::<WebGlHostState>())
    else {
        return Err(cx.vm.type_error("WebGL host state is not registered"));
    };
    Ok((cx.vm, state))
}

pub(crate) fn with_bindings<R>(
    cx: &mut JsContext<'_>,
    this: JsValue,
    f: impl FnOnce(&mut Vm, &mut WebGlBindings, &mut WebGlContext) -> JsResult<R>,
) -> JsResult<R> {
    let (vm, state) = webgl_host(cx)?;
    let Some(ctx_id) = state.context_id_for_js_obj(vm, this) else {
        return Err(vm.type_error("Illegal invocation: expected WebGLRenderingContext"));
    };
    let Some(ctx) = state.contexts.get_mut(&ctx_id) else {
        return Err(vm.type_error("WebGL context has been destroyed"));
    };
    f(vm, &mut state.bindings, ctx)
}

pub(crate) fn with_ctx_mut<R>(
    cx: &mut JsContext<'_>,
    this: JsValue,
    f: impl FnOnce(&mut Vm, &mut WebGlContext) -> JsResult<R>,
) -> JsResult<R> {
    with_bindings(cx, this, |vm, _, ctx| f(vm, ctx))
}

fn gl_value(ctx: &mut WebGlContext, result: Result<JsValue, u32>, fallback: JsValue) -> JsValue {
    result.unwrap_or_else(|code| {
        ctx.record_error(code);
        fallback
    })
}

/// GL validation errors are queued, and a lost context returns the same
/// method-specific fallback without running the operation.
pub(crate) fn with_active_ctx(
    cx: &mut JsContext<'_>, this: JsValue, fallback: JsValue,
    action: impl FnOnce(&mut Vm, &mut WebGlContext) -> Result<JsValue, u32>,
) -> JsResult<JsValue> {
    with_ctx_mut(cx, this, |vm, ctx| {
        if ctx.is_lost() { return Ok(fallback); }
        let result = action(vm, ctx);
        Ok(gl_value(ctx, result, fallback))
    })
}

/// WebIDL conversion precedes this check. Lost contexts ignore state changes.
pub(crate) fn update_ctx(
    cx: &mut JsContext<'_>,
    this: JsValue,
    update: impl FnOnce(&mut WebGlContext),
) -> JsResult<JsValue> {
    with_active_ctx(cx, this, JsValue::UNDEFINED, |_, ctx| {
        update(ctx);
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) enum ExtensionReturn { Void, Boolean, Text, List, VertexArray }

pub(crate) fn with_ext_ctx(
    cx: &mut JsContext<'_>,
    this: JsValue,
    extension: &str,
    returns: ExtensionReturn,
    f: impl FnOnce(&mut Vm, &mut WebGlBindings, &mut WebGlContext) -> JsResult<JsValue>,
) -> JsResult<JsValue> {
    let (vm, state) = webgl_host(cx)?;
    let ctx_id = this.as_obj().and_then(|o| {
        let (class_id, data_id) = vm.host_data(o)?;
        (class_id == state.bindings.classes.extension).then_some(WebGlContextId(data_id))
    });
    let Some(ctx_id) = ctx_id else {
        return Err(vm.type_error("Illegal invocation: expected WebGL extension object"));
    };
    let Some(ctx) = state.contexts.get_mut(&ctx_id) else {
        return Err(vm.type_error("WebGL context has been destroyed"));
    };
    if ctx.extension_objs.get(extension).copied() != this.as_obj() {
        if ctx.extension_objs.values().any(|&active| Some(active) == this.as_obj()) {
            return Err(vm.type_error("Illegal invocation: wrong WebGL extension"));
        }
        return Ok(match returns {
            ExtensionReturn::Void => JsValue::UNDEFINED,
            ExtensionReturn::Boolean => JsValue::FALSE,
            ExtensionReturn::Text => vm.new_string(""),
            ExtensionReturn::List => JsValue::from_obj(vm.new_array(Vec::new())),
            ExtensionReturn::VertexArray => lost_resource(vm, &state.bindings, ResKind::Vao, ctx),
        });
    }
    f(vm, &mut state.bindings, ctx)
}

pub(crate) fn throw_security_error(cx: &mut JsContext<'_>, message: &str) -> JsException {
    if let Ok(ctor) = cx.get_named(JsValue::from_obj(cx.vm.global), "DOMException") {
        if cx.vm.is_callable(ctor) {
            let msg_v = cx.vm.new_string(message);
            let name_v = cx.vm.new_string("SecurityError");
            if let Ok(obj) = cx.construct(ctor, &[msg_v, name_v], ctor) {
                return JsException::Thrown(obj);
            }
        }
    }
    let obj = cx.vm.new_error_with_proto(cx.vm.realm.error_protos[0], "SecurityError", message);
    let name_val = cx.vm.new_string("SecurityError");
    cx.vm.define_value(obj, Atom::NAME, name_val, PropFlags::HIDDEN);
    let k_code = cx.vm.atoms.intern("code");
    cx.vm.define_value(obj, k_code, JsValue::from_i32(18), PropFlags(PropFlags::ENUMERABLE));
    JsException::Thrown(JsValue::from_obj(obj))
}
