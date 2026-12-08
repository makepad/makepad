//! WebGL 1 & WebGL 2 shaders, programs, linking, reflection, and uniform/attribute locations.

use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue, ObjectKind, PropFlags};
use makepad_web_types::{GpuError, GpuShaderVarType, WebGlProgramCompileReq};

use crate::constants as gl;
use crate::state::{GlProgram, GlShader, UniformLocMeta, MAX_VERTEX_ATTRIBS};
use crate::{
    arg, extract_res_handle, make_float32_array, make_int32_array, make_res_obj, make_uint32_array,
    with_ctx_and_state, ResKind,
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
    }
}

pub(crate) fn gl_create_shader(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let shader_type = cx.to_uint32(arg(args, 0))?;
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        if !matches!(shader_type, gl::VERTEX_SHADER | gl::FRAGMENT_SHADER) {
            ctx.record_error(gl::INVALID_ENUM); return Ok(JsValue::NULL);
        }
        let id = ctx.alloc_res_id();
        let obj = make_res_obj(vm, state, ResKind::Shader, ctx_id, id);
        state.ctx_mut(ctx_id).unwrap().shaders.insert(id, GlShader {
            shader_type, source: String::new(), compiled: false, compile_status: false,
            info_log: String::new(), deleted: false, js_obj: Some(obj),
        });
        Ok(JsValue::from_obj(obj))
    })
}

pub(crate) fn gl_delete_shader(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Shader, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if !ctx.is_lost() {
            if let Some((c, id)) = handle {
                if c != ctx_id { ctx.record_error(gl::INVALID_OPERATION); }
                else if let Some(s) = ctx.shaders.get_mut(&id) { s.deleted = true; }
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_is_shader(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Shader, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::FALSE); }
        let ok = handle.filter(|(c, _)| *c == ctx_id).and_then(|(_, id)| ctx.shaders.get(&id)).is_some_and(|s| !s.deleted);
        Ok(JsValue::from_bool(ok))
    })
}

pub(crate) fn gl_shader_source(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let shader_val = arg(args, 0);
    let src = cx.to_string(arg(args, 1))?.to_string();
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Shader, shader_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        let Some((c, id)) = handle.filter(|(c, _)| *c == ctx_id) else {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED);
        };
        let _ = c;
        if let Some(s) = ctx.shaders.get_mut(&id) { s.source = src; }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_get_shader_source(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let shader_val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Shader, shader_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let Some((_, id)) = handle.filter(|(c, _)| *c == ctx_id) else {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL);
        };
        let src = ctx.shaders.get(&id).map(|s| s.source.clone()).unwrap_or_default();
        Ok(vm.new_string(&src))
    })
}

pub(crate) fn gl_compile_shader(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let shader_val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Shader, shader_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        let Some((_, id)) = handle.filter(|(c, _)| *c == ctx_id) else {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED);
        };
        if let Some(s) = ctx.shaders.get_mut(&id) {
            s.compiled = true;
            if s.source.trim().is_empty() {
                s.compile_status = false;
                s.info_log = "ERROR: empty shader source".to_string();
            } else {
                s.compile_status = true;
                s.info_log.clear();
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_get_shader_parameter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let shader_val = arg(args, 0);
    let pname = cx.to_uint32(arg(args, 1))?;
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Shader, shader_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let Some((_, id)) = handle.filter(|(c, _)| *c == ctx_id) else {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL);
        };
        let Some(s) = ctx.shaders.get(&id) else { return Ok(JsValue::NULL); };
        match pname {
            gl::SHADER_TYPE => Ok(JsValue::from_i32(s.shader_type as i32)),
            gl::DELETE_STATUS => Ok(JsValue::from_bool(s.deleted)),
            gl::COMPILE_STATUS => Ok(JsValue::from_bool(s.compile_status)),
            _ => { ctx.record_error(gl::INVALID_ENUM); Ok(JsValue::NULL) }
        }
    })
}

pub(crate) fn gl_get_shader_info_log(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let shader_val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Shader, shader_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let Some((_, id)) = handle.filter(|(c, _)| *c == ctx_id) else {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL);
        };
        let log = ctx.shaders.get(&id).map(|s| s.info_log.clone()).unwrap_or_default();
        Ok(vm.new_string(&log))
    })
}

pub(crate) fn gl_create_program(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let id = ctx.alloc_res_id();
        let obj = make_res_obj(vm, state, ResKind::Program, ctx_id, id);
        state.ctx_mut(ctx_id).unwrap().programs.insert(id, GlProgram::new(Some(obj)));
        Ok(JsValue::from_obj(obj))
    })
}

pub(crate) fn gl_delete_program(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Program, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if !ctx.is_lost() {
            if let Some((c, id)) = handle {
                if c != ctx_id { ctx.record_error(gl::INVALID_OPERATION); }
                else if let Some(p) = ctx.programs.get_mut(&id) {
                    p.deleted = true;
                    if ctx.current_program != Some(id) {
                        if let Some(gid) = p.gpu_shader.take() { ctx.device.destroy_shader(gid); }
                    }
                }
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_is_program(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = extract_res_handle(vm, state, ResKind::Program, val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::FALSE); }
        let ok = handle.filter(|(c, _)| *c == ctx_id).and_then(|(_, id)| ctx.programs.get(&id)).is_some_and(|p| !p.deleted);
        Ok(JsValue::from_bool(ok))
    })
}

pub(crate) fn gl_attach_shader(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (prog_val, shader_val) = (arg(args, 0), arg(args, 1));
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let p_h = extract_res_handle(vm, state, ResKind::Program, prog_val);
        let s_h = extract_res_handle(vm, state, ResKind::Shader, shader_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        let (Some((_, pid)), Some((_, sid))) = (p_h.filter(|(c, _)| *c == ctx_id), s_h.filter(|(c, _)| *c == ctx_id)) else {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED);
        };
        let Some(stype) = ctx.shaders.get(&sid).map(|s| s.shader_type) else {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED);
        };
        let Some(prog) = ctx.programs.get_mut(&pid) else {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED);
        };
        match stype {
            gl::VERTEX_SHADER => if prog.vert_shader.is_some() { ctx.record_error(gl::INVALID_OPERATION); } else { prog.vert_shader = Some(sid); },
            gl::FRAGMENT_SHADER => if prog.frag_shader.is_some() { ctx.record_error(gl::INVALID_OPERATION); } else { prog.frag_shader = Some(sid); },
            _ => ctx.record_error(gl::INVALID_OPERATION),
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_detach_shader(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (prog_val, shader_val) = (arg(args, 0), arg(args, 1));
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let p_h = extract_res_handle(vm, state, ResKind::Program, prog_val);
        let s_h = extract_res_handle(vm, state, ResKind::Shader, shader_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        let (Some((_, pid)), Some((_, sid))) = (p_h.filter(|(c, _)| *c == ctx_id), s_h.filter(|(c, _)| *c == ctx_id)) else {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED);
        };
        if let Some(prog) = ctx.programs.get_mut(&pid) {
            if prog.vert_shader == Some(sid) { prog.vert_shader = None; }
            else if prog.frag_shader == Some(sid) { prog.frag_shader = None; }
            else { ctx.record_error(gl::INVALID_OPERATION); }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_get_attached_shaders(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let p_h = extract_res_handle(vm, state, ResKind::Program, prog_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let Some((_, pid)) = p_h.filter(|(c, _)| *c == ctx_id) else {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL);
        };
        let mut elems = Vec::new();
        if let Some(p) = ctx.programs.get(&pid) {
            for sid in [p.vert_shader, p.frag_shader].into_iter().flatten() {
                if let Some(obj) = ctx.shaders.get(&sid).and_then(|s| s.js_obj) { elems.push(JsValue::from_obj(obj)); }
            }
        }
        Ok(JsValue::from_obj(vm.new_array(elems)))
    })
}

pub(crate) fn gl_bind_attrib_location(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    let idx = cx.to_uint32(arg(args, 1))?;
    let name = cx.to_string(arg(args, 2))?.to_string();
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let p_h = extract_res_handle(vm, state, ResKind::Program, prog_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        let Some((_, pid)) = p_h.filter(|(c, _)| *c == ctx_id) else {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED);
        };
        if idx as usize >= MAX_VERTEX_ATTRIBS { ctx.record_error(gl::INVALID_VALUE); return Ok(JsValue::UNDEFINED); }
        if name.starts_with("gl_") || name.starts_with("webgl_") {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED);
        }
        if let Some(prog) = ctx.programs.get_mut(&pid) { prog.explicit_attrib_locations.insert(name, idx); }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_link_program(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let p_h = extract_res_handle(vm, state, ResKind::Program, prog_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        let Some((_, pid)) = p_h.filter(|(c, _)| *c == ctx_id) else {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED);
        };
        let (vs_id, fs_id, explicit) = match ctx.programs.get(&pid) {
            Some(p) => (p.vert_shader, p.frag_shader, p.explicit_attrib_locations.iter().map(|(k, &v)| (k.clone(), v)).collect()),
            None => { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
        };
        let vs = vs_id.and_then(|id| ctx.shaders.get(&id)).filter(|s| s.compile_status).map(|s| s.source.clone());
        let fs = fs_id.and_then(|id| ctx.shaders.get(&id)).filter(|s| s.compile_status).map(|s| s.source.clone());
        let (Some(vertex_source), Some(fragment_source)) = (vs, fs) else {
            if let Some(p) = ctx.programs.get_mut(&pid) {
                p.linked = true; p.link_status = false;
                p.info_log = "Missing compiled vertex or fragment shader".to_string();
            }
            return Ok(JsValue::UNDEFINED);
        };
        ctx.flush_pending_pass();
        let req = WebGlProgramCompileReq {
            vertex_source, fragment_source, explicit_attrib_locations: explicit, is_webgl2: ctx.is_webgl2,
        };
        match ctx.device.compile_webgl_program(req) {
            Ok((gpu_shader, reflection)) => {
                let p = ctx.programs.get_mut(&pid).unwrap();
                if let Some(old) = p.gpu_shader.replace(gpu_shader) { ctx.device.destroy_shader(old); }
                p.link_gen = p.link_gen.wrapping_add(1);
                p.linked = true; p.link_status = true; p.validate_status = true;
                p.info_log = reflection.info_log.clone();
                p.default_uniform_data = vec![0u8; reflection.default_uniform_block_bytes as usize];
                p.sampler_units.clear();
                for u in &reflection.uniforms {
                    if let Some(slot) = u.sampler_slot {
                        for k in 0..u.size.max(1) { p.sampler_units.insert(slot + k, 0); }
                    }
                }
                p.reflection = reflection;
            }
            Err(GpuError::ShaderCompile(msg)) => {
                let p = ctx.programs.get_mut(&pid).unwrap();
                p.linked = true; p.link_status = false; p.info_log = msg;
            }
            Err(e) => {
                ctx.record_gpu_error(e);
                if let Some(p) = ctx.programs.get_mut(&pid) { p.linked = true; p.link_status = false; }
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_validate_program(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let p_h = extract_res_handle(vm, state, ResKind::Program, prog_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if !ctx.is_lost() {
            if let Some((_, pid)) = p_h.filter(|(c, _)| *c == ctx_id) {
                if let Some(p) = ctx.programs.get_mut(&pid) { p.validate_status = p.link_status; }
            } else { ctx.record_error(gl::INVALID_OPERATION); }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_use_program(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let handle = if prog_val.is_nullish() {
            None
        } else {
            match extract_res_handle(vm, state, ResKind::Program, prog_val) {
                Some((c, id)) if c == ctx_id => Some(id),
                _ => { state.ctx_mut(ctx_id).unwrap().record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED); }
            }
        };
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::UNDEFINED); }
        if let Some(pid) = handle {
            if !ctx.programs.get(&pid).is_some_and(|p| p.link_status) {
                ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::UNDEFINED);
            }
        }
        ctx.current_program = handle;
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_get_program_parameter(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    let pname = cx.to_uint32(arg(args, 1))?;
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let p_h = extract_res_handle(vm, state, ResKind::Program, prog_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let Some((_, pid)) = p_h.filter(|(c, _)| *c == ctx_id) else {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL);
        };
        let Some(p) = ctx.programs.get(&pid) else { return Ok(JsValue::NULL); };
        match pname {
            gl::DELETE_STATUS => Ok(JsValue::from_bool(p.deleted)),
            gl::LINK_STATUS => Ok(JsValue::from_bool(p.link_status)),
            gl::VALIDATE_STATUS => Ok(JsValue::from_bool(p.validate_status)),
            gl::ATTACHED_SHADERS => Ok(JsValue::from_i32((p.vert_shader.is_some() as i32) + (p.frag_shader.is_some() as i32))),
            gl::ACTIVE_ATTRIBUTES => Ok(JsValue::from_i32(p.reflection.attributes.len() as i32)),
            gl::ACTIVE_UNIFORMS => Ok(JsValue::from_i32(p.reflection.uniforms.len() as i32)),
            gl::ACTIVE_UNIFORM_BLOCKS if ctx.is_webgl2 => Ok(JsValue::from_i32(p.reflection.uniform_blocks.len() as i32)),
            _ => { ctx.record_error(gl::INVALID_ENUM); Ok(JsValue::NULL) }
        }
    })
}

pub(crate) fn gl_get_program_info_log(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let p_h = extract_res_handle(vm, state, ResKind::Program, prog_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let Some((_, pid)) = p_h.filter(|(c, _)| *c == ctx_id) else {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL);
        };
        let log = ctx.programs.get(&pid).map(|p| p.info_log.clone()).unwrap_or_default();
        Ok(vm.new_string(&log))
    })
}

fn make_active_info_obj(vm: &mut makepad_js::vm::Vm, state: &crate::WebGlHostState, name: &str, size: u32, ty: u32) -> JsValue {
    let obj = vm.alloc_object(Some(state.protos.active_info), ObjectKind::Ordinary);
    let (k1, k2, k3) = (vm.atoms.intern("name"), vm.atoms.intern("size"), vm.atoms.intern("type"));
    let s = vm.new_string(name);
    let flags = PropFlags(PropFlags::ENUMERABLE);
    vm.define_value(obj, k1, s, flags);
    vm.define_value(obj, k2, JsValue::from_i32(size as i32), flags);
    vm.define_value(obj, k3, JsValue::from_i32(ty as i32), flags);
    JsValue::from_obj(obj)
}

pub(crate) fn gl_get_active_attrib(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (prog_val, index) = (arg(args, 0), cx.to_uint32(arg(args, 1))? as usize);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let p_h = extract_res_handle(vm, state, ResKind::Program, prog_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let Some((_, pid)) = p_h.filter(|(c, _)| *c == ctx_id) else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL); };
        let info = ctx.programs.get(&pid).and_then(|p| p.reflection.attributes.get(index))
            .map(|a| (a.name.clone(), a.size.max(1), shader_var_type_to_gl(a.var_type)));
        match info {
            Some((n, sz, ty)) => Ok(make_active_info_obj(vm, state, &n, sz, ty)),
            None => { ctx.record_error(gl::INVALID_VALUE); Ok(JsValue::NULL) }
        }
    })
}

pub(crate) fn gl_get_active_uniform(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (prog_val, index) = (arg(args, 0), cx.to_uint32(arg(args, 1))? as usize);
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let p_h = extract_res_handle(vm, state, ResKind::Program, prog_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let Some((_, pid)) = p_h.filter(|(c, _)| *c == ctx_id) else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL); };
        let info = ctx.programs.get(&pid).and_then(|p| p.reflection.uniforms.get(index))
            .map(|u| (u.name.clone(), u.size.max(1), shader_var_type_to_gl(u.var_type)));
        match info {
            Some((n, sz, ty)) => Ok(make_active_info_obj(vm, state, &n, sz, ty)),
            None => { ctx.record_error(gl::INVALID_VALUE); Ok(JsValue::NULL) }
        }
    })
}

pub(crate) fn gl_get_attrib_location(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    let name = cx.to_string(arg(args, 1))?.to_string();
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let p_h = extract_res_handle(vm, state, ResKind::Program, prog_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::from_i32(-1)); }
        let Some((_, pid)) = p_h.filter(|(c, _)| *c == ctx_id) else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::from_i32(-1)); };
        let Some(p) = ctx.programs.get(&pid) else { return Ok(JsValue::from_i32(-1)); };
        if !p.link_status { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::from_i32(-1)); }
        let loc = p.reflection.attributes.iter().find(|a| a.name == name).map(|a| a.location as i32).unwrap_or(-1);
        Ok(JsValue::from_i32(loc))
    })
}

pub(crate) fn gl_get_uniform_location(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    let name = cx.to_string(arg(args, 1))?.to_string();
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let p_h = extract_res_handle(vm, state, ResKind::Program, prog_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let Some((_, pid)) = p_h.filter(|(c, _)| *c == ctx_id) else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL); };
        let matched = {
            let Some(p) = ctx.programs.get(&pid) else { return Ok(JsValue::NULL); };
            if !p.link_status { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL); }
            find_uniform_in_program(p, &name).map(|(idx, elem)| (p.link_gen, idx, elem))
        };
        let Some((link_gen, uniform_index, array_element)) = matched else { return Ok(JsValue::NULL); };
        let loc_id = ctx.alloc_res_id();
        ctx.uniform_locations.insert(loc_id, UniformLocMeta { program_id: pid, link_gen, uniform_index, array_element });
        Ok(JsValue::from_obj(make_res_obj(vm, state, ResKind::UniformLocation, ctx_id, loc_id)))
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
    with_ctx_and_state(cx, this, |vm, state, ctx_id| {
        let p_h = extract_res_handle(vm, state, ResKind::Program, prog_val);
        let l_h = extract_res_handle(vm, state, ResKind::UniformLocation, loc_val);
        let ctx = state.ctx_mut(ctx_id).unwrap();
        if ctx.is_lost() { return Ok(JsValue::NULL); }
        let (Some((_, pid)), Some((_, lid))) = (p_h.filter(|(c, _)| *c == ctx_id), l_h.filter(|(c, _)| *c == ctx_id)) else {
            ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL);
        };
        let Some(meta) = ctx.uniform_locations.get(&lid).cloned() else { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL); };
        let Some(p) = ctx.programs.get(&pid) else { return Ok(JsValue::NULL); };
        if meta.program_id != pid || meta.link_gen != p.link_gen { ctx.record_error(gl::INVALID_OPERATION); return Ok(JsValue::NULL); }
        let Some(u) = p.reflection.uniforms.get(meta.uniform_index) else { return Ok(JsValue::NULL); };
        if let Some(slot) = u.sampler_slot {
            return Ok(JsValue::from_i32(p.sampler_units.get(&(slot + meta.array_element)).copied().unwrap_or(0) as i32));
        }
        let stride = if u.array_stride > 0 { u.array_stride } else { 16 };
        let off = (u.byte_offset + meta.array_element * stride) as usize;
        let read_f32 = |i: usize| -> f32 {
            let p0 = off + i * 4;
            if p0 + 4 <= p.default_uniform_data.len() {
                f32::from_le_bytes([p.default_uniform_data[p0], p.default_uniform_data[p0 + 1], p.default_uniform_data[p0 + 2], p.default_uniform_data[p0 + 3]])
            } else { 0.0 }
        };
        use GpuShaderVarType::*;
        Ok(match u.var_type {
            Float => JsValue::number(read_f32(0) as f64),
            Int => JsValue::from_i32(read_f32(0).to_bits() as i32),
            Uint => JsValue::number(read_f32(0).to_bits() as f64),
            Bool => JsValue::from_bool(read_f32(0).to_bits() != 0),
            Vec2 => JsValue::from_obj(make_float32_array(vm, &[read_f32(0), read_f32(1)])),
            Vec3 => JsValue::from_obj(make_float32_array(vm, &[read_f32(0), read_f32(1), read_f32(2)])),
            Vec4 => JsValue::from_obj(make_float32_array(vm, &[read_f32(0), read_f32(1), read_f32(2), read_f32(3)])),
            IVec2 => JsValue::from_obj(make_int32_array(vm, &[read_f32(0).to_bits() as i32, read_f32(1).to_bits() as i32])),
            IVec3 => JsValue::from_obj(make_int32_array(vm, &[read_f32(0).to_bits() as i32, read_f32(1).to_bits() as i32, read_f32(2).to_bits() as i32])),
            IVec4 => JsValue::from_obj(make_int32_array(vm, &[read_f32(0).to_bits() as i32, read_f32(1).to_bits() as i32, read_f32(2).to_bits() as i32, read_f32(3).to_bits() as i32])),
            UVec2 => JsValue::from_obj(make_uint32_array(vm, &[read_f32(0).to_bits(), read_f32(1).to_bits()])),
            UVec3 => JsValue::from_obj(make_uint32_array(vm, &[read_f32(0).to_bits(), read_f32(1).to_bits(), read_f32(2).to_bits()])),
            UVec4 => JsValue::from_obj(make_uint32_array(vm, &[read_f32(0).to_bits(), read_f32(1).to_bits(), read_f32(2).to_bits(), read_f32(3).to_bits()])),
            Mat4 => {
                let mut v = [0.0f32; 16];
                for (i, slot) in v.iter_mut().enumerate() { *slot = read_f32(i); }
                JsValue::from_obj(make_float32_array(vm, &v))
            }
            _ => JsValue::from_i32(0),
        })
    })
}
