#![forbid(unsafe_code)]

//! `GPU`, `GPUAdapter`, `GPUDevice`, `GPUDeviceLostInfo`, error scopes, and uncaptured error events.

use std::collections::BTreeSet;

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsException, JsValue, ObjId, ObjectKind};
use makepad_web_types::{GpuDevice, GpuDeviceEvent, GpuError, GpuLimits, SanitizedAdapterInfo, Web3dApi};

use crate::buffer::{self, BufferMapState};
use crate::constants::SUPPORTED_FEATURES;
use crate::encoders_queue;
use crate::helpers::{
    accessor, arg, collect_sequence, define_readonly_field, dom_exception_val,
    enqueue_native_microtask, gpu_error_object, method, opt_label, opt_str, prop, rejected_promise,
    resolved_promise, throw_dom_exception, to_u64_enforced, type_error_val, with_state, Capability,
};
use crate::limits::{build_features_set, ResolvedLimits, LIMIT_NAMES};
use crate::pipelines_bind;
use crate::resources::{self, TextureBacking};
use crate::{GpuErrorKind, HostClass, WebGpuHostState, WebGpuPolicyDecision};

pub(crate) struct AdapterState {
    pub limits: ResolvedLimits,
    pub raw_limits: GpuLimits,
    pub features: BTreeSet<String>,
    pub features_obj: ObjId,
    pub limits_obj: ObjId,
    pub info_obj: ObjId,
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
    pub limits_obj: ObjId,
    pub adapter_info_obj: ObjId,
    pub lost_cap: Capability,
    pub lost_settled: bool,
    pub destroyed: bool,
    pub error_scopes: Vec<ErrorScope>,
    pub onuncapturederror: JsValue,
    pub event_listeners: Vec<(String, JsValue)>,
    pub pending_uncaptured: Vec<(GpuErrorKind, String)>,
    pub next_fence_id: u64,
    pub last_submitted_fence: u64,
    pub last_completed_fence: u64,
    pub pending_work_done: Vec<(u64, Capability)>,
}

impl DeviceState {
    pub(crate) fn trace(&self, tr: &mut GcTracer<'_>) {
        tr.mark_obj(self.device_obj);
        tr.mark_obj(self.queue_obj);
        tr.mark_obj(self.features_obj);
        tr.mark_obj(self.limits_obj);
        tr.mark_obj(self.adapter_info_obj);
        self.lost_cap.trace(tr);
        tr.mark_value(self.onuncapturederror);
        for (_, cb) in &self.event_listeners {
            tr.mark_value(*cb);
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
    accessor(vm, adapter_p, "features", Some(|cx, t, _| adapter_get(cx, t, 0)), None);
    accessor(vm, adapter_p, "limits", Some(|cx, t, _| adapter_get(cx, t, 1)), None);
    accessor(vm, adapter_p, "info", Some(|cx, t, _| adapter_get(cx, t, 2)), None);
    accessor(
        vm,
        adapter_p,
        "isFallbackAdapter",
        Some(|cx, t, _| with_state(cx, |vm, s| { s.receiver_id(vm, t, HostClass::GpuAdapter)?; Ok(JsValue::FALSE) })),
        None,
    );
    method(vm, adapter_p, "requestAdapterInfo", 0, adapter_request_info);
    method(vm, adapter_p, "requestDevice", 0, adapter_request_device);

    let dev_p = state.proto(HostClass::GpuDevice);
    accessor(vm, dev_p, "features", Some(|cx, t, _| device_get(cx, t, 0)), None);
    accessor(vm, dev_p, "limits", Some(|cx, t, _| device_get(cx, t, 1)), None);
    accessor(vm, dev_p, "queue", Some(|cx, t, _| device_get(cx, t, 2)), None);
    accessor(vm, dev_p, "lost", Some(|cx, t, _| device_get(cx, t, 3)), None);
    accessor(vm, dev_p, "adapterInfo", Some(|cx, t, _| device_get(cx, t, 4)), None);
    accessor(vm, dev_p, "label", Some(device_get_label), Some(device_set_label));
    accessor(vm, dev_p, "onuncapturederror", Some(device_get_onuncaptured), Some(device_set_onuncaptured));
    method(vm, dev_p, "destroy", 0, device_destroy);
    method(vm, dev_p, "pushErrorScope", 1, device_push_error_scope);
    method(vm, dev_p, "popErrorScope", 0, device_pop_error_scope);
    method(vm, dev_p, "addEventListener", 2, device_add_event_listener);
    method(vm, dev_p, "removeEventListener", 2, device_remove_event_listener);
    method(vm, dev_p, "dispatchEvent", 1, device_dispatch_event);
    method(vm, dev_p, "createBuffer", 1, buffer::device_create_buffer);
    method(vm, dev_p, "createTexture", 1, resources::device_create_texture);
    method(vm, dev_p, "createSampler", 0, resources::device_create_sampler);
    method(vm, dev_p, "createShaderModule", 1, resources::device_create_shader_module);
    method(vm, dev_p, "createQuerySet", 1, resources::device_create_query_set);
    method(vm, dev_p, "createBindGroupLayout", 1, crate::bind_groups::device_create_bind_group_layout);
    method(vm, dev_p, "createBindGroup", 1, crate::bind_groups::device_create_bind_group);
    method(vm, dev_p, "createPipelineLayout", 1, crate::bind_groups::device_create_pipeline_layout);
    method(vm, dev_p, "createRenderPipeline", 1, pipelines_bind::device_create_render_pipeline);
    method(vm, dev_p, "createRenderPipelineAsync", 1, pipelines_bind::device_create_render_pipeline_async);
    method(vm, dev_p, "createComputePipeline", 1, pipelines_bind::device_create_compute_pipeline);
    method(vm, dev_p, "createComputePipelineAsync", 1, pipelines_bind::device_create_compute_pipeline_async);
    method(vm, dev_p, "createCommandEncoder", 0, encoders_queue::device_create_command_encoder);
    method(vm, dev_p, "createRenderBundleEncoder", 1, crate::render_bundle::device_create_render_bundle_encoder);
    method(vm, dev_p, "importExternalTexture", 1, device_import_external_texture);
}

fn gpu_get_preferred_canvas_format(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        s.receiver_id(vm, this, HostClass::Gpu)?;
        Ok(vm.new_string("bgra8unorm"))
    })
}

fn gpu_wgsl_language_features(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| { s.receiver_id(vm, this, HostClass::Gpu)?; Ok(()) })?;
    Ok(JsValue::from_obj(build_features_set(cx, &[])?))
}

fn gpu_request_adapter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let options = arg(args, 0);
    let force_fallback = if !options.is_nullish() {
        let v = prop(cx, options, "forceFallbackAdapter")?;
        cx.vm.truthy(v)
    } else {
        false
    };
    let (allowed, info, raw_limits) = with_state(cx, |vm, s| {
        s.receiver_id(vm, this, HostClass::Gpu)?;
        if !s.is_secure_context || force_fallback {
            return Ok((false, SanitizedAdapterInfo::DEFAULT, GpuLimits::DEFAULT));
        }
        if let Some(hook) = s.policy_hook.as_mut() {
            if hook.check_request_adapter(&s.origin, s.is_secure_context) != WebGpuPolicyDecision::Allow {
                return Ok((false, SanitizedAdapterInfo::DEFAULT, GpuLimits::DEFAULT));
            }
        }
        Ok((true, s.backend.adapter_info(), s.backend.limits()))
    })?;
    if !allowed {
        return resolved_promise(cx, JsValue::NULL);
    }

    let feature_list: Vec<String> = SUPPORTED_FEATURES.iter().map(|s| (*s).to_string()).collect();
    let features_obj = build_features_set(cx, &feature_list)?;
    let limits = ResolvedLimits::from_gpu_limits(raw_limits);

    let adapter_val = with_state(cx, |vm, s| {
        let lim_id = s.fresh_id();
        s.limits_objects.insert(lim_id, limits);
        let limits_obj = s.alloc_host(vm, HostClass::GpuSupportedLimits, lim_id, Vec::new());

        let info_id = s.fresh_id();
        s.adapter_infos.insert(info_id, info);
        let info_obj = s.alloc_host(vm, HostClass::GpuAdapterInfo, info_id, Vec::new());

        let adapter_id = s.fresh_id();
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
                raw_limits,
                features: feature_list.into_iter().collect(),
                features_obj,
                limits_obj,
                info_obj,
            },
        );
        Ok(JsValue::from_obj(adapter_obj))
    })?;
    resolved_promise(cx, adapter_val)
}

fn adapter_get(cx: &mut JsContext<'_>, this: JsValue, slot: usize) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuAdapter)?;
        let a = s.adapters.get(&id).ok_or_else(|| vm.type_error("Invalid GPUAdapter"))?;
        Ok(JsValue::from_obj(match slot {
            0 => a.features_obj,
            1 => a.limits_obj,
            _ => a.info_obj,
        }))
    })
}

fn adapter_request_info(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let info_val = adapter_get(cx, this, 2)?;
    resolved_promise(cx, info_val)
}

fn adapter_request_device(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let adapter_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuAdapter))?;
    let desc = arg(args, 0);
    let label = if !desc.is_nullish() { opt_label(cx, desc)? } else { String::new() };
    let queue_label = if !desc.is_nullish() {
        let dq = prop(cx, desc, "defaultQueue")?;
        if !dq.is_nullish() { opt_label(cx, dq)? } else { String::new() }
    } else {
        String::new()
    };

    let (adapter_features, adapter_limits, raw_limits, adapter_info_obj) = with_state(cx, |vm, s| {
        let a = s.adapters.get(&adapter_id).ok_or_else(|| vm.type_error("Invalid GPUAdapter"))?;
        Ok((a.features.clone(), a.limits, a.raw_limits, a.info_obj))
    })?;

    let mut enabled_features = Vec::new();
    if !desc.is_nullish() {
        let req_f = prop(cx, desc, "requiredFeatures")?;
        if !req_f.is_nullish() {
            for item in collect_sequence(cx, req_f)? {
                let name = cx.to_string(item)?.to_string();
                if !adapter_features.contains(&name) {
                    let err = type_error_val(cx.vm, &format!("Unsupported WebGPU feature: {name}"));
                    return rejected_promise(cx, err);
                }
                if !enabled_features.contains(&name) {
                    enabled_features.push(name);
                }
            }
        }
    }

    let mut device_limits = adapter_limits;
    if !desc.is_nullish() {
        let req_l = prop(cx, desc, "requiredLimits")?;
        if let Some(oid) = req_l.as_obj() {
            let keys = cx.vm.own_keys(oid);
            for key in keys {
                if cx.vm.atoms.is_symbol(key) || cx.vm.atoms.is_private(key) {
                    continue;
                }
                let name = cx.vm.atoms.to_rc(key).to_string();
                let val = cx.get_prop(oid, key, req_l)?;
                if val.is_undefined() {
                    continue;
                }
                if !LIMIT_NAMES.contains(&name.as_str()) {
                    let err = dom_exception_val(cx.vm, "OperationError", &format!("Unknown required limit: {name}"));
                    return rejected_promise(cx, err);
                }
                let num = to_u64_enforced(cx, val, &name)?;
                if let Err(msg) = device_limits.apply_required(&adapter_limits, &name, num) {
                    let err = dom_exception_val(cx.vm, "OperationError", &msg);
                    return rejected_promise(cx, err);
                }
            }
        }
    }

    let backend_dev = with_state(cx, |_, s| {
        let res = s.backend.create_device(&s.origin, Web3dApi::WebGpu);
        if res.is_ok() {
            if let Some(hook) = s.policy_hook.as_mut() {
                hook.notify_active(&s.origin);
            }
        }
        Ok(res)
    })?;
    let backend_dev = match backend_dev {
        Ok(d) => d,
        Err(e) => {
            let err = dom_exception_val(cx.vm, "OperationError", &e.to_string());
            return rejected_promise(cx, err);
        }
    };

    let features_obj = build_features_set(cx, &enabled_features)?;
    let lost_cap = Capability::new(cx)?;
    lost_cap.root(cx);

    let device_val = with_state(cx, |vm, s| {
        let lim_id = s.fresh_id();
        s.limits_objects.insert(lim_id, device_limits);
        let limits_obj = s.alloc_host(vm, HostClass::GpuSupportedLimits, lim_id, Vec::new());

        let dev_id = s.fresh_id();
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
        if let ObjectKind::Host { internal, .. } = &mut vm.heap.obj_mut(queue_obj).kind {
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
                limits_obj,
                adapter_info_obj,
                lost_cap,
                lost_settled: false,
                destroyed: false,
                error_scopes: Vec::new(),
                onuncapturederror: JsValue::NULL,
                event_listeners: Vec::new(),
                pending_uncaptured: Vec::new(),
                next_fence_id: 1,
                last_submitted_fence: 0,
                last_completed_fence: 0,
                pending_work_done: Vec::new(),
            },
        );
        Ok(JsValue::from_obj(dev_obj))
    })?;
    resolved_promise(cx, device_val)
}

fn device_get(cx: &mut JsContext<'_>, this: JsValue, slot: usize) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuDevice)?;
        let d = s.devices.get(&id).ok_or_else(|| vm.type_error("Invalid GPUDevice"))?;
        Ok(JsValue::from_obj(match slot {
            0 => d.features_obj,
            1 => d.limits_obj,
            2 => d.queue_obj,
            3 => d.lost_cap.promise,
            _ => d.adapter_info_obj,
        }))
    })
}

fn device_get_label(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuDevice)?;
        let l = s.devices.get(&id).map_or("", |d| d.label.as_str()).to_string();
        Ok(vm.new_string(&l))
    })
}

fn device_set_label(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let text = cx.to_string(arg(args, 0))?.to_string();
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuDevice)?;
        if let Some(d) = s.devices.get_mut(&id) { d.label = text; }
        Ok(JsValue::UNDEFINED)
    })
}

fn device_get_onuncaptured(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuDevice)?;
        Ok(s.devices.get(&id).map_or(JsValue::NULL, |d| d.onuncapturederror))
    })
}

fn device_set_onuncaptured(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let v = arg(args, 0);
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuDevice)?;
        if let Some(d) = s.devices.get_mut(&id) {
            d.onuncapturederror = if vm.is_callable(v) { v } else { JsValue::NULL };
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn device_add_event_listener(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let ty = cx.to_string(arg(args, 0))?.to_string();
    let cb = arg(args, 1);
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuDevice)?;
        if vm.is_callable(cb) {
            if let Some(d) = s.devices.get_mut(&id) {
                if !d.event_listeners.iter().any(|(t, f)| t == &ty && *f == cb) {
                    d.event_listeners.push((ty, cb));
                }
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn device_remove_event_listener(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let ty = cx.to_string(arg(args, 0))?.to_string();
    let cb = arg(args, 1);
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuDevice)?;
        if let Some(d) = s.devices.get_mut(&id) {
            d.event_listeners.retain(|(t, f)| !(t == &ty && *f == cb));
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn device_dispatch_event(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let ev = arg(args, 0);
    let ty = opt_str(cx, ev, "type")?.unwrap_or_default();
    let (handler, listeners) = with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuDevice)?;
        let d = s.devices.get(&id).ok_or_else(|| vm.type_error("Invalid GPUDevice"))?;
        let handler = if ty == "uncapturederror" { d.onuncapturederror } else { JsValue::NULL };
        let listeners: Vec<JsValue> = d.event_listeners.iter().filter(|(t, _)| t == &ty).map(|(_, f)| *f).collect();
        Ok((handler, listeners))
    })?;
    if cx.vm.is_callable(handler) {
        let _ = cx.call(handler, this, &[ev]);
    }
    for cb in listeners {
        let _ = cx.call(cb, this, &[ev]);
    }
    Ok(JsValue::TRUE)
}

fn make_lost_info_obj(vm: &mut Vm, state: &WebGpuHostState, reason: &str, message: &str) -> JsValue {
    let obj = vm.alloc_object(Some(state.proto(HostClass::GpuDeviceLostInfo)), ObjectKind::Ordinary);
    let r = vm.new_string(reason);
    let m = vm.new_string(message);
    define_readonly_field(vm, obj, "reason", r);
    define_readonly_field(vm, obj, "message", m);
    JsValue::from_obj(obj)
}

pub(crate) fn settle_device_lost(cx: &mut JsContext<'_>, dev_id: u64, reason: &str, message: &str) -> JsResult<()> {
    let (lost_cap, lost_info, pending_work, pending_maps) = with_state(cx, |vm, s| {
        let mut pending_maps = Vec::new();
        for buf in s.buffers.values_mut() {
            if buf.device_id == dev_id {
                for rec in buf.mapped_buffers.drain(..) {
                    vm.detach_array_buffer(rec.array_buffer);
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
        Ok(dev.error_scopes.pop())
    })?;
    let Some(scope) = popped else {
        let err = dom_exception_val(cx.vm, "OperationError", "Error scope stack is empty");
        return rejected_promise(cx, err);
    };
    let val = match scope.error {
        None => JsValue::NULL,
        Some((kind, msg)) => with_state(cx, |vm, s| Ok(gpu_error_object(vm, s, kind, &msg)))?,
    };
    resolved_promise(cx, val)
}

fn device_import_external_texture(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let dev_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuDevice))?;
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

pub(crate) fn flush_uncaptured_errors(cx: &mut JsContext<'_>, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let dev_ids = with_state(cx, |_, s| Ok(std::mem::take(&mut s.pending_uncaptured_devices)))?;
    for dev_id in dev_ids {
        let items = with_state(cx, |vm, s| {
            let Some(dev) = s.devices.get_mut(&dev_id) else { return Ok(None); };
            let errs = std::mem::take(&mut dev.pending_uncaptured);
            if errs.is_empty() { return Ok(None); }
            let dev_obj = JsValue::from_obj(dev.device_obj);
            let handler = dev.onuncapturederror;
            let listeners: Vec<JsValue> = dev
                .event_listeners
                .iter()
                .filter(|(t, _)| t == "uncapturederror")
                .map(|(_, f)| *f)
                .collect();
            let evs: Vec<JsValue> = errs
                .into_iter()
                .map(|(kind, msg)| {
                    let err_obj = gpu_error_object(vm, s, kind, &msg);
                    let ev = vm.alloc_object(Some(s.proto(HostClass::GpuUncapturedErrorEvent)), ObjectKind::Ordinary);
                    let ty = vm.new_string("uncapturederror");
                    define_readonly_field(vm, ev, "type", ty);
                    define_readonly_field(vm, ev, "error", err_obj);
                    JsValue::from_obj(ev)
                })
                .collect();
            Ok(Some((dev_obj, handler, listeners, evs)))
        })?;
        if let Some((dev_obj, handler, listeners, evs)) = items {
            for ev in evs {
                cx.root(ev);
                if cx.vm.is_callable(handler) { let _ = cx.call(handler, dev_obj, &[ev]); }
                for cb in &listeners { let _ = cx.call(*cb, dev_obj, &[ev]); }
            }
        }
    }
    Ok(JsValue::UNDEFINED)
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
    let ids: Vec<u64> = with_state(cx, |_, s| Ok(s.devices.keys().copied().collect()))?;
    for id in ids { poll_single_device(cx, id)?; }
    Ok(())
}

/// Immediately loses all WebGPU devices in this document (e.g. when user revokes origin 3D opt-in).
pub fn destroy_origin_devices(cx: &mut JsContext<'_>, reason: &str) -> Result<(), JsException> {
    let ids: Vec<u64> = with_state(cx, |_, s| {
        for dev in s.devices.values_mut() { dev.backend.lose_context(reason); }
        Ok(s.devices.keys().copied().collect())
    })?;
    for id in ids { settle_device_lost(cx, id, "unknown", reason)?; }
    Ok(())
}
