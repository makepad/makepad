//! WebGL 2 UBO bindings (with 256-byte offset alignment validation), sync objects, queries, and transform feedback.

use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue};
use makepad_web_types::{GpuCommand, GpuDeviceEvent, GpuError};

use crate::constants as gl;
use crate::scalar::{components, scalar_array};
use crate::shaders_uniforms::{shader_var_type_to_gl, with_linked_program};
use crate::state::{
    GlQuery, GlSync, IndexedBufferBinding, MAX_UBO_BINDINGS,
    UBO_OFFSET_ALIGNMENT,
};
use crate::{
    arg, make_res_obj, require_res_handle, with_bindings,
    update_ctx, with_active_ctx, ResKind,
};

// --- Uniform Buffer Objects (WebGL 2) ---

pub(crate) fn gl_get_uniform_block_index(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    let name = cx.to_string(arg(args, 1))?;
    with_linked_program(cx, this, prog_val, JsValue::number(gl::INVALID_INDEX as f64), |_, _, ctx, pid| {
        let idx = ctx
            .programs
            .get(&pid)
            .and_then(|p| p.reflection.uniform_blocks.iter().find(|b| b.name == name.as_ref()))
            .map(|b| b.index)
            .unwrap_or(gl::INVALID_INDEX);
        Ok(JsValue::number(idx as f64))
    })
}

pub(crate) fn gl_uniform_block_binding(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    let [block_index, binding_point] = components::<u32, 2>(cx, args, 1)?;
    with_linked_program(cx, this, prog_val, JsValue::UNDEFINED, |_, _, ctx, pid| {
        if binding_point as usize >= MAX_UBO_BINDINGS {
            return Err(gl::INVALID_VALUE);
        }
        if let Some(p) = ctx.programs.get_mut(&pid) {
            if !p.link_status { return Err(gl::INVALID_OPERATION); }
            if block_index as usize >= p.reflection.uniform_blocks.len() { return Err(gl::INVALID_VALUE); }
            p.ubo_bindings.insert(block_index, binding_point);
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_bind_indexed_buffer<const RANGE: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let index = cx.to_uint32(arg(args, 1))? as usize;
    let buf_val = arg(args, 2);
    let range = if RANGE {
        Some((cx.to_number(arg(args, 3))?, cx.to_number(arg(args, 4))?))
    } else {
        None
    };
    crate::with_binding(cx, this, ResKind::Buffer, buf_val, |ctx, handle| {
        if !matches!(target, gl::UNIFORM_BUFFER | gl::TRANSFORM_FEEDBACK_BUFFER) {
            return Err(gl::INVALID_ENUM);
        }
        let feedback = target == gl::TRANSFORM_FEEDBACK_BUFFER;
        if index >= MAX_UBO_BINDINGS || (feedback && index >= crate::resources::MAX_TF_BINDINGS) {
            return Err(gl::INVALID_VALUE);
        }
        if feedback && ctx.current_tf().program.is_some() {
            return Err(gl::INVALID_OPERATION);
        }
        let mut slot = IndexedBufferBinding { buffer: handle, ..Default::default() };
        if let Some(bid) = handle {
            // A null buffer clears the binding regardless of the supplied range.
            if let Some((offset, size)) = range {
                if !offset.is_finite() || !size.is_finite() || offset < 0.0 || size <= 0.0 {
                    return Err(gl::INVALID_VALUE);
                }
                let (offset, size) = (offset as u64, size as u64);
                if (feedback && (offset % 4 != 0 || size % 4 != 0))
                    || (!feedback && offset % UBO_OFFSET_ALIGNMENT != 0)
                {
                    return Err(gl::INVALID_VALUE);
                }
                slot.offset = offset;
                slot.size = Some(size);
            }
            ctx.bind_buffer_object(bid, target)?;
        }
        if feedback {
            ctx.transform_feedback_buffer = handle;
            ctx.set_tf_buffer(index, slot);
        } else {
            ctx.uniform_buffer = handle;
            ctx.indexed_uniform_buffers[index] = slot;
        }
        Ok(())
    })
}

pub(crate) fn gl_get_active_uniform_block<const NAME: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let block_idx = cx.to_uint32(arg(args, 1))? as usize;
    let parameter = if NAME { None } else { Some(cx.to_uint32(arg(args, 2))?) };
    with_linked_program(cx, this, arg(args, 0), JsValue::NULL, |vm, _, ctx, pid| {
        let Some(p) = ctx.programs.get(&pid) else { return Ok(JsValue::NULL); };
        if !p.link_status { return Err(gl::INVALID_OPERATION); }
        let b = p.reflection.uniform_blocks.get(block_idx).ok_or(gl::INVALID_VALUE)?;
        let Some(pname) = parameter else { return Ok(vm.new_string(&b.name)); };
        match pname {
            gl::UNIFORM_BLOCK_BINDING => {
                let bp = p.ubo_bindings.get(&(block_idx as u32)).copied().unwrap_or(0);
                Ok(JsValue::from_i32(bp as i32))
            }
            gl::UNIFORM_BLOCK_DATA_SIZE => Ok(JsValue::from_i32(b.byte_size as i32)),
            gl::UNIFORM_BLOCK_ACTIVE_UNIFORMS => Ok(JsValue::from_i32(b.active_uniform_indices.len() as i32)),
            gl::UNIFORM_BLOCK_ACTIVE_UNIFORM_INDICES => {
                Ok(scalar_array(vm, &b.active_uniform_indices))
            }
            gl::UNIFORM_BLOCK_REFERENCED_BY_VERTEX_SHADER => Ok(JsValue::from_bool(b.referenced_by_vertex)),
            gl::UNIFORM_BLOCK_REFERENCED_BY_FRAGMENT_SHADER => Ok(JsValue::from_bool(b.referenced_by_fragment)),
            _ => Err(gl::INVALID_ENUM),
        }
    })
}

pub(crate) fn gl_get_uniform_indices(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    let names_val = arg(args, 1);
    let len = cx.length_of(names_val)?;
    let mut names = Vec::with_capacity(len);
    for i in 0..len {
        let v = cx.get_index(names_val, i)?;
        names.push(cx.to_string(v)?);
    }
    with_linked_program(cx, this, prog_val, JsValue::NULL, |vm, _, ctx, pid| {
        let Some(p) = ctx.programs.get(&pid) else { return Ok(JsValue::NULL); };
        let elems: Vec<JsValue> = names
            .iter()
            .map(|name| {
                let name = name.as_ref();
                let idx = p
                    .reflection
                    .uniforms
                    .iter()
                    .position(|u| {
                        u.name == name || (u.size > 1 && u.name.strip_suffix("[0]").is_some_and(|base| base == name))
                    })
                    .map(|i| i as u32)
                    .unwrap_or(gl::INVALID_INDEX);
                JsValue::number(idx as f64)
            })
            .collect();
        Ok(JsValue::from_obj(vm.new_array(elems)))
    })
}

pub(crate) fn gl_get_active_uniforms(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    let indices_val = arg(args, 1);
    let pname = cx.to_uint32(arg(args, 2))?;
    let len = cx.length_of(indices_val)?;
    let mut indices = Vec::with_capacity(len);
    for i in 0..len {
        let v = cx.get_index(indices_val, i)?;
        indices.push(cx.to_uint32(v)? as usize);
    }
    with_linked_program(cx, this, prog_val, JsValue::NULL, |vm, _, ctx, pid| {
        let Some(p) = ctx.programs.get(&pid) else { return Ok(JsValue::NULL); };
        let mut out = Vec::with_capacity(indices.len());
        for idx in indices {
            let u = p.reflection.uniforms.get(idx).ok_or(gl::INVALID_VALUE)?;
            let v = match pname {
                gl::UNIFORM_TYPE => JsValue::from_i32(shader_var_type_to_gl(u.var_type) as i32),
                gl::UNIFORM_SIZE => JsValue::from_i32(u.size as i32),
                gl::UNIFORM_BLOCK_INDEX => JsValue::from_i32(u.block_index),
                gl::UNIFORM_OFFSET => JsValue::from_i32(u.byte_offset as i32),
                gl::UNIFORM_ARRAY_STRIDE => JsValue::from_i32(u.array_stride as i32),
                gl::UNIFORM_MATRIX_STRIDE => JsValue::from_i32(u.matrix_stride as i32),
                gl::UNIFORM_IS_ROW_MAJOR => JsValue::FALSE,
                _ => { return Err(gl::INVALID_ENUM); }
            };
            out.push(v);
        }
        Ok(JsValue::from_obj(vm.new_array(out)))
    })
}

pub(crate) fn gl_get_indexed_parameter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let index = cx.to_uint32(arg(args, 1))? as usize;
    with_active_ctx(cx, this, JsValue::NULL, |vm, ctx| {
        if crate::params_ext::draw_buffer_parameter(target) {
            if !ctx.enabled_extensions.contains("OES_draw_buffers_indexed") {
                return Err(gl::INVALID_ENUM);
            }
            if index >= ctx.draw_buffers.len().min(ctx.limits.max_color_attachments as usize) {
                return Err(gl::INVALID_VALUE);
            }
            return Ok(crate::params_ext::draw_buffer_value(vm, &ctx.draw_buffers[index], target));
        }
        if index >= MAX_UBO_BINDINGS { return Err(gl::INVALID_VALUE); }
        let ubo = ctx.indexed_uniform_buffers[index];
        let tf = ctx.current_tf().bindings.get(index);
        if matches!(target, gl::TRANSFORM_FEEDBACK_BUFFER_BINDING | gl::TRANSFORM_FEEDBACK_BUFFER_START | gl::TRANSFORM_FEEDBACK_BUFFER_SIZE) && tf.is_none() {
            return Err(gl::INVALID_VALUE);
        }
        let tf = tf.copied().unwrap_or_default();
        match target {
            gl::UNIFORM_BUFFER_BINDING => Ok(ctx.buffer_object(ubo.buffer)),
            gl::UNIFORM_BUFFER_START => Ok(JsValue::number(ubo.offset as f64)),
            gl::UNIFORM_BUFFER_SIZE => Ok(JsValue::number(ubo.size.unwrap_or(0) as f64)),
            gl::TRANSFORM_FEEDBACK_BUFFER_BINDING => Ok(ctx.buffer_object(tf.buffer)),
            gl::TRANSFORM_FEEDBACK_BUFFER_START => Ok(JsValue::number(tf.offset as f64)),
            gl::TRANSFORM_FEEDBACK_BUFFER_SIZE => Ok(JsValue::number(tf.size.unwrap_or(0) as f64)),
            _ => Err(gl::INVALID_ENUM),
        }
    })
}

// --- WebGL 2 Sync Objects ---

pub(crate) fn gl_fence_sync(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let [condition, flags] = components::<u32, 2>(cx, args, 0)?;
    with_bindings(cx, this, |vm, bindings, ctx| {
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        if condition != gl::SYNC_GPU_COMMANDS_COMPLETE {
            ctx.record_error(gl::INVALID_ENUM);
            return Ok(JsValue::NULL);
        }
        if flags != 0 {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::NULL);
        }
        ctx.flush_pending_pass();
        let fence_id = ctx.next_fence_id;
        ctx.next_fence_id += 1;
        let _ = ctx.device.submit(&[GpuCommand::SignalFence(fence_id)]);
        let id = ctx.reserve(ResKind::Sync);
        let created_turn = ctx.turn_id;
        ctx.syncs.insert(id, GlSync { fence_id, gpu_signaled: false, condition, flags, created_turn, deleted: false });
        let obj = make_res_obj(vm, bindings, ResKind::Sync, ctx.id, id);
        Ok(JsValue::from_obj(obj))
    })
}

pub(crate) fn gl_is_sync(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    crate::is_resource(cx, this, args, ResKind::Sync, |ctx, id| {
        ctx.syncs.get(&id).is_some_and(|s| !s.deleted)
    })
}

pub(crate) fn gl_delete_sync(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    crate::delete_resource(cx, this, args, ResKind::Sync, |ctx, id| {
        if let Some(s) = ctx.syncs.get_mut(&id) {
            s.deleted = true;
        }
    })
}

pub(crate) fn poll_sync_completions(ctx: &mut crate::state::WebGlContext) {
    let mut completed = 0;
    for ev in ctx.device.poll() {
        match ev {
            GpuDeviceEvent::SubmissionComplete { fence_id } => completed = completed.max(fence_id),
            GpuDeviceEvent::DeviceLost { reason } => ctx.record_gpu_error(GpuError::ContextLost(reason)),
            GpuDeviceEvent::ValidationError(msg) => ctx.record_gpu_error(GpuError::Validation(msg)),
            GpuDeviceEvent::OutOfMemoryError(msg) => ctx.record_gpu_error(GpuError::OutOfMemory(msg)),
        }
    }
    if completed == 0 { return; }
    for s in ctx.syncs.values_mut() {
        if s.fence_id <= completed { s.gpu_signaled = true; }
    }
}

fn is_sync_signaled(s: &GlSync, turn_id: u64) -> bool {
    s.gpu_signaled && turn_id > s.created_turn
}

pub(crate) fn gl_client_wait_sync(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    let flags = cx.to_uint32(arg(args, 1))?;
    let timeout = cx.to_number(arg(args, 2))?;
    with_bindings(cx, this, |vm, bindings, ctx| {
        let (c, id) = require_res_handle(vm, bindings, ResKind::Sync, val)?;
        if ctx.is_lost() { return Ok(JsValue::from_i32(gl::WAIT_FAILED as i32)); }
        if timeout != 0.0 { // longer than MAX_CLIENT_WAIT_TIMEOUT_WEBGL
            ctx.record_error(gl::INVALID_OPERATION);
            return Ok(JsValue::from_i32(gl::WAIT_FAILED as i32));
        }
        if c != ctx.id {
            ctx.record_error(gl::INVALID_OPERATION);
            return Ok(JsValue::from_i32(gl::WAIT_FAILED as i32));
        }
        if (flags & !gl::SYNC_FLUSH_COMMANDS_BIT) != 0 {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::from_i32(gl::WAIT_FAILED as i32));
        }
        if !ctx.syncs.get(&id).is_some_and(|s| !s.deleted) {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::from_i32(gl::WAIT_FAILED as i32));
        }
        let turn = ctx.turn_id;
        if is_sync_signaled(&ctx.syncs[&id], turn) {
            return Ok(JsValue::from_i32(gl::ALREADY_SIGNALED as i32));
        }
        if (flags & gl::SYNC_FLUSH_COMMANDS_BIT) != 0 {
            ctx.flush_pending_pass();
        }
        poll_sync_completions(ctx);
        let signaled = is_sync_signaled(&ctx.syncs[&id], ctx.turn_id);
        Ok(JsValue::from_i32(if signaled {
            gl::CONDITION_SATISFIED as i32
        } else {
            gl::TIMEOUT_EXPIRED as i32
        }))
    })
}

pub(crate) fn gl_wait_sync(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    let flags = cx.to_uint32(arg(args, 1))?;
    with_bindings(cx, this, |vm, bindings, ctx| {
        let (c, id) = require_res_handle(vm, bindings, ResKind::Sync, val)?;
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if c != ctx.id {
            ctx.record_error(gl::INVALID_OPERATION);
        } else if flags != 0 || !ctx.syncs.get(&id).is_some_and(|s| !s.deleted) {
            ctx.record_error(gl::INVALID_VALUE);
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_get_sync_parameter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    let pname = cx.to_uint32(arg(args, 1))?;
    with_bindings(cx, this, |vm, bindings, ctx| {
        let (c, id) = require_res_handle(vm, bindings, ResKind::Sync, val)?;
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        if c != ctx.id { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::NULL); }
        poll_sync_completions(ctx);
        let turn = ctx.turn_id;
        let Some(s) = ctx.syncs.get(&id).filter(|s| !s.deleted) else {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::NULL);
        };
        let out = match pname {
            gl::OBJECT_TYPE => gl::SYNC_FENCE,
            gl::SYNC_CONDITION => s.condition,
            gl::SYNC_FLAGS => s.flags,
            gl::SYNC_STATUS => if is_sync_signaled(s, turn) { gl::SIGNALED } else { gl::UNSIGNALED },
            _ => { ctx.record_error(gl::INVALID_ENUM); return Ok(JsValue::NULL); }
        };
        Ok(JsValue::from_i32(out as i32))
    })
}

// --- WebGL 2 Queries (occlusion & TF only, NEVER timer queries!) & TransformFeedback ---

fn is_query_target(target: u32) -> bool {
    matches!(target, gl::ANY_SAMPLES_PASSED | gl::ANY_SAMPLES_PASSED_CONSERVATIVE | gl::TRANSFORM_FEEDBACK_PRIMITIVES_WRITTEN)
}

fn is_occlusion_target(target: u32) -> bool {
    matches!(target, gl::ANY_SAMPLES_PASSED | gl::ANY_SAMPLES_PASSED_CONSERVATIVE)
}

pub(crate) fn gl_create_query(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    crate::create_resource(cx, this, ResKind::Query, |ctx, id, obj| {
        ctx.queries.insert(id, GlQuery {
            target: None,
            active: false,
            deleted: false,
            ended_turn: None,
            occ_slots: Vec::new(),
            result: None,
            js_obj: Some(obj),
        });
    })
}

pub(crate) fn gl_delete_query(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    crate::delete_resource(cx, this, args, ResKind::Query, |ctx, id| {
        ctx.end_pending_occ_query(Some(id));
        if let Some(q) = ctx.queries.get_mut(&id) {
            q.deleted = true;
            q.active = false;
            q.js_obj = None;
            q.occ_slots.clear();
            if let Some(t) = q.target {
                if ctx.active_queries.get(&t) == Some(&id) { ctx.active_queries.remove(&t); }
            }
        }
        ctx.gc_retired_occ_bufs();
    })
}

pub(crate) fn gl_is_query(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    crate::is_resource(cx, this, args, ResKind::Query, |ctx, id| {
        ctx.queries.get(&id).is_some_and(|q| !q.deleted && q.target.is_some())
    })
}

pub(crate) fn gl_begin_query(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let val = arg(args, 1);
    with_bindings(cx, this, |vm, bindings, ctx| {
        let (c, id) = require_res_handle(vm, bindings, ResKind::Query, val)?;
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if !is_query_target(target) {
            ctx.record_error(gl::INVALID_ENUM);
            return Ok(JsValue::UNDEFINED);
        }
        if c != ctx.id {
            ctx.record_error(gl::INVALID_OPERATION);
            return Ok(JsValue::UNDEFINED);
        }
        let target_busy = ctx.active_queries.contains_key(&target)
            || (is_occlusion_target(target)
                && (ctx.active_queries.contains_key(&gl::ANY_SAMPLES_PASSED)
                    || ctx.active_queries.contains_key(&gl::ANY_SAMPLES_PASSED_CONSERVATIVE)));
        let valid = ctx.queries.get(&id).is_some_and(|q| !q.deleted && !q.active && q.target.is_none_or(|t| t == target));
        if target_busy || !valid {
            ctx.record_error(gl::INVALID_OPERATION);
            return Ok(JsValue::UNDEFINED);
        }
        if let Some(q) = ctx.queries.get_mut(&id) {
            q.target = Some(target);
            q.active = true;
            q.ended_turn = None;
            q.occ_slots.clear();
            q.result = None;
            ctx.active_queries.insert(target, id);
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_end_query(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    update_ctx(cx, this, |ctx| {
        if !is_query_target(target) {
            return ctx.record_error(gl::INVALID_ENUM);
        }
        let Some(id) = ctx.active_queries.remove(&target) else {
            return ctx.record_error(gl::INVALID_OPERATION);
        };
        ctx.end_pending_occ_query(Some(id));
        let turn = ctx.turn_id;
        if let Some(q) = ctx.queries.get_mut(&id) {
            q.active = false;
            q.ended_turn = Some(turn);
        }
    })
}

pub(crate) fn gl_get_query(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let [target, pname] = components::<u32, 2>(cx, args, 0)?;
    with_active_ctx(cx, this, JsValue::NULL, |_, ctx| {
        if !is_query_target(target) || pname != gl::CURRENT_QUERY {
            return Err(gl::INVALID_ENUM);
        }
        let obj = ctx.active_queries.get(&target)
            .and_then(|id| ctx.queries.get(id))
            .filter(|q| !q.deleted)
            .and_then(|q| q.js_obj);
        Ok(obj.map_or(JsValue::NULL, JsValue::from_obj))
    })
}

pub(crate) fn gl_get_internalformat_parameter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let [target, internalformat, pname] = components::<u32, 3>(cx, args, 0)?;
    with_active_ctx(cx, this, JsValue::NULL, |vm, ctx| {
        let fmt = crate::fbo_rbo::renderbuffer_format(ctx, internalformat);
        if target != gl::RENDERBUFFER || pname != gl::SAMPLES || fmt.is_none() || internalformat == gl::DEPTH_STENCIL {
            return Err(gl::INVALID_ENUM);
        }
        let integer = fmt.is_some_and(|f| crate::read_pixels::read_class(f, internalformat).is_integer());
        Ok(scalar_array(vm, if integer { &[] } else { crate::fbo_rbo::RENDERBUFFER_SAMPLE_COUNTS }))
    })
}

pub(crate) fn gl_get_query_parameter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    let pname = cx.to_uint32(arg(args, 1))?;
    crate::with_resource(cx, this, ResKind::Query, val, JsValue::NULL, |_, _, ctx, id| {
        let Some((active, deleted, ended_turn, cached)) =
            ctx.queries.get(&id).map(|q| (q.active, q.deleted, q.ended_turn, q.result))
        else {
            return Err(gl::INVALID_OPERATION);
        };
        if deleted || active {
            return Err(gl::INVALID_OPERATION);
        }
        if !matches!(pname, gl::QUERY_RESULT | gl::QUERY_RESULT_AVAILABLE) {
            return Err(gl::INVALID_ENUM);
        }
        let ready = ended_turn.is_some_and(|t| ctx.turn_id > t);
        if pname == gl::QUERY_RESULT_AVAILABLE {
            return Ok(JsValue::from_bool(ready));
        }
        if !ready {
            return Ok(JsValue::from_i32(0));
        }
        let val = if let Some(v) = cached {
            v
        } else {
            let slots = ctx.queries.get(&id).map_or_else(Vec::new, |q| q.occ_slots.clone());
            let mut hit = false;
            if !slots.is_empty() {
                ctx.flush_pending_pass();
                for (buf, slot) in slots {
                    if let Ok(bytes) = ctx.device.read_buffer(buf, u64::from(slot) * 8, 8) {
                        if bytes.len() >= 8 && u64::from_le_bytes(bytes[..8].try_into().unwrap()) > 0 {
                            hit = true;
                            break;
                        }
                    }
                }
            }
            let v = u32::from(hit);
            if let Some(q) = ctx.queries.get_mut(&id) {
                q.result = Some(v);
                q.occ_slots.clear();
            }
            ctx.gc_retired_occ_bufs();
            v
        };
        Ok(JsValue::from_i32(val as i32))
    })
}
