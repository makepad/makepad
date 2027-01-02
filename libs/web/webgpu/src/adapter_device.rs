#![forbid(unsafe_code)]

//! `GPU`, `GPUAdapter`, `GPUDevice`, `GPUDeviceLostInfo`, error scopes, and uncaptured error events.

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsException, JsValue, ObjId};
use makepad_web_types::gpu_types::WgslLanguageFeature;
use makepad_web_types::{GpuDevice, GpuDeviceEvent, GpuError, GpuLimits, Web3dApi};

use crate::buffer::{self, BufferMapState};
use crate::device_events::DeviceListener;
use crate::constants::{CORE_FEATURES, SUPPORTED_FEATURES};
use crate::encoders_queue;
use crate::helpers::{
    accessor, getters, label_accessor, arg, collect_sequence, define_readonly_field, dom_exception_val,
    enqueue_native_microtask, gpu_error_object, method, opt_bool, opt_label, opt_str, prop, record_entry,
    rejected_promise, resolved_promise, throw_dom_exception, type_error_val,
    with_state, Capability,
};
use crate::limits::{build_features_set, ResolvedLimits};
use crate::pipelines_bind;
use crate::resources::{self, TextureBacking};
use crate::{GpuErrorKind, HostClass, WebGpuHostState, WebGpuPolicyDecision};

/// Optional backend capabilities are captured when the adapter is requested.
type OptionalFeatures = [Option<&'static str>; 2];

fn adapter_features(optional: OptionalFeatures) -> impl Iterator<Item = &'static str> {
    SUPPORTED_FEATURES.iter().copied().chain(optional.into_iter().flatten())
}

pub(crate) struct AdapterState {
    pub limits: ResolvedLimits,
    optional: OptionalFeatures,
    pub features_obj: ObjId,
    pub limits_obj: ObjId,
    pub info_obj: ObjId,
    /// Its devices always have [`CORE_FEATURES`].
    pub core: bool,
    /// An adapter gives out one device: afterwards `requestDevice` rejects (WebGPU "consumed").
    pub consumed: bool,
}

impl AdapterState {
    pub(crate) fn trace(&self, tr: &mut GcTracer<'_>) {
        tr.mark_obj(self.features_obj);
        tr.mark_obj(self.limits_obj);
        tr.mark_obj(self.info_obj);
    }
}

pub(crate) struct ErrorScope {
    pub filter: GpuErrorKind,
    pub error: Option<(GpuErrorKind, String)>,
}

pub(crate) struct DeviceState {
    pub backend: Box<dyn GpuDevice>,
    pub raw_limits: GpuLimits,
    pub limits: ResolvedLimits,
    pub label: String,
    pub queue_label: String,
    pub device_obj: ObjId,
    pub queue_obj: ObjId,
    pub features_obj: ObjId,
    /// The features `requestDevice` enabled.
    pub features: Vec<&'static str>,
    pub limits_obj: ObjId,
    pub adapter_info_obj: ObjId,
    pub lost_cap: Capability,
    pub lost_settled: bool,
    pub destroyed: bool,
    pub error_scopes: Vec<ErrorScope>,
    pub listeners: Vec<DeviceListener>,
    pub pending_uncaptured: Vec<(GpuErrorKind, String)>,
    pub next_fence_id: u64,
    pub last_submitted_fence: u64,
    pub last_completed_fence: u64,
    pub pending_work_done: Vec<(u64, Capability)>,
}

impl DeviceState {
    /// Errors to report or `onSubmittedWorkDone` promises to settle.
    pub(crate) fn has_pending_work(&self) -> bool {
        !self.pending_uncaptured.is_empty() || !self.pending_work_done.is_empty()
    }

    pub(crate) fn trace(&self, tr: &mut GcTracer<'_>) {
        tr.mark_obj(self.device_obj);
        tr.mark_obj(self.queue_obj);
        tr.mark_obj(self.features_obj);
        tr.mark_obj(self.limits_obj);
        tr.mark_obj(self.adapter_info_obj);
        self.lost_cap.trace(tr);
        for l in &self.listeners {
            tr.mark_value(l.cb);
        }
        for (_, cap) in &self.pending_work_done {
            cap.trace(tr);
        }
    }
}

pub(crate) fn install(vm: &mut Vm, state: &mut WebGpuHostState) {
    let gpu_p = state.proto(HostClass::Gpu);
    method(vm, gpu_p, "requestAdapter", 0, gpu_request_adapter);
    method(vm, gpu_p, "getPreferredCanvasFormat", 0, gpu_get_preferred_canvas_format);
    accessor(vm, gpu_p, "wgslLanguageFeatures", Some(gpu_wgsl_language_features), None);

    let adapter_p = state.proto(HostClass::GpuAdapter);
    getters!(vm, adapter_p, GpuAdapter, required adapters, |vm, a| {
        "features" => JsValue::from_obj(a.features_obj),
        "limits" => JsValue::from_obj(a.limits_obj),
        "info" => JsValue::from_obj(a.info_obj),
    });
    method(vm, adapter_p, "requestDevice", 0, adapter_request_device);

    let dev_p = state.proto(HostClass::GpuDevice);
    getters!(vm, dev_p, GpuDevice, required devices, |vm, d| {
        "features" => JsValue::from_obj(d.features_obj),
        "limits" => JsValue::from_obj(d.limits_obj),
        "queue" => JsValue::from_obj(d.queue_obj),
        "lost" => JsValue::from_obj(d.lost_cap.promise),
        "adapterInfo" => JsValue::from_obj(d.adapter_info_obj),
    });
    label_accessor!(vm, state, GpuDevice, devices.label);
    method(vm, dev_p, "destroy", 0, device_destroy);
    method(vm, dev_p, "pushErrorScope", 1, device_push_error_scope);
    method(vm, dev_p, "popErrorScope", 0, device_pop_error_scope);
    method(vm, dev_p, "createBuffer", 1, buffer::device_create_buffer);
    method(vm, dev_p, "createTexture", 1, resources::device_create_texture);
    method(vm, dev_p, "createSampler", 0, resources::device_create_sampler);
    method(vm, dev_p, "createShaderModule", 1, resources::device_create_shader_module);
    method(vm, dev_p, "createQuerySet", 1, resources::device_create_query_set);
    method(vm, dev_p, "createBindGroupLayout", 1, crate::bind_groups::device_create_bind_group_layout);
    method(vm, dev_p, "createBindGroup", 1, crate::bind_groups::device_create_bind_group);
    method(vm, dev_p, "createPipelineLayout", 1, crate::bind_groups::device_create_pipeline_layout);
    method(vm, dev_p, "createRenderPipeline", 1, pipelines_bind::device_create_render_pipeline::<false>);
    method(vm, dev_p, "createRenderPipelineAsync", 1, pipelines_bind::device_create_render_pipeline::<true>);
    method(vm, dev_p, "createComputePipeline", 1, pipelines_bind::device_create_compute_pipeline::<false>);
    method(vm, dev_p, "createComputePipelineAsync", 1, pipelines_bind::device_create_compute_pipeline::<true>);
    method(vm, dev_p, "createCommandEncoder", 0, encoders_queue::device_create_command_encoder);
    method(vm, dev_p, "createRenderBundleEncoder", 1, crate::render_bundle::device_create_render_bundle_encoder);
    method(vm, dev_p, "importExternalTexture", 1, device_import_external_texture);
}

fn gpu_get_preferred_canvas_format(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    HostClass::Gpu.receiver(cx, this)?;
    Ok(cx.vm.new_string("bgra8unorm"))
}

fn gpu_wgsl_language_features(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    HostClass::Gpu.receiver(cx, this)?;
    let gpu = this.as_obj().unwrap();
    if let Some(&obj) = cx.vm.host_internal(gpu).and_then(|v| v.first()) { return Ok(obj); }
    let names = WgslLanguageFeature::SUPPORTED.iter().map(|f| f.name());
    let obj = JsValue::from_obj(build_features_set(cx, HostClass::WgslLanguageFeatures, names)?);
    cx.vm.host_internal_mut(gpu).unwrap().push(obj);
    Ok(obj)
}

fn gpu_request_adapter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let options = arg(args, 0);
    let force_fallback = opt_bool(cx, options, "forceFallbackAdapter", false)?;
    // Only the core and compatibility feature levels yield an adapter.
    let core = match opt_str(cx, options, "featureLevel")?.as_deref() {
        Some("core") | None => true,
        Some("compatibility") => false,
        _ => return resolved_promise(cx, JsValue::NULL),
    };
    let Some((info, raw_limits, optional)) = with_state(cx, |vm, s| {
        s.receiver_id(vm, this, HostClass::Gpu)?;
        if !s.is_secure_context || force_fallback {
            return Ok(None);
        }
        if let Some(hook) = s.policy_hook.as_mut() {
            if hook.check_request_adapter(&s.origin, s.is_secure_context) != WebGpuPolicyDecision::Allow {
                return Ok(None);
            }
        }
        let optional = [
            s.backend.supports_shader_f16().then_some("shader-f16"),
            s.backend.blends_float32().then_some("float32-blendable"),
        ];
        Ok(Some((s.backend.adapter_info(), s.backend.limits(), optional)))
    })? else {
        return resolved_promise(cx, JsValue::NULL);
    };

    let features_obj = build_features_set(cx, HostClass::GpuSupportedFeatures, adapter_features(optional))?;
    let limits = ResolvedLimits::from_gpu_limits(raw_limits);

    let adapter_val = with_state(cx, |vm, s| {
        let lim_id = s.limits_objects.reserve();
        s.limits_objects.insert(lim_id, limits);
        let limits_obj = s.alloc_host(vm, HostClass::GpuSupportedLimits, lim_id, Vec::new());

        let info_id = s.adapter_infos.reserve();
        s.adapter_infos.insert(info_id, info);
        let info_obj = s.alloc_host(vm, HostClass::GpuAdapterInfo, info_id, Vec::new());

        let adapter_id = s.adapters.reserve();
        let adapter_obj = s.alloc_host(
            vm,
            HostClass::GpuAdapter,
            adapter_id,
            vec![
                JsValue::from_obj(features_obj),
                JsValue::from_obj(limits_obj),
                JsValue::from_obj(info_obj),
            ],
        );
        s.adapters.insert(
            adapter_id,
            AdapterState {
                limits,
                optional,
                features_obj,
                limits_obj,
                info_obj,
                core,
                consumed: false,
            },
        );
        Ok(JsValue::from_obj(adapter_obj))
    })?;
    resolved_promise(cx, adapter_val)
}

/// `requestDevice` is a promise operation: a descriptor that fails conversion rejects (WebIDL).
fn adapter_request_device(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    match request_device(cx, this, args) {
        Err(JsException::Thrown(e)) => rejected_promise(cx, e),
        made => made,
    }
}

fn reject_operation(cx: &mut JsContext<'_>, message: &str) -> JsResult<JsValue> {
    let error = dom_exception_val(cx.vm, "OperationError", message);
    rejected_promise(cx, error)
}

fn request_device(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let adapter_id = HostClass::GpuAdapter.receiver(cx, this)?;
    let desc = arg(args, 0);
    let label = opt_label(cx, desc)?;
    let queue = prop(cx, desc, "defaultQueue")?;
    let queue_label = opt_label(cx, queue)?;

    let (optional, adapter_limits, adapter_info_obj, core) = with_state(cx, |vm, s| {
        let a = s.adapters.get(&adapter_id).ok_or_else(|| vm.type_error("Invalid GPUAdapter"))?;
        Ok((a.optional, a.limits, a.info_obj, a.core))
    })?;

    let mut enabled_features = if core { vec![CORE_FEATURES] } else { Vec::new() };
    let requested = prop(cx, desc, "requiredFeatures")?;
    for item in collect_sequence(cx, requested)? {
        let name = cx.to_string(item)?;
        let Some(feature) = adapter_features(optional).find(|&f| f == name.as_ref()) else {
            let err = type_error_val(cx.vm, &format!("Unsupported WebGPU feature: {name}"));
            return rejected_promise(cx, err);
        };
        if !enabled_features.contains(&feature) {
            enabled_features.push(feature);
        }
    }

    let mut device_limits = ResolvedLimits::device_base(&adapter_limits);
    // A WebIDL record must be an object. Only undefined omits the member.
    let required = prop(cx, desc, "requiredLimits")?;
    if let Some(oid) = required.as_obj() {
        for key in cx.vm.own_keys(oid) {
            let Some((name, val)) = record_entry(cx, oid, key)? else { continue };
            if val.is_undefined() { continue; }
            if let Some(msg) = device_limits.apply_required(cx, &adapter_limits, &name, val)? {
                return reject_operation(cx, &msg);
            }
        }
    } else if !required.is_undefined() {
        return Err(cx.vm.type_error("GPUDeviceDescriptor.requiredLimits must be an object"));
    }
    device_limits.unify_stage_storage_limits();
    if with_state(cx, |_, s| Ok(s.adapters.get(&adapter_id).is_some_and(|a| a.consumed)))? {
        return reject_operation(cx, "This GPUAdapter already gave out its device");
    }

    let backend_dev = with_state(cx, |_, s| Ok(s.backend.create_device(&s.origin, Web3dApi::WebGpu)))?;
    let backend_dev = match backend_dev {
        Ok(d) => d,
        Err(e) => return reject_operation(cx, &e.to_string()),
    };

    let raw_limits = backend_dev.limits();
    if !ResolvedLimits::from_gpu_limits(raw_limits).supports(&device_limits) {
        return reject_operation(cx, "The opened GPU device cannot satisfy the requested limits");
    }
    with_state(cx, |_, s| {
        if let Some(hook) = s.policy_hook.as_mut() { hook.notify_active(&s.origin); }
        Ok(())
    })?;

    let features_obj = build_features_set(cx, HostClass::GpuSupportedFeatures, enabled_features.iter().copied())?;
    let lost_cap = Capability::new(cx)?;
    lost_cap.root(cx);

    let device_val = with_state(cx, |vm, s| {
        let lim_id = s.limits_objects.reserve();
        s.limits_objects.insert(lim_id, device_limits);
        let limits_obj = s.alloc_host(vm, HostClass::GpuSupportedLimits, lim_id, Vec::new());
        // `device.adapterInfo` is its own [SameObject] copy, distinct from `adapter.info`.
        let adapter_info_id = s.receiver_id(vm, JsValue::from_obj(adapter_info_obj), HostClass::GpuAdapterInfo)?;
        let info = s.adapter_infos.get(&adapter_info_id).copied().unwrap_or_default();
        let info_id = s.adapter_infos.reserve();
        s.adapter_infos.insert(info_id, info);
        let adapter_info_obj = s.alloc_host(vm, HostClass::GpuAdapterInfo, info_id, Vec::new());

        let dev_id = s.devices.reserve();
        let queue_obj = s.alloc_host(vm, HostClass::GpuQueue, dev_id, Vec::new());
        let dev_obj = s.alloc_host(
            vm,
            HostClass::GpuDevice,
            dev_id,
            vec![
                JsValue::from_obj(queue_obj),
                JsValue::from_obj(features_obj),
                JsValue::from_obj(limits_obj),
                JsValue::from_obj(adapter_info_obj),
                JsValue::from_obj(lost_cap.promise),
            ],
        );
        if let Some(internal) = vm.host_internal_mut(queue_obj) {
            internal.push(JsValue::from_obj(dev_obj));
        }

        s.devices.insert(
            dev_id,
            DeviceState {
                backend: backend_dev,
                raw_limits,
                limits: device_limits,
                label,
                queue_label,
                device_obj: dev_obj,
                queue_obj,
                features_obj,
                features: enabled_features,
                limits_obj,
                adapter_info_obj,
                lost_cap,
                lost_settled: false,
                destroyed: false,
                error_scopes: Vec::new(),
                listeners: Vec::new(),
                pending_uncaptured: Vec::new(),
                next_fence_id: 1,
                last_submitted_fence: 0,
                last_completed_fence: 0,
                pending_work_done: Vec::new(),
            },
        );
        if let Some(a) = s.adapters.get_mut(&adapter_id) {
            a.consumed = true;
        }
        Ok(JsValue::from_obj(dev_obj))
    })?;
    resolved_promise(cx, device_val)
}

fn make_lost_info_obj(vm: &mut Vm, state: &WebGpuHostState, reason: &str, message: &str) -> JsValue {
    let obj = vm.alloc_ordinary(Some(state.proto(HostClass::GpuDeviceLostInfo)));
    let r = vm.new_string(reason);
    let m = vm.new_string(message);
    define_readonly_field(vm, obj, "reason", r);
    define_readonly_field(vm, obj, "message", m);
    JsValue::from_obj(obj)
}

pub(crate) fn settle_device_lost(cx: &mut JsContext<'_>, dev_id: u64, reason: &str, message: &str) -> JsResult<()> {
    let (lost_cap, lost_info, pending_work, pending_maps) = with_state(cx, |vm, s| {
        let mut pending_maps = Vec::new();
        for (buf_id, buf) in s.buffers.iter_mut() {
            if buf.device_id == dev_id {
                for rec in buf.mapped_buffers.drain(..) {
                    vm.detach_array_buffer_with_key(rec.array_buffer, buf_id);
                }
                if let Some(pm) = buf.pending_map.take() {
                    pending_maps.push(pm.cap);
                }
                buf.map_state = BufferMapState::Unmapped;
            }
        }
        let Some(dev) = s.devices.get_mut(&dev_id) else {
            return Ok((None, JsValue::UNDEFINED, Vec::new(), pending_maps));
        };
        let work = std::mem::take(&mut dev.pending_work_done);
        if dev.lost_settled {
            return Ok((None, JsValue::UNDEFINED, work, pending_maps));
        }
        dev.lost_settled = true;
        let cap = dev.lost_cap;
        let info = make_lost_info_obj(vm, s, reason, message);
        Ok((Some(cap), info, work, pending_maps))
    })?;

    for (_, cap) in pending_work {
        let _ = cap.resolve_with(cx, JsValue::UNDEFINED);
    }
    for cap in pending_maps {
        let err = dom_exception_val(cx.vm, "AbortError", "Device lost while buffer mapAsync pending");
        let _ = cap.reject_with(cx, err);
    }
    if let Some(cap) = lost_cap {
        let _ = cap.resolve_with(cx, lost_info);
    }
    Ok(())
}

fn device_destroy(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let dev_id = with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuDevice)?;
        let buf_ids: Vec<_> = s
            .buffers
            .values_mut()
            .filter(|b| b.device_id == id && !b.destroyed)
            .filter_map(|b| { b.destroyed = true; b.backend_id })
            .collect();
        let tex_ids: Vec<_> = s
            .textures
            .values_mut()
            .filter(|t| t.device_id == id && !t.destroyed)
            .filter_map(|t| {
                t.destroyed = true;
                match t.backing { TextureBacking::DeviceTexture(tid) => Some(tid), _ => None }
            })
            .collect();
        if let Some(dev) = s.devices.get_mut(&id) {
            dev.destroyed = true;
            for bid in buf_ids { dev.backend.destroy_buffer(bid); }
            for tid in tex_ids { dev.backend.destroy_texture(tid); }
            dev.backend.lose_context("Device was destroyed");
        }
        Ok(id)
    })?;
    settle_device_lost(cx, dev_id, "destroyed", "Device was destroyed")?;
    Ok(JsValue::UNDEFINED)
}

fn device_push_error_scope(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let filter_str = cx.to_string(arg(args, 0))?.to_string();
    let Some(filter) = GpuErrorKind::parse_filter(&filter_str) else {
        return Err(cx.vm.type_error(&format!("Invalid GPUErrorFilter: {filter_str}")));
    };
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuDevice)?;
        if let Some(dev) = s.devices.get_mut(&id) {
            dev.error_scopes.push(ErrorScope { filter, error: None });
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn device_pop_error_scope(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let popped = with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuDevice)?;
        let dev = s.devices.get_mut(&id).ok_or_else(|| vm.type_error("Invalid GPUDevice"))?;
        // A lost device reports no error, not even one from before.
        if dev.destroyed || dev.lost_settled { return Ok(Some(None)); }
        Ok(dev.error_scopes.pop().map(|scope| scope.error))
    })?;
    let Some(error) = popped else {
        return reject_operation(cx, "Error scope stack is empty");
    };
    let val = match error {
        None => JsValue::NULL,
        Some((kind, msg)) => with_state(cx, |vm, s| Ok(gpu_error_object(vm, s, kind, &msg)))?,
    };
    resolved_promise(cx, val)
}

fn device_import_external_texture(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let dev_id = HostClass::GpuDevice.receiver(cx, this)?;
    record_device_error(cx, dev_id, GpuErrorKind::Validation, "importExternalTexture is not supported")?;
    Err(throw_dom_exception(cx.vm, "NotSupportedError", "importExternalTexture is not supported"))
}

pub(crate) fn record_gpu_error(cx: &mut JsContext<'_>, dev_id: u64, err: GpuError) -> JsResult<()> {
    match err {
        GpuError::ContextLost(reason) => settle_device_lost(cx, dev_id, "unknown", &reason),
        GpuError::OutOfMemory(m) | GpuError::QuotaExceeded(m) => {
            record_device_error(cx, dev_id, GpuErrorKind::OutOfMemory, &m)
        }
        GpuError::Validation(m) | GpuError::ShaderCompile(m) | GpuError::Unsupported(m) => {
            record_device_error(cx, dev_id, GpuErrorKind::Validation, &m)
        }
    }
}

pub(crate) fn record_device_error(
    cx: &mut JsContext<'_>,
    dev_id: u64,
    kind: GpuErrorKind,
    message: &str,
) -> JsResult<()> {
    let schedule_fn = with_state(cx, |_, s| {
        let Some(dev) = s.devices.get_mut(&dev_id) else { return Ok(None); };
        if dev.destroyed || dev.lost_settled { return Ok(None); }
        for scope in dev.error_scopes.iter_mut().rev() {
            if scope.filter == kind {
                if scope.error.is_none() {
                    scope.error = Some((kind, message.to_string()));
                }
                return Ok(None);
            }
        }
        dev.pending_uncaptured.push((kind, message.to_string()));
        if !s.pending_uncaptured_devices.contains(&dev_id) {
            s.pending_uncaptured_devices.push(dev_id);
        }
        Ok(s.flush_uncaptured_fn)
    })?;
    if let Some(cb) = schedule_fn {
        enqueue_native_microtask(cx, cb)?;
    }
    Ok(())
}

pub(crate) fn poll_single_device(cx: &mut JsContext<'_>, dev_id: u64) -> JsResult<()> {
    let events = with_state(cx, |_, s| {
        Ok(s.devices.get_mut(&dev_id).map(|d| d.backend.poll()).unwrap_or_default())
    })?;
    for ev in events {
        match ev {
            GpuDeviceEvent::SubmissionComplete { fence_id } => {
                let to_resolve = with_state(cx, |_, s| {
                    let Some(dev) = s.devices.get_mut(&dev_id) else { return Ok(Vec::new()); };
                    if fence_id > dev.last_completed_fence { dev.last_completed_fence = fence_id; }
                    let mut ready = Vec::new();
                    let mut keep = Vec::new();
                    for (target, cap) in std::mem::take(&mut dev.pending_work_done) {
                        if target <= dev.last_completed_fence { ready.push(cap); } else { keep.push((target, cap)); }
                    }
                    dev.pending_work_done = keep;
                    Ok(ready)
                })?;
                for cap in to_resolve { let _ = cap.resolve_with(cx, JsValue::UNDEFINED); }
            }
            GpuDeviceEvent::DeviceLost { reason } => settle_device_lost(cx, dev_id, "unknown", &reason)?,
            GpuDeviceEvent::ValidationError(msg) => record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?,
            GpuDeviceEvent::OutOfMemoryError(msg) => record_device_error(cx, dev_id, GpuErrorKind::OutOfMemory, &msg)?,
        }
    }
    Ok(())
}

/// Polls every live WebGPU device in the realm (call from `PageSession::tick` / test harness).
pub fn poll_devices(cx: &mut JsContext<'_>) -> Result<(), JsException> {
    let ids: Vec<u64> = with_state(cx, |_, s| Ok(s.devices.keys().collect()))?;
    for id in ids { poll_single_device(cx, id)?; }
    crate::buffer::flush_pending_maps(cx, JsValue::UNDEFINED, &[])?;
    Ok(())
}

/// Immediately loses all WebGPU devices in this document (e.g. when user revokes origin 3D opt-in).
pub fn destroy_origin_devices(cx: &mut JsContext<'_>, reason: &str) -> Result<(), JsException> {
    let ids: Vec<u64> = with_state(cx, |_, s| {
        for dev in s.devices.values_mut() { dev.backend.lose_context(reason); }
        Ok(s.devices.keys().collect())
    })?;
    for id in ids { settle_device_lost(cx, id, "unknown", reason)?; }
    Ok(())
}
