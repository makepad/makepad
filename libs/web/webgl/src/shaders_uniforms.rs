//! WebGL 1 & WebGL 2 shaders, programs, linking, reflection, and uniform/attribute locations.

use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue};
use makepad_web_types::{
    GpuError, GpuShaderId, GpuShaderStage, GpuShaderVarType, WebGlProgramCompileReq, WebGlProgramReflection, GLSL_EXT_EXT_DRAW_BUFFERS,
    GLSL_EXT_ANGLE_MULTI_DRAW, GLSL_EXT_NV_NOPERSPECTIVE, GLSL_EXT_EXT_CONSERVATIVE_DEPTH,
    GLSL_EXT_EXT_FRAG_DEPTH, GLSL_EXT_EXT_SHADER_TEXTURE_LOD, GLSL_EXT_OES_STANDARD_DERIVATIVES,
    GLSL_EXT_ANGLE_CLIP_CULL_DISTANCE, GLSL_EXT_OES_MULTISAMPLE_INTERPOLATION, GLSL_EXT_OES_SAMPLE_VARIABLES,
};

use crate::constants as gl;
use crate::scalar::{shader_kind, shape, ScalarKind};
use crate::params_ext::{CLIP_CULL_DISTANCE, SAMPLE_INTERPOLATION, SAMPLE_VARIABLES};
use crate::resources::{LinkStages, PendingLink, MAX_UNIFORM_BLOCKS_PER_STAGE, MAX_UNIFORM_BLOCK_SIZE};
use crate::state::{GlProgram, GlShader, UniformLocMeta, MAX_VERTEX_ATTRIBS};
use crate::{
    arg, make_res_obj,
    require_res_handle, with_bindings, ResKind,
};

pub(crate) fn shader_var_type_to_gl(ty: GpuShaderVarType) -> u32 {
    use GpuShaderVarType::*;
    match ty {
        Bool => gl::BOOL, Int => gl::INT, Uint => gl::UNSIGNED_INT, Float => gl::FLOAT,
        Vec2 => gl::FLOAT_VEC2, Vec3 => gl::FLOAT_VEC3, Vec4 => gl::FLOAT_VEC4,
        IVec2 => gl::INT_VEC2, IVec3 => gl::INT_VEC3, IVec4 => gl::INT_VEC4,
        UVec2 => gl::UNSIGNED_INT_VEC2, UVec3 => gl::UNSIGNED_INT_VEC3, UVec4 => gl::UNSIGNED_INT_VEC4,
        BVec2 => gl::BOOL_VEC2, BVec3 => gl::BOOL_VEC3, BVec4 => gl::BOOL_VEC4,
        Mat2 => gl::FLOAT_MAT2, Mat3 => gl::FLOAT_MAT3, Mat4 => gl::FLOAT_MAT4,
        Mat2x3 => gl::FLOAT_MAT2X3, Mat2x4 => gl::FLOAT_MAT2X4,
        Mat3x2 => gl::FLOAT_MAT3X2, Mat3x4 => gl::FLOAT_MAT3X4,
        Mat4x2 => gl::FLOAT_MAT4X2, Mat4x3 => gl::FLOAT_MAT4X3,
        Sampler2d => gl::SAMPLER_2D, SamplerCube => gl::SAMPLER_CUBE,
        Sampler3d => gl::SAMPLER_3D, Sampler2dArray => gl::SAMPLER_2D_ARRAY,
        Sampler2dShadow => gl::SAMPLER_2D_SHADOW, SamplerCubeShadow => gl::SAMPLER_CUBE_SHADOW,
        Sampler2dArrayShadow => gl::SAMPLER_2D_ARRAY_SHADOW,
        ISampler2d => gl::INT_SAMPLER_2D, USampler2d => gl::UNSIGNED_INT_SAMPLER_2D,
        ISampler3d => gl::INT_SAMPLER_3D, USampler3d => gl::UNSIGNED_INT_SAMPLER_3D,
        ISampler2dArray => gl::INT_SAMPLER_2D_ARRAY, USampler2dArray => gl::UNSIGNED_INT_SAMPLER_2D_ARRAY,
        ISamplerCube => gl::INT_SAMPLER_CUBE, USamplerCube => gl::UNSIGNED_INT_SAMPLER_CUBE,
    }
}

pub(crate) fn gl_create_shader(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let shader_type = cx.to_uint32(arg(args, 0))?;
    with_bindings(cx, this, |vm, bindings, ctx| {
        if ctx.is_lost() { return Ok(crate::lost_resource(vm, bindings, ResKind::Shader, ctx)); }
        if !matches!(shader_type, gl::VERTEX_SHADER | gl::FRAGMENT_SHADER) {
            ctx.record_error(gl::INVALID_ENUM); return Ok(JsValue::NULL);
        }
        let id = ctx.alloc_res_id();
        let obj = make_res_obj(vm, bindings, ResKind::Shader, ctx.id, id);
        ctx.shaders.insert(id, GlShader {
            shader_type, source: String::new(), compiled_source: String::new(), compiled_exts: 0,
            compile_status: false, info_log: String::new(), pending: None, deleted: false, js_obj: obj,
        });
        Ok(JsValue::from_obj(obj))
    })
}

fn missing_shader_err(ctx: &crate::state::WebGlContext, id: u64) -> u32 {
    if ctx.deleted_shaders.contains(&id) { gl::INVALID_VALUE } else { gl::INVALID_OPERATION }
}

fn missing_program_err(ctx: &crate::state::WebGlContext, id: u64) -> u32 {
    if ctx.deleted_programs.contains(&id) { gl::INVALID_VALUE } else { gl::INVALID_OPERATION }
}

fn is_shader_attached(ctx: &crate::state::WebGlContext, sid: u64) -> bool {
    ctx.programs.values().any(|p| p.vert_shader == Some(sid) || p.frag_shader == Some(sid))
}

fn gc_shader_if_unattached(ctx: &mut crate::state::WebGlContext, sid: u64) {
    if ctx.shaders.get(&sid).is_some_and(|s| s.deleted) && !is_shader_attached(ctx, sid) {
        if let Some(pending) = ctx.shaders.remove(&sid).and_then(|s| s.pending) { ctx.device.cancel_webgl_compile(pending); }
        ctx.deleted_shaders.insert(sid);
    }
}

/// The cache keys describe one linked executable, including its capture
/// outputs. Finish any draws that still own those pipelines before retiring it.
fn retire_executable(ctx: &mut crate::state::WebGlContext, pid: u64) {
    let Some(shader) = ctx.programs.get(&pid).and_then(|p| p.gpu_shader) else { return };
    ctx.flush_pending_pass();
    let p = ctx.programs.get_mut(&pid).unwrap();
    ctx.pipeline_cache.retain(|key, pipe| {
        if key.shader != shader && !p.capture_outputs.iter().any(|o| o.shader == key.shader) {
            return true;
        }
        if let Some(id) = pipe { ctx.device.destroy_render_pipeline(*id); }
        false
    });
    for output in p.capture_outputs.drain(..) { ctx.device.destroy_shader(output.shader); }
    p.gpu_shader = None;
    ctx.device.destroy_shader(shader);
}

fn destroy_program(ctx: &mut crate::state::WebGlContext, pid: u64) {
    retire_executable(ctx, pid);
    if let Some(mut p) = ctx.programs.remove(&pid) {
        if let Some(pending) = p.pending.take() { ctx.device.cancel_webgl_compile(pending.compile); }
        ctx.deleted_programs.insert(pid);
        if let Some(s) = p.vert_shader { gc_shader_if_unattached(ctx, s); }
        if let Some(s) = p.frag_shader { gc_shader_if_unattached(ctx, s); }
    }
}

pub(crate) fn gl_delete_shader(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    crate::delete_resource(cx, this, args, ResKind::Shader, |ctx, id| {
        if let Some(s) = ctx.shaders.get_mut(&id) { s.deleted = true; }
        gc_shader_if_unattached(ctx, id);
    })
}

pub(crate) fn gl_is_shader(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    crate::is_resource(cx, this, args, ResKind::Shader, |ctx, id| {
        ctx.shaders.contains_key(&id)
    })
}

pub(crate) fn gl_shader_source(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let shader_val = arg(args, 0);
    let src = cx.to_string(arg(args, 1))?.to_string();
    crate::with_resource(cx, this, ResKind::Shader, shader_val, JsValue::UNDEFINED, |_, _, ctx, id| {
        let Some(shader) = ctx.shaders.get_mut(&id) else { return Err(missing_shader_err(ctx, id)); };
        shader.source = src;
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_get_shader_source(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let shader_val = arg(args, 0);
    crate::with_resource(cx, this, ResKind::Shader, shader_val, JsValue::NULL, |vm, _, ctx, id| {
        let s = ctx.shaders.get(&id).ok_or_else(|| missing_shader_err(ctx, id))?;
        Ok(vm.new_string(&s.source))
    })
}

fn ctx_glsl_exts(ctx: &crate::state::WebGlContext, shader_type: u32) -> u32 {
    let bit = |name: &str, flag| if ctx.enabled_extensions.contains(name) { flag } else { 0 };
    let shared = bit("WEBGL_multi_draw", GLSL_EXT_ANGLE_MULTI_DRAW);
    if ctx.is_webgl2 {
        return shared | bit("NV_shader_noperspective_interpolation", GLSL_EXT_NV_NOPERSPECTIVE)
            | bit("EXT_conservative_depth", GLSL_EXT_EXT_CONSERVATIVE_DEPTH)
            | bit(SAMPLE_VARIABLES, GLSL_EXT_OES_SAMPLE_VARIABLES)
            | bit(SAMPLE_INTERPOLATION, GLSL_EXT_OES_MULTISAMPLE_INTERPOLATION)
            | bit(CLIP_CULL_DISTANCE, GLSL_EXT_ANGLE_CLIP_CULL_DISTANCE);
    }
    if shader_type == gl::VERTEX_SHADER { return shared; }
    shared | bit("OES_standard_derivatives", GLSL_EXT_OES_STANDARD_DERIVATIVES)
        | bit("EXT_shader_texture_lod", GLSL_EXT_EXT_SHADER_TEXTURE_LOD)
        | bit("WEBGL_draw_buffers", GLSL_EXT_EXT_DRAW_BUFFERS)
        | bit("EXT_frag_depth", GLSL_EXT_EXT_FRAG_DEPTH)
}

pub(crate) fn gl_compile_shader(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let shader_val = arg(args, 0);
    crate::with_resource(cx, this, ResKind::Shader, shader_val, JsValue::UNDEFINED, |_, _, ctx, id| {
        let is_webgl2 = ctx.is_webgl2;
        let Some((ty, src)) = ctx.shaders.get(&id).map(|s| (s.shader_type, s.source.clone())) else {
            return Err(missing_shader_err(ctx, id));
        };
        let glsl_exts = ctx_glsl_exts(ctx, ty);
        let stage = if ty == gl::VERTEX_SHADER { GpuShaderStage::VERTEX } else { GpuShaderStage::FRAGMENT };
        let empty = src.trim().is_empty();
        let compile = if empty { None } else { ctx.device.begin_webgl_shader(&src, stage, is_webgl2, glsl_exts) };
        let result = match compile {
            Some(_) => None,
            None if empty => Some(Err(GpuError::ShaderCompile("ERROR: empty shader source".to_string()))),
            None => Some(ctx.device.compile_webgl_shader_with_exts(&src, stage, is_webgl2, glsl_exts)),
        };
        let s = ctx.shaders.get_mut(&id).unwrap();
        s.compiled_source = src;
        s.compiled_exts = glsl_exts;
        if let Some(replaced) = std::mem::replace(&mut s.pending, compile) { ctx.device.cancel_webgl_compile(replaced); }
        if let Some(result) = result { set_compile_result(s, result); }
        Ok(JsValue::UNDEFINED)
    })
}

fn set_compile_result(s: &mut GlShader, result: Result<(), GpuError>) {
    s.compile_status = result.is_ok();
    s.info_log = result.err().map_or(String::new(), |e| e.to_string());
}

/// Collects a shader's compile if it runs in the background, waiting for it if needed.
pub(crate) fn finish_compile(ctx: &mut crate::state::WebGlContext, id: u64) {
    let Some(s) = ctx.shaders.get_mut(&id) else { return };
    let Some(compile) = s.pending.take() else { return };
    let result = ctx.device.finish_webgl_shader(compile);
    set_compile_result(s, result);
}

/// Collects a program's link if it runs in the background, waiting for it if needed. The
/// current program never has one, so drawing need not ask.
pub(crate) fn finish_link(ctx: &mut crate::state::WebGlContext, pid: u64) {
    let Some(PendingLink { compile, stages }) = ctx.programs.get_mut(&pid).and_then(|p| p.pending.take()) else { return };
    let result = ctx.device.finish_webgl_program(compile);
    set_link_result(ctx, pid, stages, result);
}

/// Only calls needing the link result finish a background compile. The
/// device may report context loss while collecting that result.
pub(crate) fn with_linked_program(
    cx: &mut JsContext<'_>, this: JsValue, value: JsValue, fallback: JsValue,
    action: impl FnOnce(&mut makepad_js::vm::Vm, &crate::WebGlBindings, &mut crate::state::WebGlContext, u64)
        -> Result<JsValue, u32>,
) -> JsResult<JsValue> {
    crate::with_resource(cx, this, ResKind::Program, value, fallback, |vm, bindings, ctx, pid| {
        finish_link(ctx, pid);
        if ctx.is_lost() { return Ok(fallback); }
        action(vm, bindings, ctx, pid)
    })
}

pub(crate) fn gl_get_shader_parameter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let shader_val = arg(args, 0);
    let pname = cx.to_uint32(arg(args, 1))?;
    crate::with_resource(cx, this, ResKind::Shader, shader_val, JsValue::NULL, |_, _, ctx, id| {
        if pname == gl::COMPILE_STATUS { finish_compile(ctx, id); }
        let s = ctx.shaders.get(&id).ok_or_else(|| missing_shader_err(ctx, id))?;
        match pname {
            gl::SHADER_TYPE => Ok(JsValue::from_i32(s.shader_type as i32)),
            gl::DELETE_STATUS => Ok(JsValue::from_bool(s.deleted)),
            gl::COMPILE_STATUS => Ok(JsValue::from_bool(s.compile_status)),
            _ => Err(gl::INVALID_ENUM),
        }
    })
}

pub(crate) fn gl_get_shader_info_log(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let shader_val = arg(args, 0);
    crate::with_resource(cx, this, ResKind::Shader, shader_val, JsValue::NULL, |vm, _, ctx, id| {
        finish_compile(ctx, id);
        let s = ctx.shaders.get(&id).ok_or_else(|| missing_shader_err(ctx, id))?;
        Ok(vm.new_string(&s.info_log))
    })
}

pub(crate) fn gl_create_program(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    crate::create_resource(cx, this, ResKind::Program, |ctx, id, obj| {
        ctx.programs.insert(id, GlProgram::new(obj));
    })
}

pub(crate) fn gl_delete_program(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    crate::delete_resource(cx, this, args, ResKind::Program, |ctx, id| {
        if ctx.current_program == Some(id) {
            if let Some(p) = ctx.programs.get_mut(&id) { p.deleted = true; }
        } else {
            destroy_program(ctx, id);
        }
    })
}

pub(crate) fn gl_is_program(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    crate::is_resource(cx, this, args, ResKind::Program, |ctx, id| {
        ctx.programs.contains_key(&id)
    })
}

pub(crate) fn gl_set_shader_attached<const ATTACH: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    with_bindings(cx, this, |vm, bindings, ctx| {
        let (program_owner, pid) = require_res_handle(vm, bindings, ResKind::Program, arg(args, 0))?;
        let (shader_owner, sid) = require_res_handle(vm, bindings, ResKind::Shader, arg(args, 1))?;
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if program_owner != ctx.id || shader_owner != ctx.id {
            ctx.record_error(gl::INVALID_OPERATION);
            return Ok(JsValue::UNDEFINED);
        }
        let Some(shader) = ctx.shaders.get(&sid) else {
            ctx.record_error(missing_shader_err(ctx, sid));
            return Ok(JsValue::UNDEFINED);
        };
        let Some(program) = ctx.programs.get_mut(&pid) else {
            ctx.record_error(missing_program_err(ctx, pid));
            return Ok(JsValue::UNDEFINED);
        };
        if ATTACH {
            match shader.shader_type {
                gl::VERTEX_SHADER if program.vert_shader.is_none() => program.vert_shader = Some(sid),
                gl::FRAGMENT_SHADER if program.frag_shader.is_none() => program.frag_shader = Some(sid),
                _ => ctx.record_error(gl::INVALID_OPERATION),
            }
        } else {
            if program.vert_shader == Some(sid) {
                program.vert_shader = None;
            } else if program.frag_shader == Some(sid) {
                program.frag_shader = None;
            } else {
                ctx.record_error(gl::INVALID_OPERATION);
                return Ok(JsValue::UNDEFINED);
            }
            gc_shader_if_unattached(ctx, sid);
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_get_attached_shaders(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    crate::with_resource(cx, this, ResKind::Program, prog_val, JsValue::NULL, |vm, _, ctx, pid| {
        let p = ctx.programs.get(&pid).ok_or_else(|| missing_program_err(ctx, pid))?;
        let mut elems = Vec::new();
        for sid in [p.vert_shader, p.frag_shader].into_iter().flatten() {
            if let Some(shader) = ctx.shaders.get(&sid) { elems.push(JsValue::from_obj(shader.js_obj)); }
        }
        Ok(JsValue::from_obj(vm.new_array(elems)))
    })
}

pub(crate) fn gl_bind_attrib_location(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    let idx = cx.to_uint32(arg(args, 1))?;
    let name = cx.to_string(arg(args, 2))?.to_string();
    crate::with_resource(cx, this, ResKind::Program, prog_val, JsValue::UNDEFINED, |_, _, ctx, pid| {
        if idx as usize >= MAX_VERTEX_ATTRIBS || name.len() > max_name_len(ctx.is_webgl2) || !valid_glsl_name(&name) {
            return Err(gl::INVALID_VALUE);
        }
        if reserved_location_name(&name) {
            return Err(gl::INVALID_OPERATION);
        }
        let Some(program) = ctx.programs.get_mut(&pid) else { return Err(missing_program_err(ctx, pid)); };
        program.explicit_attrib_locations.insert(name, idx);
        Ok(JsValue::UNDEFINED)
    })
}

/// The longest attribute or uniform name a context accepts (WebGL 1: 256, WebGL 2: 1024).
fn max_name_len(webgl2: bool) -> usize { if webgl2 { 1024 } else { 256 } }

fn reserved_location_name(name: &str) -> bool {
    name.starts_with("gl_") || name.starts_with("webgl_") || name.starts_with("_webgl_")
}

fn valid_glsl_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'[' | b']'))
}

/// Why a link must fail when two active attributes (a matrix spans one location per column)
/// share a location or one runs past the last.
fn attrib_aliasing(attributes: &[makepad_web_types::WebGlActiveAttrib]) -> Option<String> {
    let mut used = 0u64;
    for a in attributes {
        if a.name.starts_with("gl_") { continue; }
        let columns = shape(a.var_type).map_or(1, |(cols, _)| cols as u32) * a.size.max(1);
        for location in a.location..a.location.saturating_add(columns) {
            if location as usize >= MAX_VERTEX_ATTRIBS {
                return Some(format!("Attribute '{}' needs locations past the last one", a.name));
            }
            if used & (1 << location) != 0 {
                return Some(format!("Attribute '{}' aliases another active attribute at location {location}", a.name));
            }
            used |= 1 << location;
        }
    }
    None
}

/// Why a link must fail over `MAX_UNIFORM_BLOCK_SIZE` or a stage's `MAX_*_UNIFORM_BLOCKS`.
fn uniform_block_excess(blocks: &[makepad_web_types::WebGlActiveUniformBlock], limit: u32) -> Option<String> {
    let count = MAX_UNIFORM_BLOCKS_PER_STAGE.min(limit as usize);
    if let Some(b) = blocks.iter().find(|b| b.byte_size > MAX_UNIFORM_BLOCK_SIZE) {
        return Some(format!("Uniform block '{}' is larger than {MAX_UNIFORM_BLOCK_SIZE} bytes", b.name));
    }
    let stages = [("vertex", blocks.iter().filter(|b| b.referenced_by_vertex).count()),
        ("fragment", blocks.iter().filter(|b| b.referenced_by_fragment).count())];
    stages.into_iter().find(|(_, n)| *n > count)
        .map(|(stage, n)| format!("The {stage} shader uses {n} uniform blocks, {count} at most"))
}

fn fail_program_link(p: &mut GlProgram, msg: Option<String>) {
    p.link_gen = p.link_gen.wrapping_add(1);
    p.link_status = false;
    if let Some(m) = msg { p.info_log = m; }
    p.reflection = Default::default();
    p.linked_tf_varyings.clear();
    p.default_uniform_data.clear();
    p.sampler_slots.clear();
}

pub(crate) fn gl_link_program(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    crate::with_resource(cx, this, ResKind::Program, prog_val, JsValue::UNDEFINED, |_, _, ctx, pid| {
        if ctx.default_tf.program == Some(pid) || ctx.transform_feedbacks.values().any(|tf| tf.program == Some(pid)) {
            return Err(gl::INVALID_OPERATION);
        }
        let (vs_id, fs_id, explicit) = match ctx.programs.get(&pid) {
            Some(p) => (p.vert_shader, p.frag_shader, p.explicit_attrib_locations.iter().map(|(k, &v)| (k.clone(), v)).collect()),
            None => return Err(missing_program_err(ctx, pid)),
        };
        let stage = |id| ctx.shaders.get(&id).filter(|s| s.compile_status || s.pending.is_some())
            .map(|s| (s.compiled_source.clone(), s.compiled_exts, s.pending));
        let (Some((vertex_source, vs_exts, vs_compile)), Some((fragment_source, fs_exts, fs_compile))) = (vs_id.and_then(stage), fs_id.and_then(stage)) else {
            retire_executable(ctx, pid);
            if let Some(p) = ctx.programs.get_mut(&pid) {
                if let Some(replaced) = p.pending.take() { ctx.device.cancel_webgl_compile(replaced.compile); }
                fail_program_link(p, Some("Missing compiled vertex or fragment shader".to_string()));
            }
            return Ok(JsValue::UNDEFINED);
        };
        let stages = LinkStages {
            capture_source: (!ctx.programs[&pid].transform_feedback_varyings.is_empty()).then(|| vertex_source.clone()),
            vertex_exts: vs_exts,
        };
        let req = WebGlProgramCompileReq {
            vertex_source, fragment_source, explicit_attrib_locations: explicit, is_webgl2: ctx.is_webgl2,
        };
        match ctx.device.begin_webgl_program(&req, vs_exts, fs_exts, [vs_compile, fs_compile]) {
            Some(compile) => {
                let p = ctx.programs.get_mut(&pid).unwrap();
                if let Some(replaced) = p.pending.replace(PendingLink { compile, stages }) { ctx.device.cancel_webgl_compile(replaced.compile); }
                if ctx.current_program == Some(pid) { finish_link(ctx, pid); }
            }
            None => {
                let result = ctx.device.compile_webgl_program_with_exts(req, vs_exts, fs_exts);
                set_link_result(ctx, pid, stages, result);
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

/// Makes a compiled program its executable, or records why the link failed.
fn set_link_result(
    ctx: &mut crate::state::WebGlContext, pid: u64, stages: LinkStages, result: Result<(GpuShaderId, WebGlProgramReflection), GpuError>,
) {
    retire_executable(ctx, pid);
    let p = ctx.programs.get_mut(&pid).unwrap();
    let (gpu_shader, reflection) = match result {
        Ok(compiled) => compiled,
        Err(GpuError::ShaderCompile(msg)) => return fail_program_link(p, Some(msg)),
        Err(e) => {
            fail_program_link(p, None);
            return ctx.record_gpu_error(e);
        }
    };
    let linked = match attrib_aliasing(&reflection.attributes).or_else(|| uniform_block_excess(&reflection.uniform_blocks, ctx.limits.max_uniform_buffers_per_stage)) {
        Some(msg) => Err(msg),
        None => crate::transform_feedback::link_varyings(p, &reflection),
    }.and_then(|varyings| {
        let outputs = match &stages.capture_source {
            Some(source) => crate::feedback_capture::compile_outputs(ctx.device.as_mut(), source, stages.vertex_exts, &reflection, &varyings, p.transform_feedback_mode)?,
            None => Vec::new(),
        };
        Ok((varyings, outputs))
    });
    let (varyings, outputs) = match linked {
        Ok(linked) => linked,
        Err(msg) => {
            ctx.device.destroy_shader(gpu_shader);
            return fail_program_link(p, Some(msg));
        }
    };
    p.capture_outputs = outputs;
    p.linked_tf_varyings = varyings;
    p.linked_tf_mode = p.transform_feedback_mode;
    p.gpu_shader = Some(gpu_shader);
    p.link_gen = p.link_gen.wrapping_add(1);
    p.link_status = true;
    p.validate_status = true;
    p.info_log = reflection.info_log.clone();
    p.default_uniform_data = vec![0u8; reflection.default_uniform_block_bytes as usize];
    p.sampler_slots.clear();
    p.ubo_bindings.clear();
    for u in &reflection.uniforms {
        if let Some(slot) = u.sampler_slot {
            let sampler = crate::texture_sampling::SamplerSlot::new(u.var_type);
            for k in 0..u.size.max(1) {
                p.sampler_slots.entry(slot + k).or_insert(sampler);
            }
        }
    }
    p.reflection = reflection;
}

pub(crate) fn gl_validate_program(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    with_linked_program(cx, this, arg(args, 0), JsValue::UNDEFINED, |_, _, ctx, pid| {
        let Some(program) = ctx.programs.get_mut(&pid) else { return Err(missing_program_err(ctx, pid)); };
        program.validate_status = program.link_status;
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_use_program(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    crate::with_binding(cx, this, ResKind::Program, prog_val, |ctx, handle| {
        if ctx.current_tf().capturing() { return Err(gl::INVALID_OPERATION); }
        if let Some(pid) = handle {
            finish_link(ctx, pid);
            let program = ctx.programs.get(&pid).ok_or_else(|| missing_program_err(ctx, pid))?;
            if !program.link_status { return Err(gl::INVALID_OPERATION); }
        }
        let prev = std::mem::replace(&mut ctx.current_program, handle);
        if let Some(old) = prev.filter(|&o| Some(o) != handle) {
            if ctx.programs.get(&old).is_some_and(|p| p.deleted) {
                destroy_program(ctx, old);
            }
        }
        Ok(())
    })
}

pub(crate) fn gl_get_program_parameter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    let pname = cx.to_uint32(arg(args, 1))?;
    crate::with_resource(cx, this, ResKind::Program, prog_val, JsValue::NULL, |_, _, ctx, pid| {
        if !matches!(pname, gl::DELETE_STATUS | gl::ATTACHED_SHADERS) { finish_link(ctx, pid); }
        let p = ctx.programs.get(&pid).ok_or_else(|| missing_program_err(ctx, pid))?;
        match pname {
            gl::DELETE_STATUS => Ok(JsValue::from_bool(p.deleted)),
            gl::LINK_STATUS => Ok(JsValue::from_bool(p.link_status)),
            gl::VALIDATE_STATUS => Ok(JsValue::from_bool(p.validate_status)),
            gl::ATTACHED_SHADERS => Ok(JsValue::from_i32((p.vert_shader.is_some() as i32) + (p.frag_shader.is_some() as i32))),
            gl::ACTIVE_ATTRIBUTES => Ok(JsValue::from_i32(p.reflection.attributes.len() as i32)),
            gl::ACTIVE_UNIFORMS => Ok(JsValue::from_i32(p.reflection.uniforms.len() as i32)),
            gl::ACTIVE_UNIFORM_BLOCKS if ctx.is_webgl2 => Ok(JsValue::from_i32(p.reflection.uniform_blocks.len() as i32)),
            gl::TRANSFORM_FEEDBACK_BUFFER_MODE if ctx.is_webgl2 => Ok(JsValue::from_i32(p.linked_tf_mode as i32)),
            gl::TRANSFORM_FEEDBACK_VARYINGS if ctx.is_webgl2 => Ok(JsValue::from_i32(p.linked_tf_varyings.len() as i32)),
            _ => Err(gl::INVALID_ENUM),
        }
    })
}

pub(crate) fn gl_get_program_info_log(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    with_linked_program(cx, this, prog_val, JsValue::NULL, |vm, _, ctx, pid| {
        let p = ctx.programs.get(&pid).ok_or_else(|| missing_program_err(ctx, pid))?;
        Ok(vm.new_string(&p.info_log))
    })
}

pub(crate) fn make_active_info_obj(vm: &mut makepad_js::vm::Vm, bindings: &crate::WebGlBindings, name: &str, size: u32, ty: u32) -> JsValue {
    let s = vm.new_string(name);
    let obj = vm.alloc_host_object(Some(bindings.protos(vm).active_info), bindings.classes.active_info, 0,
        vec![s, JsValue::from_i32(size as i32), JsValue::from_i32(ty as i32)]);
    JsValue::from_obj(obj)
}

pub(crate) fn gl_get_active<const ATTRIB: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let index = cx.to_uint32(arg(args, 1))? as usize;
    with_linked_program(cx, this, arg(args, 0), JsValue::NULL, |vm, bindings, ctx, pid| {
        let program = ctx.programs.get(&pid).ok_or_else(|| missing_program_err(ctx, pid))?;
        let info = if ATTRIB {
            program.reflection.attributes.get(index).map(|a| (&a.name, a.size, a.var_type))
        } else {
            program.reflection.uniforms.get(index).map(|u| (&u.name, u.size, u.var_type))
        };
        let (name, size, ty) = info.ok_or(gl::INVALID_VALUE)?;
        Ok(make_active_info_obj(vm, bindings, name, size.max(1), shader_var_type_to_gl(ty)))
    })
}

pub(crate) fn gl_get_location<const ATTRIB: bool>(
    cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue],
) -> JsResult<JsValue> {
    let name = cx.to_string(arg(args, 1))?;
    let absent = JsValue::from_i32(-1);
    with_linked_program(cx, this, arg(args, 0), absent, |_, _, ctx, pid| {
        if name.len() > max_name_len(ctx.is_webgl2) || (ATTRIB && !valid_glsl_name(&name)) {
            return Err(gl::INVALID_VALUE);
        }
        let p = ctx.programs.get(&pid).ok_or_else(|| missing_program_err(ctx, pid))?;
        if ATTRIB && p.deleted { return Err(gl::INVALID_VALUE); }
        if !p.link_status { return Err(gl::INVALID_OPERATION); }
        if reserved_location_name(&name) {
            return Ok(absent);
        }
        let location = if ATTRIB {
            p.reflection.attributes.iter().find(|a| a.name == name.as_ref()).map(|a| a.location)
        } else {
            p.reflection.frag_outputs.iter().find(|(n, _)| n.as_str() == name.as_ref()).map(|(_, l)| *l)
        };
        Ok(location.map_or(absent, |n| JsValue::from_i32(n as i32)))
    })
}

pub(crate) fn gl_get_uniform_location(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    let name = cx.to_string(arg(args, 1))?;
    with_linked_program(cx, this, prog_val, JsValue::NULL, |vm, bindings, ctx, pid| {
        if name.len() > max_name_len(ctx.is_webgl2) || !valid_glsl_name(&name) {
            return Err(gl::INVALID_VALUE);
        }
        let matched = {
            let p = ctx.programs.get(&pid).ok_or_else(|| missing_program_err(ctx, pid))?;
            if p.deleted { return Err(gl::INVALID_VALUE); }
            if !p.link_status { return Err(gl::INVALID_OPERATION); }
            if name.starts_with("gl_") { return Ok(JsValue::NULL); }
            find_uniform_in_program(p, &name).map(|(idx, elem)| (p.link_gen, idx, elem))
        };
        let Some((link_gen, uniform_index, array_element)) = matched else { return Ok(JsValue::NULL); };
        let loc_id = ctx.alloc_res_id();
        ctx.uniform_locations.insert(loc_id, UniformLocMeta { program_id: pid, link_gen, uniform_index, array_element });
        Ok(JsValue::from_obj(make_res_obj(vm, bindings, ResKind::UniformLocation, ctx.id, loc_id)))
    })
}

fn find_uniform_in_program(p: &GlProgram, query: &str) -> Option<(usize, u32)> {
    let (q_base, q_idx) = if let Some(open) = query.rfind('[') {
        if query.ends_with(']') {
            (&query[..open], Some(query[open + 1..query.len() - 1].parse::<u32>().ok()?))
        } else { (query, None) }
    } else { (query, None) };
    for (i, u) in p.reflection.uniforms.iter().enumerate() {
        if u.block_index >= 0 { continue; }
        let u_base = u.name.strip_suffix("[0]").unwrap_or(&u.name);
        if u.name == query { return Some((i, 0)); }
        if u_base == q_base {
            let elem = q_idx.unwrap_or(0);
            if elem < u.size.max(1) { return Some((i, elem)); }
        }
    }
    None
}

pub(crate) fn gl_get_uniform(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (prog_val, loc_val) = (arg(args, 0), arg(args, 1));
    with_bindings(cx, this, |vm, bindings, ctx| {
        let (program_owner, pid) = require_res_handle(vm, bindings, ResKind::Program, prog_val)?;
        if program_owner == ctx.id && !ctx.is_lost() { finish_link(ctx, pid); }
        let (location_owner, lid) = require_res_handle(vm, bindings, ResKind::UniformLocation, loc_val)?;
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let local = program_owner == ctx.id && location_owner == ctx.id;
        let Some(meta) = ctx.uniform_locations.get(&lid).filter(|_| local) else {
            ctx.record_error(gl::INVALID_OPERATION);
            return Ok(JsValue::NULL);
        };
        let Some(p) = ctx.programs.get(&pid) else {
            ctx.record_error(missing_program_err(ctx, pid));
            return Ok(JsValue::NULL);
        };
        if meta.program_id != pid || meta.link_gen != p.link_gen {
            ctx.record_error(gl::INVALID_OPERATION);
            return Ok(JsValue::NULL);
        }
        let Some(u) = p.reflection.uniforms.get(meta.uniform_index) else { return Ok(JsValue::NULL); };
        if let Some(slot) = u.sampler_slot {
            return Ok(JsValue::from_i32(p.sampler_slots.get(&(slot + meta.array_element)).map_or(0, |s| s.unit) as i32));
        }
        let stride = if u.array_stride > 0 { u.array_stride } else { 16 };
        let off = (u.byte_offset + meta.array_element * stride) as usize;
        let Some((cols, rows)) = shape(u.var_type) else { return Ok(JsValue::from_i32(0)); };
        let col_stride = if u.matrix_stride > 0 { u.matrix_stride as usize } else { 16 };
        let read = |i: usize| {
            let pos = if cols == 1 { off + i * 4 } else { off + i / rows * col_stride + (i % rows) * 4 };
            p.default_uniform_data.get(pos..).and_then(|bytes| bytes.first_chunk())
                .copied().map(u32::from_le_bytes).unwrap_or(0)
        };
        let kind = shader_kind(u.var_type);
        if cols * rows == 1 {
            let word = read(0);
            return Ok(match kind {
                Some(ScalarKind::Float) => JsValue::number(f32::from_bits(word) as f64),
                Some(ScalarKind::Int) => JsValue::from_i32(word as i32),
                Some(ScalarKind::Uint) => JsValue::number(word as f64),
                None => JsValue::from_bool(word != 0),
            });
        }
        let words = (0..cols * rows).map(read);
        Ok(match kind {
            Some(kind) => kind.array(vm, words),
            None => JsValue::from_obj(vm.new_array(words.map(|word| JsValue::from_bool(word != 0)).collect())),
        })
    })
}
