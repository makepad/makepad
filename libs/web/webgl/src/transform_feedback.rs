//! WebGL 2 transform feedback objects and linked output selection.

use makepad_js::error::JsResult;
use makepad_js::{JsContext, JsValue};
use makepad_web_types::{GpuShaderVarType, WebGlProgramReflection};

use crate::constants as gl;
use crate::resources::{GlTransformFeedback, MAX_TF_BINDINGS};
use crate::shaders_uniforms::{make_active_info_obj, shader_var_type_to_gl, with_linked_program};
use crate::state::{GlProgram, WebGlContext};
use crate::{arg, update_ctx, ResKind};

impl WebGlContext {
    pub(crate) fn current_tf(&self) -> &GlTransformFeedback {
        self.bound_transform_feedback.map_or(&self.default_tf, |id| &self.transform_feedbacks[&id])
    }

    pub(crate) fn current_tf_mut(&mut self) -> &mut GlTransformFeedback {
        match self.bound_transform_feedback {
            Some(id) => self.transform_feedbacks.get_mut(&id).unwrap(),
            None => &mut self.default_tf,
        }
    }

    pub(crate) fn set_tf_buffer(&mut self, index: usize, slot: crate::resources::IndexedBufferBinding) {
        let old = std::mem::replace(&mut self.current_tf_mut().bindings[index], slot);
        self.release_deleted_buffer(old.buffer);
    }

    pub(crate) fn tf_buffer_conflict(&self, buffer: u64) -> bool {
        if !self.current_tf().bindings.iter().any(|b| b.buffer == Some(buffer)) { return false; }
        let other = [self.array_buffer, self.uniform_buffer, self.copy_read_buffer, self.copy_write_buffer,
            self.pixel_pack_buffer, self.pixel_unpack_buffer, self.current_vao().element_array_buffer];
        other.contains(&Some(buffer)) || self.indexed_uniform_buffers.iter().any(|b| b.buffer == Some(buffer))
            || self.current_vao().attribs.iter().any(|a| a.buffer == Some(buffer))
    }

}

pub(crate) fn link_varyings(program: &GlProgram, reflection: &WebGlProgramReflection) -> Result<Vec<(String, GpuShaderVarType, u32)>, String> {
    let mut linked = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for name in &program.transform_feedback_varyings {
        let (base, index) = match name.split_once('[') {
            Some((base, rest)) => (base, Some(rest.strip_suffix(']').and_then(|i| i.parse::<u32>().ok())
                .ok_or_else(|| format!("Invalid transform feedback output '{name}'"))?)),
            None => (name.as_str(), None),
        };
        let (ty, size) = match base {
            "gl_Position" => (GpuShaderVarType::Vec4, 1),
            "gl_PointSize" => (GpuShaderVarType::Float, 1),
            _ => reflection.vs_outputs.iter().find(|(n, _, _)| n == base).map(|(_, ty, size)| (*ty, *size))
                .ok_or_else(|| format!("Unknown transform feedback output '{name}'"))?,
        };
        if index.is_some_and(|i| i >= size || size == 1) { return Err(format!("Invalid output subscript in '{name}'")); }
        let elements = index.map_or(0..size, |i| i..i+1);
        for i in elements {
            if !seen.insert((base, i)) { return Err(format!("Repeated transform feedback output '{name}'")); }
        }
        linked.push((name.clone(), ty, if index.is_some() { 1 } else { size }));
    }
    Ok(linked)
}

pub(crate) fn gl_create_transform_feedback(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    crate::create_resource(cx, this, ResKind::TransformFeedback, |ctx, id, obj| {
        ctx.transform_feedbacks.insert(id, GlTransformFeedback {
            js_obj: Some(obj), ..Default::default()
        });
    })
}

pub(crate) fn gl_delete_transform_feedback(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    crate::delete_resource(cx, this, args, ResKind::TransformFeedback, |ctx, id| {
        if ctx.transform_feedbacks.get(&id).is_some_and(|tf| tf.program.is_some()) {
            return ctx.record_error(gl::INVALID_OPERATION);
        }
        if let Some(tf) = ctx.transform_feedbacks.remove(&id) {
            for b in tf.bindings { ctx.release_deleted_buffer(b.buffer); }
        }
        if ctx.bound_transform_feedback == Some(id) { ctx.bound_transform_feedback = None; }
    })
}

pub(crate) fn gl_is_transform_feedback(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    crate::is_resource(cx, this, args, ResKind::TransformFeedback, |ctx, id| {
        ctx.transform_feedbacks.get(&id).is_some_and(|t| t.ever_bound)
    })
}

pub(crate) fn gl_bind_transform_feedback(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let target = cx.to_uint32(arg(args, 0))?;
    let val = arg(args, 1);
    crate::with_binding(cx, this, ResKind::TransformFeedback, val, |ctx, handle| {
        if target != gl::TRANSFORM_FEEDBACK { return Err(gl::INVALID_ENUM); }
        if ctx.current_tf().capturing() || handle.is_some_and(|id| !ctx.transform_feedbacks.contains_key(&id)) {
            return Err(gl::INVALID_OPERATION);
        }
        ctx.bound_transform_feedback = handle;
        ctx.current_tf_mut().ever_bound = true;
        Ok(())
    })
}

pub(crate) fn gl_transform_feedback_varyings(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    let varyings_val = arg(args, 1);
    let mode = cx.to_uint32(arg(args, 2))?;
    let len = cx.length_of(varyings_val)?;
    let mut names = Vec::new();
    for i in 0..len {
        let v = cx.get_index(varyings_val, i)?;
        names.push(cx.to_string(v)?.to_string());
    }
    with_linked_program(cx, this, prog_val, JsValue::UNDEFINED, |_, _, ctx, pid| {
        if !matches!(mode, gl::INTERLEAVED_ATTRIBS | gl::SEPARATE_ATTRIBS) {
            return Err(gl::INVALID_ENUM);
        }
        if mode == gl::SEPARATE_ATTRIBS && names.len() > MAX_TF_BINDINGS {
            return Err(gl::INVALID_VALUE);
        }
        if let Some(p) = ctx.programs.get_mut(&pid) {
            p.transform_feedback_varyings = names;
            p.transform_feedback_mode = mode;
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(crate) fn gl_get_transform_feedback_varying(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let prog_val = arg(args, 0);
    let index = cx.to_uint32(arg(args, 1))? as usize;
    with_linked_program(cx, this, prog_val, JsValue::NULL, |vm, bindings, ctx, pid| {
        let (name, ty, size) = ctx.programs.get(&pid)
            .and_then(|p| p.linked_tf_varyings.get(index)).ok_or(gl::INVALID_VALUE)?;
        Ok(make_active_info_obj(vm, bindings, name, *size, shader_var_type_to_gl(*ty)))
    })
}

pub(crate) fn gl_begin_transform_feedback(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mode = cx.to_uint32(arg(args, 0))?;
    update_ctx(cx, this, |ctx| {
        if !matches!(mode, gl::POINTS | gl::LINES | gl::TRIANGLES) {
            return ctx.record_error(gl::INVALID_ENUM);
        }
        let Some(p) = ctx.current_program.and_then(|id| ctx.programs.get(&id)) else {
            return ctx.record_error(gl::INVALID_OPERATION);
        };
        let tf = ctx.current_tf();
        let needed = if p.linked_tf_mode == gl::SEPARATE_ATTRIBS { p.linked_tf_varyings.len() } else { 1 };
        if tf.program.is_some() || p.linked_tf_varyings.is_empty() || tf.bindings[..needed].iter().any(|b| b.buffer.is_none())
            || tf.bindings.iter().enumerate().any(|(i, b)| b.buffer.is_some() && tf.bindings[..i].iter().any(|a| a.buffer == b.buffer))
        {
            return ctx.record_error(gl::INVALID_OPERATION);
        }
        let program = ctx.current_program;
        let tf = ctx.current_tf_mut();
        tf.program = program;
        tf.primitive = mode;
        tf.vertices_written = 0;
        tf.paused = false;
    })
}

pub(crate) fn gl_end_transform_feedback(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    update_ctx(cx, this, |ctx| {
        let tf = ctx.current_tf_mut();
        if tf.program.take().is_none() { ctx.record_error(gl::INVALID_OPERATION); }
        else { tf.paused = false; }
    })
}

pub(crate) fn gl_pause_transform_feedback(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    update_ctx(cx, this, |ctx| {
        let tf = ctx.current_tf_mut();
        if tf.program.is_none() || tf.paused { ctx.record_error(gl::INVALID_OPERATION); }
        else { tf.paused = true; }
    })
}

pub(crate) fn gl_resume_transform_feedback(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    update_ctx(cx, this, |ctx| {
        let current = ctx.current_program;
        let tf = ctx.current_tf_mut();
        if !tf.paused || tf.program != current { ctx.record_error(gl::INVALID_OPERATION); }
        else { tf.paused = false; }
    })
}
