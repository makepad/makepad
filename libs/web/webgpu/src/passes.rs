#![forbid(unsafe_code)]

//! `GPURenderPassEncoder` and `GPUComputePassEncoder`.

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};
use makepad_web_types::{
    GpuBufferUsage, GpuColorAttachment, GpuCommand, GpuComputePassCmd, GpuDepthStencilAttachment,
    GpuRenderPassCmd,
};

use crate::adapter_device::record_device_error;
use crate::encoders_queue::{collect_active_bindings, parse_dynamic_offsets, EncoderState};
use crate::helpers::{accessor, arg, collect_sequence, method, to_u64_enforced, with_state};
use crate::parse::{parse_color, parse_index_format};
use crate::{GpuErrorKind, HostClass, WebGpuHostState};

pub(crate) struct RenderPassState {
    pub device_id: u64,
    pub encoder_id: u64,
    pub color_attachments: Vec<GpuColorAttachment>,
    pub depth_stencil_attachment: Option<GpuDepthStencilAttachment>,
    pub commands: Vec<GpuRenderPassCmd>,
    pub bind_groups: [Option<(u64, Vec<u32>)>; 4],
    pub bindings_dirty: bool,
    pub ended: bool,
    pub valid: bool,
    pub draw_count: u32,
    pub label: String,
}

pub(crate) struct ComputePassState {
    pub device_id: u64,
    pub encoder_id: u64,
    pub commands: Vec<GpuComputePassCmd>,
    pub bind_groups: [Option<(u64, Vec<u32>)>; 4],
    pub bindings_dirty: bool,
    pub ended: bool,
    pub valid: bool,
    pub dispatch_count: u32,
    pub label: String,
}

pub(crate) fn install(vm: &mut Vm, state: &mut WebGpuHostState) {
    let rp = state.proto(HostClass::GpuRenderPassEncoder);
    accessor(vm, rp, "label", Some(rp_get_label), Some(rp_set_label));
    method(vm, rp, "setPipeline", 1, rp_set_pipeline);
    method(vm, rp, "setBindGroup", 2, rp_set_bind_group);
    method(vm, rp, "setVertexBuffer", 2, rp_set_vertex_buffer);
    method(vm, rp, "setIndexBuffer", 2, rp_set_index_buffer);
    method(vm, rp, "setViewport", 6, rp_set_viewport);
    method(vm, rp, "setScissorRect", 4, rp_set_scissor_rect);
    method(vm, rp, "setBlendConstant", 1, rp_set_blend_constant);
    method(vm, rp, "setStencilReference", 1, rp_set_stencil_reference);
    method(vm, rp, "draw", 1, rp_draw);
    method(vm, rp, "drawIndexed", 1, rp_draw_indexed);
    method(vm, rp, "drawIndirect", 2, rp_draw_indirect);
    method(vm, rp, "drawIndexedIndirect", 2, rp_draw_indexed_indirect);
    method(vm, rp, "executeBundles", 1, rp_execute_bundles);
    method(vm, rp, "beginOcclusionQuery", 1, rp_noop);
    method(vm, rp, "endOcclusionQuery", 0, rp_noop);
    method(vm, rp, "pushDebugGroup", 1, rp_noop);
    method(vm, rp, "popDebugGroup", 0, rp_noop);
    method(vm, rp, "insertDebugMarker", 1, rp_noop);
    method(vm, rp, "end", 0, rp_end);

    let cp = state.proto(HostClass::GpuComputePassEncoder);
    accessor(vm, cp, "label", Some(cp_get_label), Some(cp_set_label));
    method(vm, cp, "setPipeline", 1, cp_set_pipeline);
    method(vm, cp, "setBindGroup", 2, cp_set_bind_group);
    method(vm, cp, "dispatchWorkgroups", 1, cp_dispatch);
    method(vm, cp, "dispatchWorkgroupsIndirect", 2, cp_dispatch_indirect);
    method(vm, cp, "pushDebugGroup", 1, cp_noop);
    method(vm, cp, "popDebugGroup", 0, cp_noop);
    method(vm, cp, "insertDebugMarker", 1, cp_noop);
    method(vm, cp, "end", 0, cp_end);
}

fn rp_flush_bindings(state: &mut WebGpuHostState, pid: u64) {
    let bind_groups = match state.render_passes.get(&pid) {
        Some(p) if p.bindings_dirty => p.bind_groups.clone(),
        _ => return,
    };
    let bindings = collect_active_bindings(state, &bind_groups);
    if let Some(p) = state.render_passes.get_mut(&pid) {
        p.bindings_dirty = false;
        p.commands.push(GpuRenderPassCmd::SetBindings(bindings));
    }
}

fn rp_noop(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| { s.receiver_id(vm, this, HostClass::GpuRenderPassEncoder)?; Ok(JsValue::UNDEFINED) })
}

fn rp_get_label(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuRenderPassEncoder)?;
        let l = s.render_passes.get(&id).map_or("", |p| p.label.as_str()).to_string();
        Ok(vm.new_string(&l))
    })
}

fn rp_set_label(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let t = cx.to_string(arg(args, 0))?.to_string();
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuRenderPassEncoder)?;
        if let Some(p) = s.render_passes.get_mut(&id) { p.label = t; }
        Ok(JsValue::UNDEFINED)
    })
}

fn rp_set_pipeline(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuRenderPassEncoder))?;
    let pipe_id = with_state(cx, |vm, s| s.receiver_id(vm, arg(args, 0), HostClass::GpuRenderPipeline))?;
    let (dev_id, err) = with_state(cx, |_, s| {
        let backend_id = s.render_pipelines.get(&pipe_id).and_then(|p| if p.valid { p.backend_id } else { None });
        let Some(pass) = s.render_passes.get_mut(&pid) else { return Ok((0, None)); };
        let dev_id = pass.device_id;
        if pass.ended { return Ok((dev_id, Some("RenderPassEncoder already ended".to_string()))); }
        match backend_id {
            Some(bid) => { pass.commands.push(GpuRenderPassCmd::SetPipeline(bid)); Ok((dev_id, None)) }
            None => { pass.valid = false; Ok((dev_id, Some("Invalid GPURenderPipeline".into()))) }
        }
    })?;
    if let Some(msg) = err { record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?; }
    Ok(JsValue::UNDEFINED)
}

fn rp_set_bind_group(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuRenderPassEncoder))?;
    let index = cx.to_uint32(arg(args, 0))?;
    let bg_v = arg(args, 1);
    let dyn_offsets = parse_dynamic_offsets(cx, args)?;
    let bg_opt = if bg_v.is_nullish() {
        None
    } else {
        Some(with_state(cx, |vm, s| s.receiver_id(vm, bg_v, HostClass::GpuBindGroup))?)
    };
    let (dev_id, err) = with_state(cx, |_, s| {
        let dyn_expected = bg_opt.and_then(|id| s.bind_groups.get(&id)).map(|b| (b.valid, b.dynamic_offset_count));
        let Some(pass) = s.render_passes.get_mut(&pid) else { return Ok((0, None)); };
        let dev_id = pass.device_id;
        if pass.ended { return Ok((dev_id, Some("RenderPassEncoder already ended".to_string()))); }
        if index >= 4 { pass.valid = false; return Ok((dev_id, Some(format!("Bind group index {index} >= 4")))); }
        match (bg_opt, dyn_expected) {
            (None, _) => { pass.bind_groups[index as usize] = None; pass.bindings_dirty = true; Ok((dev_id, None)) }
            (Some(bg_id), Some((true, expected))) if expected == dyn_offsets.len() => {
                pass.bind_groups[index as usize] = Some((bg_id, dyn_offsets));
                pass.bindings_dirty = true;
                Ok((dev_id, None))
            }
            (Some(_), Some((false, _))) => { pass.valid = false; Ok((dev_id, Some("Invalid GPUBindGroup".into()))) }
            (Some(_), Some((true, expected))) => {
                pass.valid = false;
                Ok((dev_id, Some(format!("Expected {expected} dynamic offsets, got {}", dyn_offsets.len()))))
            }
            _ => { pass.valid = false; Ok((dev_id, Some("Unknown GPUBindGroup".into()))) }
        }
    })?;
    if let Some(msg) = err { record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?; }
    Ok(JsValue::UNDEFINED)
}

fn rp_set_vertex_buffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuRenderPassEncoder))?;
    let slot = cx.to_uint32(arg(args, 0))?;
    let buf_v = arg(args, 1);
    if buf_v.is_nullish() { return Ok(JsValue::UNDEFINED); }
    let buf_id = with_state(cx, |vm, s| s.receiver_id(vm, buf_v, HostClass::GpuBuffer))?;
    let offset = if arg(args, 2).is_undefined() { 0 } else { to_u64_enforced(cx, arg(args, 2), "offset")? };
    let size = if arg(args, 3).is_undefined() { None } else { Some(to_u64_enforced(cx, arg(args, 3), "size")?) };

    let (dev_id, err) = with_state(cx, |_, s| {
        let binfo = s.buffers.get(&buf_id).map(|b| (b.backend_id, b.usage, b.size, b.destroyed));
        let Some(pass) = s.render_passes.get_mut(&pid) else { return Ok((0, None)); };
        let dev_id = pass.device_id;
        if pass.ended { return Ok((dev_id, Some("RenderPassEncoder already ended".to_string()))); }
        match binfo {
            Some((Some(bid), usage, bsize, false))
                if usage.contains(GpuBufferUsage::VERTEX) && offset <= bsize && size.is_none_or(|sz| offset.saturating_add(sz) <= bsize) =>
            {
                pass.commands.push(GpuRenderPassCmd::SetVertexBuffer { slot, buffer: bid, offset, size });
                Ok((dev_id, None))
            }
            _ => { pass.valid = false; Ok((dev_id, Some("Invalid vertex buffer or range".into()))) }
        }
    })?;
    if let Some(msg) = err { record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?; }
    Ok(JsValue::UNDEFINED)
}

fn rp_set_index_buffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuRenderPassEncoder))?;
    let buf_id = with_state(cx, |vm, s| s.receiver_id(vm, arg(args, 0), HostClass::GpuBuffer))?;
    let fmt_s = cx.to_string(arg(args, 1))?.to_string();
    let format = parse_index_format(&fmt_s).ok_or_else(|| cx.vm.type_error(&format!("Invalid indexFormat: {fmt_s}")))?;
    let offset = if arg(args, 2).is_undefined() { 0 } else { to_u64_enforced(cx, arg(args, 2), "offset")? };
    let size = if arg(args, 3).is_undefined() { None } else { Some(to_u64_enforced(cx, arg(args, 3), "size")?) };

    let (dev_id, err) = with_state(cx, |_, s| {
        let binfo = s.buffers.get(&buf_id).map(|b| (b.backend_id, b.usage, b.size, b.destroyed));
        let Some(pass) = s.render_passes.get_mut(&pid) else { return Ok((0, None)); };
        let dev_id = pass.device_id;
        if pass.ended { return Ok((dev_id, Some("RenderPassEncoder already ended".to_string()))); }
        match binfo {
            Some((Some(bid), usage, bsize, false))
                if usage.contains(GpuBufferUsage::INDEX) && offset <= bsize && size.is_none_or(|sz| offset.saturating_add(sz) <= bsize) =>
            {
                pass.commands.push(GpuRenderPassCmd::SetIndexBuffer { buffer: bid, format, offset, size });
                Ok((dev_id, None))
            }
            _ => { pass.valid = false; Ok((dev_id, Some("Invalid index buffer or range".into()))) }
        }
    })?;
    if let Some(msg) = err { record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?; }
    Ok(JsValue::UNDEFINED)
}

fn rp_set_viewport(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuRenderPassEncoder))?;
    let x = cx.to_number(arg(args, 0))? as f32;
    let y = cx.to_number(arg(args, 1))? as f32;
    let width = cx.to_number(arg(args, 2))? as f32;
    let height = cx.to_number(arg(args, 3))? as f32;
    let min_depth = cx.to_number(arg(args, 4))? as f32;
    let max_depth = cx.to_number(arg(args, 5))? as f32;
    with_state(cx, |_, s| {
        if let Some(p) = s.render_passes.get_mut(&pid) {
            if !p.ended { p.commands.push(GpuRenderPassCmd::SetViewport { x, y, width, height, min_depth, max_depth }); }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn rp_set_scissor_rect(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuRenderPassEncoder))?;
    let x = cx.to_uint32(arg(args, 0))?;
    let y = cx.to_uint32(arg(args, 1))?;
    let width = cx.to_uint32(arg(args, 2))?;
    let height = cx.to_uint32(arg(args, 3))?;
    with_state(cx, |_, s| {
        if let Some(p) = s.render_passes.get_mut(&pid) {
            if !p.ended { p.commands.push(GpuRenderPassCmd::SetScissorRect { x, y, width, height }); }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn rp_set_blend_constant(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuRenderPassEncoder))?;
    let c = parse_color(cx, arg(args, 0))?;
    with_state(cx, |_, s| {
        if let Some(p) = s.render_passes.get_mut(&pid) {
            if !p.ended {
                p.commands.push(GpuRenderPassCmd::SetBlendConstant([c[0] as f32, c[1] as f32, c[2] as f32, c[3] as f32]));
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn rp_set_stencil_reference(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuRenderPassEncoder))?;
    let reference = cx.to_uint32(arg(args, 0))?;
    with_state(cx, |_, s| {
        if let Some(p) = s.render_passes.get_mut(&pid) {
            if !p.ended { p.commands.push(GpuRenderPassCmd::SetStencilReference(reference)); }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn rp_draw(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuRenderPassEncoder))?;
    let vertex_count = cx.to_uint32(arg(args, 0))?;
    let instance_count = if arg(args, 1).is_undefined() { 1 } else { cx.to_uint32(arg(args, 1))? };
    let first_vertex = if arg(args, 2).is_undefined() { 0 } else { cx.to_uint32(arg(args, 2))? };
    let first_instance = if arg(args, 3).is_undefined() { 0 } else { cx.to_uint32(arg(args, 3))? };

    let (dev_id, err) = with_state(cx, |_, s| {
        rp_flush_bindings(s, pid);
        let max_draws = s.render_passes.get(&pid).and_then(|p| s.devices.get(&p.device_id)).map_or(16_384, |d| d.raw_limits.max_draws_per_frame);
        let Some(p) = s.render_passes.get_mut(&pid) else { return Ok((0, None)); };
        let dev_id = p.device_id;
        if p.ended { return Ok((dev_id, Some("RenderPassEncoder already ended".to_string()))); }
        if p.draw_count >= max_draws { p.valid = false; return Ok((dev_id, Some("max_draws_per_frame limit exceeded".into()))); }
        p.draw_count += 1;
        p.commands.push(GpuRenderPassCmd::Draw { vertex_count, instance_count, first_vertex, first_instance });
        Ok((dev_id, None))
    })?;
    if let Some(msg) = err { record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?; }
    Ok(JsValue::UNDEFINED)
}

fn rp_draw_indexed(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuRenderPassEncoder))?;
    let index_count = cx.to_uint32(arg(args, 0))?;
    let instance_count = if arg(args, 1).is_undefined() { 1 } else { cx.to_uint32(arg(args, 1))? };
    let first_index = if arg(args, 2).is_undefined() { 0 } else { cx.to_uint32(arg(args, 2))? };
    let base_vertex = if arg(args, 3).is_undefined() { 0 } else { cx.to_int32(arg(args, 3))? };
    let first_instance = if arg(args, 4).is_undefined() { 0 } else { cx.to_uint32(arg(args, 4))? };

    let (dev_id, err) = with_state(cx, |_, s| {
        rp_flush_bindings(s, pid);
        let max_draws = s.render_passes.get(&pid).and_then(|p| s.devices.get(&p.device_id)).map_or(16_384, |d| d.raw_limits.max_draws_per_frame);
        let Some(p) = s.render_passes.get_mut(&pid) else { return Ok((0, None)); };
        let dev_id = p.device_id;
        if p.ended { return Ok((dev_id, Some("RenderPassEncoder already ended".to_string()))); }
        if p.draw_count >= max_draws { p.valid = false; return Ok((dev_id, Some("max_draws_per_frame limit exceeded".into()))); }
        p.draw_count += 1;
        p.commands.push(GpuRenderPassCmd::DrawIndexed { index_count, instance_count, first_index, base_vertex, first_instance });
        Ok((dev_id, None))
    })?;
    if let Some(msg) = err { record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?; }
    Ok(JsValue::UNDEFINED)
}

fn rp_draw_indirect_common(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], indexed: bool) -> JsResult<JsValue> {
    let pid = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuRenderPassEncoder))?;
    let buf_id = with_state(cx, |vm, s| s.receiver_id(vm, arg(args, 0), HostClass::GpuBuffer))?;
    let offset = to_u64_enforced(cx, arg(args, 1), "indirectOffset")?;
    let min_bytes = if indexed { 20u64 } else { 16u64 };

    let (dev_id, err) = with_state(cx, |_, s| {
        rp_flush_bindings(s, pid);
        let binfo = s.buffers.get(&buf_id).map(|b| (b.backend_id, b.usage, b.size, b.destroyed));
        let Some(p) = s.render_passes.get_mut(&pid) else { return Ok((0, None)); };
        let dev_id = p.device_id;
        if p.ended { return Ok((dev_id, Some("RenderPassEncoder already ended".to_string()))); }
        match binfo {
            Some((Some(bid), usage, bsize, false))
                if usage.contains(GpuBufferUsage::INDIRECT) && offset % 4 == 0 && offset.checked_add(min_bytes).is_some_and(|e| e <= bsize) =>
            {
                p.commands.push(if indexed {
                    GpuRenderPassCmd::DrawIndexedIndirect { indirect_buffer: bid, indirect_offset: offset }
                } else {
                    GpuRenderPassCmd::DrawIndirect { indirect_buffer: bid, indirect_offset: offset }
                });
                Ok((dev_id, None))
            }
            _ => { p.valid = false; Ok((dev_id, Some("Invalid indirect draw buffer or offset".into()))) }
        }
    })?;
    if let Some(msg) = err { record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?; }
    Ok(JsValue::UNDEFINED)
}

fn rp_draw_indirect(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    rp_draw_indirect_common(cx, this, args, false)
}

fn rp_draw_indexed_indirect(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    rp_draw_indirect_common(cx, this, args, true)
}

fn rp_execute_bundles(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuRenderPassEncoder))?;
    let items = collect_sequence(cx, arg(args, 0))?;
    let mut rb_ids = Vec::with_capacity(items.len());
    for item in items {
        rb_ids.push(with_state(cx, |vm, s| s.receiver_id(vm, item, HostClass::GpuRenderBundle))?);
    }
    let (dev_id, err) = with_state(cx, |_, s| {
        let mut replayed = Vec::new();
        for id in rb_ids {
            let Some(rb) = s.render_bundles.get(&id) else {
                return Ok((0, Some("Unknown GPURenderBundle".to_string())));
            };
            if !rb.valid { return Ok((rb.device_id, Some("Invalid GPURenderBundle".to_string()))); }
            replayed.extend(rb.commands.clone());
        }
        if let Some(p) = s.render_passes.get_mut(&pid) {
            if !p.ended {
                p.commands.extend(replayed);
                p.bind_groups = Default::default();
                p.bindings_dirty = false;
            }
        }
        Ok((0, None))
    })?;
    if let Some(msg) = err { record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?; }
    Ok(JsValue::UNDEFINED)
}

fn rp_end(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let pid = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuRenderPassEncoder))?;
    let (dev_id, err) = with_state(cx, |_, s| {
        let Some(pass) = s.render_passes.get_mut(&pid) else { return Ok((0, None)); };
        let dev_id = pass.device_id;
        if pass.ended { return Ok((dev_id, Some("RenderPassEncoder.end() called twice".to_string()))); }
        pass.ended = true;
        let enc_id = pass.encoder_id;
        let valid = pass.valid;
        let color_attachments = std::mem::take(&mut pass.color_attachments);
        let depth_stencil_attachment = pass.depth_stencil_attachment.take();
        let commands = std::mem::take(&mut pass.commands);
        let label = if pass.label.is_empty() { None } else { Some(pass.label.clone()) };
        if let Some(enc) = s.command_encoders.get_mut(&enc_id) {
            if enc.state == EncoderState::Locked { enc.state = EncoderState::Open; }
            if valid {
                enc.commands.push(GpuCommand::RenderPass { color_attachments, depth_stencil_attachment, commands, label });
            } else {
                enc.valid = false;
            }
        }
        Ok((dev_id, None))
    })?;
    if let Some(msg) = err { record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?; }
    Ok(JsValue::UNDEFINED)
}

// --- GPUComputePassEncoder ---

fn cp_flush_bindings(state: &mut WebGpuHostState, pid: u64) {
    let bind_groups = match state.compute_passes.get(&pid) {
        Some(p) if p.bindings_dirty => p.bind_groups.clone(),
        _ => return,
    };
    let bindings = collect_active_bindings(state, &bind_groups);
    if let Some(p) = state.compute_passes.get_mut(&pid) {
        p.bindings_dirty = false;
        p.commands.push(GpuComputePassCmd::SetBindings(bindings));
    }
}

fn cp_noop(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| { s.receiver_id(vm, this, HostClass::GpuComputePassEncoder)?; Ok(JsValue::UNDEFINED) })
}

fn cp_get_label(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuComputePassEncoder)?;
        let l = s.compute_passes.get(&id).map_or("", |p| p.label.as_str()).to_string();
        Ok(vm.new_string(&l))
    })
}

fn cp_set_label(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let t = cx.to_string(arg(args, 0))?.to_string();
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuComputePassEncoder)?;
        if let Some(p) = s.compute_passes.get_mut(&id) { p.label = t; }
        Ok(JsValue::UNDEFINED)
    })
}

fn cp_set_pipeline(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuComputePassEncoder))?;
    let pipe_id = with_state(cx, |vm, s| s.receiver_id(vm, arg(args, 0), HostClass::GpuComputePipeline))?;
    let (dev_id, err) = with_state(cx, |_, s| {
        let backend_id = s.compute_pipelines.get(&pipe_id).and_then(|p| if p.valid { p.backend_id } else { None });
        let Some(pass) = s.compute_passes.get_mut(&pid) else { return Ok((0, None)); };
        let dev_id = pass.device_id;
        if pass.ended { return Ok((dev_id, Some("ComputePassEncoder already ended".to_string()))); }
        match backend_id {
            Some(bid) => { pass.commands.push(GpuComputePassCmd::SetPipeline(bid)); Ok((dev_id, None)) }
            None => { pass.valid = false; Ok((dev_id, Some("Invalid GPUComputePipeline".into()))) }
        }
    })?;
    if let Some(msg) = err { record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?; }
    Ok(JsValue::UNDEFINED)
}

fn cp_set_bind_group(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuComputePassEncoder))?;
    let index = cx.to_uint32(arg(args, 0))?;
    let bg_v = arg(args, 1);
    let dyn_offsets = parse_dynamic_offsets(cx, args)?;
    let bg_opt = if bg_v.is_nullish() {
        None
    } else {
        Some(with_state(cx, |vm, s| s.receiver_id(vm, bg_v, HostClass::GpuBindGroup))?)
    };
    let (dev_id, err) = with_state(cx, |_, s| {
        let dyn_expected = bg_opt.and_then(|id| s.bind_groups.get(&id)).map(|b| (b.valid, b.dynamic_offset_count));
        let Some(pass) = s.compute_passes.get_mut(&pid) else { return Ok((0, None)); };
        let dev_id = pass.device_id;
        if pass.ended { return Ok((dev_id, Some("ComputePassEncoder already ended".to_string()))); }
        if index >= 4 { pass.valid = false; return Ok((dev_id, Some(format!("Bind group index {index} >= 4")))); }
        match (bg_opt, dyn_expected) {
            (None, _) => { pass.bind_groups[index as usize] = None; pass.bindings_dirty = true; Ok((dev_id, None)) }
            (Some(bg_id), Some((true, expected))) if expected == dyn_offsets.len() => {
                pass.bind_groups[index as usize] = Some((bg_id, dyn_offsets));
                pass.bindings_dirty = true;
                Ok((dev_id, None))
            }
            _ => { pass.valid = false; Ok((dev_id, Some("Invalid compute GPUBindGroup or dynamicOffsets".into()))) }
        }
    })?;
    if let Some(msg) = err { record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?; }
    Ok(JsValue::UNDEFINED)
}

fn cp_dispatch(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuComputePassEncoder))?;
    let x = cx.to_uint32(arg(args, 0))?;
    let y = if arg(args, 1).is_undefined() { 1 } else { cx.to_uint32(arg(args, 1))? };
    let z = if arg(args, 2).is_undefined() { 1 } else { cx.to_uint32(arg(args, 2))? };

    let (dev_id, err) = with_state(cx, |_, s| {
        cp_flush_bindings(s, pid);
        let (max_dim, max_dispatches) = s
            .compute_passes
            .get(&pid)
            .and_then(|p| s.devices.get(&p.device_id))
            .map_or((65_535, 4_096), |d| {
                (d.limits.max_compute_workgroups_per_dimension, d.raw_limits.max_dispatches_per_frame)
            });
        let Some(p) = s.compute_passes.get_mut(&pid) else { return Ok((0, None)); };
        let dev_id = p.device_id;
        if p.ended { return Ok((dev_id, Some("ComputePassEncoder already ended".to_string()))); }
        if x > max_dim || y > max_dim || z > max_dim {
            p.valid = false;
            return Ok((dev_id, Some(format!("dispatchWorkgroups ({x},{y},{z}) exceeds max {max_dim}"))));
        }
        if p.dispatch_count >= max_dispatches {
            p.valid = false;
            return Ok((dev_id, Some("max_dispatches_per_frame limit exceeded".into())));
        }
        p.dispatch_count += 1;
        p.commands.push(GpuComputePassCmd::DispatchWorkgroups { x, y, z });
        Ok((dev_id, None))
    })?;
    if let Some(msg) = err { record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?; }
    Ok(JsValue::UNDEFINED)
}

fn cp_dispatch_indirect(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pid = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuComputePassEncoder))?;
    let buf_id = with_state(cx, |vm, s| s.receiver_id(vm, arg(args, 0), HostClass::GpuBuffer))?;
    let offset = to_u64_enforced(cx, arg(args, 1), "indirectOffset")?;

    let (dev_id, err) = with_state(cx, |_, s| {
        cp_flush_bindings(s, pid);
        let binfo = s.buffers.get(&buf_id).map(|b| (b.backend_id, b.usage, b.size, b.destroyed));
        let Some(p) = s.compute_passes.get_mut(&pid) else { return Ok((0, None)); };
        let dev_id = p.device_id;
        if p.ended { return Ok((dev_id, Some("ComputePassEncoder already ended".to_string()))); }
        match binfo {
            Some((Some(bid), usage, bsize, false))
                if usage.contains(GpuBufferUsage::INDIRECT) && offset % 4 == 0 && offset.checked_add(12).is_some_and(|e| e <= bsize) =>
            {
                p.commands.push(GpuComputePassCmd::DispatchWorkgroupsIndirect { indirect_buffer: bid, indirect_offset: offset });
                Ok((dev_id, None))
            }
            _ => { p.valid = false; Ok((dev_id, Some("Invalid indirect dispatch buffer or offset".into()))) }
        }
    })?;
    if let Some(msg) = err { record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?; }
    Ok(JsValue::UNDEFINED)
}

fn cp_end(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let pid = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuComputePassEncoder))?;
    let (dev_id, err) = with_state(cx, |_, s| {
        let Some(pass) = s.compute_passes.get_mut(&pid) else { return Ok((0, None)); };
        let dev_id = pass.device_id;
        if pass.ended { return Ok((dev_id, Some("ComputePassEncoder.end() called twice".to_string()))); }
        pass.ended = true;
        let enc_id = pass.encoder_id;
        let valid = pass.valid;
        let commands = std::mem::take(&mut pass.commands);
        let label = if pass.label.is_empty() { None } else { Some(pass.label.clone()) };
        if let Some(enc) = s.command_encoders.get_mut(&enc_id) {
            if enc.state == EncoderState::Locked { enc.state = EncoderState::Open; }
            if valid {
                enc.commands.push(GpuCommand::ComputePass { commands, label });
            } else {
                enc.valid = false;
            }
        }
        Ok((dev_id, None))
    })?;
    if let Some(msg) = err { record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?; }
    Ok(JsValue::UNDEFINED)
}
