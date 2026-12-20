//! WebGL 1 & 2 getParameter, context attributes, shader precision format, extensions,
//! anti-fingerprinting enforcement, and WEBGL_lose_context lifecycle.

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, NativeCallback, PropFlags};

use crate::vao_attribs as va;
use crate::constants as gl;
use crate::scalar::{components, scalar_array, Sequence};
use crate::pipeline_cache::PipelineProbe;
use crate::fbo_rbo::draw_buffers_for_ctx;
use crate::resources::{GlEnum, MAX_TF_INTERLEAVED_COMPONENTS, MAX_UNIFORM_BLOCKS_PER_STAGE, MAX_UNIFORM_BLOCK_SIZE};
use crate::state::{MAX_TEXTURE_UNITS, MAX_UBO_BINDINGS, MAX_VERTEX_ATTRIBS, UBO_OFFSET_ALIGNMENT};
use crate::{
    arg, define_const, define_method,
    with_bindings, with_active_ctx, with_ctx_mut, with_ext_ctx, ExtensionReturn,
};

use crate::compressed_texture::{ASTC, BPTC, ETC, ETC1, FORMATS, PVRTC, RGTC, S3TC, SRGB};

/// An extension: its name, its interface (the prototype's tag) and the contexts that have it.
struct Extension { name: &'static str, interface: &'static str, webgl1: bool, webgl2: bool }

macro_rules! extensions {
    ($(($name:expr, $interface:literal, $webgl1:literal, $webgl2:literal)),* $(,)?) => {
        &[$(Extension { name: $name, interface: $interface, webgl1: $webgl1, webgl2: $webgl2 }),*]
    };
}

/// In the order `getSupportedExtensions` lists them.
const EXTENSIONS: &[Extension] = extensions![
    ("ANGLE_instanced_arrays", "ANGLEInstancedArrays", true, false),
    ("EXT_blend_minmax", "EXTBlendMinMax", true, false),
    ("EXT_clip_control", "EXTClipControl", true, true),
    ("EXT_color_buffer_float", "EXTColorBufferFloat", false, true),
    ("EXT_color_buffer_half_float", "EXTColorBufferHalfFloat", true, true),
    ("EXT_conservative_depth", "EXTConservativeDepth", false, true),
    ("EXT_depth_clamp", "EXTDepthClamp", true, true),
    ("EXT_float_blend", "EXTFloatBlend", true, true),
    ("EXT_frag_depth", "EXTFragDepth", true, false),
    ("EXT_polygon_offset_clamp", "EXTPolygonOffsetClamp", true, true),
    ("EXT_render_snorm", "EXTRenderSnorm", false, true),
    ("EXT_shader_texture_lod", "EXTShaderTextureLOD", true, false),
    (BPTC, "EXTTextureCompressionBPTC", true, true),
    (RGTC, "EXTTextureCompressionRGTC", true, true),
    ("EXT_texture_filter_anisotropic", "EXTTextureFilterAnisotropic", true, true),
    ("EXT_texture_mirror_clamp_to_edge", "EXTTextureMirrorClampToEdge", true, true),
    ("EXT_sRGB", "EXTsRGB", true, false),
    ("NV_shader_noperspective_interpolation", "NVShaderNoperspectiveInterpolation", false, true),
    ("OES_draw_buffers_indexed", "OESDrawBuffersIndexed", false, true),
    ("OES_element_index_uint", "OESElementIndexUint", true, false),
    ("OES_fbo_render_mipmap", "OESFboRenderMipmap", true, false),
    (SAMPLE_VARIABLES, "OESSampleVariables", false, true),
    (SAMPLE_INTERPOLATION, "OESShaderMultisampleInterpolation", false, true),
    ("OES_standard_derivatives", "OESStandardDerivatives", true, false),
    ("OES_texture_float", "OESTextureFloat", true, false),
    ("OES_texture_float_linear", "OESTextureFloatLinear", true, true),
    ("OES_texture_half_float", "OESTextureHalfFloat", true, false),
    ("OES_texture_half_float_linear", "OESTextureHalfFloatLinear", true, false),
    ("OES_vertex_array_object", "OESVertexArrayObject", true, false),
    (CLIP_CULL_DISTANCE, "WebGLClipCullDistance", false, true),
    ("WEBGL_color_buffer_float", "WebGLColorBufferFloat", true, false),
    (ASTC, "WebGLCompressedTextureASTC", true, true),
    (ETC, "WebGLCompressedTextureETC", true, true),
    (ETC1, "WebGLCompressedTextureETC1", true, true),
    (PVRTC, "WebGLCompressedTexturePVRTC", true, true),
    (S3TC, "WebGLCompressedTextureS3TC", true, true),
    (SRGB, "WebGLCompressedTextureS3TCsRGB", true, true),
    ("WEBGL_debug_renderer_info", "WebGLDebugRendererInfo", true, true),
    ("WEBGL_debug_shaders", "WebGLDebugShaders", true, true),
    ("WEBGL_depth_texture", "WebGLDepthTexture", true, false),
    ("WEBGL_draw_buffers", "WebGLDrawBuffers", true, false),
    ("WEBGL_lose_context", "WebGLLoseContext", true, true),
    ("WEBGL_multi_draw", "WebGLMultiDraw", true, true),
    ("WEBGL_polygon_mode", "WebGLPolygonMode", true, true),
    ("WEBGL_provoking_vertex", "WebGLProvokingVertex", false, true),
    ("WEBGL_render_shared_exponent", "WebGLRenderSharedExponent", false, true),
    (STENCIL_TEXTURING, "WebGLStencilTexturing", false, true),
];

impl Extension {
    /// Whether the context has it. Optional pipeline features are probed on first use.
    fn supported(&self, ctx: &mut crate::state::WebGlContext) -> bool {
        (if ctx.is_webgl2 { self.webgl2 } else { self.webgl1 }) && match self.name {
            "EXT_float_blend" => ctx.supports_pipeline(PipelineProbe::FloatBlend),
            "EXT_depth_clamp" => ctx.supports_pipeline(PipelineProbe::DepthClamp),
            "EXT_render_snorm" => ctx.supports_pipeline(PipelineProbe::RenderSnorm),
            "WEBGL_polygon_mode" => ctx.supports_pipeline(PipelineProbe::Wireframe),
            "WEBGL_render_shared_exponent" => ctx.supports_pipeline(PipelineProbe::SharedExponent),
            "NV_shader_noperspective_interpolation" => ctx.device.supports_noperspective(),
            "WEBGL_provoking_vertex" => ctx.device.first_provoking_vertex(),
            STENCIL_TEXTURING => ctx.device.samples_stencil(),
            _ => true,
        }
    }
}

// --- Context properties & lifecycle ---

pub(crate) fn gl_get_canvas(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_mut(cx, this, |_, ctx| Ok(ctx.canvas_obj))
}

pub(crate) fn gl_get_drawing_buffer_size<const WIDTH: bool>(
    cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue],
) -> JsResult<JsValue> {
    with_active_ctx(cx, this, JsValue::from_i32(0), |_, ctx| {
        let size = if WIDTH { ctx.drawing_buffer_width } else { ctx.drawing_buffer_height };
        Ok(JsValue::from_i32(size as i32))
    })
}

pub(crate) fn gl_get_color_space<const UNPACK: bool>(
    cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue],
) -> JsResult<JsValue> {
    with_ctx_mut(cx, this, |vm, ctx| {
        let p3 = if UNPACK { ctx.pixel_store.unpack_display_p3 } else { ctx.drawing_buffer_display_p3 };
        Ok(vm.new_string(if p3 { "display-p3" } else { "srgb" }))
    })
}

pub(crate) fn gl_set_color_space<const UNPACK: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let space = cx.to_string(arg(args, 0))?;
    with_ctx_mut(cx, this, |_, ctx| {
        let p3 = if UNPACK { &mut ctx.pixel_store.unpack_display_p3 } else { &mut ctx.drawing_buffer_display_p3 };
        match space.as_ref() {
            "srgb" => *p3 = false,
            "display-p3" => *p3 = true,
            _ => {}
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_get_drawing_buffer_format(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_mut(cx, this, |_, ctx| Ok(JsValue::from_i32(if ctx.options.alpha { gl::RGBA8 } else { gl::RGB8 } as i32)))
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
        // Web IDL writes a dictionary's members in lexicographic order.
        set(vm, "alpha", JsValue::from_bool(o.alpha));
        set(vm, "antialias", JsValue::from_bool(o.antialias));
        set(vm, "depth", JsValue::from_bool(o.depth));
        set(vm, "desynchronized", JsValue::from_bool(o.desynchronized));
        set(vm, "failIfMajorPerformanceCaveat", JsValue::from_bool(o.fail_if_major_performance_caveat));
        let pp = vm.new_string(o.power_preference.as_str());
        set(vm, "powerPreference", pp);
        set(vm, "premultipliedAlpha", JsValue::from_bool(o.premultiplied_alpha));
        set(vm, "preserveDrawingBuffer", JsValue::from_bool(o.preserve_drawing_buffer));
        set(vm, "stencil", JsValue::from_bool(o.stencil));
        // No XR device exists, so no context is compatible with one.
        set(vm, "xrCompatible", JsValue::FALSE);
        Ok(JsValue::from_obj(obj))
    })
}

pub(crate) fn gl_get_shader_precision_format(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let [shader_type, prec_type] = components::<u32, 2>(cx, args, 0)?;
    with_bindings(cx, this, |vm, bindings, ctx| {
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
        let obj = vm.alloc_host_object(Some(bindings.protos(vm).shader_precision_format),
            bindings.classes.shader_precision_format, 0,
            vec![JsValue::from_i32(rmin), JsValue::from_i32(rmax), JsValue::from_i32(prec)]);
        Ok(JsValue::from_obj(obj))
    })
}

// --- getParameter ---

pub(crate) fn gl_get_parameter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let pname = cx.to_uint32(arg(args, 0))?;
    with_active_ctx(cx, this, JsValue::NULL, |vm, ctx| {
        let limits = ctx.limits;
        let uniform_blocks = MAX_UNIFORM_BLOCKS_PER_STAGE.min(limits.max_uniform_buffers_per_stage as usize);
        let strings = ctx.strings;
        let opt_obj = |o: Option<makepad_js::ObjId>| o.map_or(JsValue::NULL, JsValue::from_obj);
        let unit = &ctx.texture_units[ctx.active_texture_unit];
        let texture = |id: Option<u64>| opt_obj(id.and_then(|id| ctx.textures.get(&id)).map(|t| t.js_obj));
        let val = match pname {
            gl::VENDOR => vm.new_string(strings.vendor),
            gl::RENDERER => vm.new_string(strings.renderer),
            gl::UNMASKED_VENDOR_WEBGL if ctx.enabled_extensions.contains("WEBGL_debug_renderer_info") => vm.new_string(strings.unmasked_vendor),
            gl::UNMASKED_RENDERER_WEBGL if ctx.enabled_extensions.contains("WEBGL_debug_renderer_info") => vm.new_string(strings.unmasked_renderer),
            gl::VERSION => vm.new_string(if ctx.is_webgl2 { strings.version_2 } else { strings.version_1 }),
            gl::SHADING_LANGUAGE_VERSION => vm.new_string(if ctx.is_webgl2 { strings.glsl_2 } else { strings.glsl_1 }),

            // Masks and pixel store flags. Boolean capabilities share the isEnabled path below.
            gl::POLYGON_MODE_WEBGL if ctx.enabled_extensions.contains("WEBGL_polygon_mode") => JsValue::from_i32(ctx.polygon_mode as i32),
            gl::DEPTH_WRITEMASK => JsValue::from_bool(ctx.depth_mask),
            gl::SAMPLE_COVERAGE_INVERT => JsValue::from_bool(ctx.sample_coverage_invert),
            gl::UNPACK_FLIP_Y_WEBGL => JsValue::from_bool(ctx.pixel_store.unpack_flip_y),
            gl::UNPACK_PREMULTIPLY_ALPHA_WEBGL => JsValue::from_bool(ctx.pixel_store.unpack_premultiply_alpha),

            // Vector / typed-array state
            gl::VIEWPORT => scalar_array(vm, &ctx.viewport),
            gl::SCISSOR_BOX => scalar_array(vm, &ctx.scissor_box),
            gl::MAX_VIEWPORT_DIMS => {
                let d = limits.max_texture_dim_2d as i32;
                scalar_array(vm, &[d, d])
            }
            gl::COLOR_CLEAR_VALUE => scalar_array(vm, &ctx.clear_color),
            gl::BLEND_COLOR => scalar_array(vm, &ctx.blend_color),
            gl::DEPTH_RANGE => scalar_array(vm, &ctx.depth_range),
            gl::ALIASED_LINE_WIDTH_RANGE => scalar_array(vm, &[1.0f32, 1.0]),
            gl::ALIASED_POINT_SIZE_RANGE => scalar_array(vm, &makepad_web_types::WEBGL_POINT_SIZE_RANGE),
            gl::COMPRESSED_TEXTURE_FORMATS => {
                let formats: Vec<_> = FORMATS.iter().filter(|f| ctx.enabled_extensions.contains(f.extension)).map(|f| f.value).collect();
                scalar_array(vm, &formats)
            }

            // Blend / depth / stencil / raster numeric state
            p if draw_buffer_parameter(p) => draw_buffer_value(vm, &ctx.draw_buffers[0], p),
            gl::DEPTH_CLEAR_VALUE => JsValue::number(ctx.clear_depth as f64),
            gl::DEPTH_FUNC => JsValue::from_i32(ctx.depth_func.gl() as i32),
            gl::STENCIL_CLEAR_VALUE => JsValue::from_i32(ctx.clear_stencil),
            gl::STENCIL_FUNC => JsValue::from_i32(ctx.stencil_front.ops.compare.gl() as i32),
            gl::STENCIL_FAIL => JsValue::from_i32(ctx.stencil_front.ops.fail_op.gl() as i32),
            gl::STENCIL_PASS_DEPTH_FAIL => JsValue::from_i32(ctx.stencil_front.ops.depth_fail_op.gl() as i32),
            gl::STENCIL_PASS_DEPTH_PASS => JsValue::from_i32(ctx.stencil_front.ops.pass_op.gl() as i32),
            gl::STENCIL_REF => JsValue::from_i32(ctx.stencil_front.ref_val),
            gl::STENCIL_VALUE_MASK => JsValue::number(ctx.stencil_front.value_mask as f64),
            gl::STENCIL_WRITEMASK => JsValue::number(ctx.stencil_front.write_mask as f64),
            gl::STENCIL_BACK_FUNC => JsValue::from_i32(ctx.stencil_back.ops.compare.gl() as i32),
            gl::STENCIL_BACK_FAIL => JsValue::from_i32(ctx.stencil_back.ops.fail_op.gl() as i32),
            gl::STENCIL_BACK_PASS_DEPTH_FAIL => JsValue::from_i32(ctx.stencil_back.ops.depth_fail_op.gl() as i32),
            gl::STENCIL_BACK_PASS_DEPTH_PASS => JsValue::from_i32(ctx.stencil_back.ops.pass_op.gl() as i32),
            gl::STENCIL_BACK_REF => JsValue::from_i32(ctx.stencil_back.ref_val),
            gl::STENCIL_BACK_VALUE_MASK => JsValue::number(ctx.stencil_back.value_mask as f64),
            gl::STENCIL_BACK_WRITEMASK => JsValue::number(ctx.stencil_back.write_mask as f64),
            gl::CULL_FACE_MODE => JsValue::from_i32(ctx.cull_face_mode as i32),
            gl::FRONT_FACE => JsValue::from_i32(ctx.front_face as i32),
            gl::CLIP_ORIGIN_EXT if ctx.enabled_extensions.contains("EXT_clip_control") => JsValue::from_i32(ctx.clip_origin as i32),
            gl::CLIP_DEPTH_MODE_EXT if ctx.enabled_extensions.contains("EXT_clip_control") => JsValue::from_i32(ctx.clip_depth_mode as i32),
            gl::PROVOKING_VERTEX_WEBGL if ctx.enabled_extensions.contains("WEBGL_provoking_vertex") => JsValue::from_i32(ctx.provoking_vertex as i32),
            gl::POLYGON_OFFSET_FACTOR => JsValue::number(ctx.polygon_offset_factor as f64),
            gl::POLYGON_OFFSET_UNITS => JsValue::number(ctx.polygon_offset_units as f64),
            gl::POLYGON_OFFSET_CLAMP_EXT if ctx.enabled_extensions.contains("EXT_polygon_offset_clamp") => JsValue::number(ctx.polygon_offset_clamp as f64),
            gl::LINE_WIDTH => JsValue::number(ctx.line_width as f64),
            gl::SAMPLE_COVERAGE_VALUE => JsValue::number(ctx.sample_coverage_value as f64),
            gl::GENERATE_MIPMAP_HINT => JsValue::from_i32(ctx.generate_mipmap_hint as i32),
            gl::FRAGMENT_SHADER_DERIVATIVE_HINT
                if ctx.is_webgl2 || ctx.enabled_extensions.contains("OES_standard_derivatives") =>
            {
                JsValue::from_i32(ctx.fragment_derivative_hint as i32)
            }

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
                JsValue::from_i32((limits.max_sampled_textures_per_stage * 2).min(MAX_TEXTURE_UNITS as u32) as i32)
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
                // the policy's limit, as far as this context's framebuffers attach
                JsValue::from_i32(limits.max_color_attachments.min(crate::resources::MAX_COLOR_ATTACHMENTS as u32) as i32)
            }
            gl::MAX_SAMPLES if ctx.is_webgl2 => JsValue::from_i32(crate::fbo_rbo::RENDERBUFFER_SAMPLE_COUNTS[0]),
            gl::MAX_CLIP_DISTANCES_WEBGL if ctx.enabled_extensions.contains(CLIP_CULL_DISTANCE) => {
                JsValue::from_i32(makepad_web_types::WEBGL_MAX_CLIP_DISTANCES as i32)
            }
            gl::MAX_CULL_DISTANCES_WEBGL | gl::MAX_COMBINED_CLIP_AND_CULL_DISTANCES_WEBGL
                if ctx.enabled_extensions.contains(CLIP_CULL_DISTANCE) => JsValue::from_i32(0),
            gl::MIN_FRAGMENT_INTERPOLATION_OFFSET_OES if ctx.enabled_extensions.contains(SAMPLE_INTERPOLATION) => JsValue::number(-0.5),
            gl::MAX_FRAGMENT_INTERPOLATION_OFFSET_OES if ctx.enabled_extensions.contains(SAMPLE_INTERPOLATION) => JsValue::number(0.4375),
            gl::FRAGMENT_INTERPOLATION_OFFSET_BITS_OES if ctx.enabled_extensions.contains(SAMPLE_INTERPOLATION) => JsValue::from_i32(4),
            gl::MAX_ELEMENTS_VERTICES | gl::MAX_ELEMENTS_INDICES if ctx.is_webgl2 => JsValue::from_i32(i32::MAX),
            gl::MAX_TEXTURE_LOD_BIAS if ctx.is_webgl2 => JsValue::number(15.0),
            gl::MAX_VERTEX_UNIFORM_BLOCKS | gl::MAX_FRAGMENT_UNIFORM_BLOCKS if ctx.is_webgl2 => {
                JsValue::from_i32(uniform_blocks as i32)
            }
            gl::MAX_COMBINED_UNIFORM_BLOCKS if ctx.is_webgl2 => {
                JsValue::from_i32((uniform_blocks * 2) as i32)
            }
            gl::MAX_UNIFORM_BUFFER_BINDINGS if ctx.is_webgl2 => JsValue::from_i32(MAX_UBO_BINDINGS as i32),
            gl::MAX_UNIFORM_BLOCK_SIZE if ctx.is_webgl2 => JsValue::from_i32(MAX_UNIFORM_BLOCK_SIZE as i32),
            gl::MAX_COMBINED_VERTEX_UNIFORM_COMPONENTS | gl::MAX_COMBINED_FRAGMENT_UNIFORM_COMPONENTS
                if ctx.is_webgl2 =>
            {
                // the loose components and the blocks', four bytes each
                JsValue::from_i32(4096 + (uniform_blocks as i32) * (MAX_UNIFORM_BLOCK_SIZE as i32) / 4)
            }
            gl::UNIFORM_BUFFER_OFFSET_ALIGNMENT if ctx.is_webgl2 => JsValue::from_i32(UBO_OFFSET_ALIGNMENT as i32),
            gl::MIN_PROGRAM_TEXEL_OFFSET if ctx.is_webgl2 => JsValue::from_i32(-8),
            gl::MAX_PROGRAM_TEXEL_OFFSET if ctx.is_webgl2 => JsValue::from_i32(7),
            gl::MAX_ELEMENT_INDEX if ctx.is_webgl2 => JsValue::number(f64::from(u32::MAX - 1)),
            gl::MAX_TRANSFORM_FEEDBACK_INTERLEAVED_COMPONENTS if ctx.is_webgl2 => JsValue::from_i32(MAX_TF_INTERLEAVED_COMPONENTS as i32),
            gl::MAX_TRANSFORM_FEEDBACK_SEPARATE_ATTRIBS if ctx.is_webgl2 => JsValue::from_i32(4),
            gl::MAX_TRANSFORM_FEEDBACK_SEPARATE_COMPONENTS if ctx.is_webgl2 => JsValue::from_i32(4),
            gl::TRANSFORM_FEEDBACK_ACTIVE if ctx.is_webgl2 => JsValue::from_bool(
                ctx.current_tf().program.is_some(),
            ),
            gl::TRANSFORM_FEEDBACK_PAUSED if ctx.is_webgl2 => JsValue::from_bool(
                ctx.current_tf().paused,
            ),
            gl::MAX_SERVER_WAIT_TIMEOUT if ctx.is_webgl2 => JsValue::from_i32(0),
            gl::MAX_CLIENT_WAIT_TIMEOUT_WEBGL if ctx.is_webgl2 => JsValue::from_i32(0),
            gl::MAX_TEXTURE_MAX_ANISOTROPY_EXT if ctx.enabled_extensions.contains("EXT_texture_filter_anisotropic") => {
                JsValue::number(16.0)
            }

            // Bit depths & multisample counts
            gl::RED_BITS..=gl::STENCIL_BITS => {
                let channel = (pname - gl::RED_BITS) as usize;
                let bits = if let Some(fbo) = ctx.draw_framebuffer.and_then(|id| ctx.framebuffers.get(&id)) {
                    let attachment = match pname {
                        gl::DEPTH_BITS => fbo.depth_stencil.or(fbo.depth),
                        gl::STENCIL_BITS => fbo.depth_stencil.or(fbo.stencil),
                        _ => {
                            let slot = fbo.draw_buffers[0].saturating_sub(gl::COLOR_ATTACHMENT0) as usize;
                            fbo.color.get(slot).copied().flatten()
                        }
                    };
                    attachment.and_then(|a| crate::fbo_query::attachment_format(ctx, a))
                        .map_or(0, |(f, i)| crate::fbo_query::format_bits(f, i)[channel])
                } else {
                    match pname {
                        gl::ALPHA_BITS if !ctx.options.alpha => 0,
                        gl::STENCIL_BITS if !ctx.options.stencil => 0,
                        gl::DEPTH_BITS => if ctx.options.depth { 24 } else { 0 },
                        _ => 8,
                    }
                };
                JsValue::from_i32(bits)
            }
            gl::SUBPIXEL_BITS => JsValue::from_i32(4),
            gl::SAMPLES | gl::SAMPLE_BUFFERS => {
                let reported = ctx.fbo_samples(ctx.draw_framebuffer) as i32;
                JsValue::from_i32(if pname == gl::SAMPLES { reported } else { i32::from(reported > 0) })
            }
            gl::IMPLEMENTATION_COLOR_READ_FORMAT | gl::IMPLEMENTATION_COLOR_READ_TYPE
                if ctx.check_fbo_status(ctx.read_framebuffer) != gl::FRAMEBUFFER_COMPLETE
                    || crate::read_pixels::read_source(ctx).is_err() => {
                return Err(gl::INVALID_OPERATION);
            }
            gl::IMPLEMENTATION_COLOR_READ_FORMAT => JsValue::from_i32(crate::read_pixels::implementation_read_pair(ctx).0 as i32),
            gl::IMPLEMENTATION_COLOR_READ_TYPE => JsValue::from_i32(crate::read_pixels::implementation_read_pair(ctx).1 as i32),

            // Bindings
            gl::ACTIVE_TEXTURE => JsValue::from_i32((gl::TEXTURE0 + ctx.active_texture_unit as u32) as i32),
            gl::CURRENT_PROGRAM => opt_obj(ctx.current_program.and_then(|id| ctx.programs.get(&id)).map(|p| p.js_obj)),
            gl::ARRAY_BUFFER_BINDING => ctx.buffer_object(ctx.array_buffer),
            gl::ELEMENT_ARRAY_BUFFER_BINDING => ctx.buffer_object(ctx.current_vao().element_array_buffer),
            gl::UNIFORM_BUFFER_BINDING if ctx.is_webgl2 => ctx.buffer_object(ctx.uniform_buffer),
            gl::TRANSFORM_FEEDBACK_BUFFER_BINDING if ctx.is_webgl2 => ctx.buffer_object(ctx.transform_feedback_buffer),
            gl::TRANSFORM_FEEDBACK_BINDING if ctx.is_webgl2 => {
                opt_obj(ctx.bound_transform_feedback.and_then(|id| ctx.transform_feedbacks.get(&id)).and_then(|tf| tf.js_obj))
            }
            gl::COPY_READ_BUFFER_BINDING if ctx.is_webgl2 => ctx.buffer_object(ctx.copy_read_buffer),
            gl::COPY_WRITE_BUFFER_BINDING if ctx.is_webgl2 => ctx.buffer_object(ctx.copy_write_buffer),
            gl::PIXEL_PACK_BUFFER_BINDING if ctx.is_webgl2 => ctx.buffer_object(ctx.pixel_pack_buffer),
            gl::PIXEL_UNPACK_BUFFER_BINDING if ctx.is_webgl2 => ctx.buffer_object(ctx.pixel_unpack_buffer),
            gl::FRAMEBUFFER_BINDING => {
                opt_obj(ctx.draw_framebuffer.and_then(|id| ctx.framebuffers.get(&id)).map(|f| f.js_obj))
            }
            gl::READ_FRAMEBUFFER_BINDING if ctx.is_webgl2 => {
                opt_obj(ctx.read_framebuffer.and_then(|id| ctx.framebuffers.get(&id)).map(|f| f.js_obj))
            }
            gl::RENDERBUFFER_BINDING => {
                opt_obj(ctx.renderbuffer.and_then(|id| ctx.renderbuffers.get(&id)).map(|r| r.js_obj))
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
            gl::TEXTURE_BINDING_2D => texture(unit.tex_2d),
            gl::TEXTURE_BINDING_CUBE_MAP => texture(unit.tex_cube),
            gl::TEXTURE_BINDING_3D if ctx.is_webgl2 => texture(unit.tex_3d),
            gl::TEXTURE_BINDING_2D_ARRAY if ctx.is_webgl2 => texture(unit.tex_2d_array),
            gl::SAMPLER_BINDING if ctx.is_webgl2 => opt_obj(
                ctx.bound_samplers[ctx.active_texture_unit]
                    .and_then(|id| ctx.samplers.get(&id))
                    .map(|s| s.js_obj),
            ),
            gl::READ_BUFFER if ctx.is_webgl2 => {
                let rb = ctx
                    .read_framebuffer
                    .and_then(|id| ctx.framebuffers.get(&id))
                    .map(|f| f.read_buffer)
                    .unwrap_or(ctx.default_read_buffer);
                JsValue::from_i32(rb as i32)
            }
            gl::DRAW_BUFFER0..=gl::DRAW_BUFFER7
                if ctx.is_webgl2 || ctx.enabled_extensions.contains("WEBGL_draw_buffers") =>
            {
                let slot = (pname - gl::DRAW_BUFFER0) as usize;
                let db = ctx
                    .draw_framebuffer
                    .and_then(|id| ctx.framebuffers.get(&id))
                    .map_or(ctx.default_draw_buffer, |f| f.draw_buffers[slot]);
                JsValue::from_i32(db as i32)
            }
            _ => match ctx.pixel_store.numeric(pname, ctx.is_webgl2) {
                Some(value) => JsValue::from_i32(*value as i32),
                None => crate::gl_state_ops::capability(ctx, pname, None).map_or(JsValue::NULL, JsValue::from_bool),
            },
        };
        Ok(val)
    })
}

pub(crate) fn draw_buffer_parameter(p: u32) -> bool {
    matches!(p, gl::BLEND_SRC_RGB | gl::BLEND_DST_RGB | gl::BLEND_SRC_ALPHA | gl::BLEND_DST_ALPHA
        | gl::BLEND_EQUATION_RGB | gl::BLEND_EQUATION_ALPHA | gl::COLOR_WRITEMASK)
}

pub(crate) fn draw_buffer_value(vm: &mut Vm, b: &crate::resources::DrawBufferState, p: u32) -> JsValue {
    let n = match p {
        gl::BLEND_SRC_RGB => b.factors[0], gl::BLEND_DST_RGB => b.factors[1],
        gl::BLEND_SRC_ALPHA => b.factors[2], gl::BLEND_DST_ALPHA => b.factors[3],
        gl::BLEND_EQUATION_RGB => b.equations[0].gl(),
        gl::BLEND_EQUATION_ALPHA => b.equations[1].gl(),
        gl::COLOR_WRITEMASK => return JsValue::from_obj(vm.new_array(b.mask.map(JsValue::from_bool).to_vec())),
        _ => return JsValue::NULL,
    };
    JsValue::from_i32(n as i32)
}

// --- Extensions ---

pub(crate) fn gl_get_supported_extensions(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_mut(cx, this, |vm, ctx| {
        if ctx.is_lost() {
            return Ok(JsValue::NULL);
        }
        let elems: Vec<JsValue> = EXTENSIONS.iter().filter(|e| e.supported(ctx)).map(|e| vm.new_string(e.name)).collect();
        Ok(JsValue::from_obj(vm.new_array(elems)))
    })
}

pub(crate) fn gl_get_extension(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let req_name = cx.to_string(arg(args, 0))?.to_string();
    with_bindings(cx, this, |vm, bindings, ctx| {
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let Some(extension) = EXTENSIONS.iter().find(|e| e.name.eq_ignore_ascii_case(&req_name) && e.supported(ctx)) else {
            return Ok(JsValue::NULL);
        };
        let canon = extension.name;
        if let Some(&cached) = ctx.extension_objs.get(canon) {
            return Ok(JsValue::from_obj(cached));
        }
        let proto = extension_proto(vm, bindings, extension);
        let ext_obj = vm.alloc_host_object(Some(proto), bindings.classes.extension, ctx.id.0, Vec::new());
        ctx.enabled_extensions.insert(canon);
        match canon {
            "OES_texture_float" => { ctx.enabled_extensions.insert("WEBGL_color_buffer_float"); }
            "OES_texture_half_float" => { ctx.enabled_extensions.insert("EXT_color_buffer_half_float"); }
            "WEBGL_multi_draw" if !ctx.is_webgl2 => { ctx.enabled_extensions.insert("ANGLE_instanced_arrays"); }
            _ => {}
        }
        if matches!(canon, "OES_texture_float" | "WEBGL_color_buffer_float" | "EXT_color_buffer_float") && ctx.supports_pipeline(PipelineProbe::FloatBlend) {
            ctx.enabled_extensions.insert("EXT_float_blend");
        }
        ctx.extension_objs.insert(canon, ext_obj);
        Ok(JsValue::from_obj(ext_obj))
    })
}

/// The prototype this realm's objects of `extension` share: its constants, then its methods.
fn extension_proto(vm: &mut Vm, bindings: &mut crate::WebGlBindings, extension: &'static Extension) -> makepad_js::ObjId {
    let key = (vm.current_realm(), extension.name);
    if let Some(&proto) = bindings.extension_protos.get(&key) { return proto; }
    let proto = vm.alloc_ordinary(Some(vm.realm.object_proto));
    bindings.extension_protos.insert(key, proto);
    vm.define_tag(proto, extension.interface);
    for f in FORMATS.iter().filter(|f| f.extension == extension.name) { define_const(vm, proto, f.name, f.value); }
    if extension.name == "WEBGL_draw_buffers" {
        for i in 0..16 { define_const(vm, proto, &format!("COLOR_ATTACHMENT{i}_WEBGL"), gl::COLOR_ATTACHMENT0 + i); }
        for i in 0..16 { define_const(vm, proto, &format!("DRAW_BUFFER{i}_WEBGL"), gl::DRAW_BUFFER0 + i); }
    }
    let (constants, methods) = extension_members(extension.name);
    for &(name, value) in constants { define_const(vm, proto, name, value); }
    for &(name, len, cb) in methods { define_method(vm, proto, name, len, cb); }
    proto
}

pub(crate) const SAMPLE_VARIABLES: &str = "OES_sample_variables";
pub(crate) const SAMPLE_INTERPOLATION: &str = "OES_shader_multisample_interpolation";
pub(crate) const CLIP_CULL_DISTANCE: &str = "WEBGL_clip_cull_distance";
pub(crate) const STENCIL_TEXTURING: &str = "WEBGL_stencil_texturing";

type ExtensionMembers = (&'static [(&'static str, u32)], &'static [(&'static str, u16, NativeCallback)]);

fn extension_members(name: &str) -> ExtensionMembers {
    use crate::gl_state_ops as st;
    match name {
        "ANGLE_instanced_arrays" => (&[("VERTEX_ATTRIB_ARRAY_DIVISOR_ANGLE", gl::VERTEX_ATTRIB_ARRAY_DIVISOR)], &[
            ("drawArraysInstancedANGLE", 4, ext_draw_instanced::<false>),
            ("drawElementsInstancedANGLE", 5, ext_draw_instanced::<true>),
            ("vertexAttribDivisorANGLE", 2, ext_vertex_attrib_divisor),
        ]),
        "EXT_blend_minmax" => (&[("MIN_EXT", gl::MIN), ("MAX_EXT", gl::MAX)], &[]),
        "EXT_clip_control" => (&[
            ("LOWER_LEFT_EXT", gl::LOWER_LEFT_EXT),
            ("UPPER_LEFT_EXT", gl::UPPER_LEFT_EXT),
            ("NEGATIVE_ONE_TO_ONE_EXT", gl::NEGATIVE_ONE_TO_ONE_EXT),
            ("ZERO_TO_ONE_EXT", gl::ZERO_TO_ONE_EXT),
            ("CLIP_ORIGIN_EXT", gl::CLIP_ORIGIN_EXT),
            ("CLIP_DEPTH_MODE_EXT", gl::CLIP_DEPTH_MODE_EXT),
        ], &[("clipControlEXT", 2, ext_clip_control)]),
        "EXT_color_buffer_half_float" => (&[
            ("RGBA16F_EXT", gl::RGBA16F),
            ("RGB16F_EXT", gl::RGB16F),
            ("FRAMEBUFFER_ATTACHMENT_COMPONENT_TYPE_EXT", gl::FRAMEBUFFER_ATTACHMENT_COMPONENT_TYPE),
            ("UNSIGNED_NORMALIZED_EXT", gl::UNSIGNED_NORMALIZED),
        ], &[]),
        "EXT_depth_clamp" => (&[("DEPTH_CLAMP_EXT", gl::DEPTH_CLAMP_EXT)], &[]),
        "EXT_polygon_offset_clamp" => (&[("POLYGON_OFFSET_CLAMP_EXT", gl::POLYGON_OFFSET_CLAMP_EXT)],
            &[("polygonOffsetClampEXT", 3, ext_polygon_offset_clamp)]),
        "EXT_texture_filter_anisotropic" => (&[
            ("TEXTURE_MAX_ANISOTROPY_EXT", gl::TEXTURE_MAX_ANISOTROPY_EXT),
            ("MAX_TEXTURE_MAX_ANISOTROPY_EXT", gl::MAX_TEXTURE_MAX_ANISOTROPY_EXT),
        ], &[]),
        "EXT_texture_mirror_clamp_to_edge" => (&[("MIRROR_CLAMP_TO_EDGE_EXT", gl::MIRROR_CLAMP_TO_EDGE_EXT)], &[]),
        "EXT_sRGB" => (&[
            ("SRGB_EXT", gl::SRGB),
            ("SRGB_ALPHA_EXT", gl::SRGB_ALPHA),
            ("SRGB8_ALPHA8_EXT", gl::SRGB8_ALPHA8),
            ("FRAMEBUFFER_ATTACHMENT_COLOR_ENCODING_EXT", gl::FRAMEBUFFER_ATTACHMENT_COLOR_ENCODING),
        ], &[]),
        "OES_draw_buffers_indexed" => (&[], &[
            ("blendEquationSeparateiOES", 3, st::gl_blend_equation::<true, true>),
            ("blendEquationiOES", 2, st::gl_blend_equation::<true, false>),
            ("blendFuncSeparateiOES", 5, st::gl_blend_func::<true, true>),
            ("blendFunciOES", 3, st::gl_blend_func::<true, false>),
            ("colorMaskiOES", 5, st::gl_color_mask::<true>),
            ("disableiOES", 2, st::indexed_enable::<false>),
            ("enableiOES", 2, st::indexed_enable::<true>),
        ]),
        SAMPLE_INTERPOLATION => (&[
            ("MIN_FRAGMENT_INTERPOLATION_OFFSET_OES", gl::MIN_FRAGMENT_INTERPOLATION_OFFSET_OES),
            ("MAX_FRAGMENT_INTERPOLATION_OFFSET_OES", gl::MAX_FRAGMENT_INTERPOLATION_OFFSET_OES),
            ("FRAGMENT_INTERPOLATION_OFFSET_BITS_OES", gl::FRAGMENT_INTERPOLATION_OFFSET_BITS_OES),
        ], &[]),
        "OES_standard_derivatives" => (&[("FRAGMENT_SHADER_DERIVATIVE_HINT_OES", gl::FRAGMENT_SHADER_DERIVATIVE_HINT)], &[]),
        "OES_texture_half_float" => (&[("HALF_FLOAT_OES", gl::HALF_FLOAT_OES)], &[]),
        // Web IDL makes every argument of these methods optional.
        "OES_vertex_array_object" => (&[("VERTEX_ARRAY_BINDING_OES", gl::VERTEX_ARRAY_BINDING)], &[
            ("bindVertexArrayOES", 0, va::gl_bind_vertex_array::<true>),
            ("createVertexArrayOES", 0, va::gl_create_vertex_array::<true>),
            ("deleteVertexArrayOES", 0, va::gl_delete_vertex_array::<true>),
            ("isVertexArrayOES", 0, va::gl_is_vertex_array::<true>),
        ]),
        CLIP_CULL_DISTANCE => (&[
            ("MAX_CLIP_DISTANCES_WEBGL", gl::MAX_CLIP_DISTANCES_WEBGL),
            ("MAX_CULL_DISTANCES_WEBGL", gl::MAX_CULL_DISTANCES_WEBGL),
            ("MAX_COMBINED_CLIP_AND_CULL_DISTANCES_WEBGL", gl::MAX_COMBINED_CLIP_AND_CULL_DISTANCES_WEBGL),
            ("CLIP_DISTANCE0_WEBGL", gl::CLIP_DISTANCE0_WEBGL),
            ("CLIP_DISTANCE1_WEBGL", gl::CLIP_DISTANCE0_WEBGL + 1),
            ("CLIP_DISTANCE2_WEBGL", gl::CLIP_DISTANCE0_WEBGL + 2),
            ("CLIP_DISTANCE3_WEBGL", gl::CLIP_DISTANCE0_WEBGL + 3),
            ("CLIP_DISTANCE4_WEBGL", gl::CLIP_DISTANCE0_WEBGL + 4),
            ("CLIP_DISTANCE5_WEBGL", gl::CLIP_DISTANCE0_WEBGL + 5),
            ("CLIP_DISTANCE6_WEBGL", gl::CLIP_DISTANCE0_WEBGL + 6),
            ("CLIP_DISTANCE7_WEBGL", gl::CLIP_DISTANCE7_WEBGL),
        ], &[]),
        "WEBGL_color_buffer_float" => (&[
            ("RGBA32F_EXT", gl::RGBA32F),
            ("FRAMEBUFFER_ATTACHMENT_COMPONENT_TYPE_EXT", gl::FRAMEBUFFER_ATTACHMENT_COMPONENT_TYPE),
            ("UNSIGNED_NORMALIZED_EXT", gl::UNSIGNED_NORMALIZED),
        ], &[]),
        ASTC => (&[], &[("getSupportedProfiles", 0, ext_astc_profiles)]),
        "WEBGL_debug_renderer_info" => (&[
            ("UNMASKED_VENDOR_WEBGL", gl::UNMASKED_VENDOR_WEBGL),
            ("UNMASKED_RENDERER_WEBGL", gl::UNMASKED_RENDERER_WEBGL),
        ], &[]),
        "WEBGL_debug_shaders" => (&[], &[("getTranslatedShaderSource", 1, ext_translated_source)]),
        "WEBGL_depth_texture" => (&[("UNSIGNED_INT_24_8_WEBGL", gl::UNSIGNED_INT_24_8)], &[]),
        "WEBGL_draw_buffers" => (&[
            ("MAX_COLOR_ATTACHMENTS_WEBGL", gl::MAX_COLOR_ATTACHMENTS),
            ("MAX_DRAW_BUFFERS_WEBGL", gl::MAX_DRAW_BUFFERS),
        ], &[("drawBuffersWEBGL", 1, ext_draw_buffers)]),
        "WEBGL_lose_context" => (&[], &[("loseContext", 0, ext_lose_context), ("restoreContext", 0, ext_restore_context)]),
        "WEBGL_multi_draw" => (&[], &[
            ("multiDrawArraysWEBGL", 6, ext_multi_draw::<false, false>),
            ("multiDrawElementsWEBGL", 7, ext_multi_draw::<true, false>),
            ("multiDrawArraysInstancedWEBGL", 8, ext_multi_draw::<false, true>),
            ("multiDrawElementsInstancedWEBGL", 9, ext_multi_draw::<true, true>),
        ]),
        "WEBGL_polygon_mode" => (&[
            ("POLYGON_MODE_WEBGL", gl::POLYGON_MODE_WEBGL),
            ("POLYGON_OFFSET_LINE_WEBGL", gl::POLYGON_OFFSET_LINE_WEBGL),
            ("LINE_WEBGL", gl::LINE_WEBGL),
            ("FILL_WEBGL", gl::FILL_WEBGL),
        ], &[("polygonModeWEBGL", 2, ext_polygon_mode)]),
        "WEBGL_provoking_vertex" => (&[
            ("FIRST_VERTEX_CONVENTION_WEBGL", gl::FIRST_VERTEX_CONVENTION_WEBGL),
            ("LAST_VERTEX_CONVENTION_WEBGL", gl::LAST_VERTEX_CONVENTION_WEBGL),
            ("PROVOKING_VERTEX_WEBGL", gl::PROVOKING_VERTEX_WEBGL),
        ], &[("provokingVertexWEBGL", 1, ext_provoking_vertex)]),
        STENCIL_TEXTURING => (&[
            ("DEPTH_STENCIL_TEXTURE_MODE_WEBGL", gl::DEPTH_STENCIL_TEXTURE_MODE_WEBGL),
            ("STENCIL_INDEX_WEBGL", gl::STENCIL_INDEX_WEBGL),
        ], &[]),
        _ => (&[], &[]),
    }
}

fn ext_polygon_mode(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let [face, mode] = components::<u32, 2>(cx, args, 0)?;
    with_ext_ctx(cx, this, "WEBGL_polygon_mode", ExtensionReturn::Void, |_, _, ctx| {
        if !ctx.is_lost() {
            if face == gl::FRONT_AND_BACK && matches!(mode, gl::LINE_WEBGL | gl::FILL_WEBGL) {
                ctx.polygon_mode = mode;
            } else {
                ctx.record_error(gl::INVALID_ENUM);
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn ext_provoking_vertex(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mode = cx.to_uint32(arg(args, 0))?;
    with_ext_ctx(cx, this, "WEBGL_provoking_vertex", ExtensionReturn::Void, |_, _, ctx| {
        if !ctx.is_lost() {
            if matches!(mode, gl::FIRST_VERTEX_CONVENTION_WEBGL | gl::LAST_VERTEX_CONVENTION_WEBGL) {
                ctx.provoking_vertex = mode;
            } else {
                ctx.record_error(gl::INVALID_ENUM);
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn ext_clip_control(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let [origin, depth] = components::<u32, 2>(cx, args, 0)?;
    with_ext_ctx(cx, this, "EXT_clip_control", ExtensionReturn::Void, |_, _, ctx| {
        if !ctx.is_lost() {
            if matches!(origin, gl::LOWER_LEFT_EXT | gl::UPPER_LEFT_EXT)
                && matches!(depth, gl::NEGATIVE_ONE_TO_ONE_EXT | gl::ZERO_TO_ONE_EXT) {
                (ctx.clip_origin, ctx.clip_depth_mode) = (origin, depth);
            } else {
                ctx.record_error(gl::INVALID_ENUM);
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn ext_polygon_offset_clamp(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let [factor, units, clamp] = components::<f32, 3>(cx, args, 0)?;
    with_ext_ctx(cx, this, "EXT_polygon_offset_clamp", ExtensionReturn::Void, |_, _, ctx| {
        if !ctx.is_lost() {
            (ctx.polygon_offset_factor, ctx.polygon_offset_units, ctx.polygon_offset_clamp) = (factor, units, clamp);
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn ext_astc_profiles(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ext_ctx(cx, this, ASTC, ExtensionReturn::List, |vm, _, ctx| {
        let profiles = if ctx.is_lost() { Vec::new() } else { vec![vm.new_string("ldr")] };
        Ok(JsValue::from_obj(vm.new_array(profiles)))
    })
}

/// The compiler takes GLSL as the page wrote it, so a shader's translation is its compiled source.
fn ext_translated_source(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let shader = arg(args, 0);
    with_ext_ctx(cx, this, "WEBGL_debug_shaders", ExtensionReturn::Text, |vm, bindings, ctx| {
        let (owner, id) = crate::require_res_handle(vm, bindings, crate::ResKind::Shader, shader)?;
        if ctx.is_lost() { return Ok(vm.new_string("")); }
        if owner != ctx.id { ctx.record_error(gl::INVALID_OPERATION); return Ok(vm.new_string("")); }
        crate::shaders_uniforms::finish_compile(ctx, id);
        let source = ctx.shaders.get(&id).filter(|s| s.compile_status).map_or("", |s| s.compiled_source.as_str());
        Ok(vm.new_string(source))
    })
}

fn ext_multi_draw<const INDEXED: bool, const INSTANCED: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    use crate::pipeline_pass::{DrawRange, DrawSource};
    let mode = cx.to_uint32(arg(args, 0))?;
    let second = if INDEXED { 4 } else { 3 };
    let end = second + if INSTANCED { 4 } else { 2 };
    let count = cx.to_int32(arg(args, end))?;
    let n = count.max(0) as usize;
    // Take one snapshot per requested slice. No JS conversion can mutate the lists between
    // bounds validation and recording, even when the caller uses shared typed arrays.
    let list = |cx: &mut JsContext<'_>, i: usize| {
        let value = arg(args, i);
        let offset = cx.to_number(arg(args, i + 1))?.trunc().rem_euclid(18446744073709551616.0) as usize;
        if n == 0 && value.as_obj().is_some_and(|o| cx.vm.typed_array_info(o).is_some() || cx.vm.is_array(value)) {
            return Ok(Some(Vec::new()));
        }
        Sequence::Slice { offset, length: n }.read::<i32>(cx, value)
    };
    let a = list(cx, 1)?;
    let ty = if INDEXED { Some(cx.to_uint32(arg(args, 3))?) } else { None };
    let b = list(cx, second)?;
    let instances = if INSTANCED { list(cx, second + 2)? } else { Some(Vec::new()) };
    with_ext_ctx(cx, this, "WEBGL_multi_draw", ExtensionReturn::Void, |vm, _, ctx| {
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if count < 0 { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); }
        let (Some(a), Some(b), Some(instances)) = (a, b, instances) else {
            ctx.record_error(gl::INVALID_OPERATION);
            return Ok(JsValue::UNDEFINED);
        };
        if INSTANCED && !ctx.is_webgl2 && n != 0 && !ctx.has_per_vertex_input() {
            ctx.record_error(gl::INVALID_OPERATION);
            return Ok(JsValue::UNDEFINED);
        }
        vm.charge_fuel(n as u64)?;
        let ranges = (0..n).map(|i| {
            let (source, count) = match ty {
                Some(ty) => (DrawSource::Elements { ty, offset: b[i] as i64 }, a[i]),
                None => (DrawSource::Arrays { first: a[i] }, b[i]),
            };
            DrawRange { source, count, instances: if INSTANCED { instances[i] } else { 1 } }
        });
        let mut checked = Vec::new();
        if checked.try_reserve_exact(n).is_err() {
            ctx.record_error(gl::OUT_OF_MEMORY);
            return Ok(JsValue::UNDEFINED);
        }
        for range in ranges {
            match ctx.validate_draw(mode, range) {
                Ok(draw) => checked.push(draw),
                Err(code) => {
                    ctx.record_error(code);
                    return Ok(JsValue::UNDEFINED);
                }
            }
        }
        for (i, range) in checked.into_iter().enumerate() {
            if let Err(code) = ctx.record_draw(mode, range, i as i32) {
                ctx.record_error(code);
                break;
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn ext_draw_instanced<const INDEXED: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let mode = cx.to_uint32(arg(args, 0))?;
    let draw = crate::buffers_draw::draw_args::<INDEXED, true>(cx, args, 1)?;
    with_ext_ctx(cx, this, "ANGLE_instanced_arrays", ExtensionReturn::Void, |_, _, ctx| {
        if !ctx.is_lost() && !ctx.has_per_vertex_input() {
            ctx.record_error(gl::INVALID_OPERATION);
        } else {
            ctx.draw_single(mode, draw);
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn ext_vertex_attrib_divisor(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let idx = cx.to_uint32(arg(args, 0))? as usize;
    let divisor = cx.to_uint32(arg(args, 1))?;
    with_ext_ctx(cx, this, "ANGLE_instanced_arrays", ExtensionReturn::Void, |_, _, ctx| {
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
    with_ext_ctx(cx, this, "WEBGL_draw_buffers", ExtensionReturn::Void, |_, _, ctx| {
        draw_buffers_for_ctx(ctx, &bufs);
        Ok(JsValue::UNDEFINED)
    })
}

fn ext_lose_context(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ext_ctx(cx, this, "WEBGL_lose_context", ExtensionReturn::Void, |_, _, ctx| {
        if ctx.is_lost() {
            ctx.record_extension_error(gl::INVALID_OPERATION);
            return Ok(JsValue::UNDEFINED);
        }
        ctx.mark_lost("WEBGL_lose_context.loseContext()", true);
        Ok(JsValue::UNDEFINED)
    })
}

fn ext_restore_context(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ext_ctx(cx, this, "WEBGL_lose_context", ExtensionReturn::Void, |_, _, ctx| {
        use crate::state::RestoreState;
        if ctx.is_lost() && ctx.lost_by_extension && matches!(ctx.restore_state, RestoreState::Allowed | RestoreState::Requested) {
            ctx.restore_state = RestoreState::Requested;
        } else {
            ctx.record_extension_error(gl::INVALID_OPERATION);
        }
        Ok(JsValue::UNDEFINED)
    })
}
