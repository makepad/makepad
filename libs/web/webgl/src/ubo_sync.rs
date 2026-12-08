//! WebGL 2 UBO bindings (with 256-byte offset alignment validation), sync objects, queries, and transform feedback.

use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue};
use makepad_web_types::{GpuCommand, GpuDeviceEvent};

use crate::constants as gl;
use crate::shaders_uniforms::shader_var_type_to_gl;
use crate::state::{
    GlQuery, GlSync, GlTransformFeedback, IndexedBufferBinding, MAX_UBO_BINDINGS,
    UBO_OFFSET_ALIGNMENT,
};
use crate::{
    arg, extract_res_handle, make_res_obj, make_uint32_array, with_ctx_and_state, with_ctx_mut,
    ResKind,
};

// --- Uniform Buffer Objects (WebGL 2) ---

pub(crate) fn gl_get_uniform_block_index(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    let name = cx.to_string(arg(args, 1))?.to_string();
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let p_h = extract_res_handle(vm, state, ResKind::Program, prog_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::number(gl::INVALID_INDEX as f64)); }
        let Some((pc, pid)) = p_h else {
            ctx.record_error(gl::INVALID_OPERATION);
            return Ok(JsValue::number(gl::INVALID_INDEX as f64));
        };
        if pc != ctx_id {
            ctx.record_error(gl::INVALID_OPERATION);
            return Ok(JsValue::number(gl::INVALID_INDEX as f64));
        }
        let idx = ctx
            .programs
            .get(&pid)
            .and_then(|p| p.reflection.uniform_blocks.iter().find(|b| b.name == name))
            .map(|b| b.index)
            .unwrap_or(gl::INVALID_INDEX);
        Ok(JsValue::number(idx as f64))
    })
}

pub(crate) fn gl_uniform_block_binding(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    let block_index = cx.to_uint32(arg(args, 1))?;
    let binding_point = cx.to_uint32(arg(args, 2))?;
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let p_h = extract_res_handle(vm, state, ResKind::Program, prog_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        let Some((pc, pid)) = p_h else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); };
        if pc != ctx_id { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
        if binding_point as usize >= MAX_UBO_BINDINGS {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::UNDEFINED);
        }
        if let Some(p) = ctx.programs.get_mut(&pid) {
            if (block_index as usize) >= p.reflection.uniform_blocks.len() {
                ctx.record_error(gl::INVALID_VALUE);
            } else {
                p.ubo_bindings.insert(block_index, binding_point);
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_bind_buffer_base(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let index = cx.to_uint32(arg(args, 1))? as usize;
    let buf_val = arg(args, 2);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = if buf_val.is_nullish() {
            None
        } else {
            match extract_res_handle(vm, state, ResKind::Buffer, buf_val) {
                Some((c, id)) if c == ctx_id => Some(id),
                _ => {
                    state.ctx_mut(ctx_id).unwrap().record_error(gl::INVALID_OPERATION);
                    return Ok(JsValue::UNDEFINED);
                }
            }
        };
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if index >= MAX_UBO_BINDINGS {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::UNDEFINED);
        }
        let slot = IndexedBufferBinding { buffer: handle, offset: 0, size: None };
        match target {
            gl::UNIFORM_BUFFER => {
                ctx.uniform_buffer = handle;
                ctx.indexed_uniform_buffers[index] = slot;
            }
            gl::TRANSFORM_FEEDBACK_BUFFER => {
                ctx.transform_feedback_buffer = handle;
                ctx.indexed_tf_buffers[index] = slot;
            }
            _ => ctx.record_error(gl::INVALID_ENUM),
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_bind_buffer_range(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let index = cx.to_uint32(arg(args, 1))? as usize;
    let buf_val = arg(args, 2);
    let offset_f = cx.to_number(arg(args, 3))?;
    let size_f = cx.to_number(arg(args, 4))?;
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = if buf_val.is_nullish() {
            None
        } else {
            match extract_res_handle(vm, state, ResKind::Buffer, buf_val) {
                Some((c, id)) if c == ctx_id => Some(id),
                _ => {
                    state.ctx_mut(ctx_id).unwrap().record_error(gl::INVALID_OPERATION);
                    return Ok(JsValue::UNDEFINED);
                }
            }
        };
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if !matches!(target, gl::UNIFORM_BUFFER | gl::TRANSFORM_FEEDBACK_BUFFER) {
            ctx.record_error(gl::INVALID_ENUM);
            return Ok(JsValue::UNDEFINED);
        }
        if index >= MAX_UBO_BINDINGS {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::UNDEFINED);
        }
        if let Some(bid) = handle {
            if !offset_f.is_finite() || !size_f.is_finite() || offset_f < 0.0 || size_f <= 0.0 {
                ctx.record_error(gl::INVALID_VALUE);
                return Ok(JsValue::UNDEFINED);
            }
            let offset = offset_f as u64;
            let size = size_f as u64;
            if target == gl::UNIFORM_BUFFER && (offset % UBO_OFFSET_ALIGNMENT) != 0 {
                ctx.record_error(gl::INVALID_VALUE);
                return Ok(JsValue::UNDEFINED);
            }
            if target == gl::TRANSFORM_FEEDBACK_BUFFER && ((offset % 4) != 0 || (size % 4) != 0) {
                ctx.record_error(gl::INVALID_VALUE);
                return Ok(JsValue::UNDEFINED);
            }
            let slot = IndexedBufferBinding { buffer: Some(bid), offset, size: Some(size) };
            if target == gl::UNIFORM_BUFFER {
                ctx.uniform_buffer = Some(bid);
                ctx.indexed_uniform_buffers[index] = slot;
            } else {
                ctx.transform_feedback_buffer = Some(bid);
                ctx.indexed_tf_buffers[index] = slot;
            }
        } else {
            let slot = IndexedBufferBinding::default();
            if target == gl::UNIFORM_BUFFER {
                ctx.uniform_buffer = None;
                ctx.indexed_uniform_buffers[index] = slot;
            } else {
                ctx.transform_feedback_buffer = None;
                ctx.indexed_tf_buffers[index] = slot;
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_get_active_uniform_block_parameter(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    let block_idx = cx.to_uint32(arg(args, 1))? as usize;
    let pname = cx.to_uint32(arg(args, 2))?;
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let p_h = extract_res_handle(vm, state, ResKind::Program, prog_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let Some((pc, pid)) = p_h else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL); };
        if pc != ctx_id { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL); }
        let Some(p) = ctx.programs.get(&pid) else { return Ok(JsValue::NULL); };
        let Some(b) = p.reflection.uniform_blocks.get(block_idx) else {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::NULL);
        };
        match pname {
            gl::UNIFORM_BLOCK_BINDING => {
                let bp = p.ubo_bindings.get(&(block_idx as u32)).copied().unwrap_or(0);
                Ok(JsValue::from_i32(bp as i32))
            }
            gl::UNIFORM_BLOCK_DATA_SIZE => Ok(JsValue::from_i32(b.byte_size as i32)),
            gl::UNIFORM_BLOCK_ACTIVE_UNIFORMS => Ok(JsValue::from_i32(b.active_uniform_indices.len() as i32)),
            gl::UNIFORM_BLOCK_ACTIVE_UNIFORM_INDICES => {
                Ok(JsValue::from_obj(make_uint32_array(vm, &b.active_uniform_indices)))
            }
            gl::UNIFORM_BLOCK_REFERENCED_BY_VERTEX_SHADER => Ok(JsValue::from_bool(b.referenced_by_vertex)),
            gl::UNIFORM_BLOCK_REFERENCED_BY_FRAGMENT_SHADER => Ok(JsValue::from_bool(b.referenced_by_fragment)),
            _ => { ctx.record_error(gl::INVALID_ENUM); Ok(JsValue::NULL) }
        }
    })
}

pub(crate) fn gl_get_active_uniform_block_name(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    let block_idx = cx.to_uint32(arg(args, 1))? as usize;
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let p_h = extract_res_handle(vm, state, ResKind::Program, prog_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let Some((pc, pid)) = p_h else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL); };
        if pc != ctx_id { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL); }
        let name = ctx
            .programs
            .get(&pid)
            .and_then(|p| p.reflection.uniform_blocks.get(block_idx))
            .map(|b| b.name.clone());
        match name {
            Some(n) => Ok(vm.new_string(&n)),
            None => { ctx.record_error(gl::INVALID_VALUE); Ok(JsValue::NULL) }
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
        names.push(cx.to_string(v)?.to_string());
    }
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let p_h = extract_res_handle(vm, state, ResKind::Program, prog_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let Some((pc, pid)) = p_h else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL); };
        if pc != ctx_id { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL); }
        let Some(p) = ctx.programs.get(&pid) else { return Ok(JsValue::NULL); };
        let elems: Vec<JsValue> = names
            .iter()
            .map(|n| {
                let idx = p
                    .reflection
                    .uniforms
                    .iter()
                    .position(|u| u.name == *n)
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
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let p_h = extract_res_handle(vm, state, ResKind::Program, prog_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let Some((pc, pid)) = p_h else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL); };
        if pc != ctx_id { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL); }
        let Some(p) = ctx.programs.get(&pid) else { return Ok(JsValue::NULL); };
        let mut out = Vec::with_capacity(indices.len());
        for idx in indices {
            let Some(u) = p.reflection.uniforms.get(idx) else {
                ctx.record_error(gl::INVALID_VALUE);
                return Ok(JsValue::NULL);
            };
            let v = match pname {
                gl::UNIFORM_TYPE => JsValue::from_i32(shader_var_type_to_gl(u.var_type) as i32),
                gl::UNIFORM_SIZE => JsValue::from_i32(u.size as i32),
                gl::UNIFORM_BLOCK_INDEX => JsValue::from_i32(u.block_index),
                gl::UNIFORM_OFFSET => JsValue::from_i32(u.byte_offset as i32),
                gl::UNIFORM_ARRAY_STRIDE => JsValue::from_i32(u.array_stride as i32),
                gl::UNIFORM_MATRIX_STRIDE => JsValue::from_i32(u.matrix_stride as i32),
                gl::UNIFORM_IS_ROW_MAJOR => JsValue::FALSE,
                _ => { ctx.record_error(gl::INVALID_ENUM); return Ok(JsValue::NULL); }
            };
            out.push(v);
        }
        Ok(JsValue::from_obj(vm.new_array(out)))
    })
}

pub(crate) fn gl_get_indexed_parameter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let index = cx.to_uint32(arg(args, 1))? as usize;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        if index >= MAX_UBO_BINDINGS { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::NULL); }
        let ubo = ctx.indexed_uniform_buffers[index];
        match target {
            gl::UNIFORM_BUFFER_BINDING => Ok(ubo
                .buffer
                .and_then(|id| ctx.buffers.get(&id))
                .and_then(|b| b.js_obj)
                .map_or(JsValue::NULL, JsValue::from_obj)),
            gl::UNIFORM_BUFFER_START => Ok(JsValue::number(ubo.offset as f64)),
            gl::UNIFORM_BUFFER_SIZE => Ok(JsValue::number(ubo.size.unwrap_or(0) as f64)),
            gl::TRANSFORM_FEEDBACK_BUFFER_BINDING => Ok(ctx.indexed_tf_buffers[index]
                .buffer
                .and_then(|id| ctx.buffers.get(&id))
                .and_then(|b| b.js_obj)
                .map_or(JsValue::NULL, JsValue::from_obj)),
            _ => { ctx.record_error(gl::INVALID_ENUM); Ok(JsValue::NULL) }
        }
    })
}

// --- WebGL 2 Sync Objects ---

pub(crate) fn gl_fence_sync(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let condition = cx.to_uint32(arg(args, 0))?;
    let flags = cx.to_uint32(arg(args, 1))?;
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let ctx = state.ctx_mut(ctx_id).unwrap();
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
        let id = ctx.alloc_res_id();
        ctx.syncs.insert(id, GlSync { fence_id, signaled: false, condition, flags, deleted: false });
        let obj = make_res_obj(vm, state, ResKind::Sync, ctx_id, id);
        Ok(JsValue::from_obj(obj))
    })
}

pub(crate) fn gl_is_sync(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Sync, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::FALSE); }
        let ok = handle
            .filter(|(c, _)| *c == ctx_id)
            .and_then(|(_, id)| ctx.syncs.get(&id))
            .is_some_and(|s| !s.deleted);
        Ok(JsValue::from_bool(ok))
    })
}

pub(crate) fn gl_delete_sync(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Sync, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if let Some((c, id)) = handle {
            if c == ctx_id {
                if let Some(s) = ctx.syncs.get_mut(&id) { s.deleted = true; }
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn poll_sync_completions(ctx: &mut crate::state::WebGlContext) {
    let events = ctx.device.poll();
    for ev in events {
        if let GpuDeviceEvent::SubmissionComplete { fence_id } = ev {
            for s in ctx.syncs.values_mut() {
                if s.fence_id <= fence_id {
                    s.signaled = true;
                }
            }
        }
    }
}

pub(crate) fn gl_client_wait_sync(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    let flags = cx.to_uint32(arg(args, 1))?;
    let _timeout = cx.to_number(arg(args, 2))?;
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Sync, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::from_i32(gl::WAIT_FAILED as i32)); }
        if (flags & !gl::SYNC_FLUSH_COMMANDS_BIT) != 0 {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::from_i32(gl::WAIT_FAILED as i32));
        }
        let Some((c, id)) = handle else {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::from_i32(gl::WAIT_FAILED as i32));
        };
        if c != ctx_id || !ctx.syncs.get(&id).is_some_and(|s| !s.deleted) {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::from_i32(gl::WAIT_FAILED as i32));
        }
        let already = ctx.syncs[&id].signaled;
        if already {
            return Ok(JsValue::from_i32(gl::ALREADY_SIGNALED as i32));
        }
        if (flags & gl::SYNC_FLUSH_COMMANDS_BIT) != 0 {
            ctx.flush_pending_pass();
        }
        poll_sync_completions(ctx);
        let signaled = ctx.syncs[&id].signaled;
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
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Sync, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if flags != 0 || handle.is_none_or(|(c, id)| c != ctx_id || !ctx.syncs.get(&id).is_some_and(|s| !s.deleted)) {
            ctx.record_error(gl::INVALID_VALUE);
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_get_sync_parameter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    let pname = cx.to_uint32(arg(args, 1))?;
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Sync, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let Some((c, id)) = handle else { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::NULL); };
        if c != ctx_id { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::NULL); }
        poll_sync_completions(ctx);
        let Some(s) = ctx.syncs.get(&id).filter(|s| !s.deleted) else {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::NULL);
        };
        let out = match pname {
            gl::OBJECT_TYPE => gl::SYNC_FENCE,
            gl::SYNC_CONDITION => s.condition,
            gl::SYNC_FLAGS => s.flags,
            gl::SYNC_STATUS => if s.signaled { gl::SIGNALED } else { gl::UNSIGNALED },
            _ => { ctx.record_error(gl::INVALID_ENUM); return Ok(JsValue::NULL); }
        };
        Ok(JsValue::from_i32(out as i32))
    })
}

// --- WebGL 2 Queries (occlusion & TF only, NEVER timer queries!) & TransformFeedback ---

pub(crate) fn gl_create_query(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let id = ctx.alloc_res_id();
        ctx.queries.insert(id, GlQuery { target: None, active: false, deleted: false });
        Ok(JsValue::from_obj(make_res_obj(vm, state, ResKind::Query, ctx_id, id)))
    })
}

pub(crate) fn gl_delete_query(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Query, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if !ctx.is_lost() {
            if let Some((c, id)) = handle {
                if c == ctx_id { if let Some(q) = ctx.queries.get_mut(&id) { q.deleted = true; } }
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_is_query(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Query, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::FALSE); }
        let ok = handle.filter(|(c, _)| *c == ctx_id).and_then(|(_, id)| ctx.queries.get(&id)).is_some_and(|q| !q.deleted);
        Ok(JsValue::from_bool(ok))
    })
}

pub(crate) fn gl_begin_query(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let val = arg(args, 1);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Query, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if !matches!(target, gl::ANY_SAMPLES_PASSED | gl::ANY_SAMPLES_PASSED_CONSERVATIVE | gl::TRANSFORM_FEEDBACK_PRIMITIVES_WRITTEN) {
            ctx.record_error(gl::INVALID_ENUM);
            return Ok(JsValue::UNDEFINED);
        }
        if let Some((c, id)) = handle.filter(|(c, _)| *c == ctx_id) {
            let _ = c;
            if let Some(q) = ctx.queries.get_mut(&id) {
                q.target = Some(target);
                q.active = true;
                ctx.active_queries.insert(target, id);
            }
        } else {
            ctx.record_error(gl::INVALID_OPERATION);
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_end_query(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if !ctx.is_lost() {
            if let Some(id) = ctx.active_queries.remove(&target) {
                if let Some(q) = ctx.queries.get_mut(&id) { q.active = false; }
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_get_query(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let pname = cx.to_uint32(arg(args, 1))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        if !matches!(target, gl::ANY_SAMPLES_PASSED | gl::ANY_SAMPLES_PASSED_CONSERVATIVE | gl::TRANSFORM_FEEDBACK_PRIMITIVES_WRITTEN) {
            ctx.record_error(gl::INVALID_ENUM);
            return Ok(JsValue::NULL);
        }
        if pname != gl::CURRENT_QUERY {
            ctx.record_error(gl::INVALID_ENUM);
        }
        Ok(JsValue::NULL)
    })
}

pub(crate) fn gl_get_internalformat_parameter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let _internalformat = cx.to_uint32(arg(args, 1))?;
    let pname = cx.to_uint32(arg(args, 2))?;
    with_ctx_mut(cx, this, |vm, ctx| {
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        if target != gl::RENDERBUFFER || pname != gl::SAMPLES {
            ctx.record_error(gl::INVALID_ENUM);
            return Ok(JsValue::NULL);
        }
        Ok(JsValue::from_obj(crate::make_int32_array(vm, &[4, 2, 1])))
    })
}

pub(crate) fn gl_get_query_parameter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    let pname = cx.to_uint32(arg(args, 1))?;
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Query, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() || handle.is_none() { return Ok(JsValue::NULL); }
        match pname {
            gl::QUERY_RESULT_AVAILABLE => Ok(JsValue::TRUE),
            gl::QUERY_RESULT => Ok(JsValue::from_i32(0)),
            _ => { ctx.record_error(gl::INVALID_ENUM); Ok(JsValue::NULL) }
        }
    })
}

pub(crate) fn gl_create_transform_feedback(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let id = ctx.alloc_res_id();
        ctx.transform_feedbacks.insert(id, GlTransformFeedback { active: false, paused: false, deleted: false });
        Ok(JsValue::from_obj(make_res_obj(vm, state, ResKind::TransformFeedback, ctx_id, id)))
    })
}

pub(crate) fn gl_delete_transform_feedback(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::TransformFeedback, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if !ctx.is_lost() {
            if let Some((c, id)) = handle {
                if c == ctx_id {
                    if let Some(tf) = ctx.transform_feedbacks.get_mut(&id) { tf.deleted = true; }
                    if ctx.bound_transform_feedback == Some(id) { ctx.bound_transform_feedback = None; }
                }
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_is_transform_feedback(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::TransformFeedback, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::FALSE); }
        let ok = handle.filter(|(c, _)| *c == ctx_id).and_then(|(_, id)| ctx.transform_feedbacks.get(&id)).is_some_and(|t| !t.deleted);
        Ok(JsValue::from_bool(ok))
    })
}

pub(crate) fn gl_bind_transform_feedback(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let val = arg(args, 1);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = if val.is_nullish() { None } else { extract_res_handle(vm, state, ResKind::TransformFeedback, val).filter(|(c, _)| *c == ctx_id).map(|(_, id)| id) };
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if target != gl::TRANSFORM_FEEDBACK { ctx.record_error(gl::INVALID_ENUM); return Ok(JsValue::UNDEFINED); }
        ctx.bound_transform_feedback = handle;
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_transform_feedback_varyings(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    let varyings_val = arg(args, 1);
    let mode = cx.to_uint32(arg(args, 2))?;
    let len = cx.length_of(varyings_val)?;
    let mut names = Vec::with_capacity(len);
    for i in 0..len {
        let v = cx.get_index(varyings_val, i)?;
        names.push(cx.to_string(v)?.to_string());
    }
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let p_h = extract_res_handle(vm, state, ResKind::Program, prog_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if let Some((c, pid)) = p_h.filter(|(c, _)| *c == ctx_id) {
            let _ = c;
            if let Some(p) = ctx.programs.get_mut(&pid) {
                p.transform_feedback_varyings = names;
                p.transform_feedback_mode = mode;
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_begin_transform_feedback(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_mut(cx, this, |_, ctx| {
        if let Some(tf) = ctx.bound_transform_feedback.and_then(|id| ctx.transform_feedbacks.get_mut(&id)) {
            tf.active = true;
            tf.paused = false;
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_end_transform_feedback(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_mut(cx, this, |_, ctx| {
        if let Some(tf) = ctx.bound_transform_feedback.and_then(|id| ctx.transform_feedbacks.get_mut(&id)) {
            tf.active = false;
            tf.paused = false;
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_pause_transform_feedback(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_mut(cx, this, |_, ctx| {
        if let Some(tf) = ctx.bound_transform_feedback.and_then(|id| ctx.transform_feedbacks.get_mut(&id)) {
            if tf.active { tf.paused = true; }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_resume_transform_feedback(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_mut(cx, this, |_, ctx| {
        if let Some(tf) = ctx.bound_transform_feedback.and_then(|id| ctx.transform_feedbacks.get_mut(&id)) {
            if tf.active && tf.paused { tf.paused = false; }
        }
        Ok(JsValue::UNDEFINED)
    })
}
