#![forbid(unsafe_code)]

//! Pure-Rust WebGPU engine and `makepad-js` host bindings decoupled from
//! HAL/shader crates via `makepad_web_types::{GpuBackend, GpuDevice}`.

mod adapter_device;
mod bind_groups;
mod buffer;
mod canvas_context;
pub mod constants;
mod encoders_queue;
mod helpers;
mod limits;
mod parse;
mod passes;
mod pipelines_bind;
mod queue;
mod render_bundle;
mod resources;
mod wgsl_reflect;

use std::collections::HashMap;
use std::sync::Arc;

use makepad_js::error::JsResult;
use makepad_js::object::SlotValue;
use makepad_js::vm::Vm;
use makepad_js::{
    Atom, GcTracer, HostClassDef, HostClassId, JsContext, JsException, JsValue, NativeCallback,
    ObjId, PropFlags,
};
use makepad_web_types::{GpuBackend, GpuCanvasSurface, GpuError, ReadbackTarget, SanitizedAdapterInfo};

pub use adapter_device::{destroy_origin_devices, poll_devices};
pub use canvas_context::create_canvas_context;
use adapter_device::{AdapterState, DeviceState};
use bind_groups::{BindGroupLayoutState, BindGroupState, PipelineLayoutState};
use buffer::BufferState;
use canvas_context::CanvasContextState;
use encoders_queue::{CommandBufferState, CommandEncoderState};
use helpers::{own, with_state};
use limits::ResolvedLimits;
use passes::{ComputePassState, RenderPassState};
use pipelines_bind::{ComputePipelineState, RenderPipelineState};
use render_bundle::{RenderBundleEncoderState, RenderBundleState};
use resources::{QuerySetState, SamplerState, ShaderModuleState, TextureState, TextureViewState};

/// Decoded RGBA8 image returned by [`ExternalImageProvider`] for `GPUQueue.copyExternalImageToTexture`.
#[derive(Clone, Debug)]
pub struct ExternalImageData {
    pub width: u32,
    pub height: u32,
    pub rgba8: Vec<u8>,
    /// `false` if the source is cross-origin tainted; triggers `SecurityError` per WebGPU spec.
    pub origin_clean: bool,
}

/// Embedder hook resolving DOM/Canvas/ImageBitmap sources passed to `copyExternalImageToTexture`.
pub trait ExternalImageProvider {
    fn resolve_external_image(&mut self, vm: &Vm, source: JsValue) -> Option<ExternalImageData>;
}

/// Embedder hook resolving `ImageBitmap` sources (decoded pixels behind a host object) for
/// `copyExternalImageToTexture`. `None`: not a bitmap. A closed bitmap resolves with zero size.
pub trait ImageBitmapProvider {
    fn resolve_image_bitmap(&mut self, vm: &Vm, source: JsValue) -> Option<ExternalImageData>;
}

impl<F: FnMut(&Vm, JsValue) -> Option<ExternalImageData>> ImageBitmapProvider for F {
    fn resolve_image_bitmap(&mut self, vm: &Vm, source: JsValue) -> Option<ExternalImageData> {
        self(vm, source)
    }
}

/// Decision returned by [`WebGpuPolicyHook::check_request_adapter`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebGpuPolicyDecision {
    Allow,
    DenySilent,
}

/// Optional embedder hook allowing `makepad-web-runtime` to enforce `PromptPerOrigin`
/// and emit `PageEvent::Web3dBlocked` / `Web3dActive`.
pub trait WebGpuPolicyHook {
    fn check_request_adapter(&mut self, origin: &str, is_secure_context: bool) -> WebGpuPolicyDecision;
    fn notify_active(&mut self, _origin: &str) {}
}

/// One presented WebGPU canvas frame returned by [`WebGpuHostState::present_dirty_canvases`].
#[derive(Clone, Debug)]
pub struct PresentedCanvas {
    pub ctx_id: u64,
    pub canvas_obj: JsValue,
    pub surface: GpuCanvasSurface,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GpuErrorKind {
    Validation,
    OutOfMemory,
    Internal,
}

impl GpuErrorKind {
    pub(crate) fn parse_filter(s: &str) -> Option<Self> {
        match s {
            "validation" => Some(Self::Validation),
            "out-of-memory" => Some(Self::OutOfMemory),
            "internal" => Some(Self::Internal),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum HostClass {
    Gpu = 0,
    GpuAdapter,
    GpuAdapterInfo,
    GpuSupportedFeatures,
    GpuSupportedLimits,
    GpuDevice,
    GpuDeviceLostInfo,
    GpuQueue,
    GpuCanvasContext,
    GpuBuffer,
    GpuTexture,
    GpuTextureView,
    GpuSampler,
    GpuShaderModule,
    GpuCompilationInfo,
    GpuCompilationMessage,
    GpuQuerySet,
    GpuBindGroupLayout,
    GpuBindGroup,
    GpuPipelineLayout,
    GpuRenderPipeline,
    GpuComputePipeline,
    GpuCommandEncoder,
    GpuRenderPassEncoder,
    GpuComputePassEncoder,
    GpuRenderBundleEncoder,
    GpuRenderBundle,
    GpuCommandBuffer,
    GpuError,
    GpuValidationError,
    GpuOutOfMemoryError,
    GpuInternalError,
    GpuPipelineError,
    GpuUncapturedErrorEvent,
}

impl HostClass {
    pub(crate) const COUNT: usize = 34;
    pub(crate) const ALL: [(HostClass, &'static str, Option<HostClass>); Self::COUNT] = [
        (Self::Gpu, "GPU", None),
        (Self::GpuAdapter, "GPUAdapter", None),
        (Self::GpuAdapterInfo, "GPUAdapterInfo", None),
        (Self::GpuSupportedFeatures, "GPUSupportedFeatures", None),
        (Self::GpuSupportedLimits, "GPUSupportedLimits", None),
        (Self::GpuDevice, "GPUDevice", None),
        (Self::GpuDeviceLostInfo, "GPUDeviceLostInfo", None),
        (Self::GpuQueue, "GPUQueue", None),
        (Self::GpuCanvasContext, "GPUCanvasContext", None),
        (Self::GpuBuffer, "GPUBuffer", None),
        (Self::GpuTexture, "GPUTexture", None),
        (Self::GpuTextureView, "GPUTextureView", None),
        (Self::GpuSampler, "GPUSampler", None),
        (Self::GpuShaderModule, "GPUShaderModule", None),
        (Self::GpuCompilationInfo, "GPUCompilationInfo", None),
        (Self::GpuCompilationMessage, "GPUCompilationMessage", None),
        (Self::GpuQuerySet, "GPUQuerySet", None),
        (Self::GpuBindGroupLayout, "GPUBindGroupLayout", None),
        (Self::GpuBindGroup, "GPUBindGroup", None),
        (Self::GpuPipelineLayout, "GPUPipelineLayout", None),
        (Self::GpuRenderPipeline, "GPURenderPipeline", None),
        (Self::GpuComputePipeline, "GPUComputePipeline", None),
        (Self::GpuCommandEncoder, "GPUCommandEncoder", None),
        (Self::GpuRenderPassEncoder, "GPURenderPassEncoder", None),
        (Self::GpuComputePassEncoder, "GPUComputePassEncoder", None),
        (Self::GpuRenderBundleEncoder, "GPURenderBundleEncoder", None),
        (Self::GpuRenderBundle, "GPURenderBundle", None),
        (Self::GpuCommandBuffer, "GPUCommandBuffer", None),
        (Self::GpuError, "GPUError", None),
        (Self::GpuValidationError, "GPUValidationError", Some(Self::GpuError)),
        (Self::GpuOutOfMemoryError, "GPUOutOfMemoryError", Some(Self::GpuError)),
        (Self::GpuInternalError, "GPUInternalError", Some(Self::GpuError)),
        (Self::GpuPipelineError, "GPUPipelineError", None),
        (Self::GpuUncapturedErrorEvent, "GPUUncapturedErrorEvent", None),
    ];
}

#[derive(Clone, Copy)]
pub(crate) struct WebGpuIntrinsics {
    pub promise_with_resolvers: ObjId,
    pub promise_resolve: ObjId,
    pub promise_then: ObjId,
    pub set_add: ObjId,
    pub set_has: ObjId,
    pub set_keys: ObjId,
    pub set_values: ObjId,
    pub set_entries: ObjId,
    pub set_for_each: ObjId,
    pub set_size_get: ObjId,
}

impl Default for WebGpuIntrinsics {
    fn default() -> Self {
        Self {
            promise_with_resolvers: ObjId::NONE,
            promise_resolve: ObjId::NONE,
            promise_then: ObjId::NONE,
            set_add: ObjId::NONE,
            set_has: ObjId::NONE,
            set_keys: ObjId::NONE,
            set_values: ObjId::NONE,
            set_entries: ObjId::NONE,
            set_for_each: ObjId::NONE,
            set_size_get: ObjId::NONE,
        }
    }
}

/// Per-document WebGPU host subsystem stored on the embedder and accessed via
/// `HostTraceHook::host_extension_mut`.
pub struct WebGpuHostState {
    backend: Arc<dyn GpuBackend>,
    origin: String,
    is_secure_context: bool,
    pub(crate) policy_hook: Option<Box<dyn WebGpuPolicyHook>>,
    pub(crate) external_image_provider: Option<Box<dyn ExternalImageProvider>>,
    pub(crate) image_bitmap_provider: Option<Box<dyn ImageBitmapProvider>>,
    installed: bool,
    next_id: u64,
    classes: [HostClassId; HostClass::COUNT],
    protos: [ObjId; HostClass::COUNT],
    ctors: [ObjId; HostClass::COUNT],
    pub(crate) intrinsics: WebGpuIntrinsics,
    pub(crate) gpu_obj: Option<ObjId>,
    pub(crate) complete_map_fn: Option<ObjId>,
    pub(crate) flush_uncaptured_fn: Option<ObjId>,
    pub(crate) pending_map_completions: Vec<u64>,
    pub(crate) pending_uncaptured_devices: Vec<u64>,
    pub(crate) adapters: HashMap<u64, AdapterState>,
    pub(crate) adapter_infos: HashMap<u64, SanitizedAdapterInfo>,
    pub(crate) limits_objects: HashMap<u64, ResolvedLimits>,
    pub(crate) devices: HashMap<u64, DeviceState>,
    pub(crate) canvas_contexts: HashMap<u64, CanvasContextState>,
    pub(crate) buffers: HashMap<u64, BufferState>,
    pub(crate) textures: HashMap<u64, TextureState>,
    pub(crate) texture_views: HashMap<u64, TextureViewState>,
    pub(crate) samplers: HashMap<u64, SamplerState>,
    pub(crate) shader_modules: HashMap<u64, ShaderModuleState>,
    pub(crate) query_sets: HashMap<u64, QuerySetState>,
    pub(crate) bind_group_layouts: HashMap<u64, BindGroupLayoutState>,
    pub(crate) pipeline_layouts: HashMap<u64, PipelineLayoutState>,
    pub(crate) bind_groups: HashMap<u64, BindGroupState>,
    pub(crate) render_pipelines: HashMap<u64, RenderPipelineState>,
    pub(crate) compute_pipelines: HashMap<u64, ComputePipelineState>,
    pub(crate) command_encoders: HashMap<u64, CommandEncoderState>,
    pub(crate) render_passes: HashMap<u64, RenderPassState>,
    pub(crate) compute_passes: HashMap<u64, ComputePassState>,
    pub(crate) render_bundle_encoders: HashMap<u64, RenderBundleEncoderState>,
    pub(crate) render_bundles: HashMap<u64, RenderBundleState>,
    pub(crate) command_buffers: HashMap<u64, CommandBufferState>,
}

impl WebGpuHostState {
    pub fn new(backend: Arc<dyn GpuBackend>, origin: String, is_secure_context: bool) -> Self {
        Self {
            backend,
            origin,
            is_secure_context,
            policy_hook: None,
            external_image_provider: None,
            image_bitmap_provider: None,
            installed: false,
            next_id: 1,
            classes: [HostClassId(0); HostClass::COUNT],
            protos: [ObjId::NONE; HostClass::COUNT],
            ctors: [ObjId::NONE; HostClass::COUNT],
            intrinsics: WebGpuIntrinsics::default(),
            gpu_obj: None,
            complete_map_fn: None,
            flush_uncaptured_fn: None,
            pending_map_completions: Vec::new(),
            pending_uncaptured_devices: Vec::new(),
            adapters: HashMap::new(),
            adapter_infos: HashMap::new(),
            limits_objects: HashMap::new(),
            devices: HashMap::new(),
            canvas_contexts: HashMap::new(),
            buffers: HashMap::new(),
            textures: HashMap::new(),
            texture_views: HashMap::new(),
            samplers: HashMap::new(),
            shader_modules: HashMap::new(),
            query_sets: HashMap::new(),
            bind_group_layouts: HashMap::new(),
            pipeline_layouts: HashMap::new(),
            bind_groups: HashMap::new(),
            render_pipelines: HashMap::new(),
            compute_pipelines: HashMap::new(),
            command_encoders: HashMap::new(),
            render_passes: HashMap::new(),
            compute_passes: HashMap::new(),
            render_bundle_encoders: HashMap::new(),
            render_bundles: HashMap::new(),
            command_buffers: HashMap::new(),
        }
    }

    pub fn backend(&self) -> &Arc<dyn GpuBackend> {
        &self.backend
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    pub fn is_secure_context(&self) -> bool {
        self.is_secure_context
    }

    pub fn gpu_object(&self) -> Option<ObjId> {
        self.gpu_obj
    }

    pub fn set_policy_hook(&mut self, hook: Option<Box<dyn WebGpuPolicyHook>>) {
        self.policy_hook = hook;
    }

    pub fn set_external_image_provider(&mut self, provider: Option<Box<dyn ExternalImageProvider>>) {
        self.external_image_provider = provider;
    }

    /// Sets the hook resolving `ImageBitmap` sources of `copyExternalImageToTexture`; consulted
    /// after the external image provider, before reading bitmap-shaped objects directly.
    pub fn set_image_bitmap_provider(&mut self, provider: Option<Box<dyn ImageBitmapProvider>>) {
        self.image_bitmap_provider = provider;
    }

    pub(crate) fn fresh_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub(crate) fn proto(&self, class: HostClass) -> ObjId {
        self.protos[class as usize]
    }

    pub(crate) fn alloc_host(
        &self,
        vm: &mut Vm,
        class: HostClass,
        data_id: u64,
        internal: Vec<JsValue>,
    ) -> ObjId {
        vm.alloc_host_object(Some(self.protos[class as usize]), self.classes[class as usize], data_id, internal)
    }

    pub(crate) fn try_id(&self, vm: &Vm, value: JsValue, class: HostClass) -> Option<u64> {
        let oid = value.as_obj()?;
        let (class_id, data_id) = vm.host_data(oid)?;
        (class_id == self.classes[class as usize]).then_some(data_id)
    }

    pub(crate) fn receiver_id(&self, vm: &mut Vm, value: JsValue, class: HostClass) -> JsResult<u64> {
        self.try_id(vm, value, class)
            .ok_or_else(|| vm.type_error(&format!("Incompatible {} receiver", HostClass::ALL[class as usize].1)))
    }

    pub(crate) fn host_class_of(&self, id: HostClassId) -> Option<HostClass> {
        if !self.installed {
            return None;
        }
        for (class, _, _) in HostClass::ALL {
            if self.classes[class as usize] == id {
                return Some(class);
            }
        }
        None
    }

    /// Creates a `GPUCanvasContext` host wrapper for a canvas JS object.
    pub fn create_canvas_context_obj(
        &mut self,
        vm: &mut Vm,
        canvas_obj: JsValue,
        width: u32,
        height: u32,
    ) -> (u64, JsValue) {
        canvas_context::create_canvas_context_inner(vm, self, canvas_obj, width, height)
    }

    /// Updates a `GPUCanvasContext`'s pixel dimensions (e.g. when `<canvas>` width/height changes).
    pub fn resize_canvas_context(&mut self, ctx_id: u64, width: u32, height: u32) -> Result<(), GpuError> {
        canvas_context::resize_canvas_context_inner(self, ctx_id, width, height)
    }

    /// Presents every dirty configured `GPUCanvasContext` and clears its frame texture slot.
    pub fn present_dirty_canvases(&mut self) -> Vec<PresentedCanvas> {
        canvas_context::present_dirty_canvases_inner(self)
    }

    /// Synchronous RGBA8 readback of a configured `GPUCanvasContext` (for `toDataURL`/`drawImage`).
    pub fn readback_canvas(&mut self, ctx_id: u64, rect: [u32; 4]) -> Result<Vec<u8>, GpuError> {
        let Some(ctx) = self.canvas_contexts.get(&ctx_id) else {
            return Err(GpuError::Validation("unknown GPUCanvasContext".into()));
        };
        let (Some(dev_id), Some(surf_id)) = (ctx.device_id, ctx.surface_id) else {
            return Err(GpuError::Validation("GPUCanvasContext is not configured".into()));
        };
        let Some(dev) = self.devices.get_mut(&dev_id) else {
            return Err(GpuError::ContextLost("GPUDevice destroyed".into()));
        };
        dev.backend.readback_texture(ReadbackTarget::Canvas(surf_id), rect)
    }

    pub fn mark_roots(&mut self, tracer: &mut GcTracer<'_>) {
        if !self.installed {
            return;
        }
        for &p in &self.protos {
            if p != ObjId::NONE {
                tracer.mark_obj(p);
            }
        }
        for &c in &self.ctors {
            if c != ObjId::NONE {
                tracer.mark_obj(c);
            }
        }
        for o in [
            self.intrinsics.promise_with_resolvers,
            self.intrinsics.promise_resolve,
            self.intrinsics.promise_then,
            self.intrinsics.set_add,
            self.intrinsics.set_has,
            self.intrinsics.set_keys,
            self.intrinsics.set_values,
            self.intrinsics.set_entries,
            self.intrinsics.set_for_each,
            self.intrinsics.set_size_get,
        ] {
            if o != ObjId::NONE {
                tracer.mark_obj(o);
            }
        }
        for o in [self.gpu_obj, self.complete_map_fn, self.flush_uncaptured_fn].into_iter().flatten() {
            tracer.mark_obj(o);
        }
        for dev in self.devices.values() {
            dev.trace(tracer);
        }
        for buf in self.buffers.values() {
            buf.trace(tracer);
        }
        for ctx in self.canvas_contexts.values() {
            ctx.trace(tracer);
        }
        for adapter in self.adapters.values() {
            adapter.trace(tracer);
        }
    }

    pub fn trace_object(&mut self, class_id: HostClassId, data_id: u64, tracer: &mut GcTracer<'_>) {
        let Some(class) = self.host_class_of(class_id) else {
            return;
        };
        match class {
            HostClass::GpuAdapter => {
                if let Some(a) = self.adapters.get(&data_id) {
                    a.trace(tracer);
                }
            }
            HostClass::GpuDevice => {
                if let Some(d) = self.devices.get(&data_id) {
                    d.trace(tracer);
                }
            }
            HostClass::GpuCanvasContext => {
                if let Some(c) = self.canvas_contexts.get(&data_id) {
                    c.trace(tracer);
                }
            }
            HostClass::GpuBuffer => {
                if let Some(b) = self.buffers.get(&data_id) {
                    b.trace(tracer);
                }
            }
            _ => {}
        }
    }

    pub fn finalize_object(&mut self, class_id: HostClassId, data_id: u64) {
        let Some(class) = self.host_class_of(class_id) else {
            return;
        };
        match class {
            HostClass::GpuAdapter => {
                self.adapters.remove(&data_id);
            }
            HostClass::GpuAdapterInfo => {
                self.adapter_infos.remove(&data_id);
            }
            HostClass::GpuSupportedLimits => {
                self.limits_objects.remove(&data_id);
            }
            HostClass::GpuCanvasContext => {
                if let Some(ctx) = self.canvas_contexts.remove(&data_id) {
                    if let (Some(dev_id), Some(surf_id)) = (ctx.device_id, ctx.surface_id) {
                        if let Some(dev) = self.devices.get_mut(&dev_id) {
                            dev.backend.destroy_canvas_surface(surf_id);
                        }
                    }
                }
            }
            HostClass::GpuBuffer => {
                if let Some(buf) = self.buffers.remove(&data_id) {
                    if !buf.destroyed {
                        if let Some(bid) = buf.backend_id {
                            if let Some(dev) = self.devices.get_mut(&buf.device_id) {
                                dev.backend.destroy_buffer(bid);
                            }
                        }
                    }
                }
            }
            HostClass::GpuTexture => {
                if let Some(tex) = self.textures.remove(&data_id) {
                    if !tex.destroyed {
                        if let resources::TextureBacking::DeviceTexture(tid) = tex.backing {
                            if let Some(dev) = self.devices.get_mut(&tex.device_id) {
                                dev.backend.destroy_texture(tid);
                            }
                        }
                    }
                }
            }
            HostClass::GpuTextureView => {
                self.texture_views.remove(&data_id);
            }
            HostClass::GpuSampler => {
                self.samplers.remove(&data_id);
            }
            HostClass::GpuShaderModule => {
                if let Some(sm) = self.shader_modules.remove(&data_id) {
                    if let Some(sid) = sm.backend_id {
                        if let Some(dev) = self.devices.get_mut(&sm.device_id) {
                            dev.backend.destroy_shader(sid);
                        }
                    }
                }
            }
            HostClass::GpuQuerySet => {
                self.query_sets.remove(&data_id);
            }
            HostClass::GpuBindGroupLayout => {
                self.bind_group_layouts.remove(&data_id);
            }
            HostClass::GpuPipelineLayout => {
                self.pipeline_layouts.remove(&data_id);
            }
            HostClass::GpuBindGroup => {
                self.bind_groups.remove(&data_id);
            }
            HostClass::GpuRenderPipeline => {
                if let Some(p) = self.render_pipelines.remove(&data_id) {
                    if let Some(pid) = p.backend_id {
                        if let Some(dev) = self.devices.get_mut(&p.device_id) {
                            dev.backend.destroy_render_pipeline(pid);
                        }
                    }
                }
            }
            HostClass::GpuComputePipeline => {
                if let Some(p) = self.compute_pipelines.remove(&data_id) {
                    if let Some(pid) = p.backend_id {
                        if let Some(dev) = self.devices.get_mut(&p.device_id) {
                            dev.backend.destroy_compute_pipeline(pid);
                        }
                    }
                }
            }
            HostClass::GpuCommandEncoder => {
                self.command_encoders.remove(&data_id);
            }
            HostClass::GpuRenderPassEncoder => {
                self.render_passes.remove(&data_id);
            }
            HostClass::GpuComputePassEncoder => {
                self.compute_passes.remove(&data_id);
            }
            HostClass::GpuRenderBundleEncoder => {
                self.render_bundle_encoders.remove(&data_id);
            }
            HostClass::GpuRenderBundle => {
                self.render_bundles.remove(&data_id);
            }
            HostClass::GpuCommandBuffer => {
                self.command_buffers.remove(&data_id);
            }
            _ => {}
        }
    }
}

fn illegal_ctor(cx: &mut JsContext<'_>, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    Err(cx.vm.type_error("Illegal constructor"))
}

fn error_ctor(class: HostClass) -> NativeCallback {
    match class {
        HostClass::GpuValidationError => |cx, _, args| {
            if cx.vm.native_new_target.is_undefined() {
                return Err(cx.vm.type_error("GPUValidationError requires new"));
            }
            let msg = if args.is_empty() {
                return Err(cx.vm.type_error("GPUValidationError requires a message"));
            } else {
                cx.to_string(args[0])?.to_string()
            };
            with_state(cx, |vm, s| Ok(helpers::gpu_error_object(vm, s, GpuErrorKind::Validation, &msg)))
        },
        HostClass::GpuOutOfMemoryError => |cx, _, args| {
            if cx.vm.native_new_target.is_undefined() {
                return Err(cx.vm.type_error("GPUOutOfMemoryError requires new"));
            }
            let msg = if args.is_empty() {
                return Err(cx.vm.type_error("GPUOutOfMemoryError requires a message"));
            } else {
                cx.to_string(args[0])?.to_string()
            };
            with_state(cx, |vm, s| Ok(helpers::gpu_error_object(vm, s, GpuErrorKind::OutOfMemory, &msg)))
        },
        HostClass::GpuInternalError => |cx, _, args| {
            if cx.vm.native_new_target.is_undefined() {
                return Err(cx.vm.type_error("GPUInternalError requires new"));
            }
            let msg = if args.is_empty() {
                return Err(cx.vm.type_error("GPUInternalError requires a message"));
            } else {
                cx.to_string(args[0])?.to_string()
            };
            with_state(cx, |vm, s| Ok(helpers::gpu_error_object(vm, s, GpuErrorKind::Internal, &msg)))
        },
        HostClass::GpuPipelineError => |cx, _, args| {
            if cx.vm.native_new_target.is_undefined() {
                return Err(cx.vm.type_error("GPUPipelineError requires new"));
            }
            let msg = if let Some(&v) = args.first() {
                if v.is_undefined() { String::new() } else { cx.to_string(v)?.to_string() }
            } else {
                String::new()
            };
            let opts = helpers::arg(args, 1);
            let reason = helpers::opt_str(cx, opts, "reason")?.ok_or_else(|| {
                cx.vm.type_error("GPUPipelineError options.reason is required")
            })?;
            if reason != "validation" && reason != "internal" {
                return Err(cx.vm.type_error("Invalid GPUPipelineErrorReason"));
            }
            with_state(cx, |vm, s| Ok(helpers::pipeline_error_object(vm, s, &reason, &msg)))
        },
        _ => illegal_ctor,
    }
}

/// Install WebGPU globals (`GPU`, `GPUAdapter`, `GPUDevice`, bitflag namespaces, `navigator.gpu`)
/// into the JS realm.
pub fn install_webgpu(cx: &mut JsContext<'_>, state: &mut WebGpuHostState) -> Result<(), JsException> {
    if state.installed {
        return Ok(());
    }
    let vm = &mut *cx.vm;

    // Cache Promise and Set intrinsics from the realm.
    let promise_ctor = vm.realm.promise_ctor;
    let promise_proto = vm.realm.promise_proto;
    let set_proto = vm.realm.collection_protos[1];
    let set_size_get = match vm.get_own(set_proto, Atom::SIZE) {
        Some((SlotValue::Accessor { get: Some(f), .. }, _)) => f,
        _ => return Err(vm.type_error("Set.prototype.size getter missing")),
    };
    state.intrinsics = WebGpuIntrinsics {
        promise_with_resolvers: own(vm, promise_ctor, "withResolvers")
            .as_obj()
            .ok_or_else(|| vm.type_error("Promise.withResolvers missing"))?,
        promise_resolve: own(vm, promise_ctor, "resolve")
            .as_obj()
            .ok_or_else(|| vm.type_error("Promise.resolve missing"))?,
        promise_then: own(vm, promise_proto, "then")
            .as_obj()
            .ok_or_else(|| vm.type_error("Promise.prototype.then missing"))?,
        set_add: own(vm, set_proto, "add").as_obj().ok_or_else(|| vm.type_error("Set.add missing"))?,
        set_has: own(vm, set_proto, "has").as_obj().ok_or_else(|| vm.type_error("Set.has missing"))?,
        set_keys: own(vm, set_proto, "keys").as_obj().ok_or_else(|| vm.type_error("Set.keys missing"))?,
        set_values: own(vm, set_proto, "values").as_obj().ok_or_else(|| vm.type_error("Set.values missing"))?,
        set_entries: own(vm, set_proto, "entries").as_obj().ok_or_else(|| vm.type_error("Set.entries missing"))?,
        set_for_each: own(vm, set_proto, "forEach").as_obj().ok_or_else(|| vm.type_error("Set.forEach missing"))?,
        set_size_get,
    };

    // Register host classes, prototypes, and global constructors.
    let global = vm.global;
    let dom_exc_proto = own(vm, global, "DOMException")
        .as_obj()
        .and_then(|c| own(vm, c, "prototype").as_obj())
        .unwrap_or(vm.realm.error_protos[0]);
    let event_proto = own(vm, global, "Event")
        .as_obj()
        .and_then(|c| own(vm, c, "prototype").as_obj())
        .unwrap_or(vm.realm.object_proto);

    for (class, name, parent) in HostClass::ALL {
        vm.host_classes.push(HostClassDef { name: name.into() });
        state.classes[class as usize] = HostClassId(vm.host_classes.len() as u32 - 1);
        let base_proto = match class {
            HostClass::GpuPipelineError => dom_exc_proto,
            HostClass::GpuUncapturedErrorEvent => event_proto,
            _ => parent.map_or(vm.realm.object_proto, |p| state.protos[p as usize]),
        };
        let proto = vm.alloc_ordinary(Some(base_proto));
        state.protos[class as usize] = proto;
        let ctor_cb = error_ctor(class);
        let ctor = vm.new_native_fn(name, 0, ctor_cb, true);
        state.ctors[class as usize] = ctor;
        vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
        if let Some(p) = parent {
            vm.set_object_proto(ctor, Some(state.ctors[p as usize]));
        }
        let tag = vm.new_string(name);
        vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
        vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
        let gkey = vm.atoms.intern(name);
        vm.define_value(global, gkey, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    }

    // Install bitflag namespaces and all interface prototypes.
    constants::install_namespaces(vm);
    limits::install(vm, state);
    canvas_context::install(vm, state);
    adapter_device::install(vm, state);
    buffer::install(vm, state);
    resources::install(vm, state);
    bind_groups::install(vm, state);
    pipelines_bind::install(vm, state);
    encoders_queue::install(vm, state);
    queue::install(vm, state);
    passes::install(vm, state);
    render_bundle::install(vm, state);

    state.complete_map_fn = Some(vm.new_native_fn(
        "__wgpuCompleteMap",
        0,
        buffer::flush_pending_maps,
        false,
    ));
    state.flush_uncaptured_fn = Some(vm.new_native_fn(
        "__wgpuFlushUncaptured",
        0,
        adapter_device::flush_uncaptured_errors,
        false,
    ));
    state.installed = true;

    // Install `navigator.gpu` ONLY in secure contexts (WebGPU spec §3 `[SecureContext]`).
    if state.is_secure_context {
        let gpu_obj = state.alloc_host(vm, HostClass::Gpu, 1, Vec::new());
        state.gpu_obj = Some(gpu_obj);
        let nav_obj = match own(vm, global, "navigator").as_obj() {
            Some(nav) => nav,
            None => {
                let nav = vm.new_object();
                let nav_key = vm.atoms.intern("navigator");
                vm.define_value(global, nav_key, JsValue::from_obj(nav), PropFlags::DEFAULT);
                nav
            }
        };
        let gpu_key = vm.atoms.intern("gpu");
        vm.define_value(
            nav_obj,
            gpu_key,
            JsValue::from_obj(gpu_obj),
            PropFlags(PropFlags::ENUMERABLE | PropFlags::CONFIGURABLE),
        );
    }

    Ok(())
}
