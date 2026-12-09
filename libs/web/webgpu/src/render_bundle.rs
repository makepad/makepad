#![forbid(unsafe_code)]

//! `GPURenderBundleEncoder` and `GPURenderBundle`.

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjId};
use makepad_web_types::GpuRenderPassCmd;

use crate::adapter_device::record_device_error;
use crate::encoders_queue::{collect_active_bindings, parse_dynamic_offsets};
use crate::helpers::{accessor, arg, method, opt_label, opt_u32, to_u64_enforced, with_state};
use crate::parse::parse_index_format;
use crate::{GpuErrorKind, HostClass, WebGpuHostState};

pub(crate) struct RenderBundleEncoderState {
    pub device_id: u64,
    pub device_obj: ObjId,
    pub commands: Vec<GpuRenderPassCmd>,
    pub bind_groups: [Option<(u64, Vec<u32>)>; 4],
    pub bindings_dirty: bool,
    pub ended: bool,
    pub valid: bool,
    pub label: String,
}

pub(crate) struct RenderBundleState {
    pub device_id: u64,
    pub commands: Vec<GpuRenderPassCmd>,
    pub valid: bool,
    pub label: String,
}

pub(crate) fn install(vm: &mut Vm, state: &mut WebGpuHostState) {
    let rbe = state.proto(HostClass::GpuRenderBundleEncoder);
    accessor(vm, rbe, "label", Some(rbe_get_label), Some(rbe_set_label));
    method(vm, rbe, "setPipeline", 1, rbe_set_pipeline);
    method(vm, rbe, "setBindGroup", 2, rbe_set_bind_group);
    method(vm, rbe, "setVertexBuffer", 2, rbe_set_vertex_buffer);
    method(vm, rbe, "setIndexBuffer", 2, rbe_set_index_buffer);
    method(vm, rbe, "draw", 1, rbe_draw);
    method(vm, rbe, "drawIndexed", 1, rbe_draw_indexed);
    method(vm, rbe, "drawIndirect", 2, rbe_draw_indirect);
    method(vm, rbe, "drawIndexedIndirect", 2, rbe_draw_indexed_indirect);
    method(vm, rbe, "pushDebugGroup", 1, rbe_noop);
    method(vm, rbe, "popDebugGroup", 0, rbe_noop);
    method(vm, rbe, "insertDebugMarker", 1, rbe_noop);
    method(vm, rbe, "finish", 0, rbe_finish);

    let rb = state.proto(HostClass::GpuRenderBundle);
    accessor(vm, rb, "label", Some(rb_get_label), Some(rb_set_label));
}

pub(crate) fn device_create_render_bundle_encoder(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let dev_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuDevice))?;
    let desc = arg(args, 0);
    if desc.is_nullish() {
        return Err(cx.vm.type_error("createRenderBundleEncoder requires a descriptor"));
    }
    let label = opt_label(cx, desc)?;
    let _sample_count = opt_u32(cx, desc, "sampleCount", 1)?;
    let dev_obj = this.as_obj().unwrap();
    with_state(cx, |vm, s| {
        let id = s.fresh_id();
        let obj = s.alloc_host(vm, HostClass::GpuRenderBundleEncoder, id, vec![this]);
        s.render_bundle_encoders.insert(
            id,
            RenderBundleEncoderState {
                device_id: dev_id,
                device_obj: dev_obj,
                commands: Vec::new(),
                bind_groups: Default::default(),
                bindings_dirty: false,
                ended: false,
                valid: true,
                label,
            },
        );
        Ok(JsValue::from_obj(obj))
    })
}

fn rbe_flush_bindings(state: &mut WebGpuHostState, id: u64) {
    let bind_groups = match state.render_bundle_encoders.get(&id) {
        Some(e) if e.bindings_dirty => e.bind_groups.clone(),
        _ => return,
    };
    let bindings = collect_active_bindings(state, &bind_groups);
    if let Some(e) = state.render_bundle_encoders.get_mut(&id) {
        e.bindings_dirty = false;
        e.commands.push(GpuRenderPassCmd::SetBindings(bindings));
    }
}

fn rbe_noop(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| { s.receiver_id(vm, this, HostClass::GpuRenderBundleEncoder)?; Ok(JsValue::UNDEFINED) })
}

fn rbe_get_label(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuRenderBundleEncoder)?;
        let l = s.render_bundle_encoders.get(&id).map_or("", |e| e.label.as_str()).to_string();
        Ok(vm.new_string(&l))
    })
}

fn rbe_set_label(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let t = cx.to_string(arg(args, 0))?.to_string();
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuRenderBundleEncoder)?;
        if let Some(e) = s.render_bundle_encoders.get_mut(&id) { e.label = t; }
        Ok(JsValue::UNDEFINED)
    })
}

fn rbe_set_pipeline(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuRenderBundleEncoder))?;
    let pipe_id = with_state(cx, |vm, s| s.receiver_id(vm, arg(args, 0), HostClass::GpuRenderPipeline))?;
    with_state(cx, |_, s| {
        let bid = s.render_pipelines.get(&pipe_id).and_then(|p| p.backend_id);
        if let (Some(e), Some(bid)) = (s.render_bundle_encoders.get_mut(&id), bid) {
            if !e.ended { e.commands.push(GpuRenderPassCmd::SetPipeline(bid)); }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn rbe_set_bind_group(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuRenderBundleEncoder))?;
    let index = cx.to_uint32(arg(args, 0))?;
    let bg_v = arg(args, 1);
    let dyn_offsets = parse_dynamic_offsets(cx, args)?;
    let bg_opt = if bg_v.is_nullish() {
        None
    } else {
        Some(with_state(cx, |vm, s| s.receiver_id(vm, bg_v, HostClass::GpuBindGroup))?)
    };
    let err = with_state(cx, |_, s| {
        let check = bg_opt.and_then(|bg| s.bind_groups.get(&bg)).map(|b| b.check_dynamic_offsets(&dyn_offsets));
        let Some(e) = s.render_bundle_encoders.get_mut(&id) else { return Ok(None) };
        if let Some(Err(msg)) = check {
            e.valid = false;
            return Ok(Some((e.device_id, msg)));
        }
        if !e.ended && index < 4 {
            e.bind_groups[index as usize] = bg_opt.map(|bg| (bg, dyn_offsets));
            e.bindings_dirty = true;
        }
        Ok(None)
    })?;
    if let Some((dev_id, msg)) = err {
        record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?;
    }
    Ok(JsValue::UNDEFINED)
}

fn rbe_set_vertex_buffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuRenderBundleEncoder))?;
    let slot = cx.to_uint32(arg(args, 0))?;
    let buf_v = arg(args, 1);
    if buf_v.is_nullish() { return Ok(JsValue::UNDEFINED); }
    let buf_id = with_state(cx, |vm, s| s.receiver_id(vm, buf_v, HostClass::GpuBuffer))?;
    let offset = if arg(args, 2).is_undefined() { 0 } else { to_u64_enforced(cx, arg(args, 2), "offset")? };
    let size = if arg(args, 3).is_undefined() { None } else { Some(to_u64_enforced(cx, arg(args, 3), "size")?) };
    with_state(cx, |_, s| {
        let bid = s.buffers.get(&buf_id).and_then(|b| b.backend_id);
        if let (Some(e), Some(bid)) = (s.render_bundle_encoders.get_mut(&id), bid) {
            if !e.ended { e.commands.push(GpuRenderPassCmd::SetVertexBuffer { slot, buffer: bid, offset, size }); }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn rbe_set_index_buffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuRenderBundleEncoder))?;
    let buf_id = with_state(cx, |vm, s| s.receiver_id(vm, arg(args, 0), HostClass::GpuBuffer))?;
    let fmt_s = cx.to_string(arg(args, 1))?.to_string();
    let format = parse_index_format(&fmt_s).ok_or_else(|| cx.vm.type_error("Invalid indexFormat"))?;
    let offset = if arg(args, 2).is_undefined() { 0 } else { to_u64_enforced(cx, arg(args, 2), "offset")? };
    let size = if arg(args, 3).is_undefined() { None } else { Some(to_u64_enforced(cx, arg(args, 3), "size")?) };
    with_state(cx, |_, s| {
        let bid = s.buffers.get(&buf_id).and_then(|b| b.backend_id);
        if let (Some(e), Some(bid)) = (s.render_bundle_encoders.get_mut(&id), bid) {
            if !e.ended { e.commands.push(GpuRenderPassCmd::SetIndexBuffer { buffer: bid, format, offset, size }); }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn rbe_draw(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuRenderBundleEncoder))?;
    let vertex_count = cx.to_uint32(arg(args, 0))?;
    let instance_count = if arg(args, 1).is_undefined() { 1 } else { cx.to_uint32(arg(args, 1))? };
    let first_vertex = if arg(args, 2).is_undefined() { 0 } else { cx.to_uint32(arg(args, 2))? };
    let first_instance = if arg(args, 3).is_undefined() { 0 } else { cx.to_uint32(arg(args, 3))? };
    with_state(cx, |_, s| {
        rbe_flush_bindings(s, id);
        if let Some(e) = s.render_bundle_encoders.get_mut(&id) {
            if !e.ended {
                e.commands.push(GpuRenderPassCmd::Draw { vertex_count, instance_count, first_vertex, first_instance });
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn rbe_draw_indexed(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuRenderBundleEncoder))?;
    let index_count = cx.to_uint32(arg(args, 0))?;
    let instance_count = if arg(args, 1).is_undefined() { 1 } else { cx.to_uint32(arg(args, 1))? };
    let first_index = if arg(args, 2).is_undefined() { 0 } else { cx.to_uint32(arg(args, 2))? };
    let base_vertex = if arg(args, 3).is_undefined() { 0 } else { cx.to_int32(arg(args, 3))? };
    let first_instance = if arg(args, 4).is_undefined() { 0 } else { cx.to_uint32(arg(args, 4))? };
    with_state(cx, |_, s| {
        rbe_flush_bindings(s, id);
        if let Some(e) = s.render_bundle_encoders.get_mut(&id) {
            if !e.ended {
                e.commands.push(GpuRenderPassCmd::DrawIndexed {
                    index_count, instance_count, first_index, base_vertex, first_instance,
                });
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn rbe_draw_indirect(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuRenderBundleEncoder))?;
    let buf_id = with_state(cx, |vm, s| s.receiver_id(vm, arg(args, 0), HostClass::GpuBuffer))?;
    let offset = to_u64_enforced(cx, arg(args, 1), "indirectOffset")?;
    with_state(cx, |_, s| {
        rbe_flush_bindings(s, id);
        let bid = s.buffers.get(&buf_id).and_then(|b| b.backend_id);
        if let (Some(e), Some(bid)) = (s.render_bundle_encoders.get_mut(&id), bid) {
            if !e.ended { e.commands.push(GpuRenderPassCmd::DrawIndirect { indirect_buffer: bid, indirect_offset: offset }); }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn rbe_draw_indexed_indirect(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuRenderBundleEncoder))?;
    let buf_id = with_state(cx, |vm, s| s.receiver_id(vm, arg(args, 0), HostClass::GpuBuffer))?;
    let offset = to_u64_enforced(cx, arg(args, 1), "indirectOffset")?;
    with_state(cx, |_, s| {
        rbe_flush_bindings(s, id);
        let bid = s.buffers.get(&buf_id).and_then(|b| b.backend_id);
        if let (Some(e), Some(bid)) = (s.render_bundle_encoders.get_mut(&id), bid) {
            if !e.ended {
                e.commands.push(GpuRenderPassCmd::DrawIndexedIndirect { indirect_buffer: bid, indirect_offset: offset });
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn rbe_finish(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuRenderBundleEncoder))?;
    let label = opt_label(cx, arg(args, 0))?;
    with_state(cx, |vm, s| {
        let e = s
            .render_bundle_encoders
            .get_mut(&id)
            .ok_or_else(|| vm.type_error("Invalid GPURenderBundleEncoder"))?;
        let (dev_id, dev_obj) = (e.device_id, e.device_obj);
        let valid = e.valid && !e.ended;
        e.ended = true;
        let commands = if valid { std::mem::take(&mut e.commands) } else { Vec::new() };
        let rb_id = s.fresh_id();
        let obj = s.alloc_host(vm, HostClass::GpuRenderBundle, rb_id, vec![JsValue::from_obj(dev_obj)]);
        s.render_bundles.insert(rb_id, RenderBundleState { device_id: dev_id, commands, valid, label });
        Ok(JsValue::from_obj(obj))
    })
}

fn rb_get_label(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuRenderBundle)?;
        let l = s.render_bundles.get(&id).map_or("", |b| b.label.as_str()).to_string();
        Ok(vm.new_string(&l))
    })
}

fn rb_set_label(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let t = cx.to_string(arg(args, 0))?.to_string();
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuRenderBundle)?;
        if let Some(b) = s.render_bundles.get_mut(&id) { b.label = t; }
        Ok(JsValue::UNDEFINED)
    })
}
