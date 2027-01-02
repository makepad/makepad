//! WebGL buffers (zero-copy TypedArray uploads), clears, draws and flush/finish.

use makepad_js::error::JsResult;
use makepad_js::object::TypedArrayKind;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};
use makepad_web_types::{GpuBufferDesc, GpuBufferUsage};

use crate::blit_clear::ClearKind;
use crate::constants as gl;
use crate::pipeline_pass::{DrawRange, DrawSource};
use crate::scalar::{components, GlScalar, ScalarKind, Sequence};
use crate::state::GlBuffer;
use crate::{
    arg, update_ctx, with_active_ctx, with_ctx_mut,
    ResKind,
};

/// Shared buffers live outside the VM's borrowable byte storage. The intrinsic typed-array
/// constructor snapshots the selected view while the VM holds the shared block.
pub(crate) fn snapshot_shared(cx: &mut JsContext<'_>, value: JsValue) -> JsResult<JsValue> {
    let Some(obj) = value.as_obj() else { return Ok(value) };
    let (buffer, offset, view_len, kind) = if let Some(view) = cx.vm.typed_array_info(obj) {
        (view.buffer, view.byte_offset, Some(view.len), view.kind)
    } else if let Some(view) = cx.vm.data_view_info(obj) {
        (view.buffer, view.byte_offset, Some(view.byte_len), TypedArrayKind::Uint8)
    } else { (obj, 0, None, TypedArrayKind::Uint8) };
    let Some(shared) = cx.vm.shared_block(buffer) else { return Ok(value) };
    let view = cx.vm.alloc_typed_array(kind, buffer, offset, view_len.unwrap_or_else(|| shared.byte_len()));
    let ctor = JsValue::from_obj(cx.vm.realm.typed_ctors[kind as usize]);
    let snapshot = cx.construct(ctor, &[JsValue::from_obj(view)], ctor)?;
    cx.root(snapshot);
    Ok(snapshot)
}

/// Zero-copy slice into an `ArrayBuffer`, `TypedArray`, or `DataView`, applying WebGL2
/// element-based `srcOffset` and `length` (`length == 0` reads through end of view).
pub(crate) fn slice_array_buffer_source(
    vm: &Vm,
    val: JsValue,
    src_offset_elems: usize,
    length_elems: usize,
) -> Result<&[u8], u32> {
    let Some(bytes) = vm.as_bytes_view(val) else { return Err(gl::INVALID_VALUE); };
    let elem_size = val.as_obj().and_then(|o| vm.typed_array_info(o)).map_or(1, |view| view.kind.elem_size());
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
    let (buffer_obj, base_off, view_len, elem_size) = if let Some(view) = vm.typed_array_info(obj) {
        let elem_size = view.kind.elem_size();
        (view.buffer, view.byte_offset, view.len.saturating_mul(elem_size), elem_size)
    } else if let Some(view) = vm.data_view_info(obj) {
        (view.buffer, view.byte_offset, view.byte_len, 1)
    } else {
        let bytes = vm.as_bytes_view(dst).ok_or(gl::INVALID_VALUE)?;
        (obj, 0, bytes.len(), 1)
    };
    let rel_start = dst_offset_elems.checked_mul(elem_size).ok_or(gl::INVALID_VALUE)?;
    let rel_end = rel_start.checked_add(src.len()).ok_or(gl::INVALID_VALUE)?;
    if rel_end > view_len { return Err(gl::INVALID_OPERATION); }
    let abs_start = base_off.checked_add(rel_start).ok_or(gl::INVALID_VALUE)?;
    let abs_end = base_off.checked_add(rel_end).ok_or(gl::INVALID_VALUE)?;
    // An immutable buffer is never written; a shared one keeps its bytes elsewhere.
    match vm.array_buffer_bytes_mut(buffer_obj) {
        Some(data) if abs_end <= data.len() => {
            data[abs_start..abs_end].copy_from_slice(src);
            Ok(())
        }
        _ => Err(gl::INVALID_OPERATION),
    }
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
    crate::create_resource(cx, this, ResKind::Buffer, |ctx, id, obj| {
        ctx.buffers.insert(id, GlBuffer {
            gpu_id: None, size: 0, usage_hint: gl::STATIC_DRAW, target_kind: None,
            index_shadow: None, index_bounds: Default::default(), deleted: false, js_obj: Some(obj),
        });
    })
}

impl crate::state::WebGlContext {
    /// The first binding fixes the kind. Copy targets may reuse either kind.
    pub(crate) fn bind_buffer_object(&mut self, id: u64, target: u32) -> Result<(), u32> {
        let buffer = self.buffers.get_mut(&id).filter(|b| !b.deleted).ok_or(gl::INVALID_OPERATION)?;
        let kind = if target == gl::ELEMENT_ARRAY_BUFFER { target } else { gl::ARRAY_BUFFER };
        let bound = *buffer.target_kind.get_or_insert(kind);
        if bound != kind && !matches!(target, gl::COPY_READ_BUFFER | gl::COPY_WRITE_BUFFER) {
            return Err(gl::INVALID_OPERATION);
        }
        Ok(())
    }

    pub(crate) fn release_deleted_buffer(&mut self, candidate: Option<u64>) {
        let Some(id) = candidate else { return };
        if !self.buffers.get(&id).is_some_and(|b| b.deleted && b.gpu_id.is_some()) { return; }
        let vao_ref = std::iter::once(&self.default_vao).chain(self.vaos.values()).any(|v| v.element_array_buffer == Some(id)
            || v.attribs.iter().any(|a| a.buffer == Some(id)));
        let tf_ref = std::iter::once(&self.default_tf).chain(self.transform_feedbacks.values())
            .any(|tf| tf.bindings.iter().any(|b| b.buffer == Some(id)));
        if vao_ref || tf_ref { return; }
        let gpu = self.buffers[&id].gpu_id;
        self.flush_if_pass_uses_buffer(gpu);
        let b = self.buffers.get_mut(&id).unwrap();
        if let Some(gpu) = b.gpu_id.take() { self.device.destroy_buffer(gpu); }
        b.index_shadow = None;
        b.js_obj = None;
    }
}

pub(crate) fn gl_delete_buffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    crate::delete_resource(cx, this, args, ResKind::Buffer, |ctx, id| {
        if ctx.buffers.get(&id).is_some_and(|b| b.deleted) { return; }
        let gpu = ctx.buffers.get(&id).and_then(|b| b.gpu_id);
        ctx.flush_if_pass_uses_buffer(gpu);
        if let Some(buf) = ctx.buffers.get_mut(&id) {
            buf.deleted = true;
        }
        if ctx.array_buffer == Some(id) { ctx.array_buffer = None; }
        if ctx.uniform_buffer == Some(id) { ctx.uniform_buffer = None; }
        if ctx.copy_read_buffer == Some(id) { ctx.copy_read_buffer = None; }
        if ctx.copy_write_buffer == Some(id) { ctx.copy_write_buffer = None; }
        if ctx.pixel_pack_buffer == Some(id) { ctx.pixel_pack_buffer = None; }
        if ctx.pixel_unpack_buffer == Some(id) { ctx.pixel_unpack_buffer = None; }
        if ctx.transform_feedback_buffer == Some(id) { ctx.transform_feedback_buffer = None; }
        for b in &mut ctx.indexed_uniform_buffers { if b.buffer == Some(id) { b.buffer = None; } }
        for b in &mut ctx.current_tf_mut().bindings { if b.buffer == Some(id) { b.buffer = None; } }
        let vao = ctx.current_vao_mut();
        if vao.element_array_buffer == Some(id) { vao.element_array_buffer = None; }
        for a in &mut vao.attribs {
            if a.buffer == Some(id) { a.buffer = None; }
        }
        ctx.release_deleted_buffer(Some(id));
    })
}

pub(crate) fn gl_is_buffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    crate::is_resource(cx, this, args, ResKind::Buffer, |ctx, id| {
        ctx.buffers.get(&id).is_some_and(|b| !b.deleted && b.target_kind.is_some())
    })
}

pub(crate) fn gl_bind_buffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let val = arg(args, 1);
    crate::with_binding(cx, this, ResKind::Buffer, val, |ctx, handle| {
        let valid_target = matches!(target, gl::ARRAY_BUFFER | gl::ELEMENT_ARRAY_BUFFER)
            || (ctx.is_webgl2 && matches!(
                target,
                gl::UNIFORM_BUFFER | gl::COPY_READ_BUFFER | gl::COPY_WRITE_BUFFER
                    | gl::PIXEL_PACK_BUFFER | gl::PIXEL_UNPACK_BUFFER | gl::TRANSFORM_FEEDBACK_BUFFER
            ));
        if !valid_target { return Err(gl::INVALID_ENUM); }
        if let Some(id) = handle {
            ctx.bind_buffer_object(id, target)?;
        }
        match target {
            gl::ARRAY_BUFFER => ctx.array_buffer = handle,
            gl::ELEMENT_ARRAY_BUFFER => {
                let old = std::mem::replace(&mut ctx.current_vao_mut().element_array_buffer, handle);
                ctx.release_deleted_buffer(old);
            }
            gl::UNIFORM_BUFFER => ctx.uniform_buffer = handle,
            gl::COPY_READ_BUFFER => ctx.copy_read_buffer = handle,
            gl::COPY_WRITE_BUFFER => ctx.copy_write_buffer = handle,
            gl::PIXEL_PACK_BUFFER => ctx.pixel_pack_buffer = handle,
            gl::PIXEL_UNPACK_BUFFER => ctx.pixel_unpack_buffer = handle,
            gl::TRANSFORM_FEEDBACK_BUFFER => ctx.transform_feedback_buffer = handle,
            _ => {}
        }
        Ok(())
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
    let data_arg = snapshot_shared(cx, arg(args, 1))?;
    let usage = cx.to_uint32(arg(args, 2))?;
    let (Some(src_offset), Some(src_length)) = (parse_opt_usize(cx, args, 3)?, parse_opt_usize(cx, args, 4)?) else {
        return with_ctx_mut(cx, this, |_, ctx| { ctx.record_error(gl::INVALID_VALUE); Ok(JsValue::UNDEFINED) });
    };
    let explicit_size = if data_arg.is_nullish() {
        return with_ctx_mut(cx, this, |_, ctx| { ctx.record_error(gl::INVALID_VALUE); Ok(JsValue::UNDEFINED) });
    } else if data_arg.as_obj().is_some_and(|o| cx.vm.is_buffer_source(o)) {
        None
    } else {
        let n = cx.to_number(data_arg)?;
        Some(if n.is_finite() { n.trunc() } else { 0.0 })
    };

    let upload = |vm: &mut Vm, ctx: &mut crate::state::WebGlContext| {
        if ctx.is_lost() { return Ok(Ok(())); }
        if !valid_buffer_usage(usage, ctx.is_webgl2) { ctx.record_error(gl::INVALID_ENUM); return Ok(Ok(())); }
        let buf_id = match ctx.bound_buffer_for_target(target) {
            Ok(id) => id,
            Err(code) => {
                ctx.record_error(code);
                return Ok(Ok(()));
            }
        };
        let active_capture = |tf: &crate::resources::GlTransformFeedback| tf.program.is_some()
            && tf.bindings.iter().any(|b| b.buffer == Some(buf_id));
        if ctx.is_webgl2 && (ctx.tf_buffer_conflict(buf_id) || active_capture(&ctx.default_tf)
            || ctx.transform_feedbacks.values().any(active_capture)) {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(Ok(()));
        }
        let (byte_size, zero_copy_slice): (u64, Option<&[u8]>) = if let Some(sz) = explicit_size {
            if !sz.is_finite() || sz < 0.0 { ctx.record_error(gl::INVALID_VALUE); return Ok(Ok(())); }
            (sz as u64, None)
        } else {
            match slice_array_buffer_source(vm, data_arg, src_offset, src_length) {
                Ok(slice) => (slice.len() as u64, Some(slice)),
                Err(code) => { ctx.record_error(code); return Ok(Ok(())); }
            }
        };
        // A pass that reads the old storage submits first; one of the same size is rewritten in
        // place rather than reallocated.
        let (old, old_size) = ctx.buffers.get(&buf_id).map_or((None, 0), |b| (b.gpu_id, b.size));
        ctx.flush_if_pass_uses_buffer(old);
        let reused = old.filter(|_| old_size == byte_size && byte_size > 0);
        let new_gpu = match reused {
            Some(id) => id,
            None => match ctx.device.create_buffer(GpuBufferDesc { size: byte_size.max(4), usage: all_buffer_usage(), label: None }) {
                Ok(id) => id,
                Err(e) => return Ok(Err(e)),
            },
        };
        let zeros;
        let contents = match zero_copy_slice {
            Some(bytes) => bytes,
            None if reused.is_some() => { zeros = vec![0u8; byte_size as usize]; &zeros[..] }
            None => &[],
        };
        if !contents.is_empty() {
            if let Err(e) = ctx.device.write_buffer(new_gpu, 0, contents) {
                if reused.is_none() { ctx.device.destroy_buffer(new_gpu); }
                return Ok(Err(e));
            }
        }
        if let Some(buf) = ctx.buffers.get_mut(&buf_id) {
            // An element buffer keeps its CPU index copy whichever target the data came through.
            let is_elem = target == gl::ELEMENT_ARRAY_BUFFER || buf.target_kind == Some(gl::ELEMENT_ARRAY_BUFFER);
            if let Some(old) = buf.gpu_id.replace(new_gpu).filter(|&o| o != new_gpu) { ctx.device.destroy_buffer(old); }
            buf.size = byte_size;
            buf.usage_hint = usage;
            buf.index_bounds.set(None);
            buf.index_shadow = is_elem.then(|| match zero_copy_slice {
                Some(s) => s.to_vec(),
                None => vec![0u8; byte_size as usize],
            });
        }
        Ok(Ok(()))
    };
    let mut result = with_ctx_mut(cx, this, upload)?;
    if matches!(result, Err(makepad_web_types::GpuError::QuotaExceeded(_))) {
        // GPU storage can fill before JS exhausts its heap. Release unreachable wrappers and retry.
        cx.collect_garbage();
        result = with_ctx_mut(cx, this, upload)?;
    }
    if let Err(e) = result { with_ctx_mut(cx, this, |_, ctx| { ctx.record_gpu_error(e); Ok(()) })?; }
    Ok(JsValue::UNDEFINED)
}

pub(crate) fn gl_buffer_sub_data(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let offset = cx.to_number(arg(args, 1))?;
    // WebIDL signed long long truncates and reduces modulo 2^64. Nonfinite values convert to zero.
    let bits = offset.trunc() % 18446744073709551616.0;
    let dst_off = bits as i128 as i64;
    let data_arg = snapshot_shared(cx, arg(args, 2))?;
    if !data_arg.as_obj().is_some_and(|o| cx.vm.is_buffer_source(o)) {
        return Err(cx.vm.type_error("bufferSubData requires a buffer source"));
    }
    let (Some(src_offset), Some(src_length)) = (parse_opt_usize(cx, args, 3)?, parse_opt_usize(cx, args, 4)?) else {
        return with_ctx_mut(cx, this, |_, ctx| { ctx.record_error(gl::INVALID_VALUE); Ok(JsValue::UNDEFINED) });
    };
    with_active_ctx(cx, this, JsValue::UNDEFINED, |vm, ctx| {
        if dst_off < 0 { return Err(gl::INVALID_VALUE); }
        let dst_off = dst_off as u64;
        let buf_id = ctx.bound_buffer_for_target(target)?;
        if ctx.is_webgl2 && ctx.tf_buffer_conflict(buf_id) {
            return Err(gl::INVALID_OPERATION);
        }
        let bytes = slice_array_buffer_source(vm, data_arg, src_offset, src_length)?;
        let buf = &ctx.buffers[&buf_id];
        if dst_off.checked_add(bytes.len() as u64).is_none_or(|end| end > buf.size) {
            return Err(gl::INVALID_VALUE);
        }
        if bytes.is_empty() { return Ok(JsValue::UNDEFINED); }
        let gpu_id = buf.gpu_id.ok_or(gl::INVALID_OPERATION)?;
        ctx.flush_if_pass_uses_buffer(Some(gpu_id));
        if let Err(e) = ctx.device.write_buffer(gpu_id, dst_off, bytes) {
            ctx.record_gpu_error(e);
            return Ok(JsValue::UNDEFINED);
        }
        let buffer = ctx.buffers.get_mut(&buf_id).unwrap();
        buffer.index_bounds.set(None);
        if let Some(shadow) = buffer.index_shadow.as_mut() {
            let s = dst_off as usize;
            if s + bytes.len() <= shadow.len() { shadow[s..s + bytes.len()].copy_from_slice(bytes); }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_copy_buffer_sub_data(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let [read_target, write_target] = components::<u32, 2>(cx, args, 0)?;
    let read_off = cx.to_number(arg(args, 2))?;
    let write_off = cx.to_number(arg(args, 3))?;
    let size = cx.to_number(arg(args, 4))?;
    with_active_ctx(cx, this, JsValue::UNDEFINED, |_, ctx| {
        if !read_off.is_finite() || !write_off.is_finite() || !size.is_finite()
            || read_off < 0.0 || write_off < 0.0 || size < 0.0
        {
            return Err(gl::INVALID_VALUE);
        }
        let src_id = ctx.bound_buffer_for_target(read_target)?;
        let dst_id = ctx.bound_buffer_for_target(write_target)?;
        let storage = |id| -> Result<_, u32> {
            let buffer = ctx.buffers.get(&id).ok_or(gl::INVALID_OPERATION)?;
            let gpu = buffer.gpu_id.ok_or(gl::INVALID_OPERATION)?;
            Ok((gpu, buffer.size, buffer.target_kind == Some(gl::ELEMENT_ARRAY_BUFFER)))
        };
        let (src_gpu, src_sz, src_elem) = storage(src_id)?;
        let (dst_gpu, dst_sz, dst_elem) = storage(dst_id)?;
        if src_elem != dst_elem || ctx.tf_buffer_conflict(src_id) || ctx.tf_buffer_conflict(dst_id) {
            return Err(gl::INVALID_OPERATION);
        }
        let (ro, wo, len) = (read_off as u64, write_off as u64, size as u64);
        if ro.saturating_add(len) > src_sz || wo.saturating_add(len) > dst_sz
            || (src_id == dst_id && len > 0 && ro < wo.saturating_add(len) && wo < ro.saturating_add(len))
        {
            return Err(gl::INVALID_VALUE);
        }
        if len > 0 {
            ctx.flush_if_pass_uses_buffer(Some(dst_gpu));
            if let Err(e) = ctx.device.copy_buffer(src_gpu, ro, dst_gpu, wo, len) { ctx.record_gpu_error(e); return Ok(JsValue::UNDEFINED); }
            copy_index_shadow(ctx, (src_id, ro), (dst_id, wo), len);
        }
        Ok(JsValue::UNDEFINED)
    })
}

/// Keeps an element buffer's CPU index copy equal to its storage after a buffer-to-buffer
/// copy: from the source's copy when it has one (overlapping ranges of one buffer included),
/// else read back from the destination.
fn copy_index_shadow(ctx: &mut crate::state::WebGlContext, (src, ro): (u64, u64), (dst, wo): (u64, u64), len: u64) {
    if ctx.buffers.get(&dst).is_none_or(|b| b.index_shadow.is_none()) { return; }
    let (ro, wo, len) = (ro as usize, wo as usize, len as usize);
    let bytes = match ctx.buffers.get(&src).and_then(|b| b.index_shadow.as_ref()) {
        Some(shadow) => shadow.get(ro..ro + len).map(<[u8]>::to_vec),
        None => {
            let gpu = ctx.buffers.get(&dst).and_then(|b| b.gpu_id);
            match gpu.map(|g| ctx.device.read_buffer(g, wo as u64, len as u64)) {
                Some(Ok(b)) => Some(b),
                Some(Err(e)) => { ctx.record_gpu_error(e); None }
                None => None,
            }
        }
    };
    let buffer = ctx.buffers.get_mut(&dst).unwrap();
    buffer.index_bounds.set(None);
    if let Some(bytes) = bytes {
        if let Some(dest) = buffer.index_shadow.as_mut().and_then(|s| s.get_mut(wo..wo + len)) {
            dest.copy_from_slice(&bytes);
        }
    } else {
        buffer.index_shadow = None;
    }
}

pub(crate) fn gl_get_buffer_parameter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let [target, pname] = components::<u32, 2>(cx, args, 0)?;
    with_active_ctx(cx, this, JsValue::NULL, |_, ctx| {
        let buf_id = ctx.bound_buffer_for_target(target)?;
        let Some(buf) = ctx.buffers.get(&buf_id) else { return Ok(JsValue::NULL); };
        match pname {
            gl::BUFFER_SIZE => Ok(JsValue::number(buf.size as f64)),
            gl::BUFFER_USAGE => Ok(JsValue::from_i32(buf.usage_hint as i32)),
            _ => Err(gl::INVALID_ENUM),
        }
    })
}

pub(crate) fn gl_get_buffer_sub_data(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let src_off = cx.to_number(arg(args, 1))?;
    let dst_buf = arg(args, 2);
    if !dst_buf.as_obj().is_some_and(|o| cx.vm.typed_array_info(o).is_some() || cx.vm.data_view_info(o).is_some()) {
        return Err(cx.vm.type_error("getBufferSubData: dstData must be an ArrayBufferView"));
    }
    let (Some(dst_off), Some(length)) = (parse_opt_usize(cx, args, 3)?, parse_opt_usize(cx, args, 4)?) else {
        return with_ctx_mut(cx, this, |_, ctx| { ctx.record_error(gl::INVALID_VALUE); Ok(JsValue::UNDEFINED) });
    };
    with_active_ctx(cx, this, JsValue::UNDEFINED, |vm, ctx| {
        if src_off < 0.0 || !src_off.is_finite() { return Err(gl::INVALID_VALUE); }
        let buf_id = ctx.bound_buffer_for_target(target)?;
        if ctx.is_webgl2 && ctx.tf_buffer_conflict(buf_id) {
            return Err(gl::INVALID_OPERATION);
        }
        let tf = ctx.current_tf();
        if tf.capturing() && tf.bindings.iter().any(|b| b.buffer == Some(buf_id)) {
            return Err(gl::INVALID_OPERATION);
        }
        let byte_len = slice_array_buffer_source(vm, dst_buf, dst_off, length)?.len();
        let Some((gpu_id, size)) = ctx.buffers.get(&buf_id).and_then(|b| Some((b.gpu_id?, b.size))) else {
            return Err(gl::INVALID_OPERATION);
        };
        let so = src_off as u64;
        if so.saturating_add(byte_len as u64) > size { return Err(gl::INVALID_VALUE); }
        ctx.flush_pending_pass();
        match ctx.device.read_buffer(gpu_id, so, byte_len as u64) {
            Ok(data) => write_into_array_buffer_view(vm, dst_buf, dst_off, &data)?,
            Err(e) => ctx.record_gpu_error(e),
        }
        Ok(JsValue::UNDEFINED)
    })
}

// --- Clear, Draw, Flush, Finish, ReadPixels ---

pub(crate) fn gl_clear_color(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let rgba = components::<f32, 4>(cx, args, 0)?;
    update_ctx(cx, this, |ctx| ctx.clear_color = rgba)
}

pub(crate) fn gl_clear_depth(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let d = (cx.to_number(arg(args, 0))? as f32).clamp(0.0, 1.0);
    update_ctx(cx, this, |ctx| ctx.clear_depth = d)
}

pub(crate) fn gl_clear_stencil(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let s = cx.to_int32(arg(args, 0))?;
    update_ctx(cx, this, |ctx| ctx.clear_stencil = s)
}

pub(crate) fn gl_clear(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mask = cx.to_uint32(arg(args, 0))?;
    with_ctx_mut(cx, this, |_, ctx| { ctx.clear_current_target(mask); Ok(JsValue::UNDEFINED) })
}

/// The four values a `clearBuffer*` vector holds from `off` (`None` when it is too short,
/// whatever the offset).
fn four<T: Copy>(vals: &[T], off: usize) -> Option<[T; 4]> {
    let v = vals.get(off..)?.get(..4)?;
    Some([v[0], v[1], v[2], v[3]])
}

pub(crate) fn gl_clear_buffer<S: GlScalar>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let buffer = cx.to_uint32(arg(args, 0))?;
    let db = cx.to_int32(arg(args, 1))?;
    let seq = Sequence::ArrayLike.read::<S>(cx, arg(args, 2))?;
    let off = parse_opt_usize(cx, args, 3)?.unwrap_or(0);
    with_ctx_mut(cx, this, |_, ctx| {
        let Some(vals) = seq else {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::UNDEFINED);
        };
        match (buffer, S::KIND) {
            (gl::COLOR, kind) => {
                let clear = match kind {
                    ScalarKind::Float => ClearKind::Float,
                    ScalarKind::Int => ClearKind::Sint,
                    ScalarKind::Uint => ClearKind::Uint,
                };
                if let Some(color) = four(&vals, off) {
                    ctx.clear_buffer_color(clear, db, color.map(Into::into));
                } else {
                    ctx.record_error(gl::INVALID_VALUE);
                }
            }
            (gl::DEPTH, ScalarKind::Float) | (gl::STENCIL, ScalarKind::Int) => {
                if db != 0 || off >= vals.len() {
                    ctx.record_error(gl::INVALID_VALUE);
                } else if buffer == gl::DEPTH {
                    ctx.clear_buffer_depth_stencil(Some(f32::from_bits(vals[off].word())), None);
                } else {
                    ctx.clear_buffer_depth_stencil(None, Some(vals[off].word()));
                }
            }
            _ => ctx.record_error(gl::INVALID_ENUM),
        }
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

/// Core draws and ANGLE use the same arguments after the optional index bounds.
pub(crate) fn draw_args<const INDEXED: bool, const INSTANCED: bool>(
    cx: &mut JsContext<'_>, args: &[JsValue], start: usize,
) -> JsResult<DrawRange> {
    let (source, count, next) = if INDEXED {
        let count = cx.to_int32(arg(args, start))?;
        let ty = cx.to_uint32(arg(args, start + 1))?;
        let offset = cx.to_number(arg(args, start + 2))? as i64;
        (DrawSource::Elements { ty, offset }, count, start + 3)
    } else {
        let [first, count] = components::<i32, 2>(cx, args, start)?;
        (DrawSource::Arrays { first }, count, start + 2)
    };
    let instances = if INSTANCED { cx.to_int32(arg(args, next))? } else { 1 };
    Ok(DrawRange { source, count, instances })
}

pub(crate) fn gl_draw<const INDEXED: bool, const INSTANCED: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let mode = cx.to_uint32(arg(args, 0))?;
    let draw = draw_args::<INDEXED, INSTANCED>(cx, args, 1)?;
    with_ctx_mut(cx, this, |_, ctx| {
        ctx.draw_single(mode, draw);
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_draw_range_elements(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let [mode, start, end] = components::<u32, 3>(cx, args, 0)?;
    let draw = draw_args::<true, false>(cx, args, 3)?;
    with_ctx_mut(cx, this, |_, ctx| {
        if end < start {
            ctx.record_error(gl::INVALID_VALUE);
        } else {
            ctx.draw_single(mode, draw);
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_flush(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    update_ctx(cx, this, |ctx| ctx.flush_pending_pass())
}

pub(crate) fn gl_finish(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    update_ctx(cx, this, |ctx| {
        ctx.flush_pending_pass();
        crate::ubo_sync::poll_sync_completions(ctx);
    })
}

