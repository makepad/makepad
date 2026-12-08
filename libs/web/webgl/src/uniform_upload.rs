//! WebGL 1 & WebGL 2 uniform uploaders (`uniform*` and `uniformMatrix*`) with TypedArray zero-copy + JS Array fallback.

use makepad_js::error::JsResult;
use makepad_js::object::TypedArrayKind;
use makepad_js::{JsContext, JsValue, ObjectKind};

use crate::constants as gl;
use crate::{arg, extract_res_handle, with_ctx_and_state, with_ctx_mut, ResKind};

fn read_f32_list(cx: &mut JsContext<'_>, val: JsValue, src_off: usize, src_len: usize) -> JsResult<Option<Vec<f32>>> {
    let Some(obj) = val.as_obj() else { return Ok(None); };
    if let Some(bytes) = cx.vm.as_bytes_view(val) {
        if let ObjectKind::TypedArray { kind: TypedArrayKind::Float32, .. } = cx.vm.heap.obj(obj).kind {
            let total = bytes.len() / 4;
            if src_off > total { return Ok(None); }
            let count = if src_len == 0 { total - src_off } else { src_len };
            if src_off + count > total { return Ok(None); }
            return Ok(Some(bytes[src_off * 4..(src_off + count) * 4]
                .chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()));
        }
    }
    if let Some(elems) = cx.vm.dense_elements(obj).cloned() {
        let total = elems.len();
        if src_off > total { return Ok(None); }
        let count = if src_len == 0 { total - src_off } else { src_len };
        if src_off + count > total { return Ok(None); }
        let mut out = Vec::with_capacity(count);
        for v in &elems[src_off..src_off + count] { out.push(cx.to_number(*v)? as f32); }
        return Ok(Some(out));
    }
    let total = cx.length_of(val)?;
    if src_off > total { return Ok(None); }
    let count = if src_len == 0 { total - src_off } else { src_len };
    if src_off + count > total { return Ok(None); }
    let mut out = Vec::with_capacity(count);
    for i in src_off..src_off + count { let v = cx.get_index(val, i)?; out.push(cx.to_number(v)? as f32); }
    Ok(Some(out))
}

fn read_i32_list(cx: &mut JsContext<'_>, val: JsValue, src_off: usize, src_len: usize) -> JsResult<Option<Vec<i32>>> {
    let Some(obj) = val.as_obj() else { return Ok(None); };
    if let Some(bytes) = cx.vm.as_bytes_view(val) {
        if let ObjectKind::TypedArray { kind: TypedArrayKind::Int32, .. } = cx.vm.heap.obj(obj).kind {
            let total = bytes.len() / 4;
            if src_off > total { return Ok(None); }
            let count = if src_len == 0 { total - src_off } else { src_len };
            if src_off + count > total { return Ok(None); }
            return Ok(Some(bytes[src_off * 4..(src_off + count) * 4]
                .chunks_exact(4).map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()));
        }
    }
    if let Some(elems) = cx.vm.dense_elements(obj).cloned() {
        let total = elems.len();
        if src_off > total { return Ok(None); }
        let count = if src_len == 0 { total - src_off } else { src_len };
        if src_off + count > total { return Ok(None); }
        let mut out = Vec::with_capacity(count);
        for v in &elems[src_off..src_off + count] { out.push(cx.to_int32(*v)?); }
        return Ok(Some(out));
    }
    let total = cx.length_of(val)?;
    if src_off > total { return Ok(None); }
    let count = if src_len == 0 { total - src_off } else { src_len };
    if src_off + count > total { return Ok(None); }
    let mut out = Vec::with_capacity(count);
    for i in src_off..src_off + count { let v = cx.get_index(val, i)?; out.push(cx.to_int32(v)?); }
    Ok(Some(out))
}

fn read_u32_list(cx: &mut JsContext<'_>, val: JsValue, src_off: usize, src_len: usize) -> JsResult<Option<Vec<u32>>> {
    let Some(obj) = val.as_obj() else { return Ok(None); };
    if let Some(bytes) = cx.vm.as_bytes_view(val) {
        if let ObjectKind::TypedArray { kind: TypedArrayKind::Uint32, .. } = cx.vm.heap.obj(obj).kind {
            let total = bytes.len() / 4;
            if src_off > total { return Ok(None); }
            let count = if src_len == 0 { total - src_off } else { src_len };
            if src_off + count > total { return Ok(None); }
            return Ok(Some(bytes[src_off * 4..(src_off + count) * 4]
                .chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()));
        }
    }
    if let Some(elems) = cx.vm.dense_elements(obj).cloned() {
        let total = elems.len();
        if src_off > total { return Ok(None); }
        let count = if src_len == 0 { total - src_off } else { src_len };
        if src_off + count > total { return Ok(None); }
        let mut out = Vec::with_capacity(count);
        for v in &elems[src_off..src_off + count] { out.push(cx.to_uint32(*v)?); }
        return Ok(Some(out));
    }
    let total = cx.length_of(val)?;
    if src_off > total { return Ok(None); }
    let count = if src_len == 0 { total - src_off } else { src_len };
    if src_off + count > total { return Ok(None); }
    let mut out = Vec::with_capacity(count);
    for i in src_off..src_off + count { let v = cx.get_index(val, i)?; out.push(cx.to_uint32(v)?); }
    Ok(Some(out))
}

fn write_uniform_words(
    cx: &mut JsContext<'_>,
    this: JsValue,
    loc_val: JsValue,
    comps: usize,
    words: &[u32],
    is_sampler_int: bool,
) -> JsResult<JsValue> {
    if loc_val.is_nullish() { return Ok(JsValue::UNDEFINED); }
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let l_h = extract_res_handle(vm, state, ResKind::UniformLocation, loc_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        let Some((_, lid)) = l_h.filter(|(c, _)| *c == ctx_id) else {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED);
        };
        let Some(meta) = ctx.uniform_locations.get(&lid).cloned() else {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED);
        };
        let Some(cur_pid) = ctx.current_program else {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED);
        };
        let Some(p) = ctx.programs.get_mut(&cur_pid) else { return Ok(JsValue::UNDEFINED); };
        if meta.program_id != cur_pid || meta.link_gen != p.link_gen {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED);
        }
        let Some(u) = p.reflection.uniforms.get(meta.uniform_index).cloned() else { return Ok(JsValue::UNDEFINED); };
        if words.is_empty() || words.len() % comps != 0 {
            ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED);
        }
        let elem_count = (words.len() / comps).min((u.size.max(1) - meta.array_element) as usize);
        if let Some(slot) = u.sampler_slot {
            if is_sampler_int && comps == 1 {
                for (i, &w) in words.iter().enumerate().take(elem_count) {
                    p.sampler_units.insert(slot + meta.array_element + i as u32, w);
                }
            }
            return Ok(JsValue::UNDEFINED);
        }
        let stride = if u.array_stride > 0 { u.array_stride as usize } else { (comps * 4).max(16) };
        for i in 0..elem_count {
            let base = u.byte_offset as usize + (meta.array_element as usize + i) * stride;
            for c in 0..comps {
                let pos = base + c * 4;
                if pos + 4 <= p.default_uniform_data.len() {
                    p.default_uniform_data[pos..pos + 4].copy_from_slice(&words[i * comps + c].to_le_bytes());
                }
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_uniform_f<const N: usize>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let loc = arg(args, 0);
    let mut words = [0u32; 4];
    for (i, w) in words.iter_mut().enumerate().take(N) { *w = (cx.to_number(arg(args, i + 1))? as f32).to_bits(); }
    write_uniform_words(cx, this, loc, N, &words[..N], false)
}

pub(crate) fn gl_uniform_fv<const N: usize>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let loc = arg(args, 0);
    let off = if args.len() >= 3 && !arg(args, 2).is_undefined() { cx.to_uint32(arg(args, 2))? as usize } else { 0 };
    let len = if args.len() >= 4 && !arg(args, 3).is_undefined() { cx.to_uint32(arg(args, 3))? as usize } else { 0 };
    let Some(vals) = read_f32_list(cx, arg(args, 1), off, len)? else {
        return with_ctx_mut(cx, this, |_, ctx| { ctx.record_error(gl::INVALID_VALUE); Ok(JsValue::UNDEFINED) });
    };
    let words: Vec<u32> = vals.into_iter().map(f32::to_bits).collect();
    write_uniform_words(cx, this, loc, N, &words, false)
}

pub(crate) fn gl_uniform_i<const N: usize>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let loc = arg(args, 0);
    let mut words = [0u32; 4];
    for (i, w) in words.iter_mut().enumerate().take(N) { *w = cx.to_int32(arg(args, i + 1))? as u32; }
    write_uniform_words(cx, this, loc, N, &words[..N], N == 1)
}

pub(crate) fn gl_uniform_iv<const N: usize>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let loc = arg(args, 0);
    let off = if args.len() >= 3 && !arg(args, 2).is_undefined() { cx.to_uint32(arg(args, 2))? as usize } else { 0 };
    let len = if args.len() >= 4 && !arg(args, 3).is_undefined() { cx.to_uint32(arg(args, 3))? as usize } else { 0 };
    let Some(vals) = read_i32_list(cx, arg(args, 1), off, len)? else {
        return with_ctx_mut(cx, this, |_, ctx| { ctx.record_error(gl::INVALID_VALUE); Ok(JsValue::UNDEFINED) });
    };
    let words: Vec<u32> = vals.into_iter().map(|v| v as u32).collect();
    write_uniform_words(cx, this, loc, N, &words, N == 1)
}

pub(crate) fn gl_uniform_ui<const N: usize>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let loc = arg(args, 0);
    let mut words = [0u32; 4];
    for (i, w) in words.iter_mut().enumerate().take(N) { *w = cx.to_uint32(arg(args, i + 1))?; }
    write_uniform_words(cx, this, loc, N, &words[..N], false)
}

pub(crate) fn gl_uniform_uiv<const N: usize>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let loc = arg(args, 0);
    let off = if args.len() >= 3 && !arg(args, 2).is_undefined() { cx.to_uint32(arg(args, 2))? as usize } else { 0 };
    let len = if args.len() >= 4 && !arg(args, 3).is_undefined() { cx.to_uint32(arg(args, 3))? as usize } else { 0 };
    let Some(vals) = read_u32_list(cx, arg(args, 1), off, len)? else {
        return with_ctx_mut(cx, this, |_, ctx| { ctx.record_error(gl::INVALID_VALUE); Ok(JsValue::UNDEFINED) });
    };
    write_uniform_words(cx, this, loc, N, &vals, false)
}

pub(crate) fn gl_uniform_matrix<const COLS: usize, const ROWS: usize>(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let loc_val = arg(args, 0);
    let transpose = cx.vm.truthy(arg(args, 1));
    let off = if args.len() >= 4 && !arg(args, 3).is_undefined() { cx.to_uint32(arg(args, 3))? as usize } else { 0 };
    let len = if args.len() >= 5 && !arg(args, 4).is_undefined() { cx.to_uint32(arg(args, 4))? as usize } else { 0 };
    let Some(vals) = read_f32_list(cx, arg(args, 2), off, len)? else {
        return with_ctx_mut(cx, this, |_, ctx| { ctx.record_error(gl::INVALID_VALUE); Ok(JsValue::UNDEFINED) });
    };
    if loc_val.is_nullish() { return Ok(JsValue::UNDEFINED); }
    let mat_elems = COLS * ROWS;
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let l_h = extract_res_handle(vm, state, ResKind::UniformLocation, loc_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if transpose && !ctx.is_webgl2 { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); }
        if vals.is_empty() || vals.len() % mat_elems != 0 { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); }
        let Some((_, lid)) = l_h.filter(|(c, _)| *c == ctx_id) else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); };
        let Some(meta) = ctx.uniform_locations.get(&lid).cloned() else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); };
        let Some(cur_pid) = ctx.current_program else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); };
        let Some(p) = ctx.programs.get_mut(&cur_pid) else { return Ok(JsValue::UNDEFINED); };
        if meta.program_id != cur_pid || meta.link_gen != p.link_gen { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
        let Some(u) = p.reflection.uniforms.get(meta.uniform_index).cloned() else { return Ok(JsValue::UNDEFINED); };
        let col_stride = if u.matrix_stride > 0 { u.matrix_stride as usize } else { 16 };
        let arr_stride = if u.array_stride > 0 { u.array_stride as usize } else { COLS * col_stride };
        let mat_count = (vals.len() / mat_elems).min((u.size.max(1) - meta.array_element) as usize);
        for m in 0..mat_count {
            let base = u.byte_offset as usize + (meta.array_element as usize + m) * arr_stride;
            let src = &vals[m * mat_elems..(m + 1) * mat_elems];
            for col in 0..COLS {
                for row in 0..ROWS {
                    let f = if transpose { src[row * COLS + col] } else { src[col * ROWS + row] };
                    let pos = base + col * col_stride + row * 4;
                    if pos + 4 <= p.default_uniform_data.len() {
                        p.default_uniform_data[pos..pos + 4].copy_from_slice(&f.to_le_bytes());
                    }
                }
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}
