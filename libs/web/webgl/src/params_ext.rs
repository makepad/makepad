//! WebGL 1 & 2 getParameter, context attributes, shader precision format, extensions,
//! anti-fingerprinting enforcement, and WEBGL_lose_context lifecycle.

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjectKind, PropFlags};

use crate::vao_attribs::{
    bind_vao_for_ctx, create_vao_for_ctx, delete_vao_for_ctx, is_vao_for_ctx,
};
use crate::constants as gl;
use crate::fbo_rbo::draw_buffers_for_ctx;
use crate::state::MAX_VERTEX_ATTRIBS;
use crate::{
    arg, define_const, define_method, make_float32_array, make_int32_array, make_uint32_array,
    with_ctx_and_state, with_ctx_mut, with_ext_ctx, WebGlContextId,
};

const WEBGL1_EXTENSIONS: &[&str] = &[
    "OES_vertex_array_object",
    "ANGLE_instanced_arrays",
    "OES_texture_float",
    "OES_texture_float_linear",
    "OES_texture_half_float",
    "OES_texture_half_float_linear",
    "OES_standard_derivatives",
    "WEBGL_depth_texture",
    "OES_element_index_uint",
    "EXT_blend_minmax",
    "WEBGL_draw_buffers",
    "EXT_shader_texture_lod",
    "EXT_frag_depth",
    "EXT_sRGB",
    "EXT_color_buffer_half_float",
    "WEBGL_color_buffer_float",
    "EXT_texture_filter_anisotropic",
    "WEBGL_lose_context",
    "WEBGL_debug_renderer_info",
];

const WEBGL2_EXTENSIONS: &[&str] = &[
    "EXT_color_buffer_float",
    "EXT_color_buffer_half_float",
    "OES_texture_float_linear",
    "EXT_texture_filter_anisotropic",
    "WEBGL_lose_context",
    "WEBGL_debug_renderer_info",
];

fn canonical_extension_name(name: &str, is_webgl2: bool) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    // Explicitly block timer query extensions for anti-fingerprinting / side-channel mitigation.
    if lower == "ext_disjoint_timer_query" || lower == "ext_disjoint_timer_query_webgl2" {
        return None;
    }
    if lower == "moz_ext_texture_filter_anisotropic" || lower == "webkit_ext_texture_filter_anisotropic" {
        return Some("EXT_texture_filter_anisotropic");
    }
    let list = if is_webgl2 { WEBGL2_EXTENSIONS } else { WEBGL1_EXTENSIONS };
    list.iter().copied().find(|ext| ext.eq_ignore_ascii_case(&lower))
}

// --- Context properties & lifecycle ---

pub(crate) fn gl_get_canvas(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_mut(cx, this, |_, ctx| Ok(ctx.canvas_obj))
}

pub(crate) fn gl_get_drawing_buffer_width(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_mut(cx, this, |_, ctx| {
        Ok(JsValue::from_i32(if ctx.is_lost() { 0 } else { ctx.drawing_buffer_width as i32 }))
    })
}

pub(crate) fn gl_get_drawing_buffer_height(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_mut(cx, this, |_, ctx| {
        Ok(JsValue::from_i32(if ctx.is_lost() { 0 } else { ctx.drawing_buffer_height as i32 }))
    })
}

pub(crate) fn gl_get_drawing_buffer_color_space(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_mut(cx, this, |vm, ctx| Ok(vm.new_string(&ctx.drawing_buffer_color_space)))
}

pub(crate) fn gl_set_drawing_buffer_color_space(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let cs = cx.to_string(arg(args, 0))?.to_string();
    with_ctx_mut(cx, this, |_, ctx| {
        if cs == "srgb" || cs == "display-p3" {
            ctx.drawing_buffer_color_space = cs;
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_is_context_lost(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_mut(cx, this, |_, ctx| Ok(JsValue::from_bool(ctx.is_lost())))
}

pub(crate) fn gl_get_error(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_mut(cx, this, |_, ctx| Ok(JsValue::from_i32(ctx.pop_error() as i32)))
}

pub(crate) fn gl_get_context_attributes(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_mut(cx, this, |vm, ctx| {
        if ctx.is_lost() {
            return Ok(JsValue::NULL);
        }
        let o = ctx.options;
        let obj = vm.new_object();
        let set = |vm: &mut Vm, k: &str, v: JsValue| {
            let atom = vm.atoms.intern(k);
            vm.define_value(obj, atom, v, PropFlags::DEFAULT);
        };
        set(vm, "alpha", JsValue::from_bool(o.alpha));
        set(vm, "depth", JsValue::from_bool(o.depth));
        set(vm, "stencil", JsValue::from_bool(o.stencil));
        set(vm, "antialias", JsValue::from_bool(o.antialias));
        set(vm, "premultipliedAlpha", JsValue::from_bool(o.premultiplied_alpha));
        set(vm, "preserveDrawingBuffer", JsValue::from_bool(o.preserve_drawing_buffer));
        let pp = vm.new_string(o.power_preference.as_str());
        set(vm, "powerPreference", pp);
        set(vm, "failIfMajorPerformanceCaveat", JsValue::from_bool(o.fail_if_major_performance_caveat));
        set(vm, "desynchronized", JsValue::from_bool(o.desynchronized));
        Ok(JsValue::from_obj(obj))
    })
}

pub(crate) fn gl_get_shader_precision_format(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let shader_type = cx.to_uint32(arg(args, 0))?;
    let prec_type = cx.to_uint32(arg(args, 1))?;
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() {
            return Ok(JsValue::NULL);
        }
        if !matches!(shader_type, gl::VERTEX_SHADER | gl::FRAGMENT_SHADER) {
            ctx.record_error(gl::INVALID_ENUM);
            return Ok(JsValue::NULL);
        }
        let (rmin, rmax, prec) = match prec_type {
            gl::LOW_FLOAT | gl::MEDIUM_FLOAT | gl::HIGH_FLOAT => (127, 127, 23),
            gl::LOW_INT | gl::MEDIUM_INT | gl::HIGH_INT => (31, 30, 0),
            _ => {
                ctx.record_error(gl::INVALID_ENUM);
                return Ok(JsValue::NULL);
            }
        };
        let obj = vm.alloc_object(Some(state.protos.shader_precision_format), ObjectKind::Ordinary);
        let flags = PropFlags(PropFlags::ENUMERABLE);
        let k1 = vm.atoms.intern("rangeMin");
        let k2 = vm.atoms.intern("rangeMax");
        let k3 = vm.atoms.intern("precision");
        vm.define_value(obj, k1, JsValue::from_i32(rmin), flags);
        vm.define_value(obj, k2, JsValue::from_i32(rmax), flags);
        vm.define_value(obj, k3, JsValue::from_i32(prec), flags);
        Ok(JsValue::from_obj(obj))
    })
}

// --- getParameter ---

pub(crate) fn gl_get_parameter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pname = cx.to_uint32(arg(args, 0))?;
    with_ctx_mut(cx, this, |vm, ctx| {
        if ctx.is_lost() {
            return Ok(JsValue::NULL);
        }
        let limits = ctx.limits;
        let strings = ctx.strings;
        let opt_obj = |o: Option<makepad_js::ObjId>| o.map_or(JsValue::NULL, JsValue::from_obj);
        let val = match pname {
            gl::VENDOR => vm.new_string(strings.vendor),
            gl::RENDERER => vm.new_string(strings.renderer),
            gl::UNMASKED_VENDOR_WEBGL if ctx.enabled_extensions.contains("WEBGL_debug_renderer_info") => vm.new_string(strings.unmasked_vendor),
            gl::UNMASKED_RENDERER_WEBGL if ctx.enabled_extensions.contains("WEBGL_debug_renderer_info") => vm.new_string(strings.unmasked_renderer),
            gl::VERSION => vm.new_string(if ctx.is_webgl2 { strings.version_2 } else { strings.version_1 }),
            gl::SHADING_LANGUAGE_VERSION => vm.new_string(if ctx.is_webgl2 { strings.glsl_2 } else { strings.glsl_1 }),

            // Boolean capabilities & masks
            gl::BLEND => JsValue::from_bool(ctx.blend),
            gl::CULL_FACE => JsValue::from_bool(ctx.cull_face),
            gl::DEPTH_TEST => JsValue::from_bool(ctx.depth_test),
            gl::DITHER => JsValue::from_bool(ctx.dither),
            gl::POLYGON_OFFSET_FILL => JsValue::from_bool(ctx.polygon_offset_fill),
            gl::SAMPLE_ALPHA_TO_COVERAGE => JsValue::from_bool(ctx.sample_alpha_to_coverage),
            gl::SAMPLE_COVERAGE => JsValue::from_bool(ctx.sample_coverage),
            gl::SCISSOR_TEST => JsValue::from_bool(ctx.scissor_test),
            gl::STENCIL_TEST => JsValue::from_bool(ctx.stencil_test),
            gl::RASTERIZER_DISCARD if ctx.is_webgl2 => JsValue::from_bool(ctx.rasterizer_discard),
            gl::DEPTH_WRITEMASK => JsValue::from_bool(ctx.depth_mask),
            gl::SAMPLE_COVERAGE_INVERT => JsValue::from_bool(ctx.sample_coverage_invert),
            gl::UNPACK_FLIP_Y_WEBGL => JsValue::from_bool(ctx.pixel_store.unpack_flip_y),
            gl::UNPACK_PREMULTIPLY_ALPHA_WEBGL => JsValue::from_bool(ctx.pixel_store.unpack_premultiply_alpha),
            gl::COLOR_WRITEMASK => {
                let arr = vm.new_array(ctx.color_mask.iter().map(|&b| JsValue::from_bool(b)).collect());
                JsValue::from_obj(arr)
            }

            // Vector / typed-array state
            gl::VIEWPORT => JsValue::from_obj(make_int32_array(vm, &ctx.viewport)),
            gl::SCISSOR_BOX => JsValue::from_obj(make_int32_array(vm, &ctx.scissor_box)),
            gl::MAX_VIEWPORT_DIMS => {
                let d = limits.max_texture_dim_2d as i32;
                JsValue::from_obj(make_int32_array(vm, &[d, d]))
            }
            gl::COLOR_CLEAR_VALUE => JsValue::from_obj(make_float32_array(vm, &ctx.clear_color)),
            gl::BLEND_COLOR => JsValue::from_obj(make_float32_array(vm, &ctx.blend_color)),
            gl::DEPTH_RANGE => JsValue::from_obj(make_float32_array(vm, &ctx.depth_range)),
            gl::ALIASED_LINE_WIDTH_RANGE => JsValue::from_obj(make_float32_array(vm, &[1.0, 1.0])),
            gl::ALIASED_POINT_SIZE_RANGE => JsValue::from_obj(make_float32_array(vm, &[1.0, 512.0])),
            gl::COMPRESSED_TEXTURE_FORMATS => JsValue::from_obj(make_uint32_array(vm, &[])),

            // Blend / depth / stencil / raster numeric state
            gl::BLEND_SRC_RGB => JsValue::from_i32(ctx.blend_src_rgb as i32),
            gl::BLEND_DST_RGB => JsValue::from_i32(ctx.blend_dst_rgb as i32),
            gl::BLEND_SRC_ALPHA => JsValue::from_i32(ctx.blend_src_alpha as i32),
            gl::BLEND_DST_ALPHA => JsValue::from_i32(ctx.blend_dst_alpha as i32),
            gl::BLEND_EQUATION_RGB => JsValue::from_i32(ctx.blend_eq_rgb as i32),
            gl::BLEND_EQUATION_ALPHA => JsValue::from_i32(ctx.blend_eq_alpha as i32),
            gl::DEPTH_CLEAR_VALUE => JsValue::number(ctx.clear_depth as f64),
            gl::DEPTH_FUNC => JsValue::from_i32(ctx.depth_func as i32),
            gl::STENCIL_CLEAR_VALUE => JsValue::from_i32(ctx.clear_stencil),
            gl::STENCIL_FUNC => JsValue::from_i32(ctx.stencil_front.func as i32),
            gl::STENCIL_FAIL => JsValue::from_i32(ctx.stencil_front.fail as i32),
            gl::STENCIL_PASS_DEPTH_FAIL => JsValue::from_i32(ctx.stencil_front.zfail as i32),
            gl::STENCIL_PASS_DEPTH_PASS => JsValue::from_i32(ctx.stencil_front.zpass as i32),
            gl::STENCIL_REF => JsValue::from_i32(ctx.stencil_front.ref_val),
            gl::STENCIL_VALUE_MASK => JsValue::number(ctx.stencil_front.value_mask as f64),
            gl::STENCIL_WRITEMASK => JsValue::number(ctx.stencil_front.write_mask as f64),
            gl::STENCIL_BACK_FUNC => JsValue::from_i32(ctx.stencil_back.func as i32),
            gl::STENCIL_BACK_FAIL => JsValue::from_i32(ctx.stencil_back.fail as i32),
            gl::STENCIL_BACK_PASS_DEPTH_FAIL => JsValue::from_i32(ctx.stencil_back.zfail as i32),
            gl::STENCIL_BACK_PASS_DEPTH_PASS => JsValue::from_i32(ctx.stencil_back.zpass as i32),
            gl::STENCIL_BACK_REF => JsValue::from_i32(ctx.stencil_back.ref_val),
            gl::STENCIL_BACK_VALUE_MASK => JsValue::number(ctx.stencil_back.value_mask as f64),
            gl::STENCIL_BACK_WRITEMASK => JsValue::number(ctx.stencil_back.write_mask as f64),
            gl::CULL_FACE_MODE => JsValue::from_i32(ctx.cull_face_mode as i32),
            gl::FRONT_FACE => JsValue::from_i32(ctx.front_face as i32),
            gl::POLYGON_OFFSET_FACTOR => JsValue::number(ctx.polygon_offset_factor as f64),
            gl::POLYGON_OFFSET_UNITS => JsValue::number(ctx.polygon_offset_units as f64),
            gl::LINE_WIDTH => JsValue::number(ctx.line_width as f64),
            gl::SAMPLE_COVERAGE_VALUE => JsValue::number(ctx.sample_coverage_value as f64),
            gl::GENERATE_MIPMAP_HINT => JsValue::from_i32(ctx.generate_mipmap_hint as i32),
            gl::FRAGMENT_SHADER_DERIVATIVE_HINT
                if ctx.is_webgl2 || ctx.enabled_extensions.contains("OES_standard_derivatives") =>
            {
                JsValue::from_i32(ctx.fragment_derivative_hint as i32)
            }

            // PixelStore
            gl::UNPACK_ALIGNMENT => JsValue::from_i32(ctx.pixel_store.unpack_alignment as i32),
            gl::PACK_ALIGNMENT => JsValue::from_i32(ctx.pixel_store.pack_alignment as i32),
            gl::UNPACK_COLORSPACE_CONVERSION_WEBGL => {
                JsValue::from_i32(ctx.pixel_store.unpack_colorspace_conversion as i32)
            }
            gl::UNPACK_ROW_LENGTH if ctx.is_webgl2 => JsValue::from_i32(ctx.pixel_store.unpack_row_length as i32),
            gl::UNPACK_IMAGE_HEIGHT if ctx.is_webgl2 => JsValue::from_i32(ctx.pixel_store.unpack_image_height as i32),
            gl::UNPACK_SKIP_PIXELS if ctx.is_webgl2 => JsValue::from_i32(ctx.pixel_store.unpack_skip_pixels as i32),
            gl::UNPACK_SKIP_ROWS if ctx.is_webgl2 => JsValue::from_i32(ctx.pixel_store.unpack_skip_rows as i32),
            gl::UNPACK_SKIP_IMAGES if ctx.is_webgl2 => JsValue::from_i32(ctx.pixel_store.unpack_skip_images as i32),
            gl::PACK_ROW_LENGTH if ctx.is_webgl2 => JsValue::from_i32(ctx.pixel_store.pack_row_length as i32),
            gl::PACK_SKIP_PIXELS if ctx.is_webgl2 => JsValue::from_i32(ctx.pixel_store.pack_skip_pixels as i32),
            gl::PACK_SKIP_ROWS if ctx.is_webgl2 => JsValue::from_i32(ctx.pixel_store.pack_skip_rows as i32),

            // Bucketed limits & capabilities (anti-fingerprinting ceilings from GpuLimits)
            gl::MAX_TEXTURE_SIZE | gl::MAX_CUBE_MAP_TEXTURE_SIZE | gl::MAX_RENDERBUFFER_SIZE => {
                JsValue::from_i32(limits.max_texture_dim_2d as i32)
            }
            gl::MAX_3D_TEXTURE_SIZE if ctx.is_webgl2 => JsValue::from_i32(limits.max_texture_dim_3d as i32),
            gl::MAX_ARRAY_TEXTURE_LAYERS if ctx.is_webgl2 => JsValue::from_i32(limits.max_texture_array_layers as i32),
            gl::MAX_VERTEX_ATTRIBS => JsValue::from_i32(limits.max_vertex_attribs.min(MAX_VERTEX_ATTRIBS as u32) as i32),
            gl::MAX_TEXTURE_IMAGE_UNITS | gl::MAX_VERTEX_TEXTURE_IMAGE_UNITS => {
                JsValue::from_i32(limits.max_sampled_textures_per_stage as i32)
            }
            gl::MAX_COMBINED_TEXTURE_IMAGE_UNITS => {
                JsValue::from_i32((limits.max_sampled_textures_per_stage * 2) as i32)
            }
            gl::MAX_VERTEX_UNIFORM_VECTORS | gl::MAX_FRAGMENT_UNIFORM_VECTORS => JsValue::from_i32(1024),
            gl::MAX_VARYING_VECTORS => JsValue::from_i32(30),
            gl::MAX_VERTEX_UNIFORM_COMPONENTS | gl::MAX_FRAGMENT_UNIFORM_COMPONENTS if ctx.is_webgl2 => {
                JsValue::from_i32(4096)
            }
            gl::MAX_VARYING_COMPONENTS if ctx.is_webgl2 => JsValue::from_i32(120),
            gl::MAX_VERTEX_OUTPUT_COMPONENTS | gl::MAX_FRAGMENT_INPUT_COMPONENTS if ctx.is_webgl2 => {
                JsValue::from_i32(120)
            }
            gl::MAX_COLOR_ATTACHMENTS | gl::MAX_DRAW_BUFFERS
                if ctx.is_webgl2 || ctx.enabled_extensions.contains("WEBGL_draw_buffers") =>
            {
                JsValue::from_i32(limits.max_color_attachments as i32)
            }
            gl::MAX_SAMPLES if ctx.is_webgl2 => JsValue::from_i32(4),
            gl::MAX_ELEMENTS_VERTICES | gl::MAX_ELEMENTS_INDICES if ctx.is_webgl2 => JsValue::from_i32(1_048_576),
            gl::MAX_TEXTURE_LOD_BIAS if ctx.is_webgl2 => JsValue::number(2.0),
            gl::MAX_VERTEX_UNIFORM_BLOCKS | gl::MAX_FRAGMENT_UNIFORM_BLOCKS if ctx.is_webgl2 => {
                JsValue::from_i32(limits.max_uniform_buffers_per_stage as i32)
            }
            gl::MAX_COMBINED_UNIFORM_BLOCKS if ctx.is_webgl2 => {
                JsValue::from_i32((limits.max_uniform_buffers_per_stage * 2) as i32)
            }
            gl::MAX_UNIFORM_BUFFER_BINDINGS if ctx.is_webgl2 => JsValue::from_i32(16),
            gl::MAX_UNIFORM_BLOCK_SIZE if ctx.is_webgl2 => JsValue::from_i32(65536),
            gl::MAX_COMBINED_VERTEX_UNIFORM_COMPONENTS | gl::MAX_COMBINED_FRAGMENT_UNIFORM_COMPONENTS
                if ctx.is_webgl2 =>
            {
                JsValue::from_i32(131_072)
            }
            gl::UNIFORM_BUFFER_OFFSET_ALIGNMENT if ctx.is_webgl2 => JsValue::from_i32(256),
            gl::MAX_SERVER_WAIT_TIMEOUT if ctx.is_webgl2 => JsValue::from_i32(0),
            gl::MAX_TEXTURE_MAX_ANISOTROPY_EXT if ctx.enabled_extensions.contains("EXT_texture_filter_anisotropic") => {
                JsValue::number(16.0)
            }

            // Bit depths & multisample counts
            gl::RED_BITS | gl::GREEN_BITS | gl::BLUE_BITS => JsValue::from_i32(8),
            gl::ALPHA_BITS => JsValue::from_i32(if ctx.options.alpha { 8 } else { 0 }),
            gl::DEPTH_BITS => JsValue::from_i32(if ctx.options.depth { 24 } else { 0 }),
            gl::STENCIL_BITS => JsValue::from_i32(if ctx.options.stencil { 8 } else { 0 }),
            gl::SUBPIXEL_BITS => JsValue::from_i32(4),
            gl::SAMPLES => JsValue::from_i32(if ctx.options.antialias { 4 } else { 0 }),
            gl::SAMPLE_BUFFERS => JsValue::from_i32(if ctx.options.antialias { 1 } else { 0 }),
            gl::IMPLEMENTATION_COLOR_READ_FORMAT => JsValue::from_i32(gl::RGBA as i32),
            gl::IMPLEMENTATION_COLOR_READ_TYPE => JsValue::from_i32(gl::UNSIGNED_BYTE as i32),

            // Bindings
            gl::ACTIVE_TEXTURE => JsValue::from_i32((gl::TEXTURE0 + ctx.active_texture_unit as u32) as i32),
            gl::CURRENT_PROGRAM => opt_obj(ctx.current_program.and_then(|id| ctx.programs.get(&id)).and_then(|p| p.js_obj)),
            gl::ARRAY_BUFFER_BINDING => opt_obj(ctx.array_buffer.and_then(|id| ctx.buffers.get(&id)).and_then(|b| b.js_obj)),
            gl::ELEMENT_ARRAY_BUFFER_BINDING => opt_obj(
                ctx.current_vao().element_array_buffer.and_then(|id| ctx.buffers.get(&id)).and_then(|b| b.js_obj),
            ),
            gl::UNIFORM_BUFFER_BINDING if ctx.is_webgl2 => {
                opt_obj(ctx.uniform_buffer.and_then(|id| ctx.buffers.get(&id)).and_then(|b| b.js_obj))
            }
            gl::COPY_READ_BUFFER_BINDING if ctx.is_webgl2 => {
                opt_obj(ctx.copy_read_buffer.and_then(|id| ctx.buffers.get(&id)).and_then(|b| b.js_obj))
            }
            gl::COPY_WRITE_BUFFER_BINDING if ctx.is_webgl2 => {
                opt_obj(ctx.copy_write_buffer.and_then(|id| ctx.buffers.get(&id)).and_then(|b| b.js_obj))
            }
            gl::PIXEL_PACK_BUFFER_BINDING if ctx.is_webgl2 => {
                opt_obj(ctx.pixel_pack_buffer.and_then(|id| ctx.buffers.get(&id)).and_then(|b| b.js_obj))
            }
            gl::PIXEL_UNPACK_BUFFER_BINDING if ctx.is_webgl2 => {
                opt_obj(ctx.pixel_unpack_buffer.and_then(|id| ctx.buffers.get(&id)).and_then(|b| b.js_obj))
            }
            gl::FRAMEBUFFER_BINDING => {
                opt_obj(ctx.draw_framebuffer.and_then(|id| ctx.framebuffers.get(&id)).and_then(|f| f.js_obj))
            }
            gl::READ_FRAMEBUFFER_BINDING if ctx.is_webgl2 => {
                opt_obj(ctx.read_framebuffer.and_then(|id| ctx.framebuffers.get(&id)).and_then(|f| f.js_obj))
            }
            gl::RENDERBUFFER_BINDING => {
                opt_obj(ctx.renderbuffer.and_then(|id| ctx.renderbuffers.get(&id)).and_then(|r| r.js_obj))
            }
            gl::VERTEX_ARRAY_BINDING
                if ctx.is_webgl2 || ctx.enabled_extensions.contains("OES_vertex_array_object") =>
            {
                if ctx.current_vao == 0 {
                    JsValue::NULL
                } else {
                    opt_obj(ctx.vaos.get(&ctx.current_vao).and_then(|v| v.js_obj))
                }
            }
            gl::TEXTURE_BINDING_2D => opt_obj(
                ctx.texture_units[ctx.active_texture_unit]
                    .tex_2d
                    .and_then(|id| ctx.textures.get(&id))
                    .and_then(|t| t.js_obj),
            ),
            gl::TEXTURE_BINDING_CUBE_MAP => opt_obj(
                ctx.texture_units[ctx.active_texture_unit]
                    .tex_cube
                    .and_then(|id| ctx.textures.get(&id))
                    .and_then(|t| t.js_obj),
            ),
            gl::TEXTURE_BINDING_3D if ctx.is_webgl2 => opt_obj(
                ctx.texture_units[ctx.active_texture_unit]
                    .tex_3d
                    .and_then(|id| ctx.textures.get(&id))
                    .and_then(|t| t.js_obj),
            ),
            gl::TEXTURE_BINDING_2D_ARRAY if ctx.is_webgl2 => opt_obj(
                ctx.texture_units[ctx.active_texture_unit]
                    .tex_2d_array
                    .and_then(|id| ctx.textures.get(&id))
                    .and_then(|t| t.js_obj),
            ),
            gl::SAMPLER_BINDING if ctx.is_webgl2 => opt_obj(
                ctx.bound_samplers[ctx.active_texture_unit]
                    .and_then(|id| ctx.samplers.get(&id))
                    .and_then(|s| s.js_obj),
            ),
            gl::READ_BUFFER if ctx.is_webgl2 => {
                let rb = ctx
                    .read_framebuffer
                    .and_then(|id| ctx.framebuffers.get(&id))
                    .map(|f| f.read_buffer)
                    .unwrap_or(gl::BACK);
                JsValue::from_i32(rb as i32)
            }
            gl::DRAW_BUFFER0..=gl::DRAW_BUFFER3
                if ctx.is_webgl2 || ctx.enabled_extensions.contains("WEBGL_draw_buffers") =>
            {
                let slot = (pname - gl::DRAW_BUFFER0) as usize;
                let db = ctx
                    .draw_framebuffer
                    .and_then(|id| ctx.framebuffers.get(&id))
                    .map(|f| f.draw_buffers[slot])
                    .unwrap_or(if slot == 0 { gl::BACK } else { gl::NONE });
                JsValue::from_i32(db as i32)
            }
            _ => {
                ctx.record_error(gl::INVALID_ENUM);
                JsValue::NULL
            }
        };
        Ok(val)
    })
}

// --- Extensions ---

pub(crate) fn gl_get_supported_extensions(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_mut(cx, this, |vm, ctx| {
        if ctx.is_lost() {
            return Ok(JsValue::NULL);
        }
        let list = if ctx.is_webgl2 { WEBGL2_EXTENSIONS } else { WEBGL1_EXTENSIONS };
        let elems: Vec<JsValue> = list.iter().map(|s| vm.new_string(s)).collect();
        Ok(JsValue::from_obj(vm.new_array(elems)))
    })
}

pub(crate) fn gl_get_extension(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let req_name = cx.to_string(arg(args, 0))?.to_string();
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let is_webgl2 = {
            let ctx = state.ctx_mut(ctx_id).unwrap();
            if ctx.is_lost() {
                return Ok(JsValue::NULL);
            }
            ctx.is_webgl2
        };
        let Some(canon) = canonical_extension_name(&req_name, is_webgl2) else {
            return Ok(JsValue::NULL);
        };
        if let Some(&cached) = state.ctx_mut(ctx_id).unwrap().extension_objs.get(canon) {
            return Ok(JsValue::from_obj(cached));
        }
        let ext_obj = build_extension_object(vm, state, ctx_id, canon);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        ctx.enabled_extensions.insert(canon);
        ctx.extension_objs.insert(canon, ext_obj);
        Ok(JsValue::from_obj(ext_obj))
    })
}

fn build_extension_object(
    vm: &mut Vm,
    state: &crate::WebGlHostState,
    ctx_id: WebGlContextId,
    canon: &'static str,
) -> makepad_js::ObjId {
    let obj = vm.alloc_object(
        Some(vm.realm.object_proto),
        ObjectKind::Host {
            class_id: state.classes.extension,
            data_id: ctx_id.0,
            internal: Vec::new(),
        },
    );
    match canon {
        "OES_vertex_array_object" => {
            define_const(vm, obj, "VERTEX_ARRAY_BINDING_OES", gl::VERTEX_ARRAY_BINDING);
            define_method(vm, obj, "createVertexArrayOES", 0, ext_create_vao);
            define_method(vm, obj, "deleteVertexArrayOES", 1, ext_delete_vao);
            define_method(vm, obj, "isVertexArrayOES", 1, ext_is_vao);
            define_method(vm, obj, "bindVertexArrayOES", 1, ext_bind_vao);
        }
        "ANGLE_instanced_arrays" => {
            define_const(vm, obj, "VERTEX_ATTRIB_ARRAY_DIVISOR_ANGLE", gl::VERTEX_ATTRIB_ARRAY_DIVISOR);
            define_method(vm, obj, "drawArraysInstancedANGLE", 4, ext_draw_arrays_instanced);
            define_method(vm, obj, "drawElementsInstancedANGLE", 5, ext_draw_elements_instanced);
            define_method(vm, obj, "vertexAttribDivisorANGLE", 2, ext_vertex_attrib_divisor);
        }
        "OES_texture_half_float" => {
            define_const(vm, obj, "HALF_FLOAT_OES", gl::HALF_FLOAT_OES);
        }
        "OES_standard_derivatives" => {
            define_const(vm, obj, "FRAGMENT_SHADER_DERIVATIVE_HINT_OES", gl::FRAGMENT_SHADER_DERIVATIVE_HINT);
        }
        "WEBGL_depth_texture" => {
            define_const(vm, obj, "UNSIGNED_INT_24_8_WEBGL", gl::UNSIGNED_INT_24_8);
        }
        "EXT_blend_minmax" => {
            define_const(vm, obj, "MIN_EXT", gl::MIN);
            define_const(vm, obj, "MAX_EXT", gl::MAX);
        }
        "WEBGL_draw_buffers" => {
            define_const(vm, obj, "COLOR_ATTACHMENT0_WEBGL", gl::COLOR_ATTACHMENT0);
            define_const(vm, obj, "COLOR_ATTACHMENT1_WEBGL", gl::COLOR_ATTACHMENT1);
            define_const(vm, obj, "COLOR_ATTACHMENT2_WEBGL", gl::COLOR_ATTACHMENT2);
            define_const(vm, obj, "COLOR_ATTACHMENT3_WEBGL", gl::COLOR_ATTACHMENT3);
            define_const(vm, obj, "DRAW_BUFFER0_WEBGL", gl::DRAW_BUFFER0);
            define_const(vm, obj, "DRAW_BUFFER1_WEBGL", gl::DRAW_BUFFER1);
            define_const(vm, obj, "DRAW_BUFFER2_WEBGL", gl::DRAW_BUFFER2);
            define_const(vm, obj, "DRAW_BUFFER3_WEBGL", gl::DRAW_BUFFER3);
            define_const(vm, obj, "MAX_COLOR_ATTACHMENTS_WEBGL", gl::MAX_COLOR_ATTACHMENTS);
            define_const(vm, obj, "MAX_DRAW_BUFFERS_WEBGL", gl::MAX_DRAW_BUFFERS);
            define_method(vm, obj, "drawBuffersWEBGL", 1, ext_draw_buffers);
        }
        "EXT_sRGB" => {
            define_const(vm, obj, "SRGB_EXT", gl::SRGB);
            define_const(vm, obj, "SRGB_ALPHA_EXT", gl::SRGB_ALPHA);
            define_const(vm, obj, "SRGB8_ALPHA8_EXT", gl::SRGB8_ALPHA8);
            define_const(vm, obj, "FRAMEBUFFER_ATTACHMENT_COLOR_ENCODING_EXT", gl::FRAMEBUFFER_ATTACHMENT_COLOR_ENCODING);
        }
        "EXT_color_buffer_half_float" => {
            define_const(vm, obj, "RGBA16F_EXT", gl::RGBA16F);
            define_const(vm, obj, "RGB16F_EXT", gl::RGB16F);
            define_const(vm, obj, "FRAMEBUFFER_ATTACHMENT_COMPONENT_TYPE_EXT", gl::FRAMEBUFFER_ATTACHMENT_COMPONENT_TYPE);
            define_const(vm, obj, "UNSIGNED_NORMALIZED_EXT", gl::UNSIGNED_NORMALIZED);
        }
        "WEBGL_color_buffer_float" => {
            define_const(vm, obj, "RGBA32F_EXT", gl::RGBA32F);
            define_const(vm, obj, "RGB32F_EXT", gl::RGB32F);
            define_const(vm, obj, "FRAMEBUFFER_ATTACHMENT_COMPONENT_TYPE_EXT", gl::FRAMEBUFFER_ATTACHMENT_COMPONENT_TYPE);
            define_const(vm, obj, "UNSIGNED_NORMALIZED_EXT", gl::UNSIGNED_NORMALIZED);
        }
        "EXT_texture_filter_anisotropic" => {
            define_const(vm, obj, "TEXTURE_MAX_ANISOTROPY_EXT", gl::TEXTURE_MAX_ANISOTROPY_EXT);
            define_const(vm, obj, "MAX_TEXTURE_MAX_ANISOTROPY_EXT", gl::MAX_TEXTURE_MAX_ANISOTROPY_EXT);
        }
        "WEBGL_debug_renderer_info" => {
            define_const(vm, obj, "UNMASKED_VENDOR_WEBGL", gl::UNMASKED_VENDOR_WEBGL);
            define_const(vm, obj, "UNMASKED_RENDERER_WEBGL", gl::UNMASKED_RENDERER_WEBGL);
        }
        "WEBGL_lose_context" => {
            define_method(vm, obj, "loseContext", 0, ext_lose_context);
            define_method(vm, obj, "restoreContext", 0, ext_restore_context);
        }
        _ => {}
    }
    obj
}

fn ext_create_vao(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ext_ctx(cx, this, |vm, state, ctx_id| Ok(create_vao_for_ctx(vm, state, ctx_id)))
}

fn ext_delete_vao(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let v = arg(args, 0);
    with_ext_ctx(cx, this, |vm, state, ctx_id| {
        delete_vao_for_ctx(vm, state, ctx_id, v);
        Ok(JsValue::UNDEFINED)
    })
}

fn ext_is_vao(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let v = arg(args, 0);
    with_ext_ctx(cx, this, |vm, state, ctx_id| Ok(JsValue::from_bool(is_vao_for_ctx(vm, state, ctx_id, v))))
}

fn ext_bind_vao(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let v = arg(args, 0);
    with_ext_ctx(cx, this, |vm, state, ctx_id| {
        bind_vao_for_ctx(vm, state, ctx_id, v);
        Ok(JsValue::UNDEFINED)
    })
}

fn ext_draw_arrays_instanced(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mode = cx.to_uint32(arg(args, 0))?;
    let first = cx.to_int32(arg(args, 1))?;
    let count = cx.to_int32(arg(args, 2))?;
    let inst = cx.to_int32(arg(args, 3))?;
    with_ext_ctx(cx, this, |_, state, ctx_id| {
        state.ctx_mut(ctx_id).unwrap().draw_arrays_impl(mode, first, count, inst);
        Ok(JsValue::UNDEFINED)
    })
}

fn ext_draw_elements_instanced(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mode = cx.to_uint32(arg(args, 0))?;
    let count = cx.to_int32(arg(args, 1))?;
    let ty = cx.to_uint32(arg(args, 2))?;
    let offset = cx.to_number(arg(args, 3))? as i64;
    let inst = cx.to_int32(arg(args, 4))?;
    with_ext_ctx(cx, this, |_, state, ctx_id| {
        state.ctx_mut(ctx_id).unwrap().draw_elements_impl(mode, count, ty, offset, inst);
        Ok(JsValue::UNDEFINED)
    })
}

fn ext_vertex_attrib_divisor(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let idx = cx.to_uint32(arg(args, 0))? as usize;
    let divisor = cx.to_uint32(arg(args, 1))?;
    with_ext_ctx(cx, this, |_, state, ctx_id| {
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if !ctx.is_lost() {
            if idx >= MAX_VERTEX_ATTRIBS { ctx.record_error(gl::INVALID_VALUE); }
            else { ctx.current_vao_mut().attribs[idx].divisor = divisor; }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn ext_draw_buffers(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let arr = arg(args, 0);
    let len = cx.length_of(arr)?;
    let mut bufs = Vec::with_capacity(len);
    for i in 0..len {
        let v = cx.get_index(arr, i)?;
        bufs.push(cx.to_uint32(v)?);
    }
    with_ext_ctx(cx, this, |_, state, ctx_id| {
        draw_buffers_for_ctx(state.ctx_mut(ctx_id).unwrap(), &bufs);
        Ok(JsValue::UNDEFINED)
    })
}

fn ext_lose_context(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ext_ctx(cx, this, |_, state, ctx_id| {
        let notice = state.ctx_mut(ctx_id).unwrap().mark_lost("WEBGL_lose_context.loseContext()", true);
        if let Some(n) = notice {
            state.pending_events.push(n);
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn ext_restore_context(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ext_ctx(cx, this, |_, state, ctx_id| {
        let backend = std::sync::Arc::clone(&state.backend);
        let origin = state.origin.clone();
        let res = state.ctx_mut(ctx_id).unwrap().restore(&*backend, &origin);
        match res {
            Ok(Some(notice)) => state.pending_events.push(notice),
            Ok(None) => {}
            Err(_) => {
                state.ctx_mut(ctx_id).unwrap().record_error(gl::INVALID_OPERATION);
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}
