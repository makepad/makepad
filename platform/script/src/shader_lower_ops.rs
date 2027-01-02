//! Lowering of arithmetic, comparison and logic operators. Literal
//! operands are folded or given their partner's type here, so the IR never
//! carries an abstract number past its use.

use crate::opcode::*;
use crate::shader::ShaderType;
use crate::shader_ir::*;
use crate::shader_lower::*;
use crate::shader_output::*;
use crate::shader_tables::*;
use crate::suggest::*;
use crate::value::*;
use crate::vm::*;
use crate::*;

fn is_uint_pod(b: &crate::mod_pod::ScriptPodBuiltins, t: ScriptPodType) -> bool {
    t == b.pod_u32 || t == b.pod_vec2u || t == b.pod_vec3u || t == b.pod_vec4u
}

pub(crate) fn is_float_pod(b: &crate::mod_pod::ScriptPodBuiltins, t: ScriptPodType) -> bool {
    t == b.pod_f32
        || t == b.pod_f16
        || t == b.pod_bf16
        || t == b.pod_vec2f
        || t == b.pod_vec3f
        || t == b.pod_vec4f
        || t == b.pod_vec2h
        || t == b.pod_vec3h
        || t == b.pod_vec4h
}

/// The type an abstract int literal takes next to `other` (the text
/// compiler's `unsigned_literal` + `int_literal_type`: a uint partner makes
/// it a uint, a float partner a float).
pub(crate) fn literal_adapt(lit: &ShaderType, other: &ShaderType, b: &crate::mod_pod::ScriptPodBuiltins) -> ShaderType {
    if !matches!(lit, ShaderType::AbstractInt) {
        return lit.clone();
    }
    match other {
        ShaderType::Pod(t) if is_uint_pod(b, *t) => ShaderType::Pod(b.pod_u32),
        ShaderType::Pod(t) if is_float_pod(b, *t) => ShaderType::AbstractFloat,
        ShaderType::AbstractFloat => ShaderType::AbstractFloat,
        _ => lit.clone(),
    }
}

impl IrFnCompiler {
    /// A lifted literal (a table-constant read) meeting a half or integer
    /// operand is cast to that operand's element type, as the folded
    /// literal would have adapted.
    pub(crate) fn adapt_lifted(&mut self, vm: &ScriptVm, output: &mut ShaderOutput, ty: ShaderType, e: ExprId, other: &ShaderType) -> (ShaderType, ExprId) {
        if output.table_consts.is_empty() || e == NO_EXPR {
            return (ty, e);
        }
        let ExprKind::Global(g) = self.f.exprs[e as usize].kind else {
            return (ty, e);
        };
        let name = output.compiled.ir.globals[g as usize].name;
        let mut lifted = false;
        for tc in &output.table_consts {
            if tc.shader_name == name {
                lifted = true;
            }
        }
        if !lifted {
            return (ty, e);
        }
        let p = &vm.bx.code.builtins.pod;
        let ShaderType::Pod(o) = other else {
            return (ty, e);
        };
        let o = *o;
        let colour = ty == ShaderType::Pod(p.pod_vec4f);
        let target = if o == p.pod_f16 || o == p.pod_vec2h || o == p.pod_vec3h {
            (!colour).then_some(p.pod_f16)
        } else if o == p.pod_vec4h {
            Some(if colour { p.pod_vec4h } else { p.pod_f16 })
        } else if o == p.pod_i32 || o == p.pod_vec2i || o == p.pod_vec3i || o == p.pod_vec4i {
            (!colour).then_some(p.pod_i32)
        } else if o == p.pod_u32 || o == p.pod_vec2u || o == p.pod_vec3u || o == p.pod_vec4u {
            (!colour).then_some(p.pod_u32)
        } else {
            None
        };
        match target {
            Some(pod) => {
                let t = Self::ir_ty(vm, output, pod);
                let c = self.expr(ExprKind::Convert(e), t);
                (ShaderType::Pod(pod), c)
            }
            None => (ty, e),
        }
    }

    pub(crate) fn lit_of(&self, e: ExprId) -> Option<IrLit> {
        if e == NO_EXPR {
            return None;
        }
        match self.f.exprs[e as usize].kind {
            ExprKind::Lit(l) => Some(l),
            _ => None,
        }
    }

    /// Folds an operator over two abstract literals. Float constants fold
    /// in f32, as the GPU computes the f32 expression the shader means (the
    /// text backends left `1.0 / 2.2` to the shader compiler, which folds it
    /// in f32).
    fn fold(&mut self, op: BinOp, a: IrLit, b: IrLit) -> Option<(ShaderType, ExprId)> {
        match (a, b) {
            (IrLit::AbstractInt(x), IrLit::AbstractInt(y)) => {
                let v = match op {
                    BinOp::Add => x.wrapping_add(y),
                    BinOp::Sub => x.wrapping_sub(y),
                    BinOp::Mul => x.wrapping_mul(y),
                    BinOp::Div => {
                        if y == 0 {
                            script_err_shader!(self.trap, "integer division by zero in a constant");
                            0
                        } else {
                            x / y
                        }
                    }
                    BinOp::Rem => {
                        if y == 0 {
                            script_err_shader!(self.trap, "integer division by zero in a constant");
                            0
                        } else {
                            x % y
                        }
                    }
                    BinOp::Shl | BinOp::Shr if !(0..=63).contains(&y) => {
                        let err = script_err_shader!(self.trap, "shift count {y} is outside 0..=63");
                        return Some((ShaderType::Error(err), self.err_expr()));
                    }
                    BinOp::Shl => x << y,
                    BinOp::Shr => x >> y,
                    BinOp::BitAnd => x & y,
                    BinOp::BitOr => x | y,
                    BinOp::BitXor => x ^ y,
                    _ => {
                        let c = match op {
                            BinOp::Eq => x == y,
                            BinOp::Ne => x != y,
                            BinOp::Lt => x < y,
                            BinOp::Le => x <= y,
                            BinOp::Gt => x > y,
                            BinOp::Ge => x >= y,
                            _ => return None,
                        };
                        let e = self.expr(ExprKind::Lit(IrLit::Bool(c)), TY_BOOL);
                        return Some((ShaderType::None, e));
                    }
                };
                let e = self.expr(ExprKind::Lit(IrLit::AbstractInt(v)), TY_AINT);
                Some((ShaderType::AbstractInt, e))
            }
            (IrLit::AbstractInt(_) | IrLit::AbstractFloat(_), IrLit::AbstractInt(_) | IrLit::AbstractFloat(_)) => {
                let x = match a {
                    IrLit::AbstractInt(i) => i as f64,
                    IrLit::AbstractFloat(f) => f,
                    _ => 0.0,
                };
                let y = match b {
                    IrLit::AbstractInt(i) => i as f64,
                    IrLit::AbstractFloat(f) => f,
                    _ => 0.0,
                };
                let arith = |x: f64, y: f64| -> Option<f64> {
                    let (x, y) = (x as f32, y as f32);
                    Some(match op {
                        BinOp::Add => x + y,
                        BinOp::Sub => x - y,
                        BinOp::Mul => x * y,
                        BinOp::Div => x / y,
                        BinOp::Rem => x % y,
                        _ => return None,
                    } as f64)
                };
                let v = match op {
                    BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => arith(x, y)?,
                    BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                        let c = match op {
                            BinOp::Eq => x == y,
                            BinOp::Ne => x != y,
                            BinOp::Lt => x < y,
                            BinOp::Le => x <= y,
                            BinOp::Gt => x > y,
                            _ => x >= y,
                        };
                        let e = self.expr(ExprKind::Lit(IrLit::Bool(c)), TY_BOOL);
                        return Some((ShaderType::None, e));
                    }
                    _ => return None,
                };
                let e = self.expr(ExprKind::Lit(IrLit::AbstractFloat(v)), TY_AFLOAT);
                Some((ShaderType::AbstractFloat, e))
            }
            _ => None,
        }
    }

    /// Check the RHS before settling an abstract count narrows it to u32.
    fn check_shift_count(&self, op: BinOp, lhs: ExprId, rhs: ExprId) {
        if !matches!(op, BinOp::Shl | BinOp::Shr) {
            return;
        }
        let count = match self.lit_of(rhs) {
            Some(IrLit::AbstractInt(v)) => v,
            Some(IrLit::I32(v)) => i64::from(v),
            Some(IrLit::U32(v)) => i64::from(v),
            Some(IrLit::I8(v)) => i64::from(v),
            Some(IrLit::U8(v)) => i64::from(v),
            Some(IrLit::I16(v)) => i64::from(v),
            Some(IrLit::U16(v)) => i64::from(v),
            Some(IrLit::I64(v)) => v,
            Some(IrLit::U64(v)) => i64::try_from(v).unwrap_or(i64::MAX),
            Some(IrLit::AbstractFloat(v)) => v as i64,
            _ => return,
        };
        // The count stays below the left operand's width.
        let max = match (lhs != NO_EXPR).then(|| self.f.ty_of(lhs)) {
            Some(TY_I8 | TY_U8) => 7,
            Some(TY_I16 | TY_U16) => 15,
            Some(TY_I64 | TY_U64) => 63,
            _ => 31,
        };
        if !(0..=max).contains(&count) {
            script_err_shader!(self.trap, "shift count {count} is outside 0..={max}");
        }
    }

    /// Gives an abstract operand its partner's scalar.
    fn settle_operand(&mut self, vm: &ScriptVm, output: &mut ShaderOutput, e: ExprId, other: &ShaderType, op: BinOp) {
        let et = if e == NO_EXPR { TY_VOID } else { self.f.exprs[e as usize].ty };
        if et != TY_AINT && et != TY_AFLOAT {
            return;
        }
        if matches!(op, BinOp::Shl | BinOp::Shr) {
            self.concretize(e, IrScalar::U32);
            return;
        }
        if let ShaderType::Pod(t) = other {
            let it = Self::ir_ty(vm, output, *t);
            if let Some(s) = output.compiled.ir.scalar_of(it) {
                self.concretize(e, s);
                return;
            }
        }
        self.concretize_default(e);
    }

    pub(crate) fn handle_not(&mut self, vm: &mut ScriptVm, output: &mut ShaderOutput) {
        let (t1, e1) = self.pop_resolved(vm, output);
        if let Some(IrLit::AbstractInt(v)) = self.lit_of(e1) {
            let e = self.expr(ExprKind::Lit(IrLit::AbstractInt(!v)), TY_AINT);
            return self.push(ShaderType::AbstractInt, e);
        }
        let pods = vm.bx.code.builtins.pod.clone();
        let concrete = t1.make_concrete(&pods);
        match concrete {
            Some(pod_ty) if pod_ty == pods.pod_bool => {
                let e = self.expr(ExprKind::Unary(UnOp::Not, e1), TY_BOOL);
                self.push(ShaderType::Pod(pod_ty), e);
            }
            Some(pod_ty) if [pods.pod_i8, pods.pod_u8, pods.pod_i16, pods.pod_u16, pods.pod_i32, pods.pod_u32, pods.pod_i64, pods.pod_u64].contains(&pod_ty) => {
                let t = Self::ir_ty(vm, output, pod_ty);
                let e = self.expr(ExprKind::Unary(UnOp::BitNot, e1), t);
                self.push(ShaderType::Pod(pod_ty), e);
            }
            Some(pod_ty) => {
                script_err_shader!(
                    self.trap,
                    "`!` in shaders only supports bool or an integer type; got {}",
                    format_pod_type_name(&vm.bx.heap, pod_ty)
                );
                self.push(ShaderType::Error(NIL), NO_EXPR);
            }
            None => {
                script_err_shader!(self.trap, "`!` in shaders requires a concrete type");
                self.push(ShaderType::Error(NIL), NO_EXPR);
            }
        }
    }

    pub(crate) fn handle_neg(&mut self, vm: &mut ScriptVm, output: &mut ShaderOutput) {
        let (t1, e1) = self.pop_resolved(vm, output);
        match self.lit_of(e1) {
            Some(IrLit::AbstractInt(v)) => {
                let e = self.expr(ExprKind::Lit(IrLit::AbstractInt(v.wrapping_neg())), TY_AINT);
                return self.push(ShaderType::AbstractInt, e);
            }
            Some(IrLit::AbstractFloat(v)) => {
                let e = self.expr(ExprKind::Lit(IrLit::AbstractFloat(-v)), TY_AFLOAT);
                return self.push(ShaderType::AbstractFloat, e);
            }
            _ => {}
        }
        let ty = type_table_neg(&t1, self.trap.pass(), &vm.bx.code.builtins.pod);
        let it = match ty.make_concrete(&vm.bx.code.builtins.pod) {
            Some(p) => Self::ir_ty(vm, output, p),
            None => TY_VOID,
        };
        let e = self.expr(ExprKind::Unary(UnOp::Neg, e1), it);
        self.push(ty, e);
    }

    pub(crate) fn handle_eq(&mut self, vm: &mut ScriptVm, output: &mut ShaderOutput, opargs: OpcodeArgs, op: BinOp) {
        let (t2, e2) = if opargs.is_u32() {
            self.packed_operand(vm, output, opargs)
        } else {
            self.pop_resolved(vm, output)
        };
        let (t1, e1) = self.pop_resolved(vm, output);
        let (t1, e1) = self.adapt_lifted(vm, output, t1, e1, &t2);
        let (t2, e2) = self.adapt_lifted(vm, output, t2, e2, &t1);
        if let (Some(a), Some(b)) = (self.lit_of(e1), self.lit_of(e2)) {
            if let Some((_, e)) = self.fold(op, a, b) {
                return self.push(ShaderType::Pod(vm.bx.code.builtins.pod.pod_bool), e);
            }
        }
        let pods = vm.bx.code.builtins.pod.clone();
        let a1 = literal_adapt(&t1, &t2, &pods);
        let a2 = literal_adapt(&t2, &t1, &pods);
        self.settle_operand(vm, output, e1, &t2, op);
        self.settle_operand(vm, output, e2, &t1, op);
        let ty = type_table_eq(&a1, &a2, self.trap.pass(), &pods);
        let (e1, e2) = self.unify_int_float(vm, output, e1, e2);
        let it = match ty.make_concrete(&pods) {
            Some(p) => Self::ir_ty(vm, output, p),
            None => TY_BOOL,
        };
        let e = self.expr(ExprKind::Binary(op, e1, e2), it);
        self.push(ty, e);
    }

    /// An integer operand next to a float of the same shape is converted
    /// (GLSL ES and WGSL have no implicit int-to-float conversion).
    fn unify_int_float(&mut self, _vm: &ScriptVm, output: &mut ShaderOutput, e1: ExprId, e2: ExprId) -> (ExprId, ExprId) {
        if e1 == NO_EXPR || e2 == NO_EXPR {
            return (e1, e2);
        }
        let (t1, t2) = (self.f.exprs[e1 as usize].ty, self.f.exprs[e2 as usize].ty);
        let (s1, s2) = (output.compiled.ir.scalar_of(t1), output.compiled.ir.scalar_of(t2));
        let (l1, l2) = (output.compiled.ir.lanes(t1), output.compiled.ir.lanes(t2));
        match (s1, s2) {
            (Some(a), Some(b)) if a.is_int() && b.is_float() && l1 == l2 && l1 > 0 => {
                let c = self.expr(ExprKind::Convert(e1), t2);
                (c, e2)
            }
            (Some(a), Some(b)) if a.is_float() && b.is_int() && l1 == l2 && l1 > 0 => {
                let c = self.expr(ExprKind::Convert(e2), t1);
                (e1, c)
            }
            _ => (e1, e2),
        }
    }

    pub(crate) fn handle_logic_test(&mut self, vm: &mut ScriptVm, output: &mut ShaderOutput, opargs: OpcodeArgs, op: BinOp) {
        let (first_type, first) = self.pop_resolved(vm, output);
        let target_ip = self.trap.ip.index + opargs.to_u32();
        // Receiver temporaries and statement-valued RHS expressions belong to
        // the guarded operand, not to the surrounding statement block.
        self.blocks.push(Vec::new());
        self.mes.push(IrMe::LogicOp { target_ip, block_depth: self.blocks.len(), op, first, first_type });
    }

    pub(crate) fn handle_logic_phi(&mut self, vm: &mut ScriptVm, output: &mut ShaderOutput) {
        loop {
            let mut ready = None;
            let mut i = self.mes.len();
            while i > 0 {
                i -= 1;
                match &self.mes[i] {
                    IrMe::FnBody { .. } | IrMe::ForLoop { .. } | IrMe::LoopBody { .. } | IrMe::IfBody { .. } => continue,
                    IrMe::LogicOp { target_ip, block_depth, .. } if self.trap.ip.index >= *target_ip && self.blocks.len() == *block_depth => {
                        ready = Some(i);
                        break;
                    }
                    _ => break,
                }
            }
            let Some(index) = ready else {
                break;
            };
            if let IrMe::LogicOp { op, first, first_type, .. } = self.mes.remove(index) {
                let (second_type, second) = self.pop_resolved(vm, output);
                let ty = type_table_logic(&first_type, &second_type, self.trap.pass(), &vm.bx.code.builtins.pod);
                let mut rhs = self.blocks.pop().unwrap_or_default();
                if !rhs.is_empty() && first != NO_EXPR && self.f.ty_of(first) == TY_BOOL {
                    let local = self.f.local(id!(_mp_logic), 0, TY_BOOL, true, LocalKind::Temp);
                    self.emit(Stmt::Local(local, first));
                    let result = self.expr(ExprKind::Local(local), TY_BOOL);
                    rhs.push(Stmt::Assign(result, second));
                    let (yes, no) = if op == BinOp::LogicAnd { (rhs, Vec::new()) } else { (Vec::new(), rhs) };
                    self.emit(Stmt::If(result, yes, no));
                    self.push(ty, result);
                    continue;
                }
                for stmt in rhs { self.emit(stmt); }
                let e = self.expr(ExprKind::Binary(op, first, second), TY_BOOL);
                self.push(ty, e);
            }
        }
    }

    pub(crate) fn handle_arithmetic(&mut self, vm: &mut ScriptVm, output: &mut ShaderOutput, opargs: OpcodeArgs, op: BinOp, is_int: bool) {
        let (t2, e2) = if opargs.is_u32() {
            self.packed_operand(vm, output, opargs)
        } else {
            self.pop_resolved(vm, output)
        };
        let (t1, e1) = self.pop_resolved(vm, output);
        let (ty, e) = self.arithmetic(vm, output, op, is_int, (t1, e1), (t2, e2));
        self.push(ty, e);
    }

    /// `a op b`, typed and folded as the operator is.
    pub(crate) fn arithmetic(&mut self, vm: &ScriptVm, output: &mut ShaderOutput, op: BinOp, is_int: bool, a: (ShaderType, ExprId), b: (ShaderType, ExprId)) -> (ShaderType, ExprId) {
        let ((t1, e1), (t2, e2)) = (a, b);
        let (t1, e1) = self.adapt_lifted(vm, output, t1, e1, &t2);
        let (t2, e2) = self.adapt_lifted(vm, output, t2, e2, &t1);
        if let (Some(a), Some(b)) = (self.lit_of(e1), self.lit_of(e2)) {
            if let Some(folded) = self.fold(op, a, b) {
                return folded;
            }
        }
        let pods = vm.bx.code.builtins.pod.clone();
        let a1 = literal_adapt(&t1, &t2, &pods);
        let a2 = literal_adapt(&t2, &t1, &pods);
        let ty = if is_int {
            type_table_int_arithmetic(&a1, &a2, self.trap.pass(), &pods)
        } else {
            type_table_float_arithmetic(&a1, &a2, self.trap.pass(), &pods)
        };
        self.check_shift_count(op, e1, e2);
        self.settle_operand(vm, output, e1, &t2, op);
        self.settle_operand(vm, output, e2, &t1, op);
        let it = match ty.make_concrete(&pods) {
            Some(p) => Self::ir_ty(vm, output, p),
            None => TY_VOID,
        };
        // Computed shift counts use the GPU's plain shift. A negative count
        // or one at least as large as the operand width is backend-defined.
        let e = self.expr(ExprKind::Binary(op, e1, e2), it);
        (ty, e)
    }

    /// `a ** b`. A whole literal exponent multiplies: the backends' `pow` is
    /// undefined for a negative base, where `x ** 2` is plain `x * x`, and it
    /// has no integers. Any other exponent is `pow(a, b)` on floats, a scalar
    /// beside a vector applying to every lane.
    pub(crate) fn handle_pow(&mut self, vm: &mut ScriptVm, output: &mut ShaderOutput, opargs: OpcodeArgs) {
        /// Past this many factors `pow` costs less than the products.
        const MAX_FACTORS: u64 = 64;
        let (t2, e2) = if opargs.is_u32() {
            self.packed_operand(vm, output, opargs)
        } else {
            self.pop_resolved(vm, output)
        };
        let (t1, e1) = self.pop_resolved(vm, output);
        if e1 == NO_EXPR || e2 == NO_EXPR {
            return self.push(ShaderType::Error(NIL), NO_EXPR);
        }
        let (t1, e1) = self.adapt_lifted(vm, output, t1, e1, &t2);
        let (t2, e2) = self.adapt_lifted(vm, output, t2, e2, &t1);
        let number = |l: Option<IrLit>| match l {
            Some(IrLit::AbstractInt(i)) => Some(i as f64),
            Some(IrLit::AbstractFloat(f)) => Some(f),
            _ => None,
        };
        let (x, y) = (number(self.lit_of(e1)), number(self.lit_of(e2)));
        if let (Some(x), Some(y)) = (x, y) {
            if let (Some(IrLit::AbstractInt(a)), Some(IrLit::AbstractInt(b))) = (self.lit_of(e1), self.lit_of(e2)) {
                if let Some(v) = u32::try_from(b).ok().and_then(|b| a.checked_pow(b)) {
                    let e = self.expr(ExprKind::Lit(IrLit::AbstractInt(v)), TY_AINT);
                    return self.push(ShaderType::AbstractInt, e);
                }
            }
            // In f32, as the GPU computes it (see `fold`).
            let v = makepad_math::deterministic::pow(x as f32, y as f32);
            if !v.is_finite() {
                return self.pow_error(output, "** of these constants is no finite number");
            }
            let e = self.expr(ExprKind::Lit(IrLit::AbstractFloat(v as f64)), TY_AFLOAT);
            return self.push(ShaderType::AbstractFloat, e);
        }
        let pods = vm.bx.code.builtins.pod.clone();
        let float = |t: &ShaderType| match t {
            ShaderType::AbstractInt | ShaderType::AbstractFloat => true,
            ShaderType::Pod(t) => is_float_pod(&pods, *t),
            _ => false,
        };
        let factors = y.filter(|y| y.fract() == 0.0 && *y != 0.0 && y.abs() <= MAX_FACTORS as f64);
        if let Some(y) = factors.filter(|y| float(&t1) || *y > 0.0 && is_int_kind(&t1, &pods)) {
            let (ty, e) = self.product(vm, output, (t1, e1), y.abs() as u64);
            if y > 0.0 {
                return self.push(ty, e);
            }
            let one = self.expr(ExprKind::Lit(IrLit::AbstractFloat(1.0)), TY_AFLOAT);
            let (ty, e) = self.arithmetic(vm, output, BinOp::Div, false, (ShaderType::AbstractFloat, one), (ty, e));
            return self.push(ty, e);
        }
        if !float(&t1) || !float(&t2) {
            return self.pow_error(output, "** takes floats or float vectors; an integer takes a positive whole literal exponent");
        }
        let ty = type_table_float_arithmetic(&literal_adapt(&t1, &t2, &pods), &literal_adapt(&t2, &t1, &pods), self.trap.pass(), &pods);
        let Some(pod) = ty.make_concrete(&pods) else {
            return self.push(ShaderType::Error(NIL), NO_EXPR);
        };
        let it = Self::ir_ty(vm, output, pod);
        let args = [(e1, &t2), (e2, &t1)].map(|(e, other)| {
            self.settle_operand(vm, output, e, other, BinOp::Mul);
            if self.f.ty_of(e) == it { e } else { self.expr(ExprKind::Construct(vec![e]), it) }
        });
        let e = self.expr(ExprKind::Builtin(Builtin::Pow, args.to_vec()), it);
        self.push(ty, e);
    }

    fn pow_error(&mut self, output: &mut ShaderOutput, message: &str) {
        output.push_error(message.into());
        script_err_shader!(self.trap, "{}", message);
        self.push(ShaderType::Error(NIL), NO_EXPR);
    }

    /// `base` multiplied by itself, `factors` (1 or more) in all, by squaring.
    fn product(&mut self, vm: &ScriptVm, output: &mut ShaderOutput, base: (ShaderType, ExprId), mut factors: u64) -> (ShaderType, ExprId) {
        let mut base = base;
        let mut odd: Option<(ShaderType, ExprId)> = None;
        while factors > 1 {
            let (kind, ir_ty) = self.repeatable(base.1, id!(_mp_pow));
            let ty = base.0;
            if factors & 1 == 1 {
                let read = (ty.clone(), self.expr(kind.clone(), ir_ty));
                odd = Some(match odd {
                    Some(odd) => self.arithmetic(vm, output, BinOp::Mul, false, odd, read),
                    None => read,
                });
            }
            let (a, b) = (self.expr(kind.clone(), ir_ty), self.expr(kind, ir_ty));
            base = self.arithmetic(vm, output, BinOp::Mul, false, (ty.clone(), a), (ty, b));
            factors >>= 1;
        }
        match odd {
            Some(odd) => self.arithmetic(vm, output, BinOp::Mul, false, odd, base),
            None => base,
        }
    }

    /// `place op= value`, checked as `place = place op value`.
    fn compound_assign(&mut self, vm: &mut ScriptVm, output: &mut ShaderOutput, place: ExprId, target: ScriptPodType, t2: ShaderType, e2: ExprId, op: BinOp, is_int: bool, what: &str) {
        self.check_writable(output, place);
        let t1 = ShaderType::Pod(target);
        let (t2, e2) = self.adapt_lifted(vm, output, t2, e2, &t1);
        let pods = vm.bx.code.builtins.pod.clone();
        let a2 = literal_adapt(&t2, &t1, &pods);
        let res = if is_int {
            type_table_int_arithmetic(&t1, &a2, self.trap.pass(), &pods)
        } else {
            type_table_float_arithmetic(&t1, &a2, self.trap.pass(), &pods)
        };
        let val_ty = res.make_concrete(&pods).unwrap_or(pods.pod_void);
        if val_ty != target {
            script_err_pod!(
                self.trap,
                "shader: {} compound assign type mismatch: expected {}, got {}",
                what,
                format_pod_type_name(&vm.bx.heap, target),
                format_pod_type_name(&vm.bx.heap, val_ty)
            );
        }
        self.check_shift_count(op, place, e2);
        self.settle_operand(vm, output, e2, &t1, op);
        self.emit(Stmt::CompoundAssign(place, op, e2));
        let n = self.nop();
        self.push(ShaderType::Pod(pods.pod_void), n);
    }

    pub(crate) fn handle_arithmetic_assign(&mut self, vm: &mut ScriptVm, output: &mut ShaderOutput, opargs: OpcodeArgs, op: BinOp, is_int: bool) {
        let (t2, e2) = if opargs.is_u32() {
            self.packed_operand(vm, output, opargs)
        } else {
            self.pop_resolved(vm, output)
        };
        let (id_ty, _) = self.pop();
        let pods = vm.bx.code.builtins.pod.clone();
        let ShaderType::Id(id) = id_ty else {
            script_err_immutable!(self.trap, "shader: compound assign target must be identifier, got {:?}", id_ty);
            let n = self.nop();
            return self.push(ShaderType::Pod(pods.pod_void), n);
        };
        let Some(var) = self.scope.find(id) else {
            script_err_not_found!(self.trap, "shader: variable {} not found in scope", id);
            let n = self.nop();
            return self.push(ShaderType::Pod(pods.pod_void), n);
        };
        // As in a plain assign: no statement for a target that is no var.
        if !matches!(var, IrVar::Local(_, _, true)) {
            script_err_immutable!(self.trap, "shader: {}", var.not_assignable(id));
            let n = self.nop();
            return self.push(ShaderType::Pod(pods.pod_void), n);
        }
        let place = self.var_expr(vm, output, var);
        self.compound_assign(vm, output, place, var.pod(), t2, e2, op, is_int, "variable");
    }

    pub(crate) fn handle_arithmetic_field_assign(&mut self, vm: &mut ScriptVm, output: &mut ShaderOutput, opargs: OpcodeArgs, op: BinOp, is_int: bool) {
        let (t2, e2) = if opargs.is_u32() {
            self.packed_operand(vm, output, opargs)
        } else {
            self.pop_resolved(vm, output)
        };
        let (field_ty, _) = self.pop();
        let (instance_ty, instance) = self.pop_resolved(vm, output);
        let pods = vm.bx.code.builtins.pod.clone();
        let ShaderType::Id(field_id) = field_ty else {
            script_err_unexpected!(self.trap, "shader: field compound assign requires identifier, got {:?}", field_ty);
            let n = self.nop();
            return self.push(ShaderType::Pod(pods.pod_void), n);
        };
        let pod_ty = match instance_ty {
            ShaderType::Pod(p) | ShaderType::PodPtr(p) => p,
            _ => {
                script_err_shader!(self.trap, "shader: cannot do field compound assign on type {:?}", instance_ty);
                let n = self.nop();
                return self.push(ShaderType::Pod(pods.pod_void), n);
            }
        };
        match vm.bx.heap.pod_field_type(pod_ty, field_id, &pods) {
            Some(ret_ty) => {
                let place = self.field_expr(vm, output, instance, pod_ty, field_id, ret_ty);
                self.compound_assign(vm, output, place, ret_ty, t2, e2, op, is_int, "field");
            }
            None => {
                script_err_not_found!(
                    self.trap,
                    "shader: field {:?} not found in pod type{}",
                    field_id,
                    suggest_pod_field(&vm.bx.heap, pod_ty, field_id)
                );
                let n = self.nop();
                self.push(ShaderType::Pod(pods.pod_void), n);
            }
        }
    }

    pub(crate) fn handle_arithmetic_index_assign(&mut self, vm: &mut ScriptVm, output: &mut ShaderOutput, opargs: OpcodeArgs, op: BinOp, is_int: bool) {
        let (t2, e2) = if opargs.is_u32() {
            self.packed_operand(vm, output, opargs)
        } else {
            self.pop_resolved(vm, output)
        };
        let (index_ty, index) = self.pop_resolved(vm, output);
        let (instance_ty, instance) = self.pop_resolved(vm, output);
        let pods = vm.bx.code.builtins.pod.clone();
        let ShaderType::Pod(pod_ty) = instance_ty else {
            script_err_shader!(self.trap, "shader: cannot do index compound assign on type {:?}", instance_ty);
            let n = self.nop();
            return self.push(ShaderType::Pod(pods.pod_void), n);
        };
        let elem = type_table_elem_type(&vm.bx.heap.pod_types[pod_ty.index as usize].ty, self.trap.pass(), &pods);
        let Some(ret_ty) = elem else {
            script_err_immutable!(self.trap, "shader: type is not indexable for compound assign");
            let n = self.nop();
            return self.push(ShaderType::Pod(pods.pod_void), n);
        };
        self.check_index_type(vm, &index_ty);
        self.check_writable(output, instance);
        let place = self.index_expr(vm, output, instance, pod_ty, &index_ty, index, ret_ty);
        self.compound_assign(vm, output, place, ret_ty, t2, e2, op, is_int, "index");
    }
}

