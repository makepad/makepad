//! WebGL pipeline state setters: enable/disable, blend, depth, stencil, cull, viewport, scissor, masks.

use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue};

use crate::constants as gl;
use crate::{arg, with_ctx_mut};

fn set_cap(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue], on: bool) -> JsResult<JsValue> {
    let cap = cx.to_uint32(arg(args, 0))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() {
            return Ok(JsValue::UNDEFINED);
        }
        match cap {
            gl::BLEND => ctx.blend = on,
            gl::CULL_FACE => ctx.cull_face = on,
            gl::DEPTH_TEST => ctx.depth_test = on,
            gl::DITHER => ctx.dither = on,
            gl::POLYGON_OFFSET_FILL => ctx.polygon_offset_fill = on,
            gl::SAMPLE_ALPHA_TO_COVERAGE => ctx.sample_alpha_to_coverage = on,
            gl::SAMPLE_COVERAGE => ctx.sample_coverage = on,
            gl::SCISSOR_TEST => ctx.scissor_test = on,
            gl::STENCIL_TEST => ctx.stencil_test = on,
            gl::RASTERIZER_DISCARD if ctx.is_webgl2 => ctx.rasterizer_discard = on,
            _ => ctx.record_error(gl::INVALID_ENUM),
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_enable(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    set_cap(cx, this, args, true)
}

pub(crate) fn gl_disable(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    set_cap(cx, this, args, false)
}

pub(crate) fn gl_is_enabled(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let cap = cx.to_uint32(arg(args, 0))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() {
            return Ok(JsValue::FALSE);
        }
        let val = match cap {
            gl::BLEND => ctx.blend,
            gl::CULL_FACE => ctx.cull_face,
            gl::DEPTH_TEST => ctx.depth_test,
            gl::DITHER => ctx.dither,
            gl::POLYGON_OFFSET_FILL => ctx.polygon_offset_fill,
            gl::SAMPLE_ALPHA_TO_COVERAGE => ctx.sample_alpha_to_coverage,
            gl::SAMPLE_COVERAGE => ctx.sample_coverage,
            gl::SCISSOR_TEST => ctx.scissor_test,
            gl::STENCIL_TEST => ctx.stencil_test,
            gl::RASTERIZER_DISCARD if ctx.is_webgl2 => ctx.rasterizer_discard,
            _ => {
                ctx.record_error(gl::INVALID_ENUM);
                false
            }
        };
        Ok(JsValue::from_bool(val))
    })
}

fn valid_blend_factor(f: u32) -> bool {
    matches!(
        f,
        gl::ZERO
            | gl::ONE
            | gl::SRC_COLOR
            | gl::ONE_MINUS_SRC_COLOR
            | gl::DST_COLOR
            | gl::ONE_MINUS_DST_COLOR
            | gl::SRC_ALPHA
            | gl::ONE_MINUS_SRC_ALPHA
            | gl::DST_ALPHA
            | gl::ONE_MINUS_DST_ALPHA
            | gl::CONSTANT_COLOR
            | gl::ONE_MINUS_CONSTANT_COLOR
            | gl::CONSTANT_ALPHA
            | gl::ONE_MINUS_CONSTANT_ALPHA
            | gl::SRC_ALPHA_SATURATE
    )
}

fn valid_blend_eq(eq: u32, allow_minmax: bool) -> bool {
    matches!(eq, gl::FUNC_ADD | gl::FUNC_SUBTRACT | gl::FUNC_REVERSE_SUBTRACT)
        || (allow_minmax && matches!(eq, gl::MIN | gl::MAX))
}

fn valid_compare_func(f: u32) -> bool {
    matches!(
        f,
        gl::NEVER | gl::LESS | gl::EQUAL | gl::LEQUAL | gl::GREATER | gl::NOTEQUAL | gl::GEQUAL | gl::ALWAYS
    )
}

fn valid_stencil_op(op: u32) -> bool {
    matches!(
        op,
        gl::KEEP | gl::ZERO | gl::REPLACE | gl::INCR | gl::INCR_WRAP | gl::DECR | gl::DECR_WRAP | gl::INVERT
    )
}

pub(crate) fn gl_blend_func(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let sfactor = cx.to_uint32(arg(args, 0))?;
    let dfactor = cx.to_uint32(arg(args, 1))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() {
            return Ok(JsValue::UNDEFINED);
        }
        if !valid_blend_factor(sfactor) || !valid_blend_factor(dfactor) {
            ctx.record_error(gl::INVALID_ENUM);
            return Ok(JsValue::UNDEFINED);
        }
        ctx.blend_src_rgb = sfactor;
        ctx.blend_dst_rgb = dfactor;
        ctx.blend_src_alpha = sfactor;
        ctx.blend_dst_alpha = dfactor;
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_blend_func_separate(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let src_rgb = cx.to_uint32(arg(args, 0))?;
    let dst_rgb = cx.to_uint32(arg(args, 1))?;
    let src_a = cx.to_uint32(arg(args, 2))?;
    let dst_a = cx.to_uint32(arg(args, 3))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() {
            return Ok(JsValue::UNDEFINED);
        }
        if !valid_blend_factor(src_rgb)
            || !valid_blend_factor(dst_rgb)
            || !valid_blend_factor(src_a)
            || !valid_blend_factor(dst_a)
        {
            ctx.record_error(gl::INVALID_ENUM);
            return Ok(JsValue::UNDEFINED);
        }
        ctx.blend_src_rgb = src_rgb;
        ctx.blend_dst_rgb = dst_rgb;
        ctx.blend_src_alpha = src_a;
        ctx.blend_dst_alpha = dst_a;
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_blend_equation(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mode = cx.to_uint32(arg(args, 0))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() {
            return Ok(JsValue::UNDEFINED);
        }
        let minmax = ctx.is_webgl2 || ctx.enabled_extensions.contains("EXT_blend_minmax");
        if !valid_blend_eq(mode, minmax) {
            ctx.record_error(gl::INVALID_ENUM);
            return Ok(JsValue::UNDEFINED);
        }
        ctx.blend_eq_rgb = mode;
        ctx.blend_eq_alpha = mode;
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_blend_equation_separate(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mode_rgb = cx.to_uint32(arg(args, 0))?;
    let mode_a = cx.to_uint32(arg(args, 1))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() {
            return Ok(JsValue::UNDEFINED);
        }
        let minmax = ctx.is_webgl2 || ctx.enabled_extensions.contains("EXT_blend_minmax");
        if !valid_blend_eq(mode_rgb, minmax) || !valid_blend_eq(mode_a, minmax) {
            ctx.record_error(gl::INVALID_ENUM);
            return Ok(JsValue::UNDEFINED);
        }
        ctx.blend_eq_rgb = mode_rgb;
        ctx.blend_eq_alpha = mode_a;
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_blend_color(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let r = cx.to_number(arg(args, 0))? as f32;
    let g = cx.to_number(arg(args, 1))? as f32;
    let b = cx.to_number(arg(args, 2))? as f32;
    let a = cx.to_number(arg(args, 3))? as f32;
    with_ctx_mut(cx, this, |_, ctx| {
        if !ctx.is_lost() {
            ctx.blend_color = [r, g, b, a];
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_color_mask(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let r = cx.vm.truthy(arg(args, 0));
    let g = cx.vm.truthy(arg(args, 1));
    let b = cx.vm.truthy(arg(args, 2));
    let a = cx.vm.truthy(arg(args, 3));
    with_ctx_mut(cx, this, |_, ctx| {
        if !ctx.is_lost() {
            ctx.color_mask = [r, g, b, a];
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_depth_func(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let func = cx.to_uint32(arg(args, 0))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() {
            return Ok(JsValue::UNDEFINED);
        }
        if !valid_compare_func(func) {
            ctx.record_error(gl::INVALID_ENUM);
            return Ok(JsValue::UNDEFINED);
        }
        ctx.depth_func = func;
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_depth_mask(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let flag = cx.vm.truthy(arg(args, 0));
    with_ctx_mut(cx, this, |_, ctx| {
        if !ctx.is_lost() {
            ctx.depth_mask = flag;
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_depth_range(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let znear = (cx.to_number(arg(args, 0))? as f32).clamp(0.0, 1.0);
    let zfar = (cx.to_number(arg(args, 1))? as f32).clamp(0.0, 1.0);
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() {
            return Ok(JsValue::UNDEFINED);
        }
        if znear > zfar {
            ctx.record_error(gl::INVALID_OPERATION);
            return Ok(JsValue::UNDEFINED);
        }
        ctx.depth_range = [znear, zfar];
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_stencil_func(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let func = cx.to_uint32(arg(args, 0))?;
    let ref_val = cx.to_int32(arg(args, 1))?;
    let mask = cx.to_uint32(arg(args, 2))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() {
            return Ok(JsValue::UNDEFINED);
        }
        if !valid_compare_func(func) {
            ctx.record_error(gl::INVALID_ENUM);
            return Ok(JsValue::UNDEFINED);
        }
        ctx.stencil_front.func = func;
        ctx.stencil_front.ref_val = ref_val;
        ctx.stencil_front.value_mask = mask;
        ctx.stencil_back.func = func;
        ctx.stencil_back.ref_val = ref_val;
        ctx.stencil_back.value_mask = mask;
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_stencil_func_separate(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let face = cx.to_uint32(arg(args, 0))?;
    let func = cx.to_uint32(arg(args, 1))?;
    let ref_val = cx.to_int32(arg(args, 2))?;
    let mask = cx.to_uint32(arg(args, 3))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() {
            return Ok(JsValue::UNDEFINED);
        }
        if !valid_compare_func(func) || !matches!(face, gl::FRONT | gl::BACK | gl::FRONT_AND_BACK) {
            ctx.record_error(gl::INVALID_ENUM);
            return Ok(JsValue::UNDEFINED);
        }
        if matches!(face, gl::FRONT | gl::FRONT_AND_BACK) {
            ctx.stencil_front.func = func;
            ctx.stencil_front.ref_val = ref_val;
            ctx.stencil_front.value_mask = mask;
        }
        if matches!(face, gl::BACK | gl::FRONT_AND_BACK) {
            ctx.stencil_back.func = func;
            ctx.stencil_back.ref_val = ref_val;
            ctx.stencil_back.value_mask = mask;
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_stencil_mask(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mask = cx.to_uint32(arg(args, 0))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if !ctx.is_lost() {
            ctx.stencil_front.write_mask = mask;
            ctx.stencil_back.write_mask = mask;
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_stencil_mask_separate(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let face = cx.to_uint32(arg(args, 0))?;
    let mask = cx.to_uint32(arg(args, 1))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() {
            return Ok(JsValue::UNDEFINED);
        }
        match face {
            gl::FRONT => ctx.stencil_front.write_mask = mask,
            gl::BACK => ctx.stencil_back.write_mask = mask,
            gl::FRONT_AND_BACK => {
                ctx.stencil_front.write_mask = mask;
                ctx.stencil_back.write_mask = mask;
            }
            _ => ctx.record_error(gl::INVALID_ENUM),
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_stencil_op(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let fail = cx.to_uint32(arg(args, 0))?;
    let zfail = cx.to_uint32(arg(args, 1))?;
    let zpass = cx.to_uint32(arg(args, 2))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() {
            return Ok(JsValue::UNDEFINED);
        }
        if !valid_stencil_op(fail) || !valid_stencil_op(zfail) || !valid_stencil_op(zpass) {
            ctx.record_error(gl::INVALID_ENUM);
            return Ok(JsValue::UNDEFINED);
        }
        ctx.stencil_front.fail = fail;
        ctx.stencil_front.zfail = zfail;
        ctx.stencil_front.zpass = zpass;
        ctx.stencil_back.fail = fail;
        ctx.stencil_back.zfail = zfail;
        ctx.stencil_back.zpass = zpass;
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_stencil_op_separate(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let face = cx.to_uint32(arg(args, 0))?;
    let fail = cx.to_uint32(arg(args, 1))?;
    let zfail = cx.to_uint32(arg(args, 2))?;
    let zpass = cx.to_uint32(arg(args, 3))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() {
            return Ok(JsValue::UNDEFINED);
        }
        if !matches!(face, gl::FRONT | gl::BACK | gl::FRONT_AND_BACK)
            || !valid_stencil_op(fail)
            || !valid_stencil_op(zfail)
            || !valid_stencil_op(zpass)
        {
            ctx.record_error(gl::INVALID_ENUM);
            return Ok(JsValue::UNDEFINED);
        }
        if matches!(face, gl::FRONT | gl::FRONT_AND_BACK) {
            ctx.stencil_front.fail = fail;
            ctx.stencil_front.zfail = zfail;
            ctx.stencil_front.zpass = zpass;
        }
        if matches!(face, gl::BACK | gl::FRONT_AND_BACK) {
            ctx.stencil_back.fail = fail;
            ctx.stencil_back.zfail = zfail;
            ctx.stencil_back.zpass = zpass;
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_cull_face(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mode = cx.to_uint32(arg(args, 0))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() {
            return Ok(JsValue::UNDEFINED);
        }
        if matches!(mode, gl::FRONT | gl::BACK | gl::FRONT_AND_BACK) {
            ctx.cull_face_mode = mode;
        } else {
            ctx.record_error(gl::INVALID_ENUM);
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_front_face(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mode = cx.to_uint32(arg(args, 0))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() {
            return Ok(JsValue::UNDEFINED);
        }
        if matches!(mode, gl::CW | gl::CCW) {
            ctx.front_face = mode;
        } else {
            ctx.record_error(gl::INVALID_ENUM);
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_polygon_offset(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let factor = cx.to_number(arg(args, 0))? as f32;
    let units = cx.to_number(arg(args, 1))? as f32;
    with_ctx_mut(cx, this, |_, ctx| {
        if !ctx.is_lost() {
            ctx.polygon_offset_factor = factor;
            ctx.polygon_offset_units = units;
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_viewport(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let x = cx.to_int32(arg(args, 0))?;
    let y = cx.to_int32(arg(args, 1))?;
    let w = cx.to_int32(arg(args, 2))?;
    let h = cx.to_int32(arg(args, 3))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() {
            return Ok(JsValue::UNDEFINED);
        }
        if w < 0 || h < 0 {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::UNDEFINED);
        }
        ctx.viewport = [x, y, w, h];
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_scissor(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let x = cx.to_int32(arg(args, 0))?;
    let y = cx.to_int32(arg(args, 1))?;
    let w = cx.to_int32(arg(args, 2))?;
    let h = cx.to_int32(arg(args, 3))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() {
            return Ok(JsValue::UNDEFINED);
        }
        if w < 0 || h < 0 {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::UNDEFINED);
        }
        ctx.scissor_box = [x, y, w, h];
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_line_width(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let width = cx.to_number(arg(args, 0))? as f32;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() {
            return Ok(JsValue::UNDEFINED);
        }
        if !width.is_finite() || width <= 0.0 {
            ctx.record_error(gl::INVALID_VALUE);
            return Ok(JsValue::UNDEFINED);
        }
        ctx.line_width = width;
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_sample_coverage(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let value = (cx.to_number(arg(args, 0))? as f32).clamp(0.0, 1.0);
    let invert = cx.vm.truthy(arg(args, 1));
    with_ctx_mut(cx, this, |_, ctx| {
        if !ctx.is_lost() {
            ctx.sample_coverage_value = value;
            ctx.sample_coverage_invert = invert;
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_hint(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let mode = cx.to_uint32(arg(args, 1))?;
    with_ctx_mut(cx, this, |_, ctx| {
        if ctx.is_lost() {
            return Ok(JsValue::UNDEFINED);
        }
        if !matches!(mode, gl::DONT_CARE | gl::FASTEST | gl::NICEST) {
            ctx.record_error(gl::INVALID_ENUM);
            return Ok(JsValue::UNDEFINED);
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
        Ok(JsValue::UNDEFINED)
    })
}
