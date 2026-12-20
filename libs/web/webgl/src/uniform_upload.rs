//! WebGL 1 & WebGL 2 uniform uploaders (`uniform*` and `uniformMatrix*`) with TypedArray zero-copy + JS Array fallback.

use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue};

use crate::constants as gl;
use crate::scalar::{components, shader_kind, shape, GlScalar, ScalarKind, Sequence};
use crate::{arg, with_optional_resource, with_ctx_mut, ResKind, WebGlContext, WebGlContextId};

/// Write little-endian words at a reflected byte offset.
pub(crate) fn put_words(block: &mut [u8], off: Option<u32>, words: &[u32]) {
    let Some(dst) = off.and_then(|o| block.get_mut(o as usize..)) else { return };
    for (out, word) in dst.chunks_exact_mut(4).zip(words) {
        out.copy_from_slice(&word.to_le_bytes());
    }
}

/// Clear and blit programs use the default clip origin and depth range.
pub(crate) fn put_blit_transform(
    block: &mut [u8], rt: Option<u32>, frag_y: Option<u32>, is_2d_fbo: bool, height: u32,
) {
    let y_flip = if is_2d_fbo { -1.0 } else { 1.0 };
    put_words(block, rt, &[y_flip, height as f32, 0.0, 1.0].map(f32::to_bits));
    let fy = if is_2d_fbo { [0.0, 1.0] } else { [height as f32, -1.0] };
    put_words(block, frag_y, &fy.map(f32::to_bits));
}

/// Scalars and vectors are a single column. Matrices occupy one padded slot per column.
fn write_uniform<S: GlScalar, T: Copy>(
    ctx: &mut WebGlContext, handle: Option<(WebGlContextId, u64)>, values: &[T],
    scalar: impl Fn(T) -> S, cols: usize, rows: usize, transpose: bool,
) -> Result<JsValue, u32> {
    let width = cols * rows;
    let invalid_length = values.is_empty() || values.len() % width != 0;
    let Some((owner, id)) = handle else { return Ok(JsValue::UNDEFINED); };
    if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
    // Matrix overloads validate transpose and length before the location.
    if cols > 1 && ((transpose && !ctx.is_webgl2) || invalid_length) {
        return Err(gl::INVALID_VALUE);
    }
    let meta = ctx.uniform_locations.get(&id).filter(|_| owner == ctx.id).ok_or(gl::INVALID_OPERATION)?;
    let cur_pid = ctx.current_program.ok_or(gl::INVALID_OPERATION)?;
    let Some(p) = ctx.programs.get_mut(&cur_pid) else { return Ok(JsValue::UNDEFINED); };
    if !p.link_status || meta.program_id != cur_pid || meta.link_gen != p.link_gen {
        return Err(gl::INVALID_OPERATION);
    }
    let Some(u) = p.reflection.uniforms.get(meta.uniform_index) else { return Ok(JsValue::UNDEFINED); };
    if invalid_length {
        return Err(gl::INVALID_VALUE);
    }
    let passed = values.len() / width;
    if u.size <= 1 && !u.name.ends_with("[0]") && passed > 1 {
        return Err(gl::INVALID_OPERATION);
    }
    let count = passed.min((u.size.max(1) - meta.array_element) as usize);
    if let Some(slot) = u.sampler_slot.filter(|_| cols == 1) {
        if S::KIND != ScalarKind::Int || rows != 1 {
            return Err(gl::INVALID_OPERATION);
        }
        let max_units = (ctx.limits.max_sampled_textures_per_stage * 2)
            .min(crate::state::MAX_TEXTURE_UNITS as u32) as i32;
        let units = &values[..count];
        if units.iter().any(|&v| !(0..max_units).contains(&(scalar(v).word() as i32))) {
            return Err(gl::INVALID_VALUE);
        }
        for (i, &v) in units.iter().enumerate() {
            let index = slot + meta.array_element + i as u32;
            let sampler = p.sampler_slots.entry(index)
                .or_insert_with(|| crate::texture_sampling::SamplerSlot::new(u.var_type));
            sampler.unit = scalar(v).word();
        }
        return Ok(JsValue::UNDEFINED);
    }
    let expected = shader_kind(u.var_type);
    if shape(u.var_type) != Some((cols, rows)) || expected.is_some_and(|kind| kind != S::KIND) {
        return Err(gl::INVALID_OPERATION);
    }
    let col_stride = if cols > 1 && u.matrix_stride > 0 { u.matrix_stride as usize } else { 16 };
    let stride = if u.array_stride > 0 { u.array_stride as usize } else { cols * col_stride };
    for (i, src) in values.chunks_exact(width).take(count).enumerate() {
        let base = u.byte_offset as usize + (meta.array_element as usize + i) * stride;
        for col in 0..cols {
            for row in 0..rows {
                let pos = base + col * col_stride + row * 4;
                if pos + 4 > p.default_uniform_data.len() { continue; }
                let mut word = scalar(src[if transpose { row * cols + col } else { col * rows + row }]).word();
                if expected.is_none() {
                    word = u32::from(if S::KIND == ScalarKind::Float { f32::from_bits(word) != 0.0 } else { word != 0 });
                }
                p.default_uniform_data[pos..pos + 4].copy_from_slice(&word.to_le_bytes());
            }
        }
    }
    Ok(JsValue::UNDEFINED)
}

pub(crate) fn gl_uniform<S: GlScalar, const N: usize>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let values = components::<S, N>(cx, args, 1)?;
    with_optional_resource(cx, this, ResKind::UniformLocation, arg(args, 0), |_, ctx, handle| {
        write_uniform(ctx, handle, &values, std::convert::identity, 1, N, false)
    })
}

pub(crate) fn gl_uniform_vector<S: GlScalar, const COLS: usize, const ROWS: usize>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let transpose = COLS > 1 && cx.vm.truthy(arg(args, 1));
    let index = if COLS > 1 { 2 } else { 1 };
    let mut optional = |i| {
        let v = arg(args, i);
        if v.is_undefined() { Ok(0) } else { cx.to_uint32(v).map(|n| n as usize) }
    };
    let source = Sequence::Slice { offset: optional(index + 1)?, length: optional(index + 2)? };
    let val = arg(args, index);
    let location = arg(args, 0);
    // Offset and length conversion may run script. Only borrow the VM's bytes
    // after that conversion, and never keep them across a callback.
    if let Some(range) = Sequence::typed_words::<S>(cx.vm, val).and_then(|words| source.bounds(words.len())) {
        return with_optional_resource(cx, this, ResKind::UniformLocation, location, |vm, ctx, handle| {
            let bytes = vm.as_bytes_view(val).ok_or(gl::INVALID_VALUE)?;
            let words = bytes.as_chunks::<4>().0.get(range).ok_or(gl::INVALID_VALUE)?;
            write_uniform(ctx, handle, words, S::from_bytes, COLS, ROWS, transpose)
        });
    }
    let Some(values) = source.read::<S>(cx, val)? else {
        return with_ctx_mut(cx, this, |_, ctx| {
            ctx.record_error(gl::INVALID_VALUE);
            Ok(JsValue::UNDEFINED)
        });
    };
    with_optional_resource(cx, this, ResKind::UniformLocation, location, |_, ctx, handle| {
        write_uniform(ctx, handle, &values, std::convert::identity, COLS, ROWS, transpose)
    })
}
