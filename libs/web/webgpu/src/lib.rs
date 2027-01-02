#![forbid(unsafe_code)]

//! Pure-Rust WebGPU engine and `makepad-js` host bindings decoupled from
//! HAL/shader crates via `makepad_web_types::{GpuBackend, GpuDevice}`.

mod adapter_device;
mod bind_groups;
mod buffer;
mod canvas_context;
mod device_events;
mod draw_inputs;
pub mod constants;
mod encoders_queue;
mod format_caps;
mod helpers;
mod layout_compat;
mod limit_checks;
mod limits;
mod parse;
mod passes;
mod pipelines_bind;
mod queue;
mod render_bundle;
mod resources;
mod wgsl_reflect;

use std::sync::Arc;

use makepad_js::error::JsResult;
use makepad_js::object::SlotValue;
use makepad_js::vm::Vm;
use makepad_js::{
    Atom, GcTracer, HostClassId, JsContext, JsException, JsValue, NativeCallback,
    ObjId, PropFlags,
};
use makepad_web_types::{
    GpuBackend, GpuCanvasSurface, GpuColorAttachment, GpuCommand, GpuError, GpuLoadOp, GpuRenderTarget, GpuStoreOp,
    HandleSlab, ReadbackTarget, SanitizedAdapterInfo,
};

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

impl HostClass {
    pub(crate) fn receiver(self, cx: &mut JsContext<'_>, value: JsValue) -> JsResult<u64> {
        with_state(cx, |vm, state| state.receiver_id(vm, value, self))
    }

    pub(crate) fn required_descriptor(
        self,
        cx: &mut JsContext<'_>,
        this: JsValue,
        args: &[JsValue],
        missing: &str,
    ) -> JsResult<(u64, JsValue)> {
        let id = self.receiver(cx, this)?;
        let desc = helpers::arg(args, 0);
        if desc.is_nullish() {
            return Err(cx.vm.type_error(missing));
        }
        Ok((id, desc))
    }

    /// An invalid descriptor still creates an object. Keep its references and
    /// register its validity before reporting the error to the device.
    pub(crate) fn create_validated(
        self, cx: &mut JsContext<'_>, device: u64, refs: Vec<JsValue>, error: Option<String>,
        register: impl FnOnce(&mut WebGpuHostState, u64, bool),
    ) -> JsResult<JsValue> {
        let value = with_state(cx, |vm, state| {
            let (id, obj) = state.fresh_host(vm, self, refs);
            register(state, id, error.is_none());
            Ok(JsValue::from_obj(obj))
        })?;
        creation_result(cx, device, value, error.map(GpuError::Validation))
    }
}

fn creation_result(cx: &mut JsContext<'_>, device: u64, value: JsValue, error: Option<GpuError>) -> JsResult<JsValue> {
    if let Some(error) = error {
        // Reporting an uncaptured error may call into JS.
        cx.root(value);
        adapter_device::record_gpu_error(cx, device, error)?;
    }
    Ok(value)
}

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

    fn class(self) -> HostClass {
        match self {
            Self::Validation => HostClass::GpuValidationError,
            Self::OutOfMemory => HostClass::GpuOutOfMemoryError,
            Self::Internal => HostClass::GpuInternalError,
        }
    }
}

// Class discriminants index the constructor, prototype and receiver tables.
macro_rules! host_classes {
    ($($class:ident => $name:literal $(: $parent:ident)?,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(usize)]
        pub(crate) enum HostClass {
            $($class,)*
        }

        impl HostClass {
            const ALL: &'static [(Self, &'static str, Option<Self>)] = &[
                $((Self::$class, $name, host_classes!(@parent $($parent)?)),)*
            ];
            const COUNT: usize = Self::ALL.len();

            fn name(self) -> &'static str {
                Self::ALL[self as usize].1
            }
        }
    };
    (@parent $parent:ident) => { Some(Self::$parent) };
    (@parent) => { None };
}

host_classes! {
    Gpu => "GPU",
    GpuAdapter => "GPUAdapter",
    GpuAdapterInfo => "GPUAdapterInfo",
    GpuSupportedFeatures => "GPUSupportedFeatures",
    WgslLanguageFeatures => "WGSLLanguageFeatures",
    GpuSupportedLimits => "GPUSupportedLimits",
    GpuDevice => "GPUDevice",
    GpuDeviceLostInfo => "GPUDeviceLostInfo",
    GpuQueue => "GPUQueue",
    GpuCanvasContext => "GPUCanvasContext",
    GpuBuffer => "GPUBuffer",
    GpuTexture => "GPUTexture",
    GpuTextureView => "GPUTextureView",
    GpuExternalTexture => "GPUExternalTexture",
    GpuSampler => "GPUSampler",
    GpuShaderModule => "GPUShaderModule",
    GpuCompilationInfo => "GPUCompilationInfo",
    GpuCompilationMessage => "GPUCompilationMessage",
    GpuQuerySet => "GPUQuerySet",
    GpuBindGroupLayout => "GPUBindGroupLayout",
    GpuBindGroup => "GPUBindGroup",
    GpuPipelineLayout => "GPUPipelineLayout",
    GpuRenderPipeline => "GPURenderPipeline",
    GpuComputePipeline => "GPUComputePipeline",
    GpuCommandEncoder => "GPUCommandEncoder",
    GpuRenderPassEncoder => "GPURenderPassEncoder",
    GpuComputePassEncoder => "GPUComputePassEncoder",
    GpuRenderBundleEncoder => "GPURenderBundleEncoder",
    GpuRenderBundle => "GPURenderBundle",
    GpuCommandBuffer => "GPUCommandBuffer",
    GpuError => "GPUError",
    GpuValidationError => "GPUValidationError": GpuError,
    GpuOutOfMemoryError => "GPUOutOfMemoryError": GpuError,
    GpuInternalError => "GPUInternalError": GpuError,
    GpuPipelineError => "GPUPipelineError",
    GpuUncapturedErrorEvent => "GPUUncapturedErrorEvent",
}

// Every cached realm function must be traced, even when it is replaced in JS.
macro_rules! intrinsic_slots {
    ($($slot:ident,)+) => {
        #[derive(Clone, Copy)]
        pub(crate) struct WebGpuIntrinsics { $(pub $slot: ObjId,)+ }

        impl WebGpuIntrinsics {
            const EMPTY: Self = Self { $($slot: ObjId::NONE,)+ };

            fn roots(self) -> impl Iterator<Item = ObjId> {
                [$(self.$slot,)+].into_iter()
            }
        }
    };
}

intrinsic_slots! {
    promise_with_resolvers, promise_resolve, promise_then,
    set_add, set_has, set_keys, set_values, set_entries, set_size_get,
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
    /// The events being dispatched, innermost last, each with whether a listener stopped its
    /// immediate propagation.
    pub(crate) dispatching: Vec<(ObjId, bool)>,
    pub(crate) adapters: HandleSlab<AdapterState>,
    pub(crate) adapter_infos: HandleSlab<SanitizedAdapterInfo>,
    pub(crate) limits_objects: HandleSlab<ResolvedLimits>,
    pub(crate) devices: HandleSlab<DeviceState>,
    pub(crate) canvas_contexts: HandleSlab<CanvasContextState>,
    pub(crate) buffers: HandleSlab<BufferState>,
    pub(crate) textures: HandleSlab<TextureState>,
    pub(crate) texture_views: HandleSlab<TextureViewState>,
    pub(crate) samplers: HandleSlab<SamplerState>,
    pub(crate) shader_modules: HandleSlab<ShaderModuleState>,
    pub(crate) query_sets: HandleSlab<QuerySetState>,
    pub(crate) bind_group_layouts: HandleSlab<BindGroupLayoutState>,
    pub(crate) pipeline_layouts: HandleSlab<PipelineLayoutState>,
    pub(crate) bind_groups: HandleSlab<BindGroupState>,
    pub(crate) render_pipelines: HandleSlab<RenderPipelineState>,
    pub(crate) compute_pipelines: HandleSlab<ComputePipelineState>,
    pub(crate) command_encoders: HandleSlab<CommandEncoderState>,
    pub(crate) render_passes: HandleSlab<RenderPassState>,
    pub(crate) compute_passes: HandleSlab<ComputePassState>,
    pub(crate) render_bundle_encoders: HandleSlab<RenderBundleEncoderState>,
    pub(crate) render_bundles: HandleSlab<RenderBundleState>,
    pub(crate) command_buffers: HandleSlab<CommandBufferState>,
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
            intrinsics: WebGpuIntrinsics::EMPTY,
            gpu_obj: None,
            complete_map_fn: None,
            flush_uncaptured_fn: None,
            pending_map_completions: Vec::new(),
            pending_uncaptured_devices: Vec::new(),
            dispatching: Vec::new(),
            adapters: HandleSlab::default(),
            adapter_infos: HandleSlab::default(),
            limits_objects: HandleSlab::default(),
            devices: HandleSlab::default(),
            canvas_contexts: HandleSlab::default(),
            buffers: HandleSlab::default(),
            textures: HandleSlab::default(),
            texture_views: HandleSlab::default(),
            samplers: HandleSlab::default(),
            shader_modules: HandleSlab::default(),
            query_sets: HandleSlab::default(),
            bind_group_layouts: HandleSlab::default(),
            pipeline_layouts: HandleSlab::default(),
            bind_groups: HandleSlab::default(),
            render_pipelines: HandleSlab::default(),
            compute_pipelines: HandleSlab::default(),
            command_encoders: HandleSlab::default(),
            render_passes: HandleSlab::default(),
            compute_passes: HandleSlab::default(),
            render_bundle_encoders: HandleSlab::default(),
            render_bundles: HandleSlab::default(),
            command_buffers: HandleSlab::default(),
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

    /// The handle a new object of `class` keeps its state under. Handles of two classes can be
    /// equal; the object's class tells them apart.
    pub(crate) fn reserve(&mut self, class: HostClass) -> u64 {
        match class {
            HostClass::GpuAdapter => self.adapters.reserve(),
            HostClass::GpuAdapterInfo => self.adapter_infos.reserve(),
            HostClass::GpuSupportedLimits => self.limits_objects.reserve(),
            HostClass::GpuDevice => self.devices.reserve(),
            HostClass::GpuCanvasContext => self.canvas_contexts.reserve(),
            HostClass::GpuBuffer => self.buffers.reserve(),
            HostClass::GpuTexture => self.textures.reserve(),
            HostClass::GpuTextureView => self.texture_views.reserve(),
            HostClass::GpuSampler => self.samplers.reserve(),
            HostClass::GpuShaderModule => self.shader_modules.reserve(),
            HostClass::GpuQuerySet => self.query_sets.reserve(),
            HostClass::GpuBindGroupLayout => self.bind_group_layouts.reserve(),
            HostClass::GpuPipelineLayout => self.pipeline_layouts.reserve(),
            HostClass::GpuBindGroup => self.bind_groups.reserve(),
            HostClass::GpuRenderPipeline => self.render_pipelines.reserve(),
            HostClass::GpuComputePipeline => self.compute_pipelines.reserve(),
            HostClass::GpuCommandEncoder => self.command_encoders.reserve(),
            HostClass::GpuRenderPassEncoder => self.render_passes.reserve(),
            HostClass::GpuComputePassEncoder => self.compute_passes.reserve(),
            HostClass::GpuRenderBundleEncoder => self.render_bundle_encoders.reserve(),
            HostClass::GpuRenderBundle => self.render_bundles.reserve(),
            HostClass::GpuCommandBuffer => self.command_buffers.reserve(),
            // The other classes keep no state of their own.
            _ => self.fresh_id(),
        }
    }

    pub(crate) fn ctor(&self, class: HostClass) -> ObjId {
        self.ctors[class as usize]
    }

    pub(crate) fn proto(&self, class: HostClass) -> ObjId {
        self.protos[class as usize]
    }

    fn fresh_host(&mut self, vm: &mut Vm, class: HostClass, refs: Vec<JsValue>) -> (u64, ObjId) {
        let id = self.reserve(class);
        (id, self.alloc_host(vm, class, id, refs))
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
            .ok_or_else(|| vm.type_error("Illegal invocation"))
    }

    pub(crate) fn host_class_of(&self, id: HostClassId) -> Option<HostClass> {
        if !self.installed {
            return None;
        }
        let index = self.classes.iter().position(|&class_id| class_id == id)?;
        Some(HostClass::ALL[index].0)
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

    /// A page without an animation callback may still need a device poll
    /// to settle a mapping or queue submission promise.
    pub fn has_pending_submissions(&self) -> bool {
        !self.pending_map_completions.is_empty()
            || self.devices.values().any(|d| !d.destroyed && !d.lost_settled && !d.pending_work_done.is_empty())
    }

    /// `OffscreenCanvas.transferToImageBitmap()` took the frame: a configured canvas starts
    /// again transparent black.
    pub fn clear_canvas(&mut self, ctx_id: u64) {
        let Some(ctx) = self.canvas_contexts.get_mut(&ctx_id) else { return };
        let (Some(dev_id), Some(surf_id)) = (ctx.device_id, ctx.surface_id) else { return };
        ctx.dirty = true;
        let Some(dev) = self.devices.get_mut(&dev_id) else { return };
        let clear = GpuCommand::RenderPass {
            color_attachments: vec![GpuColorAttachment {
                view_format: None,
                target: GpuRenderTarget::Canvas(surf_id), resolve_target: None,
                load_op: GpuLoadOp::Clear([0.0; 4]), store_op: GpuStoreOp::Store,
            }],
            depth_stencil_attachment: None, commands: Vec::new(), label: Some("webgpu-canvas-transfer".into()),
        };
        // A failed clear leaves the frame as it was; the device reports its own loss.
        let _ = dev.backend.submit(&[clear]);
    }

    pub(crate) fn device_mut(&mut self, dev_id: u64) -> Result<&mut DeviceState, GpuError> {
        self.devices.get_mut(&dev_id).ok_or_else(|| GpuError::ContextLost("GPUDevice destroyed".into()))
    }

    /// Synchronous RGBA8 readback of a configured `GPUCanvasContext` (for `toDataURL`/`drawImage`).
    pub fn readback_canvas(&mut self, ctx_id: u64, rect: [u32; 4]) -> Result<Vec<u8>, GpuError> {
        let Some(ctx) = self.canvas_contexts.get(&ctx_id) else {
            return Err(GpuError::Validation("unknown GPUCanvasContext".into()));
        };
        let (Some(dev_id), Some(surf_id)) = (ctx.device_id, ctx.surface_id) else {
            return Err(GpuError::Validation("GPUCanvasContext is not configured".into()));
        };
        self.device_mut(dev_id)?.backend.readback_texture(ReadbackTarget::Canvas(surf_id), rect)
    }

    pub fn mark_roots(&mut self, tracer: &mut GcTracer<'_>) {
        if !self.installed {
            return;
        }
        let classes = self.protos.iter().chain(&self.ctors).copied();
        for object in classes.chain(self.intrinsics.roots()) {
            if object != ObjId::NONE {
                tracer.mark_obj(object);
            }
        }
        for o in [self.gpu_obj, self.complete_map_fn, self.flush_uncaptured_fn].into_iter().flatten() {
            tracer.mark_obj(o);
        }
        // A device stays alive while it can still be lost or has work to report; after that only
        // while scripts reach it. A buffer (and so its device) stays alive while its mapping is
        // pending.
        for (id, dev) in self.devices.iter() {
            if !dev.lost_settled || dev.has_pending_work() || self.pending_uncaptured_devices.contains(&id) {
                dev.trace(tracer);
            }
        }
        for buf in self.buffers.values().filter(|b| b.pending_map.is_some()) {
            tracer.mark_obj(buf.obj);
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
            HostClass::GpuDevice => {
                self.devices.remove(&data_id);
                self.pending_uncaptured_devices.retain(|&d| d != data_id);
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
                if let Some(q) = self.query_sets.remove(&data_id).filter(|q| !q.destroyed) {
                    if let (Some(b), Some(dev)) = (q.buffer, self.devices.get_mut(&q.device_id)) { dev.backend.destroy_buffer(b); }
                }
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

fn construct_error(cx: &mut JsContext<'_>, args: &[JsValue], kind: GpuErrorKind) -> JsResult<JsValue> {
    let name = kind.class().name();
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error(&format!("{name} requires new")));
    }
    let Some(&message) = args.first() else {
        return Err(cx.vm.type_error(&format!("{name} requires a message")));
    };
    let msg = cx.to_string(message)?;
    with_state(cx, |vm, s| Ok(helpers::gpu_error_object(vm, s, kind, &msg)))
}

fn error_ctor(class: HostClass) -> NativeCallback {
    match class {
        HostClass::GpuValidationError => |cx, _, args| construct_error(cx, args, GpuErrorKind::Validation),
        HostClass::GpuOutOfMemoryError => |cx, _, args| construct_error(cx, args, GpuErrorKind::OutOfMemory),
        HostClass::GpuInternalError => |cx, _, args| construct_error(cx, args, GpuErrorKind::Internal),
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
        HostClass::GpuUncapturedErrorEvent => device_events::uncaptured_event_ctor,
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
    let mut intrinsic = |obj, owner: &str, name: &str| {
        own(vm, obj, name).as_obj().ok_or_else(|| vm.type_error(&format!("{owner}.{name} missing")))
    };
    state.intrinsics = WebGpuIntrinsics {
        promise_with_resolvers: intrinsic(promise_ctor, "Promise", "withResolvers")?,
        promise_resolve: intrinsic(promise_ctor, "Promise", "resolve")?,
        promise_then: intrinsic(promise_proto, "Promise.prototype", "then")?,
        set_add: intrinsic(set_proto, "Set", "add")?,
        set_has: intrinsic(set_proto, "Set", "has")?,
        set_keys: intrinsic(set_proto, "Set", "keys")?,
        set_values: intrinsic(set_proto, "Set", "values")?,
        set_entries: intrinsic(set_proto, "Set", "entries")?,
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
    // GPUDevice is an EventTarget (its own listener methods keep the device's event state)
    let event_target = own(vm, global, "EventTarget").as_obj();
    let event_target_proto = event_target.and_then(|c| own(vm, c, "prototype").as_obj());

    for &(class, name, parent) in HostClass::ALL {
        state.classes[class as usize] = vm.register_host_class(name);
        let base_proto = match class {
            HostClass::GpuPipelineError => dom_exc_proto,
            HostClass::GpuUncapturedErrorEvent => event_proto,
            HostClass::GpuDevice => event_target_proto.unwrap_or(vm.realm.object_proto),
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
        } else if let (HostClass::GpuDevice, Some(et)) = (class, event_target) {
            vm.set_object_proto(ctor, Some(et));
        }
        vm.define_tag(proto, name);
        vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
        let gkey = vm.atoms.intern(name);
        vm.define_value(global, gkey, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    }

    // Install bitflag namespaces and all interface prototypes.
    constants::install_namespaces(vm);
    limits::install(vm, state);
    canvas_context::install(vm, state);
    adapter_device::install(vm, state);
    device_events::install(vm, state);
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
        device_events::flush_uncaptured_errors,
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
