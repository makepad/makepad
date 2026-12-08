//! Prototype method and accessor registration for WebGLRenderingContext & WebGL2RenderingContext.

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, NativeCallback, ObjId, ObjectKind, PropFlags};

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

pub(crate) fn install_context_methods(vm: &mut Vm, proto: ObjId, is_webgl2: bool) {
    // Accessors
    define_accessor(vm, proto, "canvas", Some(pe::gl_get_canvas), None);
    define_accessor(vm, proto, "drawingBufferWidth", Some(pe::gl_get_drawing_buffer_width), None);
    define_accessor(vm, proto, "drawingBufferHeight", Some(pe::gl_get_drawing_buffer_height), None);
    define_accessor(
        vm,
        proto,
        "drawingBufferColorSpace",
        Some(pe::gl_get_drawing_buffer_color_space),
        Some(pe::gl_set_drawing_buffer_color_space),
    );

    // WebGL 1 + shared methods
    let common: &[(&str, u16, NativeCallback)] = &[
        // Context lifecycle & params & extensions
        ("getContextAttributes", 0, pe::gl_get_context_attributes),
        ("isContextLost", 0, pe::gl_is_context_lost),
        ("getError", 0, pe::gl_get_error),
        ("getParameter", 1, pe::gl_get_parameter),
        ("getShaderPrecisionFormat", 2, pe::gl_get_shader_precision_format),
        ("getSupportedExtensions", 0, pe::gl_get_supported_extensions),
        ("getExtension", 1, pe::gl_get_extension),
        // Pipeline state
        ("enable", 1, st::gl_enable),
        ("disable", 1, st::gl_disable),
        ("isEnabled", 1, st::gl_is_enabled),
        ("blendFunc", 2, st::gl_blend_func),
        ("blendFuncSeparate", 4, st::gl_blend_func_separate),
        ("blendEquation", 1, st::gl_blend_equation),
        ("blendEquationSeparate", 2, st::gl_blend_equation_separate),
        ("blendColor", 4, st::gl_blend_color),
        ("colorMask", 4, st::gl_color_mask),
        ("depthFunc", 1, st::gl_depth_func),
        ("depthMask", 1, st::gl_depth_mask),
        ("depthRange", 2, st::gl_depth_range),
        ("stencilFunc", 3, st::gl_stencil_func),
        ("stencilFuncSeparate", 4, st::gl_stencil_func_separate),
        ("stencilMask", 1, st::gl_stencil_mask),
        ("stencilMaskSeparate", 2, st::gl_stencil_mask_separate),
        ("stencilOp", 3, st::gl_stencil_op),
        ("stencilOpSeparate", 4, st::gl_stencil_op_separate),
        ("cullFace", 1, st::gl_cull_face),
        ("frontFace", 1, st::gl_front_face),
        ("polygonOffset", 2, st::gl_polygon_offset),
        ("viewport", 4, st::gl_viewport),
        ("scissor", 4, st::gl_scissor),
        ("lineWidth", 1, st::gl_line_width),
        ("sampleCoverage", 2, st::gl_sample_coverage),
        ("hint", 2, st::gl_hint),
        // Buffers & vertex attribs
        ("createBuffer", 0, bd::gl_create_buffer),
        ("deleteBuffer", 1, bd::gl_delete_buffer),
        ("isBuffer", 1, bd::gl_is_buffer),
        ("bindBuffer", 2, bd::gl_bind_buffer),
        ("bufferData", 3, bd::gl_buffer_data),
        ("bufferSubData", 3, bd::gl_buffer_sub_data),
        ("getBufferParameter", 2, bd::gl_get_buffer_parameter),
        ("enableVertexAttribArray", 1, va::gl_enable_vertex_attrib_array),
        ("disableVertexAttribArray", 1, va::gl_disable_vertex_attrib_array),
        ("vertexAttribPointer", 6, va::gl_vertex_attrib_pointer),
        ("vertexAttrib1f", 2, va::gl_vertex_attrib_f::<1>),
        ("vertexAttrib2f", 3, va::gl_vertex_attrib_f::<2>),
        ("vertexAttrib3f", 4, va::gl_vertex_attrib_f::<3>),
        ("vertexAttrib4f", 5, va::gl_vertex_attrib_f::<4>),
        ("vertexAttrib1fv", 2, va::gl_vertex_attrib_fv::<1>),
        ("vertexAttrib2fv", 2, va::gl_vertex_attrib_fv::<2>),
        ("vertexAttrib3fv", 2, va::gl_vertex_attrib_fv::<3>),
        ("vertexAttrib4fv", 2, va::gl_vertex_attrib_fv::<4>),
        ("getVertexAttrib", 2, va::gl_get_vertex_attrib),
        ("getVertexAttribOffset", 2, va::gl_get_vertex_attrib_offset),
        // Clear, draw, flush, finish, readPixels
        ("clearColor", 4, bd::gl_clear_color),
        ("clearDepth", 1, bd::gl_clear_depth),
        ("clearStencil", 1, bd::gl_clear_stencil),
        ("clear", 1, bd::gl_clear),
        ("drawArrays", 3, bd::gl_draw_arrays),
        ("drawElements", 4, bd::gl_draw_elements),
        ("flush", 0, bd::gl_flush),
        ("finish", 0, bd::gl_finish),
        ("readPixels", 7, bd::gl_read_pixels),
        // Textures
        ("createTexture", 0, tf::gl_create_texture),
        ("deleteTexture", 1, tf::gl_delete_texture),
        ("isTexture", 1, tf::gl_is_texture),
        ("activeTexture", 1, tf::gl_active_texture),
        ("bindTexture", 2, tf::gl_bind_texture),
        ("texImage2D", 6, tf::gl_tex_image_2d),
        ("texSubImage2D", 7, tf::gl_tex_sub_image_2d),
        ("compressedTexImage2D", 7, to::gl_compressed_tex_image_2d),
        ("compressedTexSubImage2D", 8, to::gl_compressed_tex_sub_image_2d),
        ("copyTexImage2D", 8, to::gl_copy_tex_image_2d),
        ("copyTexSubImage2D", 8, to::gl_copy_tex_sub_image_2d),
        ("generateMipmap", 1, to::gl_generate_mipmap),
        ("texParameteri", 3, to::gl_tex_parameteri),
        ("texParameterf", 3, to::gl_tex_parameterf),
        ("getTexParameter", 2, to::gl_get_tex_parameter),
        ("pixelStorei", 2, to::gl_pixel_storei),
        // Renderbuffers & framebuffers
        ("createRenderbuffer", 0, fr::gl_create_renderbuffer),
        ("deleteRenderbuffer", 1, fr::gl_delete_renderbuffer),
        ("isRenderbuffer", 1, fr::gl_is_renderbuffer),
        ("bindRenderbuffer", 2, fr::gl_bind_renderbuffer),
        ("renderbufferStorage", 4, fr::gl_renderbuffer_storage),
        ("getRenderbufferParameter", 2, fr::gl_get_renderbuffer_parameter),
        ("createFramebuffer", 0, fr::gl_create_framebuffer),
        ("deleteFramebuffer", 1, fr::gl_delete_framebuffer),
        ("isFramebuffer", 1, fr::gl_is_framebuffer),
        ("bindFramebuffer", 2, fr::gl_bind_framebuffer),
        ("framebufferTexture2D", 5, fr::gl_framebuffer_texture_2d),
        ("framebufferRenderbuffer", 4, fr::gl_framebuffer_renderbuffer),
        ("checkFramebufferStatus", 1, fr::gl_check_framebuffer_status),
        ("getFramebufferAttachmentParameter", 3, fr::gl_get_framebuffer_attachment_parameter),
        // Shaders, programs & uniforms
        ("createShader", 1, su::gl_create_shader),
        ("deleteShader", 1, su::gl_delete_shader),
        ("isShader", 1, su::gl_is_shader),
        ("shaderSource", 2, su::gl_shader_source),
        ("getShaderSource", 1, su::gl_get_shader_source),
        ("compileShader", 1, su::gl_compile_shader),
        ("getShaderParameter", 2, su::gl_get_shader_parameter),
        ("getShaderInfoLog", 1, su::gl_get_shader_info_log),
        ("createProgram", 0, su::gl_create_program),
        ("deleteProgram", 1, su::gl_delete_program),
        ("isProgram", 1, su::gl_is_program),
        ("attachShader", 2, su::gl_attach_shader),
        ("detachShader", 2, su::gl_detach_shader),
        ("getAttachedShaders", 1, su::gl_get_attached_shaders),
        ("bindAttribLocation", 3, su::gl_bind_attrib_location),
        ("linkProgram", 1, su::gl_link_program),
        ("validateProgram", 1, su::gl_validate_program),
        ("useProgram", 1, su::gl_use_program),
        ("getProgramParameter", 2, su::gl_get_program_parameter),
        ("getProgramInfoLog", 1, su::gl_get_program_info_log),
        ("getActiveAttrib", 2, su::gl_get_active_attrib),
        ("getActiveUniform", 2, su::gl_get_active_uniform),
        ("getAttribLocation", 2, su::gl_get_attrib_location),
        ("getUniformLocation", 2, su::gl_get_uniform_location),
        ("getUniform", 2, su::gl_get_uniform),
        ("uniform1f", 2, uu::gl_uniform_f::<1>),
        ("uniform2f", 3, uu::gl_uniform_f::<2>),
        ("uniform3f", 4, uu::gl_uniform_f::<3>),
        ("uniform4f", 5, uu::gl_uniform_f::<4>),
        ("uniform1fv", 2, uu::gl_uniform_fv::<1>),
        ("uniform2fv", 2, uu::gl_uniform_fv::<2>),
        ("uniform3fv", 2, uu::gl_uniform_fv::<3>),
        ("uniform4fv", 2, uu::gl_uniform_fv::<4>),
        ("uniform1i", 2, uu::gl_uniform_i::<1>),
        ("uniform2i", 3, uu::gl_uniform_i::<2>),
        ("uniform3i", 4, uu::gl_uniform_i::<3>),
        ("uniform4i", 5, uu::gl_uniform_i::<4>),
        ("uniform1iv", 2, uu::gl_uniform_iv::<1>),
        ("uniform2iv", 2, uu::gl_uniform_iv::<2>),
        ("uniform3iv", 2, uu::gl_uniform_iv::<3>),
        ("uniform4iv", 2, uu::gl_uniform_iv::<4>),
        ("uniformMatrix2fv", 3, uu::gl_uniform_matrix::<2, 2>),
        ("uniformMatrix3fv", 3, uu::gl_uniform_matrix::<3, 3>),
        ("uniformMatrix4fv", 3, uu::gl_uniform_matrix::<4, 4>),
    ];
    for &(name, len, cb) in common {
        define_method(vm, proto, name, len, cb);
    }

    if is_webgl2 {
        let gl2: &[(&str, u16, NativeCallback)] = &[
            // Buffers & VAOs & Instancing
            ("copyBufferSubData", 5, bd::gl_copy_buffer_sub_data),
            ("getBufferSubData", 3, bd::gl_get_buffer_sub_data),
            ("createVertexArray", 0, va::gl_create_vertex_array),
            ("deleteVertexArray", 1, va::gl_delete_vertex_array),
            ("isVertexArray", 1, va::gl_is_vertex_array),
            ("bindVertexArray", 1, va::gl_bind_vertex_array),
            ("vertexAttribIPointer", 5, va::gl_vertex_attrib_i_pointer),
            ("vertexAttribDivisor", 2, va::gl_vertex_attrib_divisor),
            ("vertexAttribI4i", 5, va::gl_vertex_attrib_i4i),
            ("vertexAttribI4ui", 5, va::gl_vertex_attrib_i4ui),
            ("vertexAttribI4iv", 2, va::gl_vertex_attrib_i4iv),
            ("vertexAttribI4uiv", 2, va::gl_vertex_attrib_i4uiv),
            ("drawArraysInstanced", 4, bd::gl_draw_arrays_instanced),
            ("drawElementsInstanced", 5, bd::gl_draw_elements_instanced),
            ("drawRangeElements", 6, bd::gl_draw_range_elements),
            ("clearBufferfv", 3, bd::gl_clear_buffer_fv),
            ("clearBufferiv", 3, bd::gl_clear_buffer_iv),
            ("clearBufferuiv", 3, bd::gl_clear_buffer_uiv),
            ("clearBufferfi", 4, bd::gl_clear_buffer_fi),
            // 3D textures, immutable storage, samplers
            ("texImage3D", 10, tf::gl_tex_image_3d),
            ("texSubImage3D", 11, tf::gl_tex_sub_image_3d),
            ("texStorage2D", 5, to::gl_tex_storage_2d),
            ("texStorage3D", 6, to::gl_tex_storage_3d),
            ("copyTexSubImage3D", 9, to::gl_copy_tex_sub_image_3d),
            ("createSampler", 0, fr::gl_create_sampler),
            ("deleteSampler", 1, fr::gl_delete_sampler),
            ("isSampler", 1, fr::gl_is_sampler),
            ("bindSampler", 2, fr::gl_bind_sampler),
            ("samplerParameteri", 3, fr::gl_sampler_parameteri),
            ("samplerParameterf", 3, fr::gl_sampler_parameterf),
            ("getSamplerParameter", 2, fr::gl_get_sampler_parameter),
            // FBO/RBO WebGL2
            ("renderbufferStorageMultisample", 5, fr::gl_renderbuffer_storage_multisample),
            ("framebufferTextureLayer", 5, fr::gl_framebuffer_texture_layer),
            ("drawBuffers", 1, fr::gl_draw_buffers),
            ("readBuffer", 1, fr::gl_read_buffer),
            ("blitFramebuffer", 10, fr::gl_blit_framebuffer),
            ("invalidateFramebuffer", 2, fr::gl_invalidate_framebuffer),
            ("invalidateSubFramebuffer", 6, fr::gl_invalidate_framebuffer),
            // WebGL2 Uniforms & UBOs
            ("uniform1ui", 2, uu::gl_uniform_ui::<1>),
            ("uniform2ui", 3, uu::gl_uniform_ui::<2>),
            ("uniform3ui", 4, uu::gl_uniform_ui::<3>),
            ("uniform4ui", 5, uu::gl_uniform_ui::<4>),
            ("uniform1uiv", 2, uu::gl_uniform_uiv::<1>),
            ("uniform2uiv", 2, uu::gl_uniform_uiv::<2>),
            ("uniform3uiv", 2, uu::gl_uniform_uiv::<3>),
            ("uniform4uiv", 2, uu::gl_uniform_uiv::<4>),
            ("uniformMatrix2x3fv", 3, uu::gl_uniform_matrix::<2, 3>),
            ("uniformMatrix3x2fv", 3, uu::gl_uniform_matrix::<3, 2>),
            ("uniformMatrix2x4fv", 3, uu::gl_uniform_matrix::<2, 4>),
            ("uniformMatrix4x2fv", 3, uu::gl_uniform_matrix::<4, 2>),
            ("uniformMatrix3x4fv", 3, uu::gl_uniform_matrix::<3, 4>),
            ("uniformMatrix4x3fv", 3, uu::gl_uniform_matrix::<4, 3>),
            ("getUniformBlockIndex", 2, us::gl_get_uniform_block_index),
            ("uniformBlockBinding", 3, us::gl_uniform_block_binding),
            ("bindBufferBase", 3, us::gl_bind_buffer_base),
            ("bindBufferRange", 5, us::gl_bind_buffer_range),
            ("getActiveUniformBlockParameter", 3, us::gl_get_active_uniform_block_parameter),
            ("getActiveUniformBlockName", 2, us::gl_get_active_uniform_block_name),
            ("getUniformIndices", 2, us::gl_get_uniform_indices),
            ("getActiveUniforms", 3, us::gl_get_active_uniforms),
            ("getIndexedParameter", 2, us::gl_get_indexed_parameter),
            // Syncs, Queries, TransformFeedback
            ("fenceSync", 2, us::gl_fence_sync),
            ("isSync", 1, us::gl_is_sync),
            ("deleteSync", 1, us::gl_delete_sync),
            ("clientWaitSync", 3, us::gl_client_wait_sync),
            ("waitSync", 3, us::gl_wait_sync),
            ("getSyncParameter", 2, us::gl_get_sync_parameter),
            ("createQuery", 0, us::gl_create_query),
            ("deleteQuery", 1, us::gl_delete_query),
            ("isQuery", 1, us::gl_is_query),
            ("beginQuery", 2, us::gl_begin_query),
            ("endQuery", 1, us::gl_end_query),
            ("getQuery", 2, us::gl_get_query),
            ("getQueryParameter", 2, us::gl_get_query_parameter),
            ("getInternalformatParameter", 3, us::gl_get_internalformat_parameter),
            ("createTransformFeedback", 0, us::gl_create_transform_feedback),
            ("deleteTransformFeedback", 1, us::gl_delete_transform_feedback),
            ("isTransformFeedback", 1, us::gl_is_transform_feedback),
            ("bindTransformFeedback", 2, us::gl_bind_transform_feedback),
            ("beginTransformFeedback", 1, us::gl_begin_transform_feedback),
            ("endTransformFeedback", 0, us::gl_end_transform_feedback),
            ("pauseTransformFeedback", 0, us::gl_pause_transform_feedback),
            ("resumeTransformFeedback", 0, us::gl_resume_transform_feedback),
            ("transformFeedbackVaryings", 3, us::gl_transform_feedback_varyings),
        ];
        for &(name, len, cb) in gl2 {
            define_method(vm, proto, name, len, cb);
        }
    }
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
    let obj = cx.vm.alloc_object(Some(proto), ObjectKind::Ordinary);
    let k_type = cx.vm.atoms.intern("type");
    let k_msg = cx.vm.atoms.intern("statusMessage");
    let v_type = cx.vm.new_string(&ev_type);
    let v_msg = cx.vm.new_string(&status_msg);
    cx.vm.define_value(obj, k_type, v_type, PropFlags::DEFAULT);
    cx.vm.define_value(obj, k_msg, v_msg, PropFlags::DEFAULT);
    Ok(JsValue::from_obj(obj))
}
