//! Lowering of variables, fields, indexing and assignments, and of `self`'s
//! IO fields (shader_vars.rs's rules).

use crate::object_heap::OBJ_GET_MAP_OWN;
use crate::mod_shader::*;
use crate::pod::{ScriptPodTy, ScriptPodTypeInline};
use crate::shader::ShaderType;
use crate::shader_ir::*;
use crate::shader_lower::*;
use crate::shader_output::*;
use crate::shader_tables::*;
use crate::suggest::*;
use crate::trap::*;
use crate::value::*;
use crate::vm::*;
use crate::*;
use makepad_live_id::*;

/// The IO kind of a shader IO marker in a stage (the backend-independent
/// half of `ShaderBackend::get_shader_io_kind_and_prefix`).
pub(crate) fn io_kind_for(mode: ShaderMode, io_type: ShaderIoType) -> Result<ShaderIoKind, String> {
    if io_type.0 >= SHADER_IO_FRAGMENT_OUTPUT_0.0 && io_type.0 <= SHADER_IO_FRAGMENT_OUTPUT_MAX.0 {
        return Ok(ShaderIoKind::FragmentOutput((io_type.0 - SHADER_IO_FRAGMENT_OUTPUT_0.0) as u8));
    }
    if let Some(m) = fragment_depth_mode(io_type) {
        return Ok(ShaderIoKind::FragmentDepth(m));
    }
    if io_type == SHADER_IO_FRAGMENT_POSITION {
        if mode != ShaderMode::Fragment {
            return Err("fragment_position() is the fragment's own position: read it in `fragment`/`pixel:` (a vertex has none yet)".to_string());
        }
        return Ok(ShaderIoKind::FragmentPosition);
    }
    if let Some(t) = texture_type_of(io_type) {
        return Ok(ShaderIoKind::Texture(t));
    }
    Ok(match io_type {
        SHADER_IO_RUST_INSTANCE => ShaderIoKind::RustInstance,
        SHADER_IO_DYN_INSTANCE => ShaderIoKind::DynInstance,
        SHADER_IO_DYN_UNIFORM => ShaderIoKind::Uniform,
        SHADER_IO_UNIFORM_BUFFER => ShaderIoKind::UniformBuffer,
        SHADER_IO_VARYING => ShaderIoKind::Varying,
        SHADER_IO_VERTEX_POSITION => ShaderIoKind::VertexPosition,
        SHADER_IO_VERTEX_BUFFER => {
            if matches!(mode, ShaderMode::Fragment) {
                return Err("a geometry attribute (self.geom.*) was read in `pixel:`, but vertex attributes only exist in the vertex stage; pass it through a varying".to_string());
            }
            ShaderIoKind::VertexBuffer
        }
        SHADER_IO_SAMPLER => ShaderIoKind::Sampler(ShaderSamplerOptions::default()),
        SHADER_IO_SCOPE_UNIFORM => ShaderIoKind::ScopeUniform,
        SHADER_IO_BUFFER_RW | SHADER_IO_WORKGROUP if mode != ShaderMode::Compute => {
            return Err("device buffers and workgroup arrays exist only in compute kernels".to_string());
        }
        SHADER_IO_BUFFER_R => ShaderIoKind::storage_buffer(true, false),
        SHADER_IO_BUFFER_RW => ShaderIoKind::storage_buffer(true, true),
        SHADER_IO_WORKGROUP => ShaderIoKind::Workgroup,
        _ => return Err(format!("no lowering for io type {:?} in {:?} stage", io_type, mode)),
    })
}

fn kinds_match(a: &ShaderIoKind, b: &ShaderIoKind) -> bool {
    use ShaderIoKind::*;
    match (a, b) {
        (StorageBuffer(_), StorageBuffer(_)) => true,
        (UniformBuffer, UniformBuffer) => true,
        (Sampler(_), Sampler(_)) => true,
        (Texture(at), Texture(bt)) => at == bt,
        (Varying, Varying) => true,
        (VertexBuffer, VertexBuffer) => true,
        (VertexPosition, VertexPosition) => true,
        (FragmentOutput(ai), FragmentOutput(bi)) => ai == bi,
        (FragmentDepth(a), FragmentDepth(b)) => a == b,
        (FragmentPosition, FragmentPosition) => true,
        (RustInstance, RustInstance) => true,
        (Uniform, Uniform) => true,
        (DynInstance, DynInstance) => true,
        (ScopeUniform, ScopeUniform) => true,
        (RustInstance, DynInstance) | (DynInstance, RustInstance) => true,
        _ => false,
    }
}

/// The global kind a registered IO entry reads as.
pub(crate) use makepad_shader::shader_output::global_kind_of;

/// Swizzle lanes of a vector field name (`x`, `xy`, `rgba` ...).
pub(crate) fn swizzle_lanes(name: LiveId) -> Option<([u8; 4], u8)> {
    let text = name.as_string(|s| s.map(|s| s.to_string()))?;
    let b = text.as_bytes();
    if b.is_empty() || b.len() > 4 {
        return None;
    }
    let mut lanes = [0u8; 4];
    for (i, c) in b.iter().enumerate() {
        lanes[i] = match c {
            b'x' | b'r' => 0,
            b'y' | b'g' => 1,
            b'z' | b'b' => 2,
            b'w' | b'a' => 3,
            _ => return None,
        };
    }
    Some((lanes, b.len() as u8))
}

/// A scalar number type an abstract int literal can be stored into.
fn is_scalar_number_pod(pods: &crate::mod_pod::ScriptPodBuiltins, t: ScriptPodType) -> bool {
    [
        pods.pod_i8, pods.pod_u8, pods.pod_i16, pods.pod_u16, pods.pod_i32, pods.pod_u32, pods.pod_i64, pods.pod_u64,
        pods.pod_f16, pods.pod_bf16, pods.pod_f32,
    ]
    .contains(&t)
}

/// The exact literal of an 8, 16 or 64-bit integer or bf16 scalar pod, with
/// its pod and IR types.
fn scalar_pod_lit(vm: &ScriptVm, value: ScriptValue) -> Option<(ScriptPodType, IrLit, TyId)> {
    let heap = &vm.bx.heap;
    let pods = &vm.bx.code.builtins.pod;
    let ty = heap.pods.get_checked(value.as_pod()?)?.ty;
    if ty == pods.pod_u64 {
        return Some((ty, IrLit::U64(heap.pod_scalar_u64(value)?), TY_U64));
    }
    if ty == pods.pod_i64 {
        return Some((ty, IrLit::I64(heap.pod_scalar_i64(value)?), TY_I64));
    }
    let n = heap.pod_scalar_number(value)?;
    Some(match ty {
        t if t == pods.pod_u8 => (t, IrLit::U8(n as u8), TY_U8),
        t if t == pods.pod_i8 => (t, IrLit::I8(n as i8), TY_I8),
        t if t == pods.pod_u16 => (t, IrLit::U16(n as u16), TY_U16),
        t if t == pods.pod_i16 => (t, IrLit::I16(n as i16), TY_I16),
        t if t == pods.pod_bf16 => (t, IrLit::BF16(n as f32), TY_BF16),
        _ => return None,
    })
}

impl IrFnCompiler {
    /// `instance.field` of a struct or a vector (a swizzle).
    pub(crate) fn field_expr(&mut self, vm: &ScriptVm, output: &mut ShaderOutput, instance: ExprId, pod_ty: ScriptPodType, field_id: LiveId, ret_ty: ScriptPodType) -> ExprId {
        let ret = Self::ir_ty(vm, output, ret_ty);
        let inst_ty = Self::ir_ty(vm, output, pod_ty);
        match output.compiled.ir.get(inst_ty).clone() {
            IrTy::Struct(s) => {
                let mut index = 0;
                for (i, f) in output.compiled.ir.structs[s as usize].fields.iter().enumerate() {
                    if f.name == field_id {
                        index = i as u32;
                    }
                }
                self.expr(ExprKind::Field(instance, index), ret)
            }
            IrTy::Vec(..) => match swizzle_lanes(field_id) {
                Some((lanes, n)) => self.expr(ExprKind::Swizzle(instance, lanes, n), ret),
                None => {
                    script_err_not_found!(self.trap, "bad swizzle {:?}", field_id);
                    self.err_expr()
                }
            },
            _ => {
                script_err_not_found!(self.trap, "field {:?} on a value that has no fields", field_id);
                self.err_expr()
            }
        }
    }

    pub(crate) fn check_index_type(&mut self, vm: &ScriptVm, index_ty: &ShaderType) {
        let b = &vm.bx.code.builtins.pod;
        match index_ty {
            ShaderType::AbstractInt => {}
            ShaderType::Pod(t) if [b.pod_i32, b.pod_u32, b.pod_i64, b.pod_u64].contains(t) => {}
            _ => {
                let got = match index_ty {
                    ShaderType::Pod(t) => format_pod_type_name(&vm.bx.heap, *t),
                    _ => format!("{:?}", index_ty),
                };
                script_err_pod!(self.trap, "array index must be integer, got {}", got);
            }
        }
    }

    /// `instance[index]` with the index proven or clamped into range
    /// (shader_vars.rs `clamped_shader_index`).
    pub(crate) fn index_expr(&mut self, vm: &ScriptVm, output: &mut ShaderOutput, instance: ExprId, instance_ty: ScriptPodType, index_ty: &ShaderType, index: ExprId, ret_ty: ScriptPodType) -> ExprId {
        let ret = Self::ir_ty(vm, output, ret_ty);
        let len = shader_index_len(&vm.bx.heap.pod_types[instance_ty.index as usize].ty);
        if index == NO_EXPR {
            // The index failed to lower (its error is already reported).
            return self.err_expr();
        }
        if output.mode == ShaderMode::Compute || matches!(self.f.exprs[instance as usize].kind, ExprKind::Global(g) if matches!(output.compiled.ir.globals[g as usize].kind, IrGlobalKind::Io(IrIo::Storage(_)))) {
            // Kernels index their buffers and arrays unclamped: an unsized
            // buffer has no length to clamp to, and a clamp per load is a
            // cost the hot loops cannot pay.
            if self.f.exprs[index as usize].ty == TY_AINT {
                self.concretize(index, IrScalar::U32);
            }
            return self.expr(ExprKind::Index(instance, index), ret);
        }
        let Some(len) = len else {
            output.push_error("shader index: an unsized array cannot be indexed in a shader".to_string());
            script_err_shader!(self.trap, "shader index: an unsized array cannot be indexed in a shader");
            return self.err_expr();
        };
        if len == 0 {
            output.push_error("shader index: cannot index an empty array".to_string());
            script_err_shader!(self.trap, "shader index: cannot index an empty array");
            return self.err_expr();
        }
        let lit = if index == NO_EXPR { None } else {
            match self.f.exprs[index as usize].kind {
                ExprKind::Lit(IrLit::AbstractInt(v)) => Some(v),
                ExprKind::Lit(IrLit::I32(v)) => Some(v as i64),
                ExprKind::Lit(IrLit::U32(v)) => Some(v as i64),
                _ => None,
            }
        };
        if let Some(v) = lit {
            if v < 0 || v as u64 >= len as u64 {
                let message = format!("index {v} is out of bounds for length {len}");
                output.push_error(format!("shader index: {message}"));
                script_err_shader!(self.trap, "shader index: {}", message);
                return self.err_expr();
            }
            self.concretize(index, IrScalar::I32);
            return self.expr(ExprKind::Index(instance, index), ret);
        }
        let max = (len - 1) as u32;
        let unsigned = matches!(index_ty, ShaderType::Pod(t) if *t == vm.bx.code.builtins.pod.pod_u32);
        let clamped = if unsigned {
            let m = self.expr(ExprKind::Lit(IrLit::U32(max)), TY_U32);
            self.expr(ExprKind::Builtin(Builtin::Min, vec![index, m]), TY_U32)
        } else {
            let i = if self.f.exprs[index as usize].ty == TY_I32 {
                index
            } else {
                self.concretize_default(index);
                if self.f.exprs[index as usize].ty == TY_I32 {
                    index
                } else {
                    self.expr(ExprKind::Convert(index), TY_I32)
                }
            };
            let lo = self.expr(ExprKind::Lit(IrLit::I32(0)), TY_I32);
            let hi = self.expr(ExprKind::Lit(IrLit::I32(max as i32)), TY_I32);
            self.expr(ExprKind::Builtin(Builtin::Clamp, vec![i, lo, hi]), TY_I32)
        };
        self.expr(ExprKind::Index(instance, clamped), ret)
    }

    /// A write into a kernel's read-only buffer (`shader.buffer`) is refused.
    pub(crate) fn check_writable(&mut self, output: &ShaderOutput, mut instance: ExprId) {
        if instance == NO_EXPR {
            return;
        }
        loop {
            match self.f.exprs[instance as usize].kind {
                ExprKind::Index(base, _) | ExprKind::Field(base, _) | ExprKind::Swizzle(base, _, _) | ExprKind::Deref(base) => instance = base,
                ExprKind::Global(g) => {
                    if output.compiled.ir.globals[g as usize].kind == IrGlobalKind::Io(IrIo::Storage(false)) {
                        output_err_readonly(self, output.compiled.ir.globals[g as usize].name);
                    }
                    break;
                }
                _ => break,
            }
        }
    }

    pub(crate) fn void_nop(&mut self, vm: &ScriptVm) {
        let n = self.nop();
        self.push(ShaderType::Pod(vm.bx.code.builtins.pod.pod_void), n);
    }

    pub(crate) fn handle_assign(&mut self, vm: &mut ScriptVm, output: &mut ShaderOutput) {
        let (value_ty, value) = self.pop();
        let (value_ty, value) = self.resolve_value(vm, output, value_ty, value);
        let (id_ty, _) = self.pop();
        let ShaderType::Id(id) = id_ty else {
            script_err_immutable!(self.trap, "shader assign target is not an id");
            return self.void_nop(vm);
        };
        let Some(var) = self.scope.find(id) else {
            script_err_not_found!(
                self.trap,
                "variable {:?} not found in shader scope{}",
                id,
                suggest_from_live_ids(id, &self.scope.all_names())
            );
            return self.void_nop(vm);
        };
        // Nothing else is assigned: `self` or a scope object has no place (`var_expr` gives
        // NO_EXPR), and an if closing over that assignment indexed its exprs by it.
        if !matches!(var, IrVar::Local(_, _, true) | IrVar::CooperativeMatrix(_, _, true)) {
            script_err_immutable!(self.trap, "{}", var.not_assignable(id));
            return self.void_nop(vm);
        }
        if let IrVar::CooperativeMatrix(_, ty, _) = var {
            if value_ty != ShaderType::CooperativeMatrix(ty) {
                script_err_shader!(self.trap, "cooperative matrix assignment requires the same component, shape and use");
                return self.void_nop(vm);
            }
            let place = self.var_expr(vm, output, var);
            self.emit(Stmt::Assign(place, value));
            return self.void_nop(vm);
        }
        if matches!(value_ty, ShaderType::CooperativeMatrix(_)) {
            script_err_shader!(self.trap, "cannot assign a cooperative matrix to a scalar or pod");
            return self.void_nop(vm);
        }
        let _ = value_ty;
        let target = var.pod();
        let place = self.var_expr(vm, output, var);
        let value = self.coerce(vm, output, value, target);
        self.emit(Stmt::Assign(place, value));
        self.void_nop(vm);
    }

    pub(crate) fn handle_assign_field(&mut self, vm: &mut ScriptVm, output: &mut ShaderOutput) {
        let (value_ty, value) = self.pop_resolved(vm, output);
        let (field_ty, _) = self.pop();
        let (instance_ty, instance) = self.pop_resolved(vm, output);
        let pods = vm.bx.code.builtins.pod.clone();
        let ShaderType::Id(field_id) = field_ty else {
            script_err_unexpected!(self.trap, "field assign requires Id field type");
            return self.void_nop(vm);
        };
        match instance_ty {
            ShaderType::Pod(pod_ty) | ShaderType::PodPtr(pod_ty) => {
                self.check_writable(output, instance);
                let Some(ret_ty) = vm.bx.heap.pod_field_type(pod_ty, field_id, &pods) else {
                    script_err_not_found!(
                        self.trap,
                        "field {:?} not found on pod{}",
                        field_id,
                        suggest_pod_field(&vm.bx.heap, pod_ty, field_id)
                    );
                    return self.void_nop(vm);
                };
                let val_ty = if matches!(value_ty, ShaderType::AbstractInt) && is_scalar_number_pod(&pods, ret_ty) {
                    ret_ty
                } else {
                    value_ty.make_concrete(&pods).unwrap_or(pods.pod_void)
                };
                if val_ty != ret_ty && !matches!(value_ty, ShaderType::AbstractFloat) {
                    script_err_pod!(
                        self.trap,
                        "field {:?} type mismatch: expected {}, got {}",
                        field_id,
                        format_pod_type_name(&vm.bx.heap, ret_ty),
                        format_pod_type_name(&vm.bx.heap, val_ty)
                    );
                }
                let place = self.field_expr(vm, output, instance, pod_ty, field_id, ret_ty);
                let value = self.coerce(vm, output, value, ret_ty);
                self.emit(Stmt::Assign(place, value));
                self.void_nop(vm);
            }
            ShaderType::IoSelf(obj) => {
                let field_id = self.self_name(field_id);
                let value_v = vm.bx.heap.value(obj, field_id.into(), self.trap.pass());
                if let Some(value_obj) = value_v.as_object() {
                    if let Some(io_type) = vm.bx.heap.as_shader_io(value_obj) {
                        let allowed = match io_type {
                            SHADER_IO_VARYING => output.mode == ShaderMode::Vertex,
                            SHADER_IO_VERTEX_POSITION => output.mode == ShaderMode::Vertex,
                            t if t.0 >= SHADER_IO_FRAGMENT_OUTPUT_0.0 && t.0 <= SHADER_IO_FRAGMENT_OUTPUT_MAX.0 => output.mode == ShaderMode::Fragment,
                            t if fragment_depth_mode(t).is_some() => output.mode == ShaderMode::Fragment,
                            _ => false,
                        };
                        if !allowed {
                            script_err_immutable!(self.trap, "cannot assign to shader io in this mode");
                            return self.void_nop(vm);
                        }
                        let proto = vm.bx.heap.proto(value_obj);
                        let ty = type_from_value(vm, proto);
                        let concrete = match ty {
                            ShaderType::Pod(pt) | ShaderType::PodType(pt) => Some(pt),
                            _ => None,
                        };
                        if let Some(pod_ty) = concrete {
                            let val_ty = value_ty.make_concrete(&pods).unwrap_or(pods.pod_void);
                            if val_ty != pod_ty && !matches!(value_ty, ShaderType::AbstractInt | ShaderType::AbstractFloat) {
                                script_err_pod!(
                                    self.trap,
                                    "shader io field {:?} type mismatch: expected {}, got {}",
                                    field_id,
                                    format_pod_type_name(&vm.bx.heap, pod_ty),
                                    format_pod_type_name(&vm.bx.heap, val_ty)
                                );
                            }
                            let kind = match io_kind_for(output.mode, io_type) {
                                Ok(k) => k,
                                Err(e) => {
                                    output.push_error(format!("shader: {}", e));
                                    return self.void_nop(vm);
                                }
                            };
                            let mut exists = false;
                            for io in &output.compiled.io {
                                if io.name == field_id {
                                    exists = true;
                                }
                            }
                            if !exists {
                                output.compiled.io.push(ShaderIo { kind, name: field_id, ty: pod_ty.into(), buffer_index: None, instance_lane: None });
                            }
                            let place = self.io_global_expr(vm, output, field_id, pod_ty);
                            let value = self.coerce(vm, output, value, pod_ty);
                            self.emit(Stmt::Assign(place, value));
                            return self.void_nop(vm);
                        }
                    }
                }
                script_err_shader!(self.trap, "no matching shader type for self field");
                self.void_nop(vm);
            }
            _ => {
                script_err_shader!(self.trap, "no matching shader type for instance");
                self.void_nop(vm);
            }
        }
    }

    /// The global an IO entry (by name, as registered) reads as.
    pub(crate) fn io_global_expr(&mut self, vm: &ScriptVm, output: &mut ShaderOutput, name: LiveId, pod_ty: ScriptPodType) -> ExprId {
        let mut kind = None;
        for io in &output.compiled.io {
            if io.name == name {
                kind = Some(io.kind.clone());
                break;
            }
        }
        let gk = kind.as_ref().and_then(global_kind_of);
        let Some(gk) = gk else {
            script_err_shader!(self.trap, "shader io {:?} has no shader representation", name);
            return self.err_expr();
        };
        let ty = match gk {
            IrGlobalKind::Io(IrIo::Texture(t)) => output.compiled.ir.ty(IrTy::Texture(t)),
            _ => Self::ir_ty(vm, output, pod_ty),
        };
        let g = output.compiled.ir.global(gk, name, ty);
        self.expr(ExprKind::Global(g), ty)
    }

    pub(crate) fn handle_array_index(&mut self, vm: &mut ScriptVm, output: &mut ShaderOutput) {
        let (index_ty, index) = self.pop_resolved(vm, output);
        let (instance_ty, instance) = self.pop_resolved(vm, output);
        let pods = vm.bx.code.builtins.pod.clone();
        let ShaderType::Pod(pod_ty) = instance_ty else {
            script_err_shader!(self.trap, "array index requires Pod type, got {:?}", instance_ty);
            return self.void_nop(vm);
        };
        let elem = type_table_elem_type(&vm.bx.heap.pod_types[pod_ty.index as usize].ty, self.trap.pass(), &pods);
        let Some(ret_ty) = elem else {
            script_err_shader!(self.trap, "type is not indexable");
            return self.void_nop(vm);
        };
        self.check_index_type(vm, &index_ty);
        let e = self.index_expr(vm, output, instance, pod_ty, &index_ty, index, ret_ty);
        self.push(ShaderType::Pod(ret_ty), e);
    }

    pub(crate) fn handle_assign_index(&mut self, vm: &mut ScriptVm, output: &mut ShaderOutput) {
        let (value_ty, value) = self.pop_resolved(vm, output);
        let (index_ty, index) = self.pop_resolved(vm, output);
        let (instance_ty, instance) = self.pop_resolved(vm, output);
        let pods = vm.bx.code.builtins.pod.clone();
        let ShaderType::Pod(pod_ty) = instance_ty else {
            script_err_shader!(self.trap, "index assign requires Pod type");
            return self.void_nop(vm);
        };
        let elem = type_table_elem_type(&vm.bx.heap.pod_types[pod_ty.index as usize].ty, self.trap.pass(), &pods);
        let Some(ret_ty) = elem else {
            script_err_immutable!(self.trap, "index assign not supported for this type");
            return self.void_nop(vm);
        };
        self.check_index_type(vm, &index_ty);
        self.check_writable(output, instance);
        let val_ty = if matches!(value_ty, ShaderType::AbstractInt) && is_scalar_number_pod(&pods, ret_ty) {
            ret_ty
        } else {
            value_ty.make_concrete(&pods).unwrap_or(pods.pod_void)
        };
        if val_ty != ret_ty && !matches!(value_ty, ShaderType::AbstractFloat) {
            script_err_pod!(
                self.trap,
                "index assign type mismatch: expected {}, got {}",
                format_pod_type_name(&vm.bx.heap, ret_ty),
                format_pod_type_name(&vm.bx.heap, val_ty)
            );
        }
        let place = self.index_expr(vm, output, instance, pod_ty, &index_ty, index, ret_ty);
        let value = self.coerce(vm, output, value, ret_ty);
        self.emit(Stmt::Assign(place, value));
        self.void_nop(vm);
    }

    pub(crate) fn handle_assign_me(&mut self, vm: &mut ScriptVm, output: &mut ShaderOutput) {
        let (val_ty, val) = self.pop();
        let (id_ty, _) = self.pop();
        let ShaderType::Id(id) = id_ty else {
            script_err_unexpected!(self.trap, "assign_me requires Id type");
            return self.void_nop(vm);
        };
        let (val_ty, val) = self.resolve_value(vm, output, val_ty, val);
        if let Some(IrMe::Pod { args, .. }) = self.mes.last_mut() {
            let mixed = args.last().map(|l| l.name.is_none()).unwrap_or(false);
            args.push(IrPodArg { name: Some(id), ty: val_ty, e: val });
            if mixed {
                script_err_pod!(self.trap, "mixing named and ordered args");
            }
        } else {
            script_err_unexpected!(self.trap, "assign_me requires Pod on me stack");
        }
    }

    fn infer_unmarked(vm: &ScriptVm, value: ScriptValue) -> Option<(ShaderIoType, ScriptPodType)> {
        let pod_ty = match type_from_value(vm, value) {
            ShaderType::Pod(p) | ShaderType::PodType(p) => p,
            _ => return None,
        };
        let io_type = match &vm.bx.heap.pod_types[pod_ty.index as usize].ty {
            ScriptPodTy::F32 | ScriptPodTy::F16 | ScriptPodTy::U32 | ScriptPodTy::I32 => SHADER_IO_DYN_INSTANCE,
            ScriptPodTy::Vec(_) | ScriptPodTy::Mat(_) => SHADER_IO_DYN_UNIFORM,
            _ => return None,
        };
        Some((io_type, pod_ty))
    }

    /// Registers `field_id` as IO of kind `kind` (an existing entry keeps
    /// its kind) and pushes its read.
    fn push_io_field(&mut self, vm: &mut ScriptVm, output: &mut ShaderOutput, field_id: LiveId, kind: ShaderIoKind, pod_ty: ScriptPodType) {
        let mut existing = None;
        for io in &output.compiled.io {
            if io.name == field_id {
                existing = Some(io.kind.clone());
            }
        }
        let _kind = match existing {
            Some(k) if !kinds_match(&k, &kind) => k,
            _ => kind.clone(),
        };
        vm.bx.heap.pod_type_name_if_not_set(pod_ty, field_id);
        let mut exists = false;
        for io in &output.compiled.io {
            if io.name == field_id {
                exists = true;
            }
        }
        if !exists {
            output.validate_vertex_fetch_io(&vm.bx.heap, &kind, field_id, pod_ty.into());
            output.compiled.io.push(ShaderIo { kind, name: field_id, ty: pod_ty.into(), buffer_index: None, instance_lane: None });
        }
        let e = self.io_global_expr(vm, output, field_id, pod_ty);
        self.push(ShaderType::Pod(pod_ty), e);
    }

    pub(crate) fn handle_field(&mut self, vm: &mut ScriptVm, output: &mut ShaderOutput) {
        let (field_ty, field_e) = self.pop();
        let (instance_ty, instance) = self.pop_resolved(vm, output);
        let pods = vm.bx.code.builtins.pod.clone();
        let ShaderType::Id(field_id) = field_ty else {
            script_err_not_found!(self.trap, "field {:?} not found on shader type {:?}", field_ty, instance_ty);
            return self.void_nop(vm);
        };
        match instance_ty {
            ShaderType::Pod(pod_ty) | ShaderType::PodPtr(pod_ty) => {
                let Some(ret_ty) = vm.bx.heap.pod_field_type(pod_ty, field_id, &pods) else {
                    script_err_not_found!(
                        self.trap,
                        "field {:?} not found on Pod{}",
                        field_id,
                        suggest_pod_field(&vm.bx.heap, pod_ty, field_id)
                    );
                    return self.void_nop(vm);
                };
                // The view-dependent pass matrices.
                if instance != NO_EXPR {
                    if let ExprKind::Global(g) = self.f.exprs[instance as usize].kind {
                        let glob = &output.compiled.ir.globals[g as usize];
                        if glob.kind == IrGlobalKind::Io(IrIo::UniformBuffer) && glob.name == id!(draw_pass) {
                            let which = match field_id {
                                id!(camera_projection) => Some(PassMatrix::CameraProjection),
                                id!(camera_view) => Some(PassMatrix::CameraView),
                                id!(depth_projection) => Some(PassMatrix::DepthProjection),
                                id!(depth_view) => Some(PassMatrix::DepthView),
                                id!(camera_inv) => Some(PassMatrix::CameraInv),
                                _ => None,
                            };
                            if field_id == id!(time) {
                                // every backend spells this read differently: flag it here
                                output.compiled.uses_time = true;
                            }
                            if let Some(which) = which {
                                let t = Self::ir_ty(vm, output, ret_ty);
                                let e = self.expr(ExprKind::PassMatrix(which), t);
                                return self.push(ShaderType::Pod(ret_ty), e);
                            }
                        }
                    }
                }
                let logical = logical_fetch_pod_type(vm, ret_ty);
                let e = self.field_expr(vm, output, instance, pod_ty, field_id, ret_ty);
                self.push(ShaderType::Pod(logical), e);
            }
            ShaderType::Texture(tex_type) => {
                self.push(ShaderType::Texture(tex_type), instance);
                self.push(ShaderType::Id(field_id), field_e);
            }
            ShaderType::ScopeObject(obj) => self.handle_scope_object_field(vm, output, obj, field_id, field_e),
            ShaderType::ScopeUniformBuffer { obj, pod_ty } => {
                let Some(ret_ty) = vm.bx.heap.pod_field_type(pod_ty, field_id, &pods) else {
                    script_err_not_found!(
                        self.trap,
                        "field {:?} not found on ScopeUniformBuffer{}",
                        field_id,
                        suggest_pod_field(&vm.bx.heap, pod_ty, field_id)
                    );
                    return self.void_nop(vm);
                };
                let mut shader_name = None;
                for sub in &output.scope_uniform_buffers {
                    if sub.obj == obj {
                        shader_name = Some(sub.shader_name);
                    }
                }
                let shader_name = match shader_name {
                    Some(n) => n,
                    None => {
                        let (shader_name, struct_type_name) = generate_scope_uniform_buffer_names(output, obj);
                        output.scope_uniform_buffers.push(ScopeUniformBufferSource { obj, pod_ty, shader_name });
                        vm.bx.heap.pod_type_name_if_not_set(pod_ty, struct_type_name);
                        output.compiled.io.push(ShaderIo {
                            kind: ShaderIoKind::UniformBuffer,
                            name: shader_name,
                            ty: pod_ty.into(),
                            buffer_index: None, instance_lane: None,
                        });
                        shader_name
                    }
                };
                let base = self.io_global_expr(vm, output, shader_name, pod_ty);
                let e = self.field_expr(vm, output, base, pod_ty, field_id, ret_ty);
                self.push(ShaderType::Pod(ret_ty), e);
            }
            ShaderType::IoSelf(obj) => {
                // A namespaced fn's input read starts here (see ShaderFnInput).
                if let Some(input) = self.ns.as_ref().and_then(|ns| ns.input).filter(|input| input.field == field_id) {
                    let _ = input;
                    let mark = NsInputMark {
                        tex: NO_EXPR,
                        exprs: self.f.exprs.len(),
                        locals: self.f.locals.len(),
                        stmts: self.blocks.last().map_or(0, |b| b.len()),
                        blocks: self.blocks.len(),
                        fn_cost: self.fn_cost,
                        loop_cost: self.loop_frames.last().map(|f| f.body),
                    };
                    self.handle_io_self_field(vm, output, obj, field_id);
                    let tex = self.stack.exprs.last().copied().unwrap_or(NO_EXPR);
                    self.ns_input_mark = Some(NsInputMark { tex, ..mark });
                    return;
                }
                let field_id = self.self_name(field_id);
                self.handle_io_self_field(vm, output, obj, field_id)
            }
            _ => {
                script_err_not_found!(self.trap, "field {:?} not found on shader type {:?}", field_id, instance_ty);
                self.void_nop(vm);
            }
        }
    }

    fn handle_scope_object_field(&mut self, vm: &mut ScriptVm, output: &mut ShaderOutput, obj: ScriptObject, field_id: LiveId, field_e: ExprId) {
        let value = vm.bx.heap.value(obj, field_id.into(), NoTrap);
        if obj == vm.bx.heap.module(id!(shader)) && matches!(
            field_id,
            id!(row_major) | id!(column_major) | id!(col_major)
                | id!(row_major_swizzle32) | id!(column_major_swizzle32)
                | id!(matrix_a) | id!(matrix_b) | id!(matrix_accumulator)
                | id!(scale_ue8m0) | id!(scale_ue4m3)
        ) {
            if let Some(v) = value.as_number() {
                let e = self.expr(ExprKind::Lit(IrLit::U32(v as u32)), TY_U32);
                return self.push(ShaderType::Pod(vm.bx.code.builtins.pod.pod_u32), e);
            }
        }
        if !value.is_nil() && !value.is_err() && self.trap.err_is_empty() {
            if let Some(value_obj) = value.as_object() {
                if vm.bx.heap.as_shader_io(value_obj).is_some() {
                    script_err_shader!(self.trap, "shader_io not supported on scope objects");
                    return self.void_nop(vm);
                }
                if vm.bx.heap.as_fn(value_obj).is_some() {
                    self.push(ShaderType::ScopeObject(obj), NO_EXPR);
                    self.push(ShaderType::Id(field_id), field_e);
                    return;
                }
                let enum_value = vm.bx.heap.value(value_obj, id!(_repr_u32_enum_value).into(), NoTrap);
                if !enum_value.is_nil() {
                    self.trap.err_take();
                    if let Some(f) = enum_value.as_f64() {
                        let e = self.expr(ExprKind::Lit(IrLit::U32(f as u32)), TY_U32);
                        return self.push(ShaderType::Pod(vm.bx.code.builtins.pod.pod_u32), e);
                    }
                }
                self.trap.err_take();
                self.push(ShaderType::ScopeObject(value_obj), NO_EXPR);
                return;
            }
            if let Some(pod_ty) = get_scope_value_pod_type(vm, value) {
                let shader_name = self.register_scope_uniform(vm, output, obj, field_id, pod_ty);
                let e = self.scope_uniform_expr(vm, output, shader_name, pod_ty);
                return self.push(ShaderType::Pod(pod_ty), e);
            }
        }
        self.trap.err_take();
        if let Some(field_type_id) = vm.bx.heap.field_type_from_type_check(obj, field_id) {
            if let Some(pod_ty) = vm.bx.heap.type_id_to_pod_type(field_type_id, &vm.bx.code.builtins.pod) {
                let shader_name = self.register_scope_uniform(vm, output, obj, field_id, pod_ty);
                let e = self.scope_uniform_expr(vm, output, shader_name, pod_ty);
                return self.push(ShaderType::Pod(pod_ty), e);
            }
        }
        script_err_not_found!(
            self.trap,
            "field {:?} not found on ScopeObject{}",
            field_id,
            suggest_property(&vm.bx.heap, obj, field_id.into())
        );
        self.void_nop(vm);
    }

    fn handle_io_self_field(&mut self, vm: &mut ScriptVm, output: &mut ShaderOutput, obj: ScriptObject, field_id: LiveId) {
        // Unlike ordinary IO, type descriptors belong to the most-derived
        // prototype: a specialization can replace a matrix's shape.
        let direct = vm.bx.heap.value(obj, field_id.into(), NoTrap);
        if let Some(desc) = direct.as_object().filter(|o| vm.bx.heap.as_shader_io(*o) == Some(SHADER_COOPERATIVE_MATRIX)) {
            return self.push_cooperative_type(vm, output, desc);
        }
        let (value, maybe_io_type) = get_io_self_field_value(vm, obj, field_id, self.trap.pass());
        if let Some(io_type) = maybe_io_type {
            if let Some(format) = storage_texture_format(io_type) {
                if output.mode != ShaderMode::Compute {
                    output.push_error("storage textures exist only in compute kernels".into());
                    return self.void_nop(vm);
                }
                let ty = output.compiled.ir.ty(IrTy::Texture(TextureType::Texture2d));
                let g = output.compiled.ir.global(IrGlobalKind::StorageTexture(format), field_id, ty);
                let e = self.expr(ExprKind::Global(g), ty);
                return self.push(ShaderType::Texture(TextureType::Texture2d), e);
            }
            let value_obj = value.as_object().unwrap();
            let proto = vm.bx.heap.proto(value_obj);
            let ty = type_from_value(vm, proto);
            let concrete = match ty {
                ShaderType::Pod(pt) | ShaderType::PodType(pt) => Some(pt),
                _ => None,
            };
            let kind = match io_kind_for(output.mode, io_type) {
                Ok(k) => k,
                Err(e) => {
                    output.push_error(format!("shader: {}", e));
                    script_err_shader!(self.trap, "shader: {}", e);
                    return self.void_nop(vm);
                }
            };
            if matches!(kind, ShaderIoKind::StorageBuffer(_) | ShaderIoKind::Workgroup) {
                if output.mode != ShaderMode::Compute && !output.use_vulkan &&
                    !matches!(output.backend, crate::shader_backend::ShaderBackend::Metal | crate::shader_backend::ShaderBackend::Hlsl) {
                    output.push_error("storage buffers in draw shaders need Metal, Vulkan or D3D11".into());
                    return self.void_nop(vm);
                }
                let Some(elem) = concrete else {
                    script_err_shader!(self.trap, "kernel array `{}` needs an element type (f32, u32, vec4f ...)", field_id);
                    return self.void_nop(vm);
                };
                let elem_inline = ScriptPodTypeInline { self_ref: elem, data: vm.bx.heap.pod_types[elem.index as usize].clone() };
                let align_of = elem_inline.data.ty.align_of();
                let arr = if matches!(kind, ShaderIoKind::Workgroup) {
                    let len = vm.bx.heap.value(value_obj, id!(len).into(), NoTrap).as_number().unwrap_or(0.0);
                    if len < 1.0 || len.fract() != 0.0 {
                        script_err_shader!(self.trap, "workgroup array `{}` needs a whole length", field_id);
                        return self.void_nop(vm);
                    }
                    let len = len as usize;
                    let Some(array) = crate::pod_heap::fixed_array_type(elem_inline, len) else {
                        script_err_shader!(self.trap, "workgroup array `{}` has an invalid layout", field_id);
                        return self.void_nop(vm);
                    };
                    vm.bx.heap.new_pod_array_type(array, NIL)
                } else {
                    vm.bx.heap.new_pod_array_type(ScriptPodTy::VariableArray { align_of, ty: Box::new(elem_inline) }, NIL)
                };
                return self.push_io_field(vm, output, field_id, kind, arr);
            }
            if let ShaderIoKind::Texture(tex_type) = kind {
                let mut exists = false;
                for io in &output.compiled.io {
                    if io.name == field_id {
                        exists = true;
                    }
                }
                if !exists {
                    output.compiled.io.push(ShaderIo { kind: kind.clone(), name: field_id, ty: ScriptPodType::VOID.into(), buffer_index: None, instance_lane: None });
                }
                let e = self.texture_expr(output, field_id, tex_type);
                return self.push(ShaderType::Texture(tex_type), e);
            }
            if let Some(pod_ty) = concrete {
                return self.push_io_field(vm, output, field_id, kind, pod_ty);
            }
        }
        if output.mode == ShaderMode::Compute {
            // A kernel's plain number fields are compile-time constants (a
            // variant overrides them: `Gemv{rows_per_group: 4}`).
            let pods = vm.bx.code.builtins.pod.clone();
            if let Some(v) = value.as_u32() {
                let e = self.expr(ExprKind::Lit(IrLit::U32(v)), TY_U32);
                return self.push(ShaderType::Pod(pods.pod_u32), e);
            }
            if let Some(v) = value.as_i32() {
                let e = self.expr(ExprKind::Lit(IrLit::I32(v)), TY_I32);
                return self.push(ShaderType::Pod(pods.pod_i32), e);
            }
            if let Some(v) = value.as_f32() {
                let e = self.expr(ExprKind::Lit(IrLit::F32(v)), TY_F32);
                return self.push(ShaderType::Pod(pods.pod_f32), e);
            }
            if let Some(v) = value.as_u40() {
                let e = self.expr(ExprKind::Lit(IrLit::AbstractInt(v as i64)), TY_AINT);
                return self.push(ShaderType::AbstractInt, e);
            }
            if let Some(v) = value.as_f64() {
                let (ty, e) = if v.fract() == 0.0 && v.abs() < 9.0e15 {
                    (ShaderType::AbstractInt, self.expr(ExprKind::Lit(IrLit::AbstractInt(v as i64)), TY_AINT))
                } else {
                    (ShaderType::AbstractFloat, self.expr(ExprKind::Lit(IrLit::AbstractFloat(v)), TY_AFLOAT))
                };
                return self.push(ty, e);
            }
            if let Some(b) = value.as_bool() {
                let e = self.expr(ExprKind::Lit(IrLit::Bool(b)), TY_BOOL);
                return self.push(ShaderType::Pod(vm.bx.code.builtins.pod.pod_bool), e);
            }
            // A scalar pod field (`mask: 0xffff_ffff_ffff_ffffu64`) keeps
            // its type and every bit.
            if let Some((pod_ty, lit, ty)) = scalar_pod_lit(vm, value) {
                let e = self.expr(ExprKind::Lit(lit), ty);
                return self.push(ShaderType::Pod(pod_ty), e);
            }
        }
        if let Some((io_type, pod_ty)) = Self::infer_unmarked(vm, value) {
            let kind = match io_kind_for(output.mode, io_type) {
                Ok(k) => k,
                Err(e) => {
                    output.push_error(format!("shader: {}", e));
                    return self.void_nop(vm);
                }
            };
            return self.push_io_field(vm, output, field_id, kind, pod_ty);
        }
        self.trap.err_take();
        let mut rust_ty = None;
        for io in &output.compiled.io {
            if io.name == field_id && matches!(io.kind, ShaderIoKind::RustInstance) {
                rust_ty = Some(io.ty);
            }
        }
        if let Some(pod_ty) = rust_ty {
            let e = self.io_global_expr(vm, output, field_id, pod_ty.into());
            return self.push(ShaderType::Pod(pod_ty.into()), e);
        }
        script_err_shader!(
            self.trap,
            "shader field `{}` needs explicit IO marker (uniform/instance/varying) or implicit scalar/vec/mat type",
            field_id
        );
        self.void_nop(vm);
    }

    pub(crate) fn handle_let_dyn(&mut self, vm: &mut ScriptVm, output: &mut ShaderOutput, opargs: crate::opcode::OpcodeArgs, is_var: bool) {
        if opargs.is_nil() {
            script_err_not_allowed!(self.trap, "shader let requires initializer");
            self.pop();
            return;
        }
        let (ty_value, value) = self.pop_resolved(vm, output);
        let (ty_id, _) = self.pop();
        let ShaderType::Id(id) = ty_id else {
            script_err_unexpected!(self.trap, "let requires Id");
            return;
        };
        if let ShaderType::CooperativeMatrix(ty) = ty_value {
            let local = self.f.local(id, 0, ty, is_var, LocalKind::User);
            self.scope.define(id, IrVar::CooperativeMatrix(local, ty, is_var));
            self.emit(Stmt::Local(local, value));
            return;
        }
        let Some(ty) = ty_value.make_concrete(&vm.bx.code.builtins.pod) else {
            script_err_shader!(self.trap, "cannot determine shader type for let");
            return;
        };
        let value = self.coerce(vm, output, value, ty);
        let ir_ty = Self::ir_ty(vm, output, ty);
        let local = self.f.local(id, 0, ir_ty, is_var, LocalKind::User);
        self.scope.define(id, IrVar::Local(local, ty, is_var));
        self.emit(Stmt::Local(local, value));
    }
}

fn output_err_readonly(c: &mut IrFnCompiler, name: LiveId) {
    script_err_immutable!(c.trap, "kernel buffer `{}` is read-only (declare it with shader.buffer_rw to write it)", name);
}

fn logical_fetch_pod_type(vm: &ScriptVm, pod_ty: ScriptPodType) -> ScriptPodType {
    match vm.bx.heap.pod_type_ref(pod_ty).ty {
        ScriptPodTy::Packed(packed) if packed.is_vec4() => vm.bx.code.builtins.pod.pod_vec4f,
        ScriptPodTy::Packed(_) => vm.bx.code.builtins.pod.pod_vec2f,
        _ => pod_ty,
    }
}

// ---- io and value typing (shared with the reflection) ----

pub(crate) fn type_from_value(vm: &ScriptVm, value: ScriptValue) -> ShaderType {
    if let Some(pod_ty) = vm.bx.code.builtins.pod.value_to_exact_type(value) {
        return ShaderType::Pod(pod_ty);
    }
    // Check if it's a color - colors map to vec4f
    if value.is_color() {
        return ShaderType::Pod(vm.bx.code.builtins.pod.pod_vec4f);
    }
    // Check if it's a repr(u32) enum variant - these have _repr_u32_enum_value set
    if let Some(obj) = value.as_object() {
        let enum_val = vm
            .bx
            .heap
            .value(obj, id!(_repr_u32_enum_value).into(), NoTrap);
        if enum_val.is_f64() {
            // repr(u32) enum variants map to u32 in shaders (matches enum constant emission)
            return ShaderType::Pod(vm.bx.code.builtins.pod.pod_u32);
        }
    }
    if let Some(pod_ty) = vm.bx.heap.pod_type(value) {
        return ShaderType::PodType(pod_ty);
    }
    if let Some(pod) = value.as_pod() {
        let pod = &vm.bx.heap.pods[pod];
        return ShaderType::Pod(pod.ty);
    }
    if let Some(pod_ty) = value.as_pod_type() {
        return ShaderType::Pod(pod_ty);
    }
    ShaderType::None
}

/// Find the highest (most ancestral) shader IO definition for a field in the prototype chain.
/// This ensures that if a parent defines `x: shader.uniform(vec4f)` and a child overrides
/// with `x: #ffff`, we still use the uniform type from the parent.
/// Returns (value_object, shader_io_type) if found, or None if no shader IO marker exists.
pub(crate) fn find_highest_shader_io(
    vm: &ScriptVm,
    io_self: ScriptObject,
    field_id: LiveId,
    _trap: ScriptTrap,
) -> Option<(ScriptObject, ShaderIoType)> {
    let mut result: Option<(ScriptObject, ShaderIoType)> = None;
    let mut current: Option<ScriptObject> = Some(io_self);

    // Walk up the prototype chain
    while let Some(obj) = current {
        // Check if this object has the field directly (not inherited)
        let own = vm.bx.heap.obj_get(OBJ_GET_MAP_OWN, obj, field_id.into(), NoTrap);
        if own.found {
            if let Some(value_obj) = own.value.as_object() {
                if let Some(io_type) = vm.bx.heap.as_shader_io(value_obj) {
                    // Found a shader IO marker - keep track of it (will be overwritten by higher ones)
                    result = Some((value_obj, io_type));
                }
            }
        }

        // Move to parent prototype
        current = vm.bx.heap.proto(obj).as_object();
    }

    result
}

/// Get the value for a field, preferring inherited shader IO markers over local values.
/// If a shader IO marker exists higher in the prototype chain, returns that.
/// Otherwise returns the normal (lowest/most derived) value.
pub(crate) fn get_io_self_field_value(
    vm: &ScriptVm,
    io_self: ScriptObject,
    field_id: LiveId,
    trap: ScriptTrap,
) -> (ScriptValue, Option<ShaderIoType>) {
    // First, try to find the highest shader IO definition
    if let Some((io_obj, io_type)) = find_highest_shader_io(vm, io_self, field_id, trap) {
        return (io_obj.into(), Some(io_type));
    }

    // No shader IO marker found - get the normal value (for RustInstance
    // fields). A miss is expected (the caller falls back to the instance
    // fields), so it is looked up without the trap: its error, with a
    // "did you mean" scan of the object, was built only to be cleared.
    let value = vm.bx.heap.value(io_self, field_id.into(), NoTrap);
    (value, None)
}

/// How many elements an indexable shader type has: a fixed array's length,
/// a vector's lanes, a matrix's columns (`MatCxR`, indexed by its first
/// dimension in every backend). `None` for an unsized array, which has no
/// length the emitter could clamp against.
pub(crate) fn shader_index_len(ty: &ScriptPodTy) -> Option<usize> {
    use crate::pod::{ScriptPodMat as M, ScriptPodVec as V};
    match ty {
        ScriptPodTy::FixedArray { len, .. } => Some(*len),
        ScriptPodTy::Vec(v) => Some(match v {
            V::Vec2f | V::Vec2h | V::Vec2u | V::Vec2i | V::Vec2b => 2,
            V::Vec3f | V::Vec3h | V::Vec3u | V::Vec3i | V::Vec3b => 3,
            V::Vec4f | V::Vec4h | V::Vec4u | V::Vec4i | V::Vec4b => 4,
        }),
        ScriptPodTy::Mat(m) => Some(match m {
            M::Mat2x2f | M::Mat2x3f | M::Mat2x4f => 2,
            M::Mat3x2f | M::Mat3x3f | M::Mat3x4f => 3,
            M::Mat4x2f | M::Mat4x3f | M::Mat4x4f => 4,
        }),
        _ => None,
    }
}
