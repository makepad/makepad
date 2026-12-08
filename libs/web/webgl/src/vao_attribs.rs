//! WebGL VAOs and vertex attribute state bindings (shared with OES_vertex_array_object & ANGLE_instanced_arrays).

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};

use crate::buffers_draw::{read_number_seq_f32, read_number_seq_i32, read_number_seq_u32};
use crate::constants as gl;
use crate::state::{GlVao, MAX_VERTEX_ATTRIBS};
use crate::{
    arg, extract_res_handle, make_float32_array, make_res_obj, with_ctx_and_state, with_ctx_mut,
    ResKind, WebGlContextId,
};

pub(crate) fn create_vao_for_ctx(vm: &mut Vm, state: &mut crate::WebGlHostState, ctx_id: WebGlContextId) -> JsValue {
    let ctx = state.ctx_mut(ctx_id).unwrap();
    if ctx.is_lost() { return JsValue::NULL; }
    let id = ctx.alloc_res_id();
    let obj = make_res_obj(vm, state, ResKind::Vao, ctx_id, id);
    let mut vao = GlVao::default();
    vao.js_obj = Some(obj);
    state.ctx_mut(ctx_id).unwrap().vaos.insert(id, vao);
    JsValue::from_obj(obj)
}

pub(crate) fn delete_vao_for_ctx(vm: &Vm, state: &mut crate::WebGlHostState, ctx_id: WebGlContextId, val: JsValue) {
    let handle = extract_res_handle(vm, state, ResKind::Vao, val);
    let ctx = state.ctx_mut(ctx_id).unwrap();
    if ctx.is_lost() { return; }
    let Some((c, id)) = handle else { return; };
    if c != ctx_id { ctx.record_error(gl::INVALID_OPERATION); return; }
    if let Some(v) = ctx.vaos.get_mut(&id) { v.deleted = true; }
    if ctx.current_vao == id { ctx.current_vao = 0; }
}

pub(crate) fn is_vao_for_ctx(vm: &Vm, state: &mut crate::WebGlHostState, ctx_id: WebGlContextId, val: JsValue) -> bool {
    let handle = extract_res_handle(vm, state, ResKind::Vao, val);
    let ctx = state.ctx_mut(ctx_id).unwrap();
    if ctx.is_lost() { return false; }
    handle.filter(|(c, _)| *c == ctx_id).and_then(|(_, id)| ctx.vaos.get(&id)).is_some_and(|v| !v.deleted)
}

pub(crate) fn bind_vao_for_ctx(vm: &Vm, state: &mut crate::WebGlHostState, ctx_id: WebGlContextId, val: JsValue) {
    let handle = if val.is_nullish() {
        Some(0)
    } else {
        extract_res_handle(vm, state, ResKind::Vao, val).filter(|(c, _)| *c == ctx_id).map(|(_, id)| id)
    };
    let ctx = state.ctx_mut(ctx_id).unwrap();
    if ctx.is_lost() { return; }
    let Some(id) = handle else { ctx.record_error(gl::INVALID_OPERATION); return; };
    if id != 0 && !ctx.vaos.get(&id).is_some_and(|v| !v.deleted) {
        ctx.record_error(gl::INVALID_OPERATION);
        return;
    }
    ctx.current_vao = id;
}

pub(crate) fn gl_create_vertex_array(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_and_state(cx, this, |vm, state, ctx_id| Ok(create_vao_for_ctx(vm, state, ctx_id)))
}

pub(crate) fn gl_delete_vertex_array(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| { delete_vao_for_ctx(vm, state, ctx_id, val); Ok(JsValue::UNDEFINED) })
}

pub(crate) fn gl_is_vertex_array(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| Ok(JsValue::from_bool(is_vao_for_ctx(vm, state, ctx_id, val))))
}

pub(crate) fn gl_bind_vertex_array(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| { bind_vao_for_ctx(vm, state, ctx_id, val); Ok(JsValue::UNDEFINED) })
}

pub(crate) fn gl_enable_vertex_attrib_array(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let idx = cx.to_uint32(arg(args, 0))? as usize;
    with_ctx_mut(cx, this, |_, ctx| {
        if !ctx.is_lost() {
            if idx >= MAX_VERTEX_ATTRIBS { ctx.record_error(gl::INVALID_VALUE); }
            else { ctx.current_vao_mut().attribs[idx].enabled = true; }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_disable_vertex_attrib_array(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let idx = cx.to_uint32(arg(args, 0))? as usize;
    with_ctx_mut(cx, this, |_, ctx| {
        if !ctx.is_lost() {
            if idx >= MAX_VERTEX_ATTRIBS { ctx.record_error(gl::INVALID_VALUE); }
            else { ctx.current_vao_mut().attribs[idx].enabled = false; }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_vertex_attrib_pointer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let idx = cx.to_uint32(arg(args, 0))? as usize;
    let size = cx.to_int32(arg(args, 1))?;
    let ty = cx.to_uint32(arg(args, 2))?;
    let normalized = cx.vm.truthy(arg(args, 3));
    let stride = cx.to_int32(arg(args, 4))?;
    let offset = cx.to_number(arg(args, 5))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if idx >= MAX_VERTEX_ATTRIBS || !(1..=4).contains(&size) || stride < 0 || stride > 255 || offset < 0.0 {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::UNDEFINED);
        }
        let valid_ty = matches!(ty, gl::BYTE | gl::UNSIGNED_BYTE | gl::SHORT | gl::UNSIGNED_SHORT | gl::FLOAT)
            || (ctx.is_webgl2 && matches!(ty, gl::HALF_FLOAT | gl::INT | gl::UNSIGNED_INT | gl::INT_2_10_10_10_REV | gl::UNSIGNED_INT_2_10_10_10_REV));
        if !valid_ty { ctx.record_error(gl::INVALID_ENUM); return Ok(JsValue::UNDEFINED); }
        let Some(buf) = ctx.array_buffer else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); };
        let a = &mut ctx.current_vao_mut().attribs[idx];
        a.buffer = Some(buf); a.size = size as u32; a.ty = ty;
        a.normalized = normalized; a.integer = false; a.stride = stride as u32; a.offset = offset as u64;
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_vertex_attrib_i_pointer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let idx = cx.to_uint32(arg(args, 0))? as usize;
    let size = cx.to_int32(arg(args, 1))?;
    let ty = cx.to_uint32(arg(args, 2))?;
    let stride = cx.to_int32(arg(args, 3))?;
    let offset = cx.to_number(arg(args, 4))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if idx >= MAX_VERTEX_ATTRIBS || !(1..=4).contains(&size) || stride < 0 || stride > 255 || offset < 0.0 {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::UNDEFINED);
        }
        if !matches!(ty, gl::BYTE | gl::UNSIGNED_BYTE | gl::SHORT | gl::UNSIGNED_SHORT | gl::INT | gl::UNSIGNED_INT) {
            ctx.record_error(gl::INVALID_ENUM);
            return Ok(JsValue::UNDEFINED);
        }
        let Some(buf) = ctx.array_buffer else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); };
        let a = &mut ctx.current_vao_mut().attribs[idx];
        a.buffer = Some(buf); a.size = size as u32; a.ty = ty;
        a.normalized = false; a.integer = true; a.stride = stride as u32; a.offset = offset as u64;
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_vertex_attrib_divisor(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let idx = cx.to_uint32(arg(args, 0))? as usize;
    let divisor = cx.to_uint32(arg(args, 1))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if !ctx.is_lost() {
            if idx >= MAX_VERTEX_ATTRIBS { ctx.record_error(gl::INVALID_VALUE); }
            else { ctx.current_vao_mut().attribs[idx].divisor = divisor; }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_vertex_attrib_f<const N: usize>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let idx = cx.to_uint32(arg(args, 0))? as usize;
    let mut vals = [0.0f32, 0.0, 0.0, 1.0];
    for (i, slot) in vals.iter_mut().enumerate().take(N) {
        *slot = cx.to_number(arg(args, i + 1))? as f32;
    }
    with_ctx_mut(cx, this, |_, ctx| {
        if !ctx.is_lost() {
            if idx >= MAX_VERTEX_ATTRIBS { ctx.record_error(gl::INVALID_VALUE); }
            else { ctx.generic_attribs[idx] = vals; }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_vertex_attrib_fv<const N: usize>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let idx = cx.to_uint32(arg(args, 0))? as usize;
    let seq = read_number_seq_f32(cx, arg(args, 1))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if idx >= MAX_VERTEX_ATTRIBS { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); }
        let Some(v) = seq.filter(|s| s.len() >= N) else { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); };
        let mut vals = [0.0f32, 0.0, 0.0, 1.0];
        vals[..N].copy_from_slice(&v[..N]);
        ctx.generic_attribs[idx] = vals;
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_vertex_attrib_i4i(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let idx = cx.to_uint32(arg(args, 0))? as usize;
    let v = [
        f32::from_bits(cx.to_int32(arg(args, 1))? as u32), f32::from_bits(cx.to_int32(arg(args, 2))? as u32),
        f32::from_bits(cx.to_int32(arg(args, 3))? as u32), f32::from_bits(cx.to_int32(arg(args, 4))? as u32),
    ];
    with_ctx_mut(cx, this, |_, ctx| {
        if !ctx.is_lost() {
            if idx >= MAX_VERTEX_ATTRIBS { ctx.record_error(gl::INVALID_VALUE); } else { ctx.generic_attribs[idx] = v; }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_vertex_attrib_i4ui(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let idx = cx.to_uint32(arg(args, 0))? as usize;
    let v = [
        f32::from_bits(cx.to_uint32(arg(args, 1))?), f32::from_bits(cx.to_uint32(arg(args, 2))?),
        f32::from_bits(cx.to_uint32(arg(args, 3))?), f32::from_bits(cx.to_uint32(arg(args, 4))?),
    ];
    with_ctx_mut(cx, this, |_, ctx| {
        if !ctx.is_lost() {
            if idx >= MAX_VERTEX_ATTRIBS { ctx.record_error(gl::INVALID_VALUE); } else { ctx.generic_attribs[idx] = v; }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_vertex_attrib_i4iv(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let idx = cx.to_uint32(arg(args, 0))? as usize;
    let seq = read_number_seq_i32(cx, arg(args, 1))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if !ctx.is_lost() {
            if idx >= MAX_VERTEX_ATTRIBS || seq.as_ref().is_none_or(|s| s.len() < 4) { ctx.record_error(gl::INVALID_VALUE); }
            else if let Some(s) = seq {
                ctx.generic_attribs[idx] = [f32::from_bits(s[0] as u32), f32::from_bits(s[1] as u32), f32::from_bits(s[2] as u32), f32::from_bits(s[3] as u32)];
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_vertex_attrib_i4uiv(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let idx = cx.to_uint32(arg(args, 0))? as usize;
    let seq = read_number_seq_u32(cx, arg(args, 1))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if !ctx.is_lost() {
            if idx >= MAX_VERTEX_ATTRIBS || seq.as_ref().is_none_or(|s| s.len() < 4) { ctx.record_error(gl::INVALID_VALUE); }
            else if let Some(s) = seq {
                ctx.generic_attribs[idx] = [f32::from_bits(s[0]), f32::from_bits(s[1]), f32::from_bits(s[2]), f32::from_bits(s[3])];
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_get_vertex_attrib(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let idx = cx.to_uint32(arg(args, 0))? as usize;
    let pname = cx.to_uint32(arg(args, 1))?;
    with_ctx_mut(cx, this, |vm, ctx| {
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        if idx >= MAX_VERTEX_ATTRIBS { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::NULL); }
        let a = ctx.current_vao().attribs[idx];
        match pname {
            gl::VERTEX_ATTRIB_ARRAY_ENABLED => Ok(JsValue::from_bool(a.enabled)),
            gl::VERTEX_ATTRIB_ARRAY_SIZE => Ok(JsValue::from_i32(a.size as i32)),
            gl::VERTEX_ATTRIB_ARRAY_STRIDE => Ok(JsValue::from_i32(a.stride as i32)),
            gl::VERTEX_ATTRIB_ARRAY_TYPE => Ok(JsValue::from_i32(a.ty as i32)),
            gl::VERTEX_ATTRIB_ARRAY_NORMALIZED => Ok(JsValue::from_bool(a.normalized)),
            gl::VERTEX_ATTRIB_ARRAY_INTEGER if ctx.is_webgl2 => Ok(JsValue::from_bool(a.integer)),
            gl::VERTEX_ATTRIB_ARRAY_DIVISOR if ctx.is_webgl2 || ctx.enabled_extensions.contains("ANGLE_instanced_arrays") => {
                Ok(JsValue::from_i32(a.divisor as i32))
            }
            gl::VERTEX_ATTRIB_ARRAY_BUFFER_BINDING => Ok(a.buffer.and_then(|id| ctx.buffers.get(&id)).and_then(|b| b.js_obj).map_or(JsValue::NULL, JsValue::from_obj)),
            gl::CURRENT_VERTEX_ATTRIB => Ok(JsValue::from_obj(make_float32_array(vm, &ctx.generic_attribs[idx]))),
            _ => { ctx.record_error(gl::INVALID_ENUM); Ok(JsValue::NULL) }
        }
    })
}

pub(crate) fn gl_get_vertex_attrib_offset(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let idx = cx.to_uint32(arg(args, 0))? as usize;
    let pname = cx.to_uint32(arg(args, 1))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() { return Ok(JsValue::from_i32(0)); }
        if idx >= MAX_VERTEX_ATTRIBS { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::from_i32(0)); }
        if pname != gl::VERTEX_ATTRIB_ARRAY_POINTER { ctx.record_error(gl::INVALID_ENUM); return Ok(JsValue::from_i32(0)); }
        Ok(JsValue::number(ctx.current_vao().attribs[idx].offset as f64))
    })
}
