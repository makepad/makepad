//! Prototype method and accessor registration for WebGLRenderingContext & WebGL2RenderingContext.

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, NativeCallback, ObjId, PropFlags};

use crate::buffers_draw as bd;
use crate::fbo_rbo as fr;
use crate::gl_state_ops as st;
use crate::params_ext as pe;
use crate::shaders_uniforms as su;
use crate::texture_ops as to;
use crate::textures_fbo as tf;
use crate::ubo_sync as us;
use crate::uniform_upload as uu;
use crate::vao_attribs as va;
use crate::{arg, define_accessor, define_method};

// Web IDL uses the shortest overload for both Function.length and the minimum
// argument count. Check it before any conversion can run script or change GL state.
macro_rules! methods {
    ($(($name:literal, $len:literal, $callback:path)),* $(,)?) => {
        &[$(($name, $len, |cx, this, args| {
            if args.get(..$len).is_none() {
                return Err(cx.vm.type_error(concat!($name, " requires at least ", stringify!($len), " arguments")));
            }
            $callback(cx, this, args)
        })),*]
    };
}

/// The attributes come before the constants, as the interface lists them.
pub(crate) fn install_context_attributes(vm: &mut Vm, proto: ObjId) {
    define_accessor(vm, proto, "canvas", Some(pe::gl_get_canvas), None);
    define_accessor(vm, proto, "drawingBufferWidth", Some(pe::gl_get_drawing_buffer_size::<true>), None);
    define_accessor(vm, proto, "drawingBufferHeight", Some(pe::gl_get_drawing_buffer_size::<false>), None);
    define_accessor(
        vm,
        proto,
        "drawingBufferColorSpace",
        Some(pe::gl_get_color_space::<false>),
        Some(pe::gl_set_color_space::<false>),
    );
    define_accessor(vm, proto, "unpackColorSpace", Some(pe::gl_get_color_space::<true>), Some(pe::gl_set_color_space::<true>));
}

pub(crate) fn install_context_methods(vm: &mut Vm, proto: ObjId, is_webgl2: bool) {
    type Methods = &'static [(&'static str, u16, NativeCallback)];
    // Each interface lists its methods by name, the ones Web IDL overloads or takes from a
    // second partial interface after the others.
    let common: [Methods; 2] = [methods![
        ("activeTexture", 1, tf::gl_active_texture),
        ("attachShader", 2, su::gl_set_shader_attached::<true>),
        ("bindAttribLocation", 3, su::gl_bind_attrib_location),
        ("bindRenderbuffer", 2, fr::gl_bind_renderbuffer),
        ("blendColor", 4, st::gl_blend_color),
        ("blendEquation", 1, st::gl_blend_equation::<false, false>),
        ("blendEquationSeparate", 2, st::gl_blend_equation::<false, true>),
        ("blendFunc", 2, st::gl_blend_func::<false, false>),
        ("blendFuncSeparate", 4, st::gl_blend_func::<false, true>),
        ("bufferData", 3, bd::gl_buffer_data),
        ("bufferSubData", 3, bd::gl_buffer_sub_data),
        ("checkFramebufferStatus", 1, fr::gl_check_framebuffer_status),
        ("compileShader", 1, su::gl_compile_shader),
        ("compressedTexImage2D", 7, crate::compressed_texture::upload::<false, false>),
        ("compressedTexSubImage2D", 8, crate::compressed_texture::upload::<false, true>),
        ("copyTexImage2D", 8, crate::copy_tex::gl_copy_tex_image_2d),
        ("copyTexSubImage2D", 8, crate::copy_tex::gl_copy_tex_sub_image::<false>),
        ("createBuffer", 0, bd::gl_create_buffer),
        ("createFramebuffer", 0, fr::gl_create_framebuffer),
        ("createProgram", 0, su::gl_create_program),
        ("createRenderbuffer", 0, fr::gl_create_renderbuffer),
        ("createShader", 1, su::gl_create_shader),
        ("createTexture", 0, tf::gl_create_texture),
        ("cullFace", 1, st::gl_cull_face),
        ("deleteBuffer", 1, bd::gl_delete_buffer),
        ("deleteFramebuffer", 1, fr::gl_delete_framebuffer),
        ("deleteProgram", 1, su::gl_delete_program),
        ("deleteRenderbuffer", 1, fr::gl_delete_renderbuffer),
        ("deleteShader", 1, su::gl_delete_shader),
        ("deleteTexture", 1, tf::gl_delete_texture),
        ("depthFunc", 1, st::gl_depth_func),
        ("depthMask", 1, st::gl_depth_mask),
        ("depthRange", 2, st::gl_depth_range),
        ("detachShader", 2, su::gl_set_shader_attached::<false>),
        ("disable", 1, st::gl_set_enabled::<false>),
        ("enable", 1, st::gl_set_enabled::<true>),
        ("finish", 0, bd::gl_finish),
        ("flush", 0, bd::gl_flush),
        ("framebufferRenderbuffer", 4, fr::gl_framebuffer_renderbuffer),
        ("framebufferTexture2D", 5, fr::gl_framebuffer_texture_2d),
        ("frontFace", 1, st::gl_front_face),
        ("generateMipmap", 1, to::gl_generate_mipmap),
        ("getActiveAttrib", 2, su::gl_get_active::<true>),
        ("getActiveUniform", 2, su::gl_get_active::<false>),
        ("getAttachedShaders", 1, su::gl_get_attached_shaders),
        ("getAttribLocation", 2, su::gl_get_location::<true>),
        ("getBufferParameter", 2, bd::gl_get_buffer_parameter),
        ("getContextAttributes", 0, pe::gl_get_context_attributes),
        ("getError", 0, pe::gl_get_error),
        ("getExtension", 1, pe::gl_get_extension),
        ("getFramebufferAttachmentParameter", 3, crate::fbo_query::gl_get_framebuffer_attachment_parameter),
        ("getParameter", 1, pe::gl_get_parameter),
        ("getProgramInfoLog", 1, su::gl_get_program_info_log),
        ("getProgramParameter", 2, su::gl_get_program_parameter),
        ("getRenderbufferParameter", 2, fr::gl_get_renderbuffer_parameter),
        ("getShaderInfoLog", 1, su::gl_get_shader_info_log),
        ("getShaderParameter", 2, su::gl_get_shader_parameter),
        ("getShaderPrecisionFormat", 2, pe::gl_get_shader_precision_format),
        ("getShaderSource", 1, su::gl_get_shader_source),
        ("getSupportedExtensions", 0, pe::gl_get_supported_extensions),
        ("getTexParameter", 2, to::gl_get_tex_parameter),
        ("getUniform", 2, su::gl_get_uniform),
        ("getUniformLocation", 2, su::gl_get_uniform_location),
        ("getVertexAttrib", 2, va::gl_get_vertex_attrib),
        ("getVertexAttribOffset", 2, va::gl_get_vertex_attrib_offset),
        ("hint", 2, st::gl_hint),
        ("isBuffer", 1, bd::gl_is_buffer),
        ("isContextLost", 0, pe::gl_is_context_lost),
        ("isEnabled", 1, st::gl_is_enabled),
        ("isFramebuffer", 1, fr::gl_is_framebuffer),
        ("isProgram", 1, su::gl_is_program),
        ("isRenderbuffer", 1, fr::gl_is_renderbuffer),
        ("isShader", 1, su::gl_is_shader),
        ("isTexture", 1, tf::gl_is_texture),
        ("lineWidth", 1, st::gl_line_width),
        ("linkProgram", 1, su::gl_link_program),
        ("pixelStorei", 2, to::gl_pixel_storei),
        ("polygonOffset", 2, st::gl_polygon_offset),
        ("readPixels", 7, crate::read_pixels::gl_read_pixels),
        ("renderbufferStorage", 4, fr::gl_renderbuffer_storage::<false>),
        ("sampleCoverage", 2, st::gl_sample_coverage),
        ("shaderSource", 2, su::gl_shader_source),
        ("stencilFunc", 3, st::gl_stencil_func::<false>),
        ("stencilFuncSeparate", 4, st::gl_stencil_func::<true>),
        ("stencilMask", 1, st::gl_stencil_mask::<false>),
        ("stencilMaskSeparate", 2, st::gl_stencil_mask::<true>),
        ("stencilOp", 3, st::gl_stencil_op::<false>),
        ("stencilOpSeparate", 4, st::gl_stencil_op::<true>),
        ("texImage2D", 6, tf::gl_tex_image::<false, false>),
        ("texParameterf", 3, to::gl_tex_parameter::<true>),
        ("texParameteri", 3, to::gl_tex_parameter::<false>),
        ("texSubImage2D", 7, tf::gl_tex_image::<false, true>),
        ("useProgram", 1, su::gl_use_program),
        ("validateProgram", 1, su::gl_validate_program),
    ], methods![
        ("bindBuffer", 2, bd::gl_bind_buffer),
        ("bindFramebuffer", 2, fr::gl_bind_framebuffer),
        ("bindTexture", 2, tf::gl_bind_texture),
        ("clear", 1, bd::gl_clear),
        ("clearColor", 4, bd::gl_clear_color),
        ("clearDepth", 1, bd::gl_clear_depth),
        ("clearStencil", 1, bd::gl_clear_stencil),
        ("colorMask", 4, st::gl_color_mask::<false>),
        ("disableVertexAttribArray", 1, va::gl_set_vertex_attrib_enabled::<false>),
        ("drawArrays", 3, bd::gl_draw::<false, false>),
        ("drawElements", 4, bd::gl_draw::<true, false>),
        ("enableVertexAttribArray", 1, va::gl_set_vertex_attrib_enabled::<true>),
        ("scissor", 4, st::gl_set_rect::<false>),
        ("uniform1f", 2, uu::gl_uniform::<f32, 1>),
        ("uniform1fv", 2, uu::gl_uniform_vector::<f32, 1, 1>),
        ("uniform1i", 2, uu::gl_uniform::<i32, 1>),
        ("uniform1iv", 2, uu::gl_uniform_vector::<i32, 1, 1>),
        ("uniform2f", 3, uu::gl_uniform::<f32, 2>),
        ("uniform2fv", 2, uu::gl_uniform_vector::<f32, 1, 2>),
        ("uniform2i", 3, uu::gl_uniform::<i32, 2>),
        ("uniform2iv", 2, uu::gl_uniform_vector::<i32, 1, 2>),
        ("uniform3f", 4, uu::gl_uniform::<f32, 3>),
        ("uniform3fv", 2, uu::gl_uniform_vector::<f32, 1, 3>),
        ("uniform3i", 4, uu::gl_uniform::<i32, 3>),
        ("uniform3iv", 2, uu::gl_uniform_vector::<i32, 1, 3>),
        ("uniform4f", 5, uu::gl_uniform::<f32, 4>),
        ("uniform4fv", 2, uu::gl_uniform_vector::<f32, 1, 4>),
        ("uniform4i", 5, uu::gl_uniform::<i32, 4>),
        ("uniform4iv", 2, uu::gl_uniform_vector::<i32, 1, 4>),
        ("uniformMatrix2fv", 3, uu::gl_uniform_vector::<f32, 2, 2>),
        ("uniformMatrix3fv", 3, uu::gl_uniform_vector::<f32, 3, 3>),
        ("uniformMatrix4fv", 3, uu::gl_uniform_vector::<f32, 4, 4>),
        ("vertexAttrib1f", 2, va::gl_vertex_attrib::<f32, 1, false>),
        ("vertexAttrib1fv", 2, va::gl_vertex_attrib::<f32, 1, true>),
        ("vertexAttrib2f", 3, va::gl_vertex_attrib::<f32, 2, false>),
        ("vertexAttrib2fv", 2, va::gl_vertex_attrib::<f32, 2, true>),
        ("vertexAttrib3f", 4, va::gl_vertex_attrib::<f32, 3, false>),
        ("vertexAttrib3fv", 2, va::gl_vertex_attrib::<f32, 3, true>),
        ("vertexAttrib4f", 5, va::gl_vertex_attrib::<f32, 4, false>),
        ("vertexAttrib4fv", 2, va::gl_vertex_attrib::<f32, 4, true>),
        ("vertexAttribPointer", 6, va::gl_vertex_attrib_pointer::<false>),
        ("viewport", 4, st::gl_set_rect::<true>),
    ]];
    let webgl2: [Methods; 2] = [methods![
        ("beginQuery", 2, us::gl_begin_query),
        ("beginTransformFeedback", 1, crate::transform_feedback::gl_begin_transform_feedback),
        ("bindBufferBase", 3, us::gl_bind_indexed_buffer::<false>),
        ("bindBufferRange", 5, us::gl_bind_indexed_buffer::<true>),
        ("bindSampler", 2, fr::gl_bind_sampler),
        ("bindTransformFeedback", 2, crate::transform_feedback::gl_bind_transform_feedback),
        ("bindVertexArray", 1, va::gl_bind_vertex_array::<false>),
        ("blitFramebuffer", 10, fr::gl_blit_framebuffer),
        ("clientWaitSync", 3, us::gl_client_wait_sync),
        ("compressedTexImage3D", 8, crate::compressed_texture::upload::<true, false>),
        ("compressedTexSubImage3D", 10, crate::compressed_texture::upload::<true, true>),
        ("copyBufferSubData", 5, bd::gl_copy_buffer_sub_data),
        ("copyTexSubImage3D", 9, crate::copy_tex::gl_copy_tex_sub_image::<true>),
        ("createQuery", 0, us::gl_create_query),
        ("createSampler", 0, fr::gl_create_sampler),
        ("createTransformFeedback", 0, crate::transform_feedback::gl_create_transform_feedback),
        ("createVertexArray", 0, va::gl_create_vertex_array::<false>),
        ("deleteQuery", 1, us::gl_delete_query),
        ("deleteSampler", 1, fr::gl_delete_sampler),
        ("deleteSync", 1, us::gl_delete_sync),
        ("deleteTransformFeedback", 1, crate::transform_feedback::gl_delete_transform_feedback),
        ("deleteVertexArray", 1, va::gl_delete_vertex_array::<false>),
        ("drawArraysInstanced", 4, bd::gl_draw::<false, true>),
        ("drawElementsInstanced", 5, bd::gl_draw::<true, true>),
        ("drawRangeElements", 6, bd::gl_draw_range_elements),
        ("endQuery", 1, us::gl_end_query),
        ("endTransformFeedback", 0, crate::transform_feedback::gl_end_transform_feedback),
        ("fenceSync", 2, us::gl_fence_sync),
        ("framebufferTextureLayer", 5, fr::gl_framebuffer_texture_layer),
        ("getActiveUniformBlockName", 2, us::gl_get_active_uniform_block::<true>),
        ("getActiveUniformBlockParameter", 3, us::gl_get_active_uniform_block::<false>),
        ("getActiveUniforms", 3, us::gl_get_active_uniforms),
        ("getBufferSubData", 3, bd::gl_get_buffer_sub_data),
        ("getFragDataLocation", 2, su::gl_get_location::<false>),
        ("getIndexedParameter", 2, us::gl_get_indexed_parameter),
        ("getInternalformatParameter", 3, us::gl_get_internalformat_parameter),
        ("getQuery", 2, us::gl_get_query),
        ("getQueryParameter", 2, us::gl_get_query_parameter),
        ("getSamplerParameter", 2, to::gl_get_sampler_parameter),
        ("getSyncParameter", 2, us::gl_get_sync_parameter),
        ("getTransformFeedbackVarying", 2, crate::transform_feedback::gl_get_transform_feedback_varying),
        ("getUniformBlockIndex", 2, us::gl_get_uniform_block_index),
        ("getUniformIndices", 2, us::gl_get_uniform_indices),
        ("invalidateFramebuffer", 2, fr::gl_invalidate_framebuffer::<false>),
        ("invalidateSubFramebuffer", 6, fr::gl_invalidate_framebuffer::<true>),
        ("isQuery", 1, us::gl_is_query),
        ("isSampler", 1, fr::gl_is_sampler),
        ("isSync", 1, us::gl_is_sync),
        ("isTransformFeedback", 1, crate::transform_feedback::gl_is_transform_feedback),
        ("isVertexArray", 1, va::gl_is_vertex_array::<false>),
        ("pauseTransformFeedback", 0, crate::transform_feedback::gl_pause_transform_feedback),
        ("readBuffer", 1, fr::gl_read_buffer),
        ("renderbufferStorageMultisample", 5, fr::gl_renderbuffer_storage::<true>),
        ("resumeTransformFeedback", 0, crate::transform_feedback::gl_resume_transform_feedback),
        ("samplerParameterf", 3, to::gl_sampler_parameter::<true>),
        ("samplerParameteri", 3, to::gl_sampler_parameter::<false>),
        ("texImage3D", 10, tf::gl_tex_image::<true, false>),
        ("texStorage2D", 5, to::gl_tex_storage::<false>),
        ("texStorage3D", 6, to::gl_tex_storage::<true>),
        ("texSubImage3D", 11, tf::gl_tex_image::<true, true>),
        ("transformFeedbackVaryings", 3, crate::transform_feedback::gl_transform_feedback_varyings),
        ("uniform1ui", 2, uu::gl_uniform::<u32, 1>),
        ("uniform2ui", 3, uu::gl_uniform::<u32, 2>),
        ("uniform3ui", 4, uu::gl_uniform::<u32, 3>),
        ("uniform4ui", 5, uu::gl_uniform::<u32, 4>),
        ("uniformBlockBinding", 3, us::gl_uniform_block_binding),
        ("vertexAttribDivisor", 2, va::gl_vertex_attrib_divisor),
        ("vertexAttribI4i", 5, va::gl_vertex_attrib::<i32, 4, false>),
        ("vertexAttribI4ui", 5, va::gl_vertex_attrib::<u32, 4, false>),
        ("vertexAttribIPointer", 5, va::gl_vertex_attrib_pointer::<true>),
        ("waitSync", 3, us::gl_wait_sync),
    ], methods![
        ("clearBufferfi", 4, bd::gl_clear_buffer_fi),
        ("clearBufferfv", 3, bd::gl_clear_buffer::<f32>),
        ("clearBufferiv", 3, bd::gl_clear_buffer::<i32>),
        ("clearBufferuiv", 3, bd::gl_clear_buffer::<u32>),
        ("drawBuffers", 1, fr::gl_draw_buffers),
        ("uniform1uiv", 2, uu::gl_uniform_vector::<u32, 1, 1>),
        ("uniform2uiv", 2, uu::gl_uniform_vector::<u32, 1, 2>),
        ("uniform3uiv", 2, uu::gl_uniform_vector::<u32, 1, 3>),
        ("uniform4uiv", 2, uu::gl_uniform_vector::<u32, 1, 4>),
        ("uniformMatrix2x3fv", 3, uu::gl_uniform_vector::<f32, 2, 3>),
        ("uniformMatrix2x4fv", 3, uu::gl_uniform_vector::<f32, 2, 4>),
        ("uniformMatrix3x2fv", 3, uu::gl_uniform_vector::<f32, 3, 2>),
        ("uniformMatrix3x4fv", 3, uu::gl_uniform_vector::<f32, 3, 4>),
        ("uniformMatrix4x2fv", 3, uu::gl_uniform_vector::<f32, 4, 2>),
        ("uniformMatrix4x3fv", 3, uu::gl_uniform_vector::<f32, 4, 3>),
        ("vertexAttribI4iv", 2, va::gl_vertex_attrib::<i32, 4, true>),
        ("vertexAttribI4uiv", 2, va::gl_vertex_attrib::<u32, 4, true>),
    ]];
    for (shared, own) in common.into_iter().zip(webgl2) {
        let mut methods = shared.to_vec();
        if is_webgl2 { methods.extend_from_slice(own); }
        methods.sort_unstable_by_key(|m| m.0);
        for (name, len, cb) in methods { define_method(vm, proto, name, len, cb); }
    }
    define_accessor(vm, proto, "drawingBufferFormat", Some(pe::gl_get_drawing_buffer_format), None);
}

pub(crate) fn install_reflection_attributes(vm: &mut Vm, protos: crate::WebGlProtos) {
    let active = protos.active_info;
    define_accessor(vm, active, "size", Some(reflection_field::<false, 1>), None);
    define_accessor(vm, active, "type", Some(reflection_field::<false, 2>), None);
    define_accessor(vm, active, "name", Some(reflection_field::<false, 0>), None);
    let precision = protos.shader_precision_format;
    define_accessor(vm, precision, "rangeMin", Some(reflection_field::<true, 0>), None);
    define_accessor(vm, precision, "rangeMax", Some(reflection_field::<true, 1>), None);
    define_accessor(vm, precision, "precision", Some(reflection_field::<true, 2>), None);
}

fn reflection_field<const PRECISION: bool, const INDEX: usize>(
    cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue],
) -> JsResult<JsValue> {
    let (vm, state) = crate::webgl_host(cx)?;
    let class = if PRECISION { state.bindings.classes.shader_precision_format } else { state.bindings.classes.active_info };
    let field = this.as_obj().and_then(|obj| {
        if vm.host_data(obj)?.0 != class { return None; }
        vm.host_internal(obj)?.get(INDEX).copied()
    });
    field.ok_or_else(|| vm.type_error("Illegal invocation: wrong WebGL reflection object"))
}

pub(crate) fn context_event_ctor(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("WebGLContextEvent constructor requires 'new'"));
    }
    let ev_type = cx.to_string(arg(args, 0))?.to_string();
    let status_msg = if args.len() >= 2 && arg(args, 1).is_object() {
        let v = cx.get_named(arg(args, 1), "statusMessage")?;
        if v.is_undefined() { String::new() } else { cx.to_string(v)?.to_string() }
    } else {
        String::new()
    };
    let proto = cx
        .get_named(JsValue::from_obj(cx.vm.global), "WebGLContextEvent")
        .ok()
        .and_then(|c| cx.get_named(c, "prototype").ok())
        .and_then(|p| p.as_obj())
        .unwrap_or(cx.vm.realm.object_proto);
    let obj = cx.vm.alloc_ordinary(Some(proto));
    let k_type = cx.vm.atoms.intern("type");
    let k_msg = cx.vm.atoms.intern("statusMessage");
    let v_type = cx.vm.new_string(&ev_type);
    let v_msg = cx.vm.new_string(&status_msg);
    cx.vm.define_value(obj, k_type, v_type, PropFlags::DEFAULT);
    cx.vm.define_value(obj, k_msg, v_msg, PropFlags::DEFAULT);
    Ok(JsValue::from_obj(obj))
}
