//! WebGL pipeline state setters: enable/disable, blend, depth, stencil, cull, viewport, scissor, masks.

use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue};
use makepad_web_types::{GpuBlendOperation, GpuCompareFunction, GpuStencilOperation};

use crate::constants as gl;
use crate::pipeline_cache::map_blend_factor;
use crate::resources::GlEnum;
use crate::scalar::components;
use crate::params_ext::CLIP_CULL_DISTANCE;
use crate::{arg, update_ctx, with_ctx_mut};

/// Keep extension checks and the source of each flag identical for enable,
/// disable, isEnabled and getParameter. A global blend write updates every slot.
pub(crate) fn capability(ctx: &mut crate::state::WebGlContext, cap: u32, set: Option<bool>) -> Option<bool> {
    let flag = match cap {
        gl::BLEND => {
            if let Some(on) = set {
                for buffer in &mut ctx.draw_buffers { buffer.blend = on; }
            }
            return Some(ctx.draw_buffers[0].blend);
        }
        gl::CULL_FACE => &mut ctx.cull_face,
        gl::DEPTH_TEST => &mut ctx.depth_test,
        gl::DITHER => &mut ctx.dither,
        gl::POLYGON_OFFSET_FILL => &mut ctx.polygon_offset_fill,
        gl::POLYGON_OFFSET_LINE_WEBGL if ctx.enabled_extensions.contains("WEBGL_polygon_mode") => &mut ctx.polygon_offset_line,
        gl::SAMPLE_ALPHA_TO_COVERAGE => &mut ctx.sample_alpha_to_coverage,
        gl::SAMPLE_COVERAGE => &mut ctx.sample_coverage,
        gl::SCISSOR_TEST => &mut ctx.scissor_test,
        gl::STENCIL_TEST => &mut ctx.stencil_test,
        gl::RASTERIZER_DISCARD if ctx.is_webgl2 => &mut ctx.rasterizer_discard,
        gl::DEPTH_CLAMP_EXT if ctx.enabled_extensions.contains("EXT_depth_clamp") => &mut ctx.depth_clamp,
        gl::CLIP_DISTANCE0_WEBGL..=gl::CLIP_DISTANCE7_WEBGL if ctx.enabled_extensions.contains(CLIP_CULL_DISTANCE) => {
            let plane = 1 << (cap - gl::CLIP_DISTANCE0_WEBGL);
            if let Some(on) = set {
                if on { ctx.clip_planes |= plane } else { ctx.clip_planes &= !plane }
            }
            return Some(ctx.clip_planes & plane != 0);
        }
        _ => {
            ctx.record_error(gl::INVALID_ENUM);
            return None;
        }
    };
    if let Some(on) = set { *flag = on; }
    Some(*flag)
}

pub(crate) fn gl_set_enabled<const ON: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let cap = cx.to_uint32(arg(args, 0))?;
    update_ctx(cx, this, |ctx| {
        capability(ctx, cap, Some(ON));
    })
}

pub(crate) fn gl_is_enabled(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let cap = cx.to_uint32(arg(args, 0))?;
    with_ctx_mut(cx, this, |_, ctx| {
        Ok(JsValue::from_bool(!ctx.is_lost() && capability(ctx, cap, None).unwrap_or(false)))
    })
}

fn conflicting_blend_constants(src: u32, dst: u32) -> bool {
    let const_color = |f| matches!(f, gl::CONSTANT_COLOR | gl::ONE_MINUS_CONSTANT_COLOR);
    let const_alpha = |f| matches!(f, gl::CONSTANT_ALPHA | gl::ONE_MINUS_CONSTANT_ALPHA);
    (const_color(src) && const_alpha(dst)) || (const_alpha(src) && const_color(dst))
}

fn update_draw_buffers(
    cx: &mut JsContext<'_>, this: JsValue, index: Option<u32>,
    update: impl FnOnce(&mut [crate::resources::DrawBufferState], bool, bool) -> Result<(), u32>,
) -> JsResult<JsValue> {
    let apply = |ctx: &mut crate::state::WebGlContext| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        let minmax = ctx.is_webgl2 || ctx.enabled_extensions.contains("EXT_blend_minmax");
        let buffers = if let Some(i) = index {
            let limit = ctx.limits.max_color_attachments.min(ctx.draw_buffers.len() as u32);
            if i >= limit { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); }
            std::slice::from_mut(&mut ctx.draw_buffers[i as usize])
        } else { &mut ctx.draw_buffers[..] };
        if let Err(code) = update(buffers, ctx.is_webgl2, minmax) { ctx.record_error(code); }
        Ok(JsValue::UNDEFINED)
    };
    if index.is_some() {
        crate::with_ext_ctx(cx, this, "OES_draw_buffers_indexed", crate::ExtensionReturn::Void, |_, _, ctx| apply(ctx))
    } else {
        with_ctx_mut(cx, this, |_, ctx| apply(ctx))
    }
}

pub(crate) fn indexed_enable<const ON: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let [cap, index] = components::<u32, 2>(cx, args, 0)?;
    update_draw_buffers(cx, this, Some(index), |buffers, _, _| {
        if cap != gl::BLEND { return Err(gl::INVALID_ENUM); }
        buffers[0].blend = ON;
        Ok(())
    })
}

pub(crate) fn gl_blend_func<const INDEXED: bool, const SEPARATE: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let index = if INDEXED { Some(cx.to_uint32(arg(args, 0))?) } else { None };
    let i = usize::from(INDEXED);
    let [src, dst] = components::<u32, 2>(cx, args, i)?;
    let [src_alpha, dst_alpha] = if SEPARATE { components(cx, args, i + 2)? } else { [src, dst] };
    let factors = [src, dst, src_alpha, dst_alpha];
    update_draw_buffers(cx, this, index, |buffers, gl2, _| {
        if !factors.into_iter().all(|factor| map_blend_factor(factor).is_some())
            || (!gl2 && (dst == gl::SRC_ALPHA_SATURATE || dst_alpha == gl::SRC_ALPHA_SATURATE))
        {
            return Err(gl::INVALID_ENUM);
        }
        if conflicting_blend_constants(src, dst) { return Err(gl::INVALID_OPERATION); }
        for b in buffers { b.factors = factors; }
        Ok(())
    })
}

pub(crate) fn gl_blend_equation<const INDEXED: bool, const SEPARATE: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let index = if INDEXED { Some(cx.to_uint32(arg(args, 0))?) } else { None };
    let rgb = cx.to_uint32(arg(args, usize::from(INDEXED)))?;
    let alpha = if SEPARATE { cx.to_uint32(arg(args, usize::from(INDEXED)+1))? } else { rgb };
    update_draw_buffers(cx, this, index, |buffers, _, minmax| {
        let equation = |value| GpuBlendOperation::from_gl(value)
            .filter(|op| minmax || !matches!(op, GpuBlendOperation::Min | GpuBlendOperation::Max))
            .ok_or(gl::INVALID_ENUM);
        let equations = [equation(rgb)?, equation(alpha)?];
        for b in buffers { b.equations = equations; }
        Ok(())
    })
}

pub(crate) fn gl_blend_color(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let rgba = components::<f32, 4>(cx, args, 0)?;
    update_ctx(cx, this, |ctx| {
        ctx.blend_color = rgba.map(|v| v.clamp(0.0, 1.0));
    })
}

pub(crate) fn gl_color_mask<const INDEXED: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let index = if INDEXED { Some(cx.to_uint32(arg(args, 0))?) } else { None };
    let mask = std::array::from_fn(|i| cx.vm.truthy(arg(args, usize::from(INDEXED) + i)));
    update_draw_buffers(cx, this, index, |buffers, _, _| {
        for b in buffers { b.mask = mask; }
        Ok(())
    })
}

pub(crate) fn gl_depth_func(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let func = cx.to_uint32(arg(args, 0))?;
    update_ctx(cx, this, |ctx| {
        match GpuCompareFunction::from_gl(func) {
            Some(func) => ctx.depth_func = func,
            None => ctx.record_error(gl::INVALID_ENUM),
        }
    })
}

pub(crate) fn gl_depth_mask(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let flag = cx.vm.truthy(arg(args, 0));
    update_ctx(cx, this, |ctx| {
        ctx.depth_mask = flag;
    })
}

pub(crate) fn gl_depth_range(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let [raw_near, raw_far] = components::<f32, 2>(cx, args, 0)?;
    update_ctx(cx, this, |ctx| {
        if raw_near > raw_far {
            return ctx.record_error(gl::INVALID_OPERATION);
        }
        ctx.depth_range = [raw_near.clamp(0.0, 1.0), raw_far.clamp(0.0, 1.0)];
    })
}

fn stencil_face(cx: &mut JsContext<'_>, args: &[JsValue], separate: bool) -> JsResult<(u32, usize)> {
    if separate {
        Ok((cx.to_uint32(arg(args, 0))?, 1))
    } else {
        Ok((gl::FRONT_AND_BACK, 0))
    }
}

fn update_stencil<T: Copy>(
    cx: &mut JsContext<'_>, this: JsValue, face: u32, value: Option<T>,
    update: impl Fn(&mut crate::resources::StencilFaceGl, T),
) -> JsResult<JsValue> {
    update_ctx(cx, this, |ctx| {
        let Some(value) = value.filter(|_| matches!(face, gl::FRONT | gl::BACK | gl::FRONT_AND_BACK)) else {
            return ctx.record_error(gl::INVALID_ENUM);
        };
        if face != gl::BACK { update(&mut ctx.stencil_front, value); }
        if face != gl::FRONT { update(&mut ctx.stencil_back, value); }
    })
}

pub(crate) fn gl_stencil_func<const SEPARATE: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let (face, i) = stencil_face(cx, args, SEPARATE)?;
    let func = cx.to_uint32(arg(args, i))?;
    let ref_val = cx.to_int32(arg(args, i + 1))?;
    let mask = cx.to_uint32(arg(args, i + 2))?;
    update_stencil(cx, this, face, GpuCompareFunction::from_gl(func), |stencil, func| {
        stencil.ops.compare = func;
        stencil.ref_val = ref_val;
        stencil.value_mask = mask;
    })
}

pub(crate) fn gl_stencil_mask<const SEPARATE: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let (face, i) = stencil_face(cx, args, SEPARATE)?;
    let mask = cx.to_uint32(arg(args, i))?;
    update_stencil(cx, this, face, Some(mask), |stencil, mask| stencil.write_mask = mask)
}

pub(crate) fn gl_stencil_op<const SEPARATE: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let (face, i) = stencil_face(cx, args, SEPARATE)?;
    let ops = match components::<u32, 3>(cx, args, i)?.map(GpuStencilOperation::from_gl) {
        [Some(fail), Some(zfail), Some(zpass)] => Some([fail, zfail, zpass]),
        _ => None,
    };
    update_stencil(cx, this, face, ops, |stencil, [fail, zfail, zpass]| {
        stencil.ops.fail_op = fail;
        stencil.ops.depth_fail_op = zfail;
        stencil.ops.pass_op = zpass;
    })
}

pub(crate) fn gl_cull_face(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mode = cx.to_uint32(arg(args, 0))?;
    update_ctx(cx, this, |ctx| {
        if matches!(mode, gl::FRONT | gl::BACK | gl::FRONT_AND_BACK) {
            ctx.cull_face_mode = mode;
        } else {
            ctx.record_error(gl::INVALID_ENUM);
        }
    })
}

pub(crate) fn gl_front_face(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mode = cx.to_uint32(arg(args, 0))?;
    update_ctx(cx, this, |ctx| {
        if matches!(mode, gl::CW | gl::CCW) {
            ctx.front_face = mode;
        } else {
            ctx.record_error(gl::INVALID_ENUM);
        }
    })
}

pub(crate) fn gl_polygon_offset(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let [factor, units] = components::<f32, 2>(cx, args, 0)?;
    update_ctx(cx, this, |ctx| {
        ctx.polygon_offset_factor = factor;
        ctx.polygon_offset_units = units;
        ctx.polygon_offset_clamp = 0.0;
    })
}

pub(crate) fn gl_set_rect<const VIEWPORT: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let [x, y, w, h] = components::<i32, 4>(cx, args, 0)?;
    update_ctx(cx, this, |ctx| {
        if w < 0 || h < 0 {
            return ctx.record_error(gl::INVALID_VALUE);
        }
        if VIEWPORT {
            let max_dim = ctx.limits.max_texture_dim_2d as i32;
            ctx.viewport = [x, y, w.min(max_dim), h.min(max_dim)];
        } else {
            ctx.scissor_box = [x, y, w, h];
        }
    })
}

pub(crate) fn gl_line_width(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let width = cx.to_number(arg(args, 0))? as f32;
    update_ctx(cx, this, |ctx| {
        if !width.is_finite() || width <= 0.0 {
            return ctx.record_error(gl::INVALID_VALUE);
        }
        ctx.line_width = width;
    })
}

pub(crate) fn gl_sample_coverage(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let value = (cx.to_number(arg(args, 0))? as f32).clamp(0.0, 1.0);
    let invert = cx.vm.truthy(arg(args, 1));
    update_ctx(cx, this, |ctx| {
        ctx.sample_coverage_value = value;
        ctx.sample_coverage_invert = invert;
    })
}

pub(crate) fn gl_hint(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let [target, mode] = components::<u32, 2>(cx, args, 0)?;
    update_ctx(cx, this, |ctx| {
        if !matches!(mode, gl::DONT_CARE | gl::FASTEST | gl::NICEST) {
            return ctx.record_error(gl::INVALID_ENUM);
        }
        match target {
            gl::GENERATE_MIPMAP_HINT => ctx.generate_mipmap_hint = mode,
            gl::FRAGMENT_SHADER_DERIVATIVE_HINT
                if ctx.is_webgl2 || ctx.enabled_extensions.contains("OES_standard_derivatives") =>
            {
                ctx.fragment_derivative_hint = mode;
            }
            _ => ctx.record_error(gl::INVALID_ENUM),
        }
    })
}
