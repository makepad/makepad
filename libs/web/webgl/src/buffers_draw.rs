//! WebGL buffers (zero-copy TypedArray uploads), clears, draws, flush/finish, and readPixels.

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjectKind};
use makepad_web_types::{GpuBufferDesc, GpuBufferUsage, ReadbackTarget};

use crate::constants as gl;
use crate::state::GlBuffer;
use crate::{
    arg, extract_res_handle, make_res_obj, throw_security_error, with_ctx_and_state, with_ctx_mut,
    ResKind,
};

/// Zero-copy slice into an `ArrayBuffer`, `TypedArray`, or `DataView`, applying WebGL2
/// element-based `srcOffset` and `length` (`length == 0` reads through end of view).
pub(crate) fn slice_array_buffer_source(
    vm: &Vm,
    val: JsValue,
    src_offset_elems: usize,
    length_elems: usize,
) -> Result<&[u8], u32> {
    let Some(bytes) = vm.as_bytes_view(val) else { return Err(gl::INVALID_VALUE); };
    let elem_size = match val.as_obj().map(|o| &vm.heap.obj(o).kind) {
        Some(ObjectKind::TypedArray { kind, .. }) => kind.elem_size(),
        _ => 1,
    };
    let start = src_offset_elems.checked_mul(elem_size).ok_or(gl::INVALID_VALUE)?;
    if start > bytes.len() { return Err(gl::INVALID_VALUE); }
    let end = if length_elems == 0 {
        bytes.len()
    } else {
        start.checked_add(length_elems.checked_mul(elem_size).ok_or(gl::INVALID_VALUE)?).ok_or(gl::INVALID_VALUE)?
    };
    if end > bytes.len() { return Err(gl::INVALID_VALUE); }
    Ok(&bytes[start..end])
}

/// Write `src` bytes into a JS `TypedArray` or `DataView` at element offset `dst_offset_elems`.
pub(crate) fn write_into_array_buffer_view(
    vm: &mut Vm,
    dst: JsValue,
    dst_offset_elems: usize,
    src: &[u8],
) -> Result<(), u32> {
    let Some(obj) = dst.as_obj() else { return Err(gl::INVALID_VALUE); };
    let (buffer_obj, base_off, view_len, elem_size) = match &vm.heap.obj(obj).kind {
        ObjectKind::TypedArray { kind, buffer, byte_offset, len } => {
            (*buffer, *byte_offset, len.saturating_mul(kind.elem_size()), kind.elem_size())
        }
        ObjectKind::DataView { buffer, byte_offset, byte_len } => (*buffer, *byte_offset, *byte_len, 1),
        ObjectKind::ArrayBuffer { data, detached: false } => {
            let end = dst_offset_elems.checked_add(src.len()).ok_or(gl::INVALID_VALUE)?;
            if end > data.len() { return Err(gl::INVALID_OPERATION); }
            if let ObjectKind::ArrayBuffer { data, detached: false } = &mut vm.heap.obj_mut(obj).kind {
                data[dst_offset_elems..end].copy_from_slice(src);
                return Ok(());
            }
            return Err(gl::INVALID_OPERATION);
        }
        _ => return Err(gl::INVALID_VALUE),
    };
    let rel_start = dst_offset_elems.checked_mul(elem_size).ok_or(gl::INVALID_VALUE)?;
    let rel_end = rel_start.checked_add(src.len()).ok_or(gl::INVALID_VALUE)?;
    if rel_end > view_len { return Err(gl::INVALID_OPERATION); }
    let abs_start = base_off.checked_add(rel_start).ok_or(gl::INVALID_VALUE)?;
    let abs_end = base_off.checked_add(rel_end).ok_or(gl::INVALID_VALUE)?;
    match &mut vm.heap.obj_mut(buffer_obj).kind {
        ObjectKind::ArrayBuffer { data, detached: false } if abs_end <= data.len() => {
            data[abs_start..abs_end].copy_from_slice(src);
            Ok(())
        }
        _ => Err(gl::INVALID_OPERATION),
    }
}

pub(crate) fn read_number_seq_f32(cx: &mut JsContext<'_>, val: JsValue) -> JsResult<Option<Vec<f32>>> {
    let Some(obj) = val.as_obj() else { return Ok(None); };
    if let Some(bytes) = cx.vm.as_bytes_view(val) {
        if let ObjectKind::TypedArray { kind: makepad_js::object::TypedArrayKind::Float32, .. } = cx.vm.heap.obj(obj).kind {
            return Ok(Some(bytes.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()));
        }
    }
    if let Some(elems) = cx.vm.dense_elements(obj).cloned() {
        let mut out = Vec::with_capacity(elems.len());
        for v in elems { out.push(cx.to_number(v)? as f32); }
        return Ok(Some(out));
    }
    let len = cx.length_of(val)?;
    let mut out = Vec::with_capacity(len);
    for i in 0..len { let v = cx.get_index(val, i)?; out.push(cx.to_number(v)? as f32); }
    Ok(Some(out))
}

pub(crate) fn read_number_seq_i32(cx: &mut JsContext<'_>, val: JsValue) -> JsResult<Option<Vec<i32>>> {
    let Some(obj) = val.as_obj() else { return Ok(None); };
    if let Some(bytes) = cx.vm.as_bytes_view(val) {
        if let ObjectKind::TypedArray { kind: makepad_js::object::TypedArrayKind::Int32, .. } = cx.vm.heap.obj(obj).kind {
            return Ok(Some(bytes.chunks_exact(4).map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()));
        }
    }
    if let Some(elems) = cx.vm.dense_elements(obj).cloned() {
        let mut out = Vec::with_capacity(elems.len());
        for v in elems { out.push(cx.to_int32(v)?); }
        return Ok(Some(out));
    }
    let len = cx.length_of(val)?;
    let mut out = Vec::with_capacity(len);
    for i in 0..len { let v = cx.get_index(val, i)?; out.push(cx.to_int32(v)?); }
    Ok(Some(out))
}

pub(crate) fn read_number_seq_u32(cx: &mut JsContext<'_>, val: JsValue) -> JsResult<Option<Vec<u32>>> {
    let Some(obj) = val.as_obj() else { return Ok(None); };
    if let Some(bytes) = cx.vm.as_bytes_view(val) {
        if let ObjectKind::TypedArray { kind: makepad_js::object::TypedArrayKind::Uint32, .. } = cx.vm.heap.obj(obj).kind {
            return Ok(Some(bytes.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()));
        }
    }
    if let Some(elems) = cx.vm.dense_elements(obj).cloned() {
        let mut out = Vec::with_capacity(elems.len());
        for v in elems { out.push(cx.to_uint32(v)?); }
        return Ok(Some(out));
    }
    let len = cx.length_of(val)?;
    let mut out = Vec::with_capacity(len);
    for i in 0..len { let v = cx.get_index(val, i)?; out.push(cx.to_uint32(v)?); }
    Ok(Some(out))
}

fn valid_buffer_usage(usage: u32, is_webgl2: bool) -> bool {
    matches!(usage, gl::STREAM_DRAW | gl::STATIC_DRAW | gl::DYNAMIC_DRAW)
        || (is_webgl2 && matches!(usage, gl::STREAM_READ | gl::STREAM_COPY | gl::STATIC_READ | gl::STATIC_COPY | gl::DYNAMIC_READ | gl::DYNAMIC_COPY))
}

fn all_buffer_usage() -> GpuBufferUsage {
    GpuBufferUsage::VERTEX.union(GpuBufferUsage::INDEX).union(GpuBufferUsage::UNIFORM).union(GpuBufferUsage::COPY_SRC).union(GpuBufferUsage::COPY_DST)
}

// --- Buffers ---

pub(crate) fn gl_create_buffer(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let id = ctx.alloc_res_id();
        let obj = make_res_obj(vm, state, ResKind::Buffer, ctx_id, id);
        state.ctx_mut(ctx_id).unwrap().buffers.insert(id, GlBuffer {
            gpu_id: None, size: 0, usage_hint: gl::STATIC_DRAW, target_kind: None,
            index_shadow: None, deleted: false, js_obj: Some(obj),
        });
        Ok(JsValue::from_obj(obj))
    })
}

pub(crate) fn gl_delete_buffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Buffer, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        let Some((h_ctx, id)) = handle else { return Ok(JsValue::UNDEFINED); };
        if h_ctx != ctx_id { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
        ctx.flush_pending_pass();
        if let Some(buf) = ctx.buffers.get_mut(&id) {
            buf.deleted = true;
            if let Some(gid) = buf.gpu_id.take() { ctx.device.destroy_buffer(gid); }
        }
        if ctx.array_buffer == Some(id) { ctx.array_buffer = None; }
        if ctx.uniform_buffer == Some(id) { ctx.uniform_buffer = None; }
        if ctx.copy_read_buffer == Some(id) { ctx.copy_read_buffer = None; }
        if ctx.copy_write_buffer == Some(id) { ctx.copy_write_buffer = None; }
        if ctx.pixel_pack_buffer == Some(id) { ctx.pixel_pack_buffer = None; }
        if ctx.pixel_unpack_buffer == Some(id) { ctx.pixel_unpack_buffer = None; }
        if ctx.transform_feedback_buffer == Some(id) { ctx.transform_feedback_buffer = None; }
        for b in &mut ctx.indexed_uniform_buffers { if b.buffer == Some(id) { b.buffer = None; } }
        for b in &mut ctx.indexed_tf_buffers { if b.buffer == Some(id) { b.buffer = None; } }
        if ctx.current_vao().element_array_buffer == Some(id) { ctx.current_vao_mut().element_array_buffer = None; }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_is_buffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Buffer, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::FALSE); }
        let ok = handle.filter(|(c, _)| *c == ctx_id).and_then(|(_, id)| ctx.buffers.get(&id)).is_some_and(|b| !b.deleted && b.target_kind.is_some());
        Ok(JsValue::from_bool(ok))
    })
}

pub(crate) fn gl_bind_buffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let val = arg(args, 1);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = if val.is_nullish() {
            None
        } else {
            match extract_res_handle(vm, state, ResKind::Buffer, val) {
                Some((c, id)) if c == ctx_id => Some(id),
                _ => { state.ctx_mut(ctx_id).unwrap().record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
            }
        };
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if let Some(id) = handle {
            let Some(buf) = ctx.buffers.get_mut(&id) else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); };
            if buf.deleted { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
            let is_elem = target == gl::ELEMENT_ARRAY_BUFFER;
            match buf.target_kind {
                None => buf.target_kind = Some(if is_elem { gl::ELEMENT_ARRAY_BUFFER } else { gl::ARRAY_BUFFER }),
                Some(gl::ELEMENT_ARRAY_BUFFER) if !is_elem => { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
                Some(k) if k != gl::ELEMENT_ARRAY_BUFFER && is_elem => { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
                _ => {}
            }
        }
        match target {
            gl::ARRAY_BUFFER => ctx.array_buffer = handle,
            gl::ELEMENT_ARRAY_BUFFER => ctx.current_vao_mut().element_array_buffer = handle,
            gl::UNIFORM_BUFFER if ctx.is_webgl2 => ctx.uniform_buffer = handle,
            gl::COPY_READ_BUFFER if ctx.is_webgl2 => ctx.copy_read_buffer = handle,
            gl::COPY_WRITE_BUFFER if ctx.is_webgl2 => ctx.copy_write_buffer = handle,
            gl::PIXEL_PACK_BUFFER if ctx.is_webgl2 => ctx.pixel_pack_buffer = handle,
            gl::PIXEL_UNPACK_BUFFER if ctx.is_webgl2 => ctx.pixel_unpack_buffer = handle,
            gl::TRANSFORM_FEEDBACK_BUFFER if ctx.is_webgl2 => ctx.transform_feedback_buffer = handle,
            _ => ctx.record_error(gl::INVALID_ENUM),
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn parse_opt_usize(cx: &mut JsContext<'_>, args: &[JsValue], idx: usize) -> JsResult<Option<usize>> {
    if args.len() > idx && !arg(args, idx).is_undefined() {
        let n = cx.to_number(arg(args, idx))?;
        if !n.is_finite() || n < 0.0 { return Ok(None); }
        return Ok(Some(n as usize));
    }
    Ok(Some(0))
}

pub(crate) fn gl_buffer_data(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let data_arg = arg(args, 1);
    let usage = cx.to_uint32(arg(args, 2))?;
    let (Some(src_offset), Some(src_length)) = (parse_opt_usize(cx, args, 3)?, parse_opt_usize(cx, args, 4)?) else {
        return with_ctx_mut(cx, this, |_, ctx| { ctx.record_error(gl::INVALID_VALUE); Ok(JsValue::UNDEFINED) });
    };
    let explicit_size = if data_arg.is_number() || data_arg.is_nullish() {
        Some(if data_arg.is_nullish() { 0.0 } else { cx.to_number(data_arg)? })
    } else { None };

    with_ctx_mut(cx, this, |vm, ctx| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if !valid_buffer_usage(usage, ctx.is_webgl2) { ctx.record_error(gl::INVALID_ENUM); return Ok(JsValue::UNDEFINED); }
        let buf_id = match ctx.bound_buffer_for_target(target) {
            Ok(Some(id)) => id,
            Ok(None) => { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
            Err(c) => { ctx.record_error(c); return Ok(JsValue::UNDEFINED); }
        };
        let (byte_size, zero_copy_slice): (u64, Option<&[u8]>) = if let Some(sz) = explicit_size {
            if !sz.is_finite() || sz < 0.0 { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); }
            (sz as u64, None)
        } else {
            match slice_array_buffer_source(vm, data_arg, src_offset, src_length) {
                Ok(slice) => (slice.len() as u64, Some(slice)),
                Err(code) => { ctx.record_error(code); return Ok(JsValue::UNDEFINED); }
            }
        };
        ctx.flush_pending_pass();
        let new_gpu = match ctx.device.create_buffer(GpuBufferDesc { size: byte_size.max(4), usage: all_buffer_usage(), label: None }) {
            Ok(id) => id,
            Err(e) => { ctx.record_gpu_error(e); return Ok(JsValue::UNDEFINED); }
        };
        if let Some(bytes) = zero_copy_slice {
            if !bytes.is_empty() {
                if let Err(e) = ctx.device.write_buffer(new_gpu, 0, bytes) {
                    ctx.device.destroy_buffer(new_gpu);
                    ctx.record_gpu_error(e);
                    return Ok(JsValue::UNDEFINED);
                }
            }
        }
        let is_elem = target == gl::ELEMENT_ARRAY_BUFFER;
        if let Some(buf) = ctx.buffers.get_mut(&buf_id) {
            if let Some(old) = buf.gpu_id.replace(new_gpu) { ctx.device.destroy_buffer(old); }
            buf.size = byte_size;
            buf.usage_hint = usage;
            buf.index_shadow = is_elem.then(|| match zero_copy_slice {
                Some(s) => s.to_vec(),
                None => vec![0u8; byte_size as usize],
            });
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_buffer_sub_data(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let dst_off_f = cx.to_number(arg(args, 1))?;
    let data_arg = arg(args, 2);
    let (Some(src_offset), Some(src_length)) = (parse_opt_usize(cx, args, 3)?, parse_opt_usize(cx, args, 4)?) else {
        return with_ctx_mut(cx, this, |_, ctx| { ctx.record_error(gl::INVALID_VALUE); Ok(JsValue::UNDEFINED) });
    };
    with_ctx_mut(cx, this, |vm, ctx| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if !dst_off_f.is_finite() || dst_off_f < 0.0 { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); }
        let dst_off = dst_off_f as u64;
        let buf_id = match ctx.bound_buffer_for_target(target) {
            Ok(Some(id)) => id,
            Ok(None) => { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
            Err(c) => { ctx.record_error(c); return Ok(JsValue::UNDEFINED); }
        };
        let bytes = match slice_array_buffer_source(vm, data_arg, src_offset, src_length) {
            Ok(b) => b,
            Err(c) => { ctx.record_error(c); return Ok(JsValue::UNDEFINED); }
        };
        let Some((gpu_id, size)) = ctx.buffers.get(&buf_id).and_then(|b| Some((b.gpu_id?, b.size))) else {
            ctx.record_error(gl::INVALID_OPERATION);
            return Ok(JsValue::UNDEFINED);
        };
        if dst_off.checked_add(bytes.len() as u64).is_none_or(|end| end > size) {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::UNDEFINED);
        }
        if bytes.is_empty() { return Ok(JsValue::UNDEFINED); }
        ctx.flush_pending_pass();
        if let Err(e) = ctx.device.write_buffer(gpu_id, dst_off, bytes) {
            ctx.record_gpu_error(e);
            return Ok(JsValue::UNDEFINED);
        }
        if let Some(shadow) = ctx.buffers.get_mut(&buf_id).and_then(|b| b.index_shadow.as_mut()) {
            let s = dst_off as usize;
            if s + bytes.len() <= shadow.len() { shadow[s..s + bytes.len()].copy_from_slice(bytes); }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_copy_buffer_sub_data(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let read_target = cx.to_uint32(arg(args, 0))?;
    let write_target = cx.to_uint32(arg(args, 1))?;
    let read_off = cx.to_number(arg(args, 2))?;
    let write_off = cx.to_number(arg(args, 3))?;
    let size = cx.to_number(arg(args, 4))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if read_off < 0.0 || write_off < 0.0 || size < 0.0 { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); }
        let src_id = match ctx.bound_buffer_for_target(read_target) {
            Ok(Some(id)) => id, Ok(None) => { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
            Err(c) => { ctx.record_error(c); return Ok(JsValue::UNDEFINED); }
        };
        let dst_id = match ctx.bound_buffer_for_target(write_target) {
            Ok(Some(id)) => id, Ok(None) => { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
            Err(c) => { ctx.record_error(c); return Ok(JsValue::UNDEFINED); }
        };
        let Some((src_gpu, src_sz)) = ctx.buffers.get(&src_id).and_then(|b| Some((b.gpu_id?, b.size))) else {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED);
        };
        let Some((dst_gpu, dst_sz)) = ctx.buffers.get(&dst_id).and_then(|b| Some((b.gpu_id?, b.size))) else {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED);
        };
        let (ro, wo, len) = (read_off as u64, write_off as u64, size as u64);
        if ro.saturating_add(len) > src_sz || wo.saturating_add(len) > dst_sz {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::UNDEFINED);
        }
        if len > 0 {
            ctx.flush_pending_pass();
            if let Err(e) = ctx.device.copy_buffer(src_gpu, ro, dst_gpu, wo, len) { ctx.record_gpu_error(e); }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_get_buffer_parameter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let pname = cx.to_uint32(arg(args, 1))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let buf_id = match ctx.bound_buffer_for_target(target) {
            Ok(Some(id)) => id, Ok(None) => { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL); }
            Err(c) => { ctx.record_error(c); return Ok(JsValue::NULL); }
        };
        let Some(buf) = ctx.buffers.get(&buf_id) else { return Ok(JsValue::NULL); };
        match pname {
            gl::BUFFER_SIZE => Ok(JsValue::number(buf.size as f64)),
            gl::BUFFER_USAGE => Ok(JsValue::from_i32(buf.usage_hint as i32)),
            _ => { ctx.record_error(gl::INVALID_ENUM); Ok(JsValue::NULL) }
        }
    })
}

pub(crate) fn gl_get_buffer_sub_data(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let src_off = cx.to_number(arg(args, 1))?;
    let dst_buf = arg(args, 2);
    let dst_off = parse_opt_usize(cx, args, 3)?.unwrap_or(0);
    let length = parse_opt_usize(cx, args, 4)?.unwrap_or(0);
    with_ctx_mut(cx, this, |vm, ctx| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if src_off < 0.0 || !src_off.is_finite() { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); }
        let buf_id = match ctx.bound_buffer_for_target(target) {
            Ok(Some(id)) => id, Ok(None) => { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
            Err(c) => { ctx.record_error(c); return Ok(JsValue::UNDEFINED); }
        };
        let byte_len = match slice_array_buffer_source(vm, dst_buf, dst_off, length) {
            Ok(s) => s.len(), Err(c) => { ctx.record_error(c); return Ok(JsValue::UNDEFINED); }
        };
        let Some((gpu_id, size)) = ctx.buffers.get(&buf_id).and_then(|b| Some((b.gpu_id?, b.size))) else {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED);
        };
        let so = src_off as u64;
        if so.saturating_add(byte_len as u64) > size { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); }
        ctx.flush_pending_pass();
        match ctx.device.read_buffer(gpu_id, so, byte_len as u64) {
            Ok(data) => { if let Err(c) = write_into_array_buffer_view(vm, dst_buf, dst_off, &data) { ctx.record_error(c); } }
            Err(e) => ctx.record_gpu_error(e),
        }
        Ok(JsValue::UNDEFINED)
    })
}

// --- Clear, Draw, Flush, Finish, ReadPixels ---

pub(crate) fn gl_clear_color(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let rgba = [cx.to_number(arg(args, 0))? as f32, cx.to_number(arg(args, 1))? as f32, cx.to_number(arg(args, 2))? as f32, cx.to_number(arg(args, 3))? as f32];
    with_ctx_mut(cx, this, |_, ctx| { if !ctx.is_lost() { ctx.clear_color = rgba; } Ok(JsValue::UNDEFINED) })
}

pub(crate) fn gl_clear_depth(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let d = (cx.to_number(arg(args, 0))? as f32).clamp(0.0, 1.0);
    with_ctx_mut(cx, this, |_, ctx| { if !ctx.is_lost() { ctx.clear_depth = d; } Ok(JsValue::UNDEFINED) })
}

pub(crate) fn gl_clear_stencil(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let s = cx.to_int32(arg(args, 0))?;
    with_ctx_mut(cx, this, |_, ctx| { if !ctx.is_lost() { ctx.clear_stencil = s; } Ok(JsValue::UNDEFINED) })
}

pub(crate) fn gl_clear(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mask = cx.to_uint32(arg(args, 0))?;
    with_ctx_mut(cx, this, |_, ctx| { ctx.clear_current_target(mask); Ok(JsValue::UNDEFINED) })
}

pub(crate) fn gl_clear_buffer_fv(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let buffer = cx.to_uint32(arg(args, 0))?;
    let db = cx.to_int32(arg(args, 1))?;
    let seq = read_number_seq_f32(cx, arg(args, 2))?;
    let off = parse_opt_usize(cx, args, 3)?.unwrap_or(0);
    with_ctx_mut(cx, this, |_, ctx| {
        let Some(vals) = seq else { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); };
        match buffer {
            gl::COLOR if off + 4 <= vals.len() => ctx.clear_buffer_color(db, [vals[off] as f64, vals[off + 1] as f64, vals[off + 2] as f64, vals[off + 3] as f64]),
            gl::DEPTH if db == 0 && off < vals.len() => ctx.clear_buffer_depth_stencil(Some(vals[off]), None),
            gl::COLOR | gl::DEPTH => ctx.record_error(gl::INVALID_VALUE),
            _ => ctx.record_error(gl::INVALID_ENUM),
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_clear_buffer_iv(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let buffer = cx.to_uint32(arg(args, 0))?;
    let db = cx.to_int32(arg(args, 1))?;
    let seq = read_number_seq_i32(cx, arg(args, 2))?;
    let off = parse_opt_usize(cx, args, 3)?.unwrap_or(0);
    with_ctx_mut(cx, this, |_, ctx| {
        let Some(vals) = seq else { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); };
        match buffer {
            gl::COLOR if off + 4 <= vals.len() => ctx.clear_buffer_color(db, [vals[off] as f64, vals[off + 1] as f64, vals[off + 2] as f64, vals[off + 3] as f64]),
            gl::STENCIL if db == 0 && off < vals.len() => ctx.clear_buffer_depth_stencil(None, Some(vals[off] as u32)),
            gl::COLOR | gl::STENCIL => ctx.record_error(gl::INVALID_VALUE),
            _ => ctx.record_error(gl::INVALID_ENUM),
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_clear_buffer_uiv(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let buffer = cx.to_uint32(arg(args, 0))?;
    let db = cx.to_int32(arg(args, 1))?;
    let seq = read_number_seq_u32(cx, arg(args, 2))?;
    let off = parse_opt_usize(cx, args, 3)?.unwrap_or(0);
    with_ctx_mut(cx, this, |_, ctx| {
        let Some(vals) = seq else { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); };
        if buffer != gl::COLOR { ctx.record_error(gl::INVALID_ENUM); }
        else if off + 4 > vals.len() { ctx.record_error(gl::INVALID_VALUE); }
        else { ctx.clear_buffer_color(db, [vals[off] as f64, vals[off + 1] as f64, vals[off + 2] as f64, vals[off + 3] as f64]); }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_clear_buffer_fi(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let buffer = cx.to_uint32(arg(args, 0))?;
    let db = cx.to_int32(arg(args, 1))?;
    let depth = cx.to_number(arg(args, 2))? as f32;
    let stencil = cx.to_int32(arg(args, 3))? as u32;
    with_ctx_mut(cx, this, |_, ctx| {
        if buffer != gl::DEPTH_STENCIL { ctx.record_error(gl::INVALID_ENUM); }
        else if db != 0 { ctx.record_error(gl::INVALID_VALUE); }
        else { ctx.clear_buffer_depth_stencil(Some(depth), Some(stencil)); }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_draw_arrays(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (m, f, c) = (cx.to_uint32(arg(args, 0))?, cx.to_int32(arg(args, 1))?, cx.to_int32(arg(args, 2))?);
    with_ctx_mut(cx, this, |_, ctx| { ctx.draw_arrays_impl(m, f, c, 1); Ok(JsValue::UNDEFINED) })
}

pub(crate) fn gl_draw_elements(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (m, c, t, o) = (cx.to_uint32(arg(args, 0))?, cx.to_int32(arg(args, 1))?, cx.to_uint32(arg(args, 2))?, cx.to_number(arg(args, 3))? as i64);
    with_ctx_mut(cx, this, |_, ctx| { ctx.draw_elements_impl(m, c, t, o, 1); Ok(JsValue::UNDEFINED) })
}

pub(crate) fn gl_draw_arrays_instanced(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (m, f, c, i) = (cx.to_uint32(arg(args, 0))?, cx.to_int32(arg(args, 1))?, cx.to_int32(arg(args, 2))?, cx.to_int32(arg(args, 3))?);
    with_ctx_mut(cx, this, |_, ctx| { ctx.draw_arrays_impl(m, f, c, i); Ok(JsValue::UNDEFINED) })
}

pub(crate) fn gl_draw_elements_instanced(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (m, c, t, o, i) = (cx.to_uint32(arg(args, 0))?, cx.to_int32(arg(args, 1))?, cx.to_uint32(arg(args, 2))?, cx.to_number(arg(args, 3))? as i64, cx.to_int32(arg(args, 4))?);
    with_ctx_mut(cx, this, |_, ctx| { ctx.draw_elements_impl(m, c, t, o, i); Ok(JsValue::UNDEFINED) })
}

pub(crate) fn gl_draw_range_elements(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (m, s, e, c, t, o) = (
        cx.to_uint32(arg(args, 0))?, cx.to_uint32(arg(args, 1))?, cx.to_uint32(arg(args, 2))?,
        cx.to_int32(arg(args, 3))?, cx.to_uint32(arg(args, 4))?, cx.to_number(arg(args, 5))? as i64,
    );
    with_ctx_mut(cx, this, |_, ctx| {
        if e < s { ctx.record_error(gl::INVALID_VALUE); } else { ctx.draw_elements_impl(m, c, t, o, 1); }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_flush(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_mut(cx, this, |_, ctx| { if !ctx.is_lost() { ctx.flush_pending_pass(); } Ok(JsValue::UNDEFINED) })
}

pub(crate) fn gl_finish(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_mut(cx, this, |_, ctx| {
        if !ctx.is_lost() { ctx.flush_pending_pass(); let _ = ctx.device.poll(); }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_read_pixels(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (x, y, width, height) = (cx.to_int32(arg(args, 0))?, cx.to_int32(arg(args, 1))?, cx.to_int32(arg(args, 2))?, cx.to_int32(arg(args, 3))?);
    let dst_arg = arg(args, 6);
    let dst_offset = parse_opt_usize(cx, args, 7)?.unwrap_or(0);

    if with_ctx_mut(cx, this, |_, ctx| Ok(!ctx.origin_clean))? {
        return Err(throw_security_error(
            cx,
            "Failed to execute 'readPixels' on WebGLRenderingContext: The canvas has been tainted by cross-origin data.",
        ));
    }

    with_ctx_mut(cx, this, |vm, ctx| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if width < 0 || height < 0 { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); }
        if ctx.check_fbo_status(ctx.read_framebuffer) != gl::FRAMEBUFFER_COMPLETE {
            ctx.record_error(gl::INVALID_FRAMEBUFFER_OPERATION);
            return Ok(JsValue::UNDEFINED);
        }
        if width == 0 || height == 0 { return Ok(JsValue::UNDEFINED); }
        ctx.flush_pending_pass();
        let target = match ctx.read_framebuffer {
            None => ReadbackTarget::Canvas(ctx.surface_id),
            Some(fbo_id) => {
                let Some(fbo) = ctx.framebuffers.get(&fbo_id) else {
                    ctx.record_error(gl::INVALID_FRAMEBUFFER_OPERATION);
                    return Ok(JsValue::UNDEFINED);
                };
                let slot = fbo.read_buffer.saturating_sub(gl::COLOR_ATTACHMENT0) as usize;
                match fbo.color.get(slot).and_then(|o| *o) {
                    Some(crate::state::FboAttachment::Texture { tex_id, level, layer, .. }) => {
                        let Some(id) = ctx.textures.get(&tex_id).and_then(|t| t.gpu_id) else {
                            ctx.record_error(gl::INVALID_FRAMEBUFFER_OPERATION); return Ok(JsValue::UNDEFINED);
                        };
                        ReadbackTarget::Texture { id, mip_level: level, array_layer: layer }
                    }
                    Some(crate::state::FboAttachment::Renderbuffer { rbo_id }) => {
                        let Some(id) = ctx.renderbuffers.get(&rbo_id).and_then(|r| r.gpu_id) else {
                            ctx.record_error(gl::INVALID_FRAMEBUFFER_OPERATION); return Ok(JsValue::UNDEFINED);
                        };
                        ReadbackTarget::Texture { id, mip_level: 0, array_layer: 0 }
                    }
                    None => { ctx.record_error(gl::INVALID_FRAMEBUFFER_OPERATION); return Ok(JsValue::UNDEFINED); }
                }
            }
        };
        match ctx.device.readback_texture(target, [x.max(0) as u32, y.max(0) as u32, width as u32, height as u32]) {
            Ok(pixels) => {
                if !dst_arg.is_nullish() && !dst_arg.is_number() {
                    if let Err(c) = write_into_array_buffer_view(vm, dst_arg, dst_offset, &pixels) { ctx.record_error(c); }
                }
            }
            Err(e) => ctx.record_gpu_error(e),
        }
        Ok(JsValue::UNDEFINED)
    })
}
