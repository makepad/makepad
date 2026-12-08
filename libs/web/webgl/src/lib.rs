#![forbid(unsafe_code)]

//! Pure-Rust WebGL 1 & WebGL 2 engine and `makepad-js` host bindings
//! decoupled from HAL/shader crates via `makepad_web_types::{GpuBackend, GpuDevice}`.

pub mod constants;

mod buffers_draw;
mod fbo_rbo;
mod gl_state_ops;
mod js_bindings;
mod params_ext;
mod pipeline_cache;
mod pipeline_pass;
mod resources;
mod shaders_uniforms;
mod state;
mod texture_ops;
mod textures_fbo;
mod ubo_sync;
mod uniform_upload;
mod vao_attribs;

use std::any::TypeId;
use std::collections::HashMap;
use std::sync::Arc;

use makepad_js::error::JsResult;
use makepad_js::object::TypedArrayKind;
use makepad_js::vm::Vm;
use makepad_js::{
    Atom, GcTracer, HostClassDef, HostClassId, JsContext, JsException, JsValue, NativeCallback,
    ObjId, ObjectKind, PropFlags,
};
use makepad_web_types::{GpuBackend, GpuCanvasSurface, GpuError, ReadbackTarget, Web3dApi};

use crate::state::WebGlContext;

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
}

/// Embedder hook allowing `libs/web/runtime` (or tests) to plug DOM `HTMLImageElement`,
/// `HTMLCanvasElement`, `HTMLVideoElement`, and `ImageBitmap` sources into `texImage2D`
/// without circular crate dependencies.
pub trait ExternalImageProvider {
    fn resolve_image(&mut self, vm: &mut Vm, val: JsValue) -> Result<Option<ExternalImageData>, JsException>;
}

/// Event emitted by WebGL contexts so the runtime can dispatch DOM `WebGLContextEvent`s.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebGlContextEventNotice {
    ContextLost { ctx_id: WebGlContextId, canvas_obj: JsValue, reason: String },
    ContextRestored { ctx_id: WebGlContextId, canvas_obj: JsValue },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResKind {
    Buffer,
    Framebuffer,
    Program,
    Renderbuffer,
    Shader,
    Texture,
    UniformLocation,
    Query,
    Sampler,
    Sync,
    TransformFeedback,
    Vao,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct WebGlClasses {
    pub context1: HostClassId,
    pub context2: HostClassId,
    pub buffer: HostClassId,
    pub framebuffer: HostClassId,
    pub program: HostClassId,
    pub renderbuffer: HostClassId,
    pub shader: HostClassId,
    pub texture: HostClassId,
    pub uniform_location: HostClassId,
    pub query: HostClassId,
    pub sampler: HostClassId,
    pub sync: HostClassId,
    pub transform_feedback: HostClassId,
    pub vao: HostClassId,
    pub extension: HostClassId,
}

impl Default for WebGlClasses {
    fn default() -> Self {
        let z = HostClassId(u32::MAX);
        Self {
            context1: z,
            context2: z,
            buffer: z,
            framebuffer: z,
            program: z,
            renderbuffer: z,
            shader: z,
            texture: z,
            uniform_location: z,
            query: z,
            sampler: z,
            sync: z,
            transform_feedback: z,
            vao: z,
            extension: z,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct WebGlProtos {
    pub context1: ObjId,
    pub context2: ObjId,
    pub buffer: ObjId,
    pub framebuffer: ObjId,
    pub program: ObjId,
    pub renderbuffer: ObjId,
    pub shader: ObjId,
    pub texture: ObjId,
    pub uniform_location: ObjId,
    pub active_info: ObjId,
    pub shader_precision_format: ObjId,
    pub context_event: ObjId,
    pub query: ObjId,
    pub sampler: ObjId,
    pub sync: ObjId,
    pub transform_feedback: ObjId,
    pub vao: ObjId,
}

impl Default for WebGlProtos {
    fn default() -> Self {
        let n = ObjId::NONE;
        Self {
            context1: n,
            context2: n,
            buffer: n,
            framebuffer: n,
            program: n,
            renderbuffer: n,
            shader: n,
            texture: n,
            uniform_location: n,
            active_info: n,
            shader_precision_format: n,
            context_event: n,
            query: n,
            sampler: n,
            sync: n,
            transform_feedback: n,
            vao: n,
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

impl Default for WebGlStrings {
    fn default() -> Self {
        Self {
            vendor: "Makepad", renderer: "Makepad WebGL", unmasked_vendor: "Makepad", unmasked_renderer: "Makepad WebGL",
            version_1: "WebGL 1.0 (Makepad)", version_2: "WebGL 2.0 (Makepad)",
            glsl_1: "WebGL GLSL ES 1.00 (Makepad)", glsl_2: "WebGL GLSL ES 3.00 (Makepad)",
        }
    }
}

impl WebGlStrings {
    pub const SAFARI_MACOS: Self = Self {
        vendor: "WebKit", renderer: "WebKit WebGL", unmasked_vendor: "Apple Inc.", unmasked_renderer: "Apple GPU",
        version_1: "WebGL 1.0", version_2: "WebGL 2.0", glsl_1: "WebGL GLSL ES 1.00", glsl_2: "WebGL GLSL ES 3.00",
    };
}

/// Per-document WebGL host subsystem stored on the embedder and accessed via
/// `HostTraceHook::host_extension_mut`.
pub struct WebGlHostState {
    strings: WebGlStrings,
    pub(crate) backend: Arc<dyn GpuBackend>,
    pub(crate) origin: String,
    pub(crate) installed: bool,
    pub(crate) classes: WebGlClasses,
    pub(crate) protos: WebGlProtos,
    next_ctx_id: u64,
    pub(crate) contexts: HashMap<WebGlContextId, WebGlContext>,
    pub(crate) external_image_provider: Option<Box<dyn ExternalImageProvider>>,
    pub(crate) pending_events: Vec<WebGlContextEventNotice>,
}

impl WebGlHostState {
    pub fn set_strings(&mut self, strings: WebGlStrings) { self.strings = strings; }

    pub fn new(backend: Arc<dyn GpuBackend>, origin: String) -> Self {
        let adapter = backend.adapter_info();
        let strings = WebGlStrings {
            vendor: adapter.gl_vendor, renderer: adapter.gl_renderer,
            unmasked_vendor: adapter.gl_vendor, unmasked_renderer: adapter.gl_renderer, ..Default::default()
        };
        Self {
            strings,
            backend,
            origin,
            installed: false,
            classes: WebGlClasses::default(),
            protos: WebGlProtos::default(),
            next_ctx_id: 1,
            contexts: HashMap::new(),
            external_image_provider: None,
            pending_events: Vec::new(),
        }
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

    pub fn owns_class(&self, class_id: HostClassId) -> bool {
        if !self.installed {
            return false;
        }
        let c = self.classes;
        [
            c.context1, c.context2, c.buffer, c.framebuffer, c.program, c.renderbuffer,
            c.shader, c.texture, c.uniform_location, c.query, c.sampler, c.sync,
            c.transform_feedback, c.vao, c.extension,
        ]
        .contains(&class_id)
    }

    pub fn context_id_for_js_obj(&self, vm: &Vm, val: JsValue) -> Option<WebGlContextId> {
        let obj = val.as_obj()?;
        if let ObjectKind::Host { class_id, data_id, .. } = vm.heap.obj(obj).kind {
            if class_id == self.classes.context1 || class_id == self.classes.context2 {
                return Some(WebGlContextId(data_id));
            }
        }
        None
    }

    pub fn resize_context(&mut self, ctx_id: WebGlContextId, width: u32, height: u32) {
        if let Some(ctx) = self.contexts.get_mut(&ctx_id) {
            ctx.resize(width, height);
        }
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
        let ids: Vec<WebGlContextId> = self
            .contexts
            .iter()
            .filter_map(|(&id, ctx)| if ctx.dirty && !ctx.context_lost { Some(id) } else { None })
            .collect();
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            match self.present_context(id) {
                Ok(Some(surf)) => out.push((id, Ok(surf))),
                Ok(None) => {}
                Err(e) => out.push((id, Err(e))),
            }
        }
        out
    }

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
        let pixels = ctx.device.readback_texture(ReadbackTarget::Canvas(ctx.surface_id), [0, 0, w, h])?;
        Ok((w, h, pixels))
    }

    pub fn lose_all_contexts(&mut self, reason: &str) {
        for ctx in self.contexts.values_mut() {
            if let Some(notice) = ctx.mark_lost(reason, false) {
                self.pending_events.push(notice);
            }
        }
    }

    pub fn poll_events(&mut self) -> Vec<WebGlContextEventNotice> {
        for ctx in self.contexts.values_mut() {
            if let Some(notice) = ctx.sync_device_lost() {
                self.pending_events.push(notice);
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

    pub(crate) fn ctx_mut(&mut self, id: WebGlContextId) -> Option<&mut WebGlContext> {
        self.contexts.get_mut(&id)
    }

    pub fn mark_roots(&mut self, tracer: &mut GcTracer<'_>) {
        if !self.installed {
            return;
        }
        let p = self.protos;
        for obj in [
            p.context1, p.context2, p.buffer, p.framebuffer, p.program, p.renderbuffer,
            p.shader, p.texture, p.uniform_location, p.active_info, p.shader_precision_format,
            p.context_event, p.query, p.sampler, p.sync, p.transform_feedback, p.vao,
        ] {
            if obj != ObjId::NONE {
                tracer.mark_obj(obj);
            }
        }
        for ctx in self.contexts.values() {
            tracer.mark_value(ctx.canvas_obj);
            tracer.mark_obj(ctx.js_obj);
            for &ext in ctx.extension_objs.values() {
                tracer.mark_obj(ext);
            }
            for b in ctx.buffers.values() { if let Some(o) = b.js_obj { tracer.mark_obj(o); } }
            for v in ctx.vaos.values() { if let Some(o) = v.js_obj { tracer.mark_obj(o); } }
            for t in ctx.textures.values() { if let Some(o) = t.js_obj { tracer.mark_obj(o); } }
            for s in ctx.samplers.values() { if let Some(o) = s.js_obj { tracer.mark_obj(o); } }
            for r in ctx.renderbuffers.values() { if let Some(o) = r.js_obj { tracer.mark_obj(o); } }
            for f in ctx.framebuffers.values() { if let Some(o) = f.js_obj { tracer.mark_obj(o); } }
            for s in ctx.shaders.values() { if let Some(o) = s.js_obj { tracer.mark_obj(o); } }
            for pr in ctx.programs.values() { if let Some(o) = pr.js_obj { tracer.mark_obj(o); } }
        }
        for ev in &self.pending_events {
            match ev {
                WebGlContextEventNotice::ContextLost { canvas_obj, .. }
                | WebGlContextEventNotice::ContextRestored { canvas_obj, .. } => {
                    tracer.mark_value(*canvas_obj);
                }
            }
        }
    }

    pub fn trace_object(&mut self, _class_id: HostClassId, _data_id: u64, _tracer: &mut GcTracer<'_>) {}

    pub fn finalize_object(&mut self, _class_id: HostClassId, _data_id: u64) {}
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
    opts.alpha = read_bool(cx, "alpha", opts.alpha)?;
    opts.depth = read_bool(cx, "depth", opts.depth)?;
    opts.stencil = read_bool(cx, "stencil", opts.stencil)?;
    opts.antialias = read_bool(cx, "antialias", opts.antialias)?;
    opts.premultiplied_alpha = read_bool(cx, "premultipliedAlpha", opts.premultiplied_alpha)?;
    opts.preserve_drawing_buffer = read_bool(cx, "preserveDrawingBuffer", opts.preserve_drawing_buffer)?;
    opts.fail_if_major_performance_caveat =
        read_bool(cx, "failIfMajorPerformanceCaveat", opts.fail_if_major_performance_caveat)?;
    opts.desynchronized = read_bool(cx, "desynchronized", opts.desynchronized)?;
    let pp = cx.get_named(val, "powerPreference")?;
    if !pp.is_undefined() {
        opts.power_preference = WebGlPowerPreference::parse(&cx.to_string(pp)?);
    }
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
    let reg_class = |vm: &mut Vm, name: &str| -> HostClassId {
        vm.host_classes.push(HostClassDef { name: name.to_string() });
        HostClassId(vm.host_classes.len() as u32 - 1)
    };
    state.classes = WebGlClasses {
        context1: reg_class(vm, "WebGLRenderingContext"),
        context2: reg_class(vm, "WebGL2RenderingContext"),
        buffer: reg_class(vm, "WebGLBuffer"),
        framebuffer: reg_class(vm, "WebGLFramebuffer"),
        program: reg_class(vm, "WebGLProgram"),
        renderbuffer: reg_class(vm, "WebGLRenderbuffer"),
        shader: reg_class(vm, "WebGLShader"),
        texture: reg_class(vm, "WebGLTexture"),
        uniform_location: reg_class(vm, "WebGLUniformLocation"),
        query: reg_class(vm, "WebGLQuery"),
        sampler: reg_class(vm, "WebGLSampler"),
        sync: reg_class(vm, "WebGLSync"),
        transform_feedback: reg_class(vm, "WebGLTransformFeedback"),
        vao: reg_class(vm, "WebGLVertexArrayObject"),
        extension: reg_class(vm, "WebGLExtension"),
    };

    let def_iface = |vm: &mut Vm, name: &str, ctor_fn: NativeCallback| -> (ObjId, ObjId) {
        let proto = vm.alloc_object(Some(vm.realm.object_proto), ObjectKind::Ordinary);
        let ctor = vm.new_native_fn(name, 0, ctor_fn, true);
        vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
        let tag = vm.new_string(name);
        vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
        vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
        let key = vm.atoms.intern(name);
        vm.define_value(vm.global, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
        (proto, ctor)
    };

    let (p1, c1) = def_iface(vm, "WebGLRenderingContext", illegal_ctor);
    let (p2, c2) = def_iface(vm, "WebGL2RenderingContext", illegal_ctor);
    constants::install_constants(vm, p1, c1, false);
    constants::install_constants(vm, p2, c2, true);
    js_bindings::install_context_methods(vm, p1, false);
    js_bindings::install_context_methods(vm, p2, true);

    state.protos = WebGlProtos {
        context1: p1,
        context2: p2,
        buffer: def_iface(vm, "WebGLBuffer", illegal_ctor).0,
        framebuffer: def_iface(vm, "WebGLFramebuffer", illegal_ctor).0,
        program: def_iface(vm, "WebGLProgram", illegal_ctor).0,
        renderbuffer: def_iface(vm, "WebGLRenderbuffer", illegal_ctor).0,
        shader: def_iface(vm, "WebGLShader", illegal_ctor).0,
        texture: def_iface(vm, "WebGLTexture", illegal_ctor).0,
        uniform_location: def_iface(vm, "WebGLUniformLocation", illegal_ctor).0,
        active_info: def_iface(vm, "WebGLActiveInfo", illegal_ctor).0,
        shader_precision_format: def_iface(vm, "WebGLShaderPrecisionFormat", illegal_ctor).0,
        context_event: def_iface(vm, "WebGLContextEvent", js_bindings::context_event_ctor).0,
        query: def_iface(vm, "WebGLQuery", illegal_ctor).0,
        sampler: def_iface(vm, "WebGLSampler", illegal_ctor).0,
        sync: def_iface(vm, "WebGLSync", illegal_ctor).0,
        transform_feedback: def_iface(vm, "WebGLTransformFeedback", illegal_ctor).0,
        vao: def_iface(vm, "WebGLVertexArrayObject", illegal_ctor).0,
    };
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
    let api = if is_webgl2 { Web3dApi::WebGl2 } else { Web3dApi::WebGl1 };
    let device = state
        .backend
        .create_device(&state.origin, api)
        .map_err(|e| vm.type_error(&e.to_string()))?;
    let ctx_id = WebGlContextId(state.next_ctx_id);
    state.next_ctx_id += 1;

    let proto = if is_webgl2 { state.protos.context2 } else { state.protos.context1 };
    let class_id = if is_webgl2 { state.classes.context2 } else { state.classes.context1 };
    let js_obj = vm.alloc_object(
        Some(proto),
        ObjectKind::Host { class_id, data_id: ctx_id.0, internal: Vec::new() },
    );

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
    )
    .map_err(|e| vm.type_error(&e.to_string()))?;

    state.contexts.insert(ctx_id, ctx);
    Ok((ctx_id, JsValue::from_obj(js_obj)))
}

// --- Internal JS & Handle Helpers ---

fn illegal_ctor(cx: &mut JsContext<'_>, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    Err(cx.vm.type_error("Illegal constructor"))
}

pub(crate) fn arg(args: &[JsValue], i: usize) -> JsValue {
    args.get(i).copied().unwrap_or(JsValue::UNDEFINED)
}

pub(crate) fn define_method(vm: &mut Vm, proto: ObjId, name: &str, len: u16, cb: NativeCallback) {
    let f = vm.new_native_fn(name, len, cb, false);
    let key = vm.atoms.intern(name);
    vm.define_value(proto, key, JsValue::from_obj(f), PropFlags::HIDDEN);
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
        let f = vm.new_native_fn(name, 0, g, false);
        vm.define_accessor(proto, key, f, true, flags);
    }
    if let Some(s) = set {
        let f = vm.new_native_fn(name, 1, s, false);
        vm.define_accessor(proto, key, f, false, flags);
    }
}

pub(crate) fn define_const(vm: &mut Vm, obj: ObjId, name: &str, val: u32) {
    let key = vm.atoms.intern(name);
    vm.define_value(obj, key, JsValue::number(val as f64), PropFlags(PropFlags::ENUMERABLE));
}

fn pack_handle(ctx_id: WebGlContextId, res_id: u64) -> u64 {
    ((ctx_id.0 & 0xFFFF_FFFF) << 32) | (res_id & 0xFFFF_FFFF)
}

fn unpack_handle(data_id: u64) -> (WebGlContextId, u64) {
    (WebGlContextId(data_id >> 32), data_id & 0xFFFF_FFFF)
}

pub(crate) fn make_res_obj(
    vm: &mut Vm,
    state: &WebGlHostState,
    kind: ResKind,
    ctx_id: WebGlContextId,
    res_id: u64,
) -> ObjId {
    let (class_id, proto) = match kind {
        ResKind::Buffer => (state.classes.buffer, state.protos.buffer),
        ResKind::Framebuffer => (state.classes.framebuffer, state.protos.framebuffer),
        ResKind::Program => (state.classes.program, state.protos.program),
        ResKind::Renderbuffer => (state.classes.renderbuffer, state.protos.renderbuffer),
        ResKind::Shader => (state.classes.shader, state.protos.shader),
        ResKind::Texture => (state.classes.texture, state.protos.texture),
        ResKind::UniformLocation => (state.classes.uniform_location, state.protos.uniform_location),
        ResKind::Query => (state.classes.query, state.protos.query),
        ResKind::Sampler => (state.classes.sampler, state.protos.sampler),
        ResKind::Sync => (state.classes.sync, state.protos.sync),
        ResKind::TransformFeedback => (state.classes.transform_feedback, state.protos.transform_feedback),
        ResKind::Vao => (state.classes.vao, state.protos.vao),
    };
    vm.alloc_object(
        Some(proto),
        ObjectKind::Host { class_id, data_id: pack_handle(ctx_id, res_id), internal: Vec::new() },
    )
}

pub(crate) fn extract_res_handle(
    vm: &Vm,
    state: &WebGlHostState,
    kind: ResKind,
    val: JsValue,
) -> Option<(WebGlContextId, u64)> {
    let obj = val.as_obj()?;
    let expected = match kind {
        ResKind::Buffer => state.classes.buffer,
        ResKind::Framebuffer => state.classes.framebuffer,
        ResKind::Program => state.classes.program,
        ResKind::Renderbuffer => state.classes.renderbuffer,
        ResKind::Shader => state.classes.shader,
        ResKind::Texture => state.classes.texture,
        ResKind::UniformLocation => state.classes.uniform_location,
        ResKind::Query => state.classes.query,
        ResKind::Sampler => state.classes.sampler,
        ResKind::Sync => state.classes.sync,
        ResKind::TransformFeedback => state.classes.transform_feedback,
        ResKind::Vao => state.classes.vao,
    };
    if let ObjectKind::Host { class_id, data_id, .. } = vm.heap.obj(obj).kind {
        if class_id == expected {
            return Some(unpack_handle(data_id));
        }
    }
    None
}

pub(crate) fn with_ctx_and_state<R>(
    cx: &mut JsContext<'_>,
    this: JsValue,
    f: impl FnOnce(&mut Vm, &mut WebGlHostState, WebGlContextId) -> JsResult<R>,
) -> JsResult<R> {
    let Some(host) = cx.host.as_deref_mut() else {
        return Err(cx.vm.type_error("No active WebGL host"));
    };
    let Some(state) = host
        .host_extension_mut(TypeId::of::<WebGlHostState>())
        .and_then(|a| a.downcast_mut::<WebGlHostState>())
    else {
        return Err(cx.vm.type_error("WebGL host state is not registered"));
    };
    let Some(ctx_id) = state.context_id_for_js_obj(cx.vm, this) else {
        return Err(cx.vm.type_error("Illegal invocation: expected WebGLRenderingContext"));
    };
    if !state.contexts.contains_key(&ctx_id) {
        return Err(cx.vm.type_error("WebGL context has been destroyed"));
    }
    f(cx.vm, state, ctx_id)
}

pub(crate) fn with_ctx_mut<R>(
    cx: &mut JsContext<'_>,
    this: JsValue,
    f: impl FnOnce(&mut Vm, &mut WebGlContext) -> JsResult<R>,
) -> JsResult<R> {
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let ctx = state.ctx_mut(ctx_id).expect("checked live ctx");
        f(vm, ctx)
    })
}

pub(crate) fn with_ext_ctx<R>(
    cx: &mut JsContext<'_>,
    this: JsValue,
    f: impl FnOnce(&mut Vm, &mut WebGlHostState, WebGlContextId) -> JsResult<R>,
) -> JsResult<R> {
    let Some(host) = cx.host.as_deref_mut() else {
        return Err(cx.vm.type_error("No active WebGL host"));
    };
    let Some(state) = host
        .host_extension_mut(TypeId::of::<WebGlHostState>())
        .and_then(|a| a.downcast_mut::<WebGlHostState>())
    else {
        return Err(cx.vm.type_error("WebGL host state is not registered"));
    };
    let ctx_id = this.as_obj().and_then(|o| match cx.vm.heap.obj(o).kind {
        ObjectKind::Host { class_id, data_id, .. } if class_id == state.classes.extension => {
            Some(WebGlContextId(data_id))
        }
        _ => None,
    });
    let Some(ctx_id) = ctx_id else {
        return Err(cx.vm.type_error("Illegal invocation: expected WebGL extension object"));
    };
    if !state.contexts.contains_key(&ctx_id) {
        return Err(cx.vm.type_error("WebGL context has been destroyed"));
    }
    f(cx.vm, state, ctx_id)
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

pub(crate) fn make_float32_array(vm: &mut Vm, values: &[f32]) -> ObjId {
    let mut bytes = Vec::with_capacity(values.len() * 4);
    for &v in values {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    let buffer = vm.new_array_buffer(bytes);
    vm.alloc_object(
        Some(vm.realm.typed_protos[TypedArrayKind::Float32 as usize]),
        ObjectKind::TypedArray { kind: TypedArrayKind::Float32, buffer, byte_offset: 0, len: values.len() },
    )
}

pub(crate) fn make_int32_array(vm: &mut Vm, values: &[i32]) -> ObjId {
    let mut bytes = Vec::with_capacity(values.len() * 4);
    for &v in values {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    let buffer = vm.new_array_buffer(bytes);
    vm.alloc_object(
        Some(vm.realm.typed_protos[TypedArrayKind::Int32 as usize]),
        ObjectKind::TypedArray { kind: TypedArrayKind::Int32, buffer, byte_offset: 0, len: values.len() },
    )
}

pub(crate) fn make_uint32_array(vm: &mut Vm, values: &[u32]) -> ObjId {
    let mut bytes = Vec::with_capacity(values.len() * 4);
    for &v in values {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    let buffer = vm.new_array_buffer(bytes);
    vm.alloc_object(
        Some(vm.realm.typed_protos[TypedArrayKind::Uint32 as usize]),
        ObjectKind::TypedArray { kind: TypedArrayKind::Uint32, buffer, byte_offset: 0, len: values.len() },
    )
}
