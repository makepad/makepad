//! WebGL VAOs and vertex attribute state bindings (shared with OES_vertex_array_object & ANGLE_instanced_arrays).

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};

use crate::constants as gl;
use crate::scalar::{components, GlScalar, Sequence};
use crate::state::{GlVao, WebGlContext, MAX_VERTEX_ATTRIBS};
use crate::{
    arg, make_res_obj, opt_res_handle, update_ctx, with_active_ctx, with_bindings, with_ext_ctx,
    ExtensionReturn, ResKind, WebGlBindings,
};

/// Core and OES share all VAO operations, but accept different receivers.
fn with_vao_ctx<const OES: bool>(
    cx: &mut JsContext<'_>, this: JsValue, returns: ExtensionReturn,
    f: impl FnOnce(&mut Vm, &mut WebGlBindings, &mut WebGlContext) -> JsResult<JsValue>,
) -> JsResult<JsValue> {
    if OES {
        with_ext_ctx(cx, this, "OES_vertex_array_object", returns, f)
    } else {
        with_bindings(cx, this, f)
    }
}

pub(crate) fn gl_create_vertex_array<const OES: bool>(
    cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue],
) -> JsResult<JsValue> {
    with_vao_ctx::<OES>(cx, this, ExtensionReturn::VertexArray, |vm, bindings, ctx| {
        let lost = ctx.is_lost();
        let id = ctx.reserve(ResKind::Vao);
        let obj = make_res_obj(vm, bindings, ResKind::Vao, ctx.id, id);
        if !lost {
            ctx.vaos.insert(id, GlVao { js_obj: Some(obj), ..Default::default() });
        }
        Ok(JsValue::from_obj(obj))
    })
}

pub(crate) fn gl_is_vertex_array<const OES: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    with_vao_ctx::<OES>(cx, this, ExtensionReturn::Boolean, |vm, bindings, ctx| {
        let handle = opt_res_handle(vm, bindings, ResKind::Vao, arg(args, 0))?;
        let live = !ctx.is_lost() && handle.is_some_and(|(owner, id)| {
            owner == ctx.id && ctx.vaos.get(&id).is_some_and(|vao| vao.ever_bound)
        });
        Ok(JsValue::from_bool(live))
    })
}

pub(crate) fn gl_delete_vertex_array<const OES: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    with_vao_ctx::<OES>(cx, this, ExtensionReturn::Void, |vm, bindings, ctx| {
        let handle = opt_res_handle(vm, bindings, ResKind::Vao, arg(args, 0))?;
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        let Some((owner, id)) = handle else { return Ok(JsValue::UNDEFINED); };
        if owner != ctx.id {
            ctx.record_error(gl::INVALID_OPERATION);
            return Ok(JsValue::UNDEFINED);
        }
        if let Some(vao) = ctx.vaos.remove(&id) {
            ctx.release_deleted_buffer(vao.element_array_buffer);
            for a in vao.attribs { ctx.release_deleted_buffer(a.buffer); }
        }
        if ctx.current_vao == id { ctx.current_vao = 0; }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_bind_vertex_array<const OES: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    with_vao_ctx::<OES>(cx, this, ExtensionReturn::Void, |vm, bindings, ctx| {
        let handle = opt_res_handle(vm, bindings, ResKind::Vao, arg(args, 0))?;
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        let (owner, id) = handle.unwrap_or((ctx.id, 0));
        if owner != ctx.id {
            ctx.record_error(gl::INVALID_OPERATION);
        } else if id == 0 {
            ctx.current_vao = 0;
        } else if let Some(vao) = ctx.vaos.get_mut(&id) {
            vao.ever_bound = true;
            ctx.current_vao = id;
        } else {
            ctx.record_error(gl::INVALID_OPERATION);
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_set_vertex_attrib_enabled<const ON: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let idx = cx.to_uint32(arg(args, 0))? as usize;
    update_ctx(cx, this, |ctx| {
        if idx >= MAX_VERTEX_ATTRIBS { ctx.record_error(gl::INVALID_VALUE); }
        else { ctx.current_vao_mut().attribs[idx].enabled = ON; }
    })
}

pub(crate) fn gl_vertex_attrib_pointer<const INTEGER: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let idx = cx.to_uint32(arg(args, 0))? as usize;
    let size = cx.to_int32(arg(args, 1))?;
    let ty = cx.to_uint32(arg(args, 2))?;
    let normalized = !INTEGER && cx.vm.truthy(arg(args, 3));
    let stride_arg = if INTEGER { 3 } else { 4 };
    let stride = cx.to_int32(arg(args, stride_arg))?;
    let offset = cx.to_number(arg(args, stride_arg + 1))?;
    update_ctx(cx, this, |ctx| {
        if idx >= MAX_VERTEX_ATTRIBS || !(1..=4).contains(&size) || !(0..=255).contains(&stride) || offset < 0.0 {
            return ctx.record_error(gl::INVALID_VALUE);
        }
        let packed = matches!(ty, gl::INT_2_10_10_10_REV | gl::UNSIGNED_INT_2_10_10_10_REV);
        let valid = match ty {
            gl::BYTE | gl::UNSIGNED_BYTE | gl::SHORT | gl::UNSIGNED_SHORT => true,
            gl::INT | gl::UNSIGNED_INT => INTEGER || ctx.is_webgl2,
            gl::FLOAT => !INTEGER,
            _ => !INTEGER && ctx.is_webgl2 && (ty == gl::HALF_FLOAT || packed),
        };
        if !valid { return ctx.record_error(gl::INVALID_ENUM); }
        if (packed && size != 4) || !attrib_pointer_ok(ctx.array_buffer, ty, stride, offset) {
            return ctx.record_error(gl::INVALID_OPERATION);
        }
        let buffer = ctx.array_buffer;
        let attrib = &mut ctx.current_vao_mut().attribs[idx];
        let old = std::mem::replace(&mut attrib.buffer, buffer);
        attrib.size = size as u32;
        attrib.ty = ty;
        attrib.normalized = normalized;
        attrib.integer = INTEGER;
        attrib.stride = stride as u32;
        attrib.offset = offset as u64;
        ctx.release_deleted_buffer(old);
    })
}

fn attrib_pointer_ok(buffer: Option<u64>, ty: u32, stride: i32, offset: f64) -> bool {
    let elem: u64 = match ty {
        gl::BYTE | gl::UNSIGNED_BYTE => 1,
        gl::SHORT | gl::UNSIGNED_SHORT | gl::HALF_FLOAT | gl::HALF_FLOAT_OES => 2,
        _ => 4,
    };
    (buffer.is_some() || offset == 0.0) && (offset as u64) % elem == 0 && (stride as u64) % elem == 0
}

pub(crate) fn gl_vertex_attrib_divisor(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let idx = cx.to_uint32(arg(args, 0))? as usize;
    let divisor = cx.to_uint32(arg(args, 1))?;
    update_ctx(cx, this, |ctx| {
        if idx >= MAX_VERTEX_ATTRIBS { ctx.record_error(gl::INVALID_VALUE); }
        else { ctx.current_vao_mut().attribs[idx].divisor = divisor; }
    })
}

pub(crate) fn gl_vertex_attrib<S: GlScalar, const N: usize, const VECTOR: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let idx = cx.to_uint32(arg(args, 0))? as usize;
    let values = if VECTOR {
        Sequence::ArrayLike.read::<S>(cx, arg(args, 1))?
            .and_then(|v| v.first_chunk::<N>().copied())
    } else {
        Some(components::<S, N>(cx, args, 1)?)
    };
    update_ctx(cx, this, |ctx| {
        if idx >= MAX_VERTEX_ATTRIBS { return ctx.record_error(gl::INVALID_VALUE); }
        let Some(values) = values else { return ctx.record_error(gl::INVALID_VALUE); };
        let mut attrib = [0.0f32, 0.0, 0.0, 1.0];
        for (slot, component) in attrib.iter_mut().zip(values) {
            *slot = f32::from_bits(component.word());
        }
        ctx.generic_attribs[idx] = attrib;
        ctx.generic_attrib_kinds[idx] = S::KIND;
    })
}

pub(crate) fn gl_get_vertex_attrib(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let idx = cx.to_uint32(arg(args, 0))? as usize;
    let pname = cx.to_uint32(arg(args, 1))?;
    with_active_ctx(cx, this, JsValue::NULL, |vm, ctx| {
        if idx >= MAX_VERTEX_ATTRIBS { return Err(gl::INVALID_VALUE); }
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
            gl::VERTEX_ATTRIB_ARRAY_BUFFER_BINDING => Ok(ctx.buffer_object(a.buffer)),
            gl::CURRENT_VERTEX_ATTRIB => {
                let words = ctx.generic_attribs[idx].into_iter().map(f32::to_bits);
                Ok(ctx.generic_attrib_kinds[idx].array(vm, words))
            }
            _ => Err(gl::INVALID_ENUM),
        }
    })
}

pub(crate) fn gl_get_vertex_attrib_offset(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let idx = cx.to_uint32(arg(args, 0))? as usize;
    let pname = cx.to_uint32(arg(args, 1))?;
    with_active_ctx(cx, this, JsValue::from_i32(0), |_, ctx| {
        if idx >= MAX_VERTEX_ATTRIBS { return Err(gl::INVALID_VALUE); }
        if pname != gl::VERTEX_ATTRIB_ARRAY_POINTER { return Err(gl::INVALID_ENUM); }
        Ok(JsValue::number(ctx.current_vao().attribs[idx].offset as f64))
    })
}
