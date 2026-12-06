//! Subgroup matrix types and operations, available only in compute kernels.
//! `shader.coopmat(component, rows, cols, usage)` describes a type. Components
//! are f16/f32/i32/u32 or shader.i8/shader.u8; usage is shader.matrix_a,
//! shader.matrix_b or shader.matrix_accumulator. These are opaque locals.
//! All participating subgroup lanes must execute each matrix operation with
//! the same pointer, stride and layout. Load/store strides count elements of
//! the pointed-to array (including packed u32/vec4u elements), not bytes.
//! `coopmat_fill(Type, scalar)` constructs a local. Load takes
//! `(Type, array[offset], stride, layout)`; store takes the same arguments
//! with a matrix value in place of Type. `coopmat_mul_add(a, b, c)` returns
//! the accumulator, `coopmat_scale(matrix, scalar)` scales its components,
//! and `coopmat_convert(Type, matrix)` changes their scalar type.
use crate::shader::{ShaderMode, ShaderType};
use crate::shader_ir::*;
use crate::shader_lower::IrFnCompiler;
use crate::shader_output::ShaderOutput;
use crate::*;
use makepad_live_id::*;

impl IrFnCompiler {
    pub(crate) fn push_cooperative_type(&mut self, vm: &ScriptVm, output: &mut ShaderOutput, desc: ScriptObject) {
        let result = (|| {
            if output.mode != ShaderMode::Compute {
                return Err("cooperative matrices exist only in compute kernels");
            }
            let component = vm.bx.heap.proto(desc);
            let p = &vm.bx.code.builtins.pod;
            let scalar = match component.as_pod_type().or_else(|| vm.bx.heap.pod_type(component)) {
                Some(t) if t == p.pod_f16 => CooperativeScalar::F16,
                Some(t) if t == p.pod_bf16 => CooperativeScalar::BF16,
                Some(t) if t == p.pod_i8 => CooperativeScalar::I8,
                Some(t) if t == p.pod_u8 => CooperativeScalar::U8,
                Some(t) if t == p.pod_f32 => CooperativeScalar::F32,
                Some(t) if t == p.pod_i32 => CooperativeScalar::I32,
                Some(t) if t == p.pod_u32 => CooperativeScalar::U32,
                _ => match component.as_number() {
                    Some(0.0) => CooperativeScalar::I8,
                    Some(1.0) => CooperativeScalar::U8,
                    Some(2.0) => CooperativeScalar::BF16,
                    Some(3.0) => CooperativeScalar::TF32,
                    Some(4.0) => CooperativeScalar::F8E4M3,
                    Some(5.0) => CooperativeScalar::F8E5M2,
                    Some(6.0) => CooperativeScalar::F4E2M1,
                    _ => return Err("unknown cooperative matrix component"),
                },
            };
            let number = |name| vm.bx.heap.value(desc, name, NoTrap).as_number();
            let dim = |name| match number(name) {
                Some(n) if n >= 1.0 && n <= u32::MAX as f64 && n.fract() == 0.0 => Ok(n as u32),
                _ => Err("matrix dimensions must be positive constant u32 values"),
            };
            let usage = match number(id!(usage).into()) {
                Some(0.0) => CooperativeUse::A,
                Some(1.0) => CooperativeUse::B,
                Some(2.0) => CooperativeUse::Accumulator,
                _ => return Err("matrix use must be matrix_a, matrix_b or matrix_accumulator"),
            };
            Ok(CooperativeMatrix { scalar, rows: dim(id!(rows).into())?, cols: dim(id!(cols).into())?, usage })
        })();
        match result {
            Ok(matrix) => {
                let ty = output.compiled.ir.ty(IrTy::CooperativeMatrix(matrix));
                self.push(ShaderType::CooperativeMatrixType(ty), NO_EXPR);
            }
            Err(message) => {
                output.push_error(message.into());
                script_err_shader!(self.trap, "{}", message);
                self.push(ShaderType::Error(NIL), NO_EXPR);
            }
        }
    }

    pub(crate) fn lower_cooperative_call(&mut self, vm: &ScriptVm, output: &mut ShaderOutput, name: LiveId, args: &[(ShaderType, ExprId)]) -> Result<(ShaderType, ExprId), String> {
        if output.mode != ShaderMode::Compute {
            return Err("cooperative matrices exist only in compute kernels".into());
        }
        let count = match name {
            id!(coopmat_load) | id!(coopmat_store) => 4,
            id!(coopmat_mul_add) | id!(coopmat_set) => 3,
            id!(coopmat_len) | id!(coopmat_row_sum) => 1,
            id!(coopmat_mul_add_scaled) => 6,
            _ => 2,
        };
        if args.len() != count { return Err(format!("expected {count} arguments")); }
        let type_arg = matches!(name, id!(coopmat_fill) | id!(coopmat_load) | id!(coopmat_convert)
            | id!(coopmat_len) | id!(coopmat_row_of) | id!(coopmat_col_of) | id!(coopmat_repack_c_to_a));
        let ty = match args[0].0 {
            ShaderType::CooperativeMatrixType(t) if type_arg => t,
            ShaderType::CooperativeMatrix(t) if !type_arg => t,
            _ => return Err(if type_arg { "first argument must be a shader.coopmat type" } else { "first argument must be a cooperative matrix" }.into()),
        };
        let IrTy::CooperativeMatrix(matrix) = *output.compiled.ir.get(ty) else { unreachable!() };
        let matrix_arg = |i: usize| -> Result<CooperativeMatrix, String> {
            if let ShaderType::CooperativeMatrix(t) = args[i].0 {
                if let IrTy::CooperativeMatrix(m) = *output.compiled.ir.get(t) { return Ok(m); }
            }
            Err(format!("argument {} must be a cooperative matrix", i + 1))
        };
        let mut result_ty = ty;
        let kind = match name {
            id!(coopmat_mul_add) | id!(coopmat_mul_add_scaled) => {
                let b = matrix_arg(1)?;
                let c = matrix_arg(2)?;
                if matrix.usage != CooperativeUse::A || b.usage != CooperativeUse::B || c.usage != CooperativeUse::Accumulator
                    || matrix.cols != b.rows || matrix.rows != c.rows || b.cols != c.cols
                    || matrix.scalar.is_float() != b.scalar.is_float() || matrix.scalar.is_float() != c.scalar.is_float() {
                    return Err("mul_add requires compatible A[M,K], B[K,N], accumulator[M,N] matrices".into());
                }
                result_ty = self.f.exprs[args[2].1 as usize].ty;
                if name == id!(coopmat_mul_add_scaled) {
                    if matrix.scalar != CooperativeScalar::F4E2M1 || b.scalar != matrix.scalar
                        || c.scalar != CooperativeScalar::F32 || matrix.rows != 16 || matrix.cols != 64
                        || !matches!(b.cols, 8 | 16) {
                        return Err("scaled MMA requires f4e2m1 A[16,64], B[64,8|16], and f32 C".into());
                    }
                    for &(_, arg) in &args[3..5] {
                        self.concretize(arg, IrScalar::U32);
                        if arg == NO_EXPR || self.f.ty_of(arg) != TY_U32 { return Err("block scales and format must be u32".into()) }
                    }
                    let format = args[5].1;
                    self.concretize(format, IrScalar::U32);
                    let fmt = match self.lit_of(format) {
                        Some(IrLit::I32(x @ (0 | 1))) => x as u32,
                        Some(IrLit::U32(x @ (0 | 1))) => x,
                        _ => return Err("block scale format must be constant scale_ue8m0 or scale_ue4m3".into()),
                    };
                    let mut operands: Vec<_> = args[..5].iter().map(|a| a.1).collect();
                    operands.push(self.expr(ExprKind::Lit(IrLit::U32(fmt)), TY_U32));
                    ExprKind::Builtin(Builtin::CooperativeMulAddScaled, operands)
                } else {
                    ExprKind::Builtin(Builtin::CooperativeMulAdd, args.iter().map(|a| a.1).collect())
                }
            }
            id!(coopmat_len) | id!(coopmat_get) | id!(coopmat_set) | id!(coopmat_row_of) | id!(coopmat_col_of) => {
                if matrix.usage != CooperativeUse::Accumulator || (matrix.rows != 8 && matrix.rows % 16 != 0) || matrix.cols % 8 != 0 {
                    return Err("lane operations require an accumulator with 8 rows or a multiple of 16 rows and a multiple of 8 columns".into());
                }
                let mut operands = vec![if type_arg { self.expr(ExprKind::Nop, ty) } else { args[0].1 }];
                if args.len() > 1 {
                    let idx = args[1].1;
                    self.concretize(idx, IrScalar::U32);
                    if idx == NO_EXPR || !matches!(self.f.ty_of(idx), TY_I32 | TY_U32) {
                        return Err("matrix element index must be i32 or u32".into());
                    }
                    operands.push(if self.f.ty_of(idx) == TY_U32 { idx } else { self.expr(ExprKind::Convert(idx), TY_U32) });
                }
                result_ty = TY_U32;
                if !type_arg {
                    let scalar = match matrix.scalar {
                        CooperativeScalar::F32 | CooperativeScalar::BF16 | CooperativeScalar::F16 |
                        CooperativeScalar::I32 | CooperativeScalar::U32 => matrix.scalar.ir_scalar().unwrap(),
                        _ => return Err("unsupported accumulator element type".into()),
                    };
                    result_ty = scalar.ty_id();
                    if name == id!(coopmat_set) {
                        let val = args[2].1;
                        if val == NO_EXPR { return Err("set requires a numeric scalar".into()) }
                        self.concretize(val, scalar);
                        let vt = self.f.ty_of(val);
                        if !matches!(output.compiled.ir.get(vt), IrTy::Scalar(s) if *s != IrScalar::Bool) {
                            return Err("set requires a numeric scalar".into());
                        }
                        operands.push(if vt == result_ty { val } else { self.expr(ExprKind::Convert(val), result_ty) });
                        result_ty = ty;
                    }
                }
                ExprKind::Builtin(Builtin::from_name(name).unwrap(), operands)
            }
            id!(coopmat_row_sum) | id!(coopmat_row_max) | id!(coopmat_row_scale) => {
                let half_scale = name == id!(coopmat_row_scale) && matrix.scalar == CooperativeScalar::F16;
                if (!half_scale && matrix.scalar != CooperativeScalar::F32) || matrix.usage != CooperativeUse::Accumulator
                    || matrix.rows != 16 || matrix.cols % 8 != 0 {
                    return Err("row operations require an f32 accumulator of shape [16,8*k] (row_scale also accepts f16)".into());
                }
                let pair = output.compiled.ir.vec_ty(2, IrScalar::F32);
                if args.len() == 2 && (args[1].1 == NO_EXPR || self.f.ty_of(args[1].1) != pair) {
                    return Err("row operation requires a vec2f".into());
                }
                if name != id!(coopmat_row_scale) { result_ty = pair; }
                ExprKind::Builtin(Builtin::from_name(name).unwrap(), args.iter().map(|a| a.1).collect())
            }
            id!(coopmat_repack_c_to_a) => {
                let src = matrix_arg(1)?;
                if src.usage != CooperativeUse::Accumulator || matrix.usage != CooperativeUse::A
                    || (src.rows, src.cols) != (16, 16) || (matrix.rows, matrix.cols) != (16, 16)
                    || !matches!(src.scalar, CooperativeScalar::F32 | CooperativeScalar::F16)
                    || !matches!(matrix.scalar, CooperativeScalar::F16 | CooperativeScalar::BF16) {
                    return Err("repack requires a 16x16 f32/f16 accumulator and f16/bf16 A".into());
                }
                ExprKind::Builtin(Builtin::CooperativeRepackCToA, vec![args[1].1])
            }
            id!(coopmat_convert) => {
                let src = matrix_arg(1)?;
                if src.rows != matrix.rows || src.cols != matrix.cols || src.usage != matrix.usage {
                    return Err("convert preserves matrix dimensions and use".into());
                }
                ExprKind::Convert(args[1].1)
            }
            id!(coopmat_load) | id!(coopmat_store) => {
                let place = args[1].1;
                if place == NO_EXPR { return Err("memory operand must be a buffer or workgroup element".into()); }
                let ExprKind::Index(base, _) = self.f.exprs[place as usize].kind else {
                    return Err("memory operand must be a buffer or workgroup element".into());
                };
                let ExprKind::Global(g) = self.f.exprs[base as usize].kind else {
                    return Err("matrix memory must be a device buffer or workgroup array".into());
                };
                let storage = output.compiled.ir.globals[g as usize].kind;
                if !matches!(storage, IrGlobalKind::Io(IrIo::Storage(_) | IrIo::Workgroup)) {
                    return Err("matrix memory must be a device buffer or workgroup array".into());
                }
                if name == id!(coopmat_store) && storage == IrGlobalKind::Io(IrIo::Storage(false)) {
                    return Err("cannot store into a read-only buffer".into());
                }
                if !matches!(output.compiled.ir.get(self.f.exprs[place as usize].ty), IrTy::Scalar(s) | IrTy::Vec(_, s) if *s != IrScalar::Bool) {
                    return Err("matrix memory elements must be numeric scalars or vectors".into());
                }
                for i in 2..4 {
                    let e = args[i].1;
                    if e == NO_EXPR { return Err("stride and layout must be integers".into()); }
                    self.concretize(e, IrScalar::U32);
                    if !matches!(self.f.exprs[e as usize].ty, TY_U32 | TY_I32) { return Err("stride and layout must be integers".into()); }
                }
                let ok_layout = match self.f.exprs[args[3].1 as usize].kind {
                    ExprKind::Lit(IrLit::U32(v)) => v <= 1 || (name == id!(coopmat_load) && v <= 3),
                    ExprKind::Lit(IrLit::I32(v)) => (0..=1).contains(&v) || (name == id!(coopmat_load) && (2..=3).contains(&v)),
                    _ => false,
                };
                if !ok_layout {
                    return Err("layout must be constant row_major/column_major (or *_swizzle32 on coopmat_load)".into());
                }
                if name == id!(coopmat_load) {
                    ExprKind::Builtin(Builtin::CooperativeLoad, vec![place, args[2].1, args[3].1])
                } else {
                    result_ty = TY_VOID;
                    ExprKind::Builtin(Builtin::CooperativeStore, vec![place, args[0].1, args[2].1, args[3].1])
                }
            }
            _ => {
                let e = args[1].1;
                if e == NO_EXPR { return Err("fill/scale requires a numeric scalar".into()); }
                self.concretize(e, if matrix.scalar.is_float() { IrScalar::F32 } else { IrScalar::I32 });
                if !matches!(output.compiled.ir.get(self.f.exprs[e as usize].ty), IrTy::Scalar(s) if *s != IrScalar::Bool) {
                    return Err("fill/scale requires a numeric scalar".into());
                }
                if name == id!(coopmat_fill) { ExprKind::Construct(vec![e]) }
                else { ExprKind::Builtin(Builtin::CooperativeScale, vec![args[0].1, e]) }
            }
        };
        let e = self.expr(kind, result_ty);
        let p = &vm.bx.code.builtins.pod;
        let result = match output.compiled.ir.get(result_ty) {
            IrTy::CooperativeMatrix(_) => ShaderType::CooperativeMatrix(result_ty),
            IrTy::Vec(2, IrScalar::F32) => ShaderType::Pod(p.pod_vec2f),
            _ => ShaderType::Pod(match result_ty {
                TY_VOID => p.pod_void, TY_F32 => p.pod_f32, TY_F16 => p.pod_f16,
                TY_BF16 => p.pod_bf16, TY_I32 => p.pod_i32, TY_U32 => p.pod_u32,
                _ => return Err("invalid cooperative builtin result".into()),
            }),
        };
        Ok((result, e))
    }
}
