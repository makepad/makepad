#![forbid(unsafe_code)]

//! IR lowering shared by the GLSL ES and WGSL front ends.

use makepad_shader::shader_ir::{
    Builtin, ExprId, ExprKind, IrFunction, IrModule, IrScalar, IrTy, Stmt, TyId, UnOp, TY_BOOL,
};
use makepad_web_types::GpuError;

use crate::shader_ident_id;

/// Builtins with the same spelling and first-argument result type in both
/// languages. Version rules, overloads and aliases belong to the caller.
pub(crate) fn math_builtin(name: &str) -> Option<Builtin> {
    Some(match name {
        "abs" => Builtin::Abs,
        "acos" => Builtin::Acos,
        "acosh" => Builtin::Acosh,
        "asin" => Builtin::Asin,
        "asinh" => Builtin::Asinh,
        "atan" => Builtin::Atan,
        "atanh" => Builtin::Atanh,
        "ceil" => Builtin::Ceil,
        "clamp" => Builtin::Clamp,
        "cos" => Builtin::Cos,
        "cosh" => Builtin::Cosh,
        "exp" => Builtin::Exp,
        "exp2" => Builtin::Exp2,
        "floor" => Builtin::Floor,
        "fract" => Builtin::Fract,
        "log" => Builtin::Log,
        "log2" => Builtin::Log2,
        "max" => Builtin::Max,
        "min" => Builtin::Min,
        "mix" => Builtin::Mix,
        "normalize" => Builtin::Normalize,
        "pow" => Builtin::Pow,
        "round" => Builtin::Round,
        "sign" => Builtin::Sign,
        "sin" => Builtin::Sin,
        "sinh" => Builtin::Sinh,
        "sqrt" => Builtin::Sqrt,
        "tan" => Builtin::Tan,
        "tanh" => Builtin::Tanh,
        "trunc" => Builtin::Trunc,
        _ => return None,
    })
}

pub(crate) fn coerce_to_result(op: Builtin) -> bool {
    matches!(op, Builtin::Min | Builtin::Max | Builtin::Clamp | Builtin::Mix
        | Builtin::Step | Builtin::Smoothstep | Builtin::Pow | Builtin::Atan2)
}

pub(crate) fn break_unless(f: &mut IrFunction, condition: ExprId) -> Stmt {
    let stop = f.expr(ExprKind::Unary(UnOp::Not, condition), TY_BOOL);
    Stmt::If(stop, vec![Stmt::Break], Vec::new())
}

/// A step runs on normal fallthrough and before continues in this body.
/// Keep condition evaluation at the head, outside the body scope.
pub(crate) fn loop_stmt(mut head: Vec<Stmt>, mut body: Vec<Stmt>, step: Vec<Stmt>) -> Stmt {
    inject_before_continue(&mut body, &step);
    if head.is_empty() {
        head = body;
    } else {
        head.extend(body);
    }
    head.extend(step);
    Stmt::Loop(head)
}

/// Branches that continue this loop must still run its step. Nested loops
/// supply their own step.
fn inject_before_continue(stmts: &mut Vec<Stmt>, step: &[Stmt]) {
    if step.is_empty() { return; }
    let mut i = 0;
    while i < stmts.len() {
        match &mut stmts[i] {
            Stmt::Continue => {
                stmts.splice(i..i, step.iter().cloned());
                i += step.len();
            }
            Stmt::If(_, a, b) => {
                inject_before_continue(a, step);
                inject_before_continue(b, step);
            }
            _ => {}
        }
        i += 1;
    }
}

/// The indexed element type and the bound, if known at compile time.
pub(crate) fn indexed_type(m: &mut IrModule, ty: TyId) -> Option<(TyId, Option<u32>)> {
    Some(match *m.get(ty) {
        IrTy::Array(elem, n) => (elem, (n > 0).then_some(n)),
        IrTy::Vec(n, scalar) => (scalar.ty_id(), Some(n.into())),
        IrTy::Mat(cols, rows) => (m.vec_ty(rows, IrScalar::F32), Some(cols.into())),
        _ => return None,
    })
}

/// A field of a lowered value or place. GLSL also permits assignment through
/// nested swizzles, which must address the original vector.
pub(crate) fn field<const GLSL: bool>(
    m: &mut IrModule, f: &mut IrFunction, base: ExprId, field: &str,
) -> Result<ExprId, GpuError> {
    match *m.get(f.ty_of(base)) {
        IrTy::Vec(_, scalar) => {
            let (lanes, n) = swizzle::<GLSL>(field).ok_or_else(|| {
                let kind = if GLSL { "GLSL vector" } else { "WGSL" };
                GpuError::ShaderCompile(format!("invalid {kind} swizzle '.{field}'"))
            })?;
            let ty = m.vec_ty(n, scalar);
            if GLSL {
                if let ExprKind::Swizzle(source, outer, _) = f.exprs[base as usize].kind {
                    let composed = lanes.map(|lane| outer[lane as usize]);
                    return Ok(f.expr(ExprKind::Swizzle(source, composed, n), ty));
                }
            }
            Ok(f.expr(ExprKind::Swizzle(base, lanes, n), ty))
        }
        IrTy::Struct(si) => {
            let id = shader_ident_id(field);
            let fields = &m.structs[si as usize].fields;
            let index = fields.iter().position(|f| f.name == id).ok_or_else(|| {
                let kind = if GLSL { "struct" } else { "WGSL struct" };
                GpuError::ShaderCompile(format!("unknown {kind} field '.{field}'"))
            })?;
            Ok(f.expr(ExprKind::Field(base, index as u32), fields[index].ty))
        }
        _ if GLSL => Err(GpuError::ShaderCompile(format!("cannot access field '.{field}' on non-struct/vector"))),
        _ => Err(GpuError::ShaderCompile(format!("cannot access '.{field}' on non-struct/vec"))),
    }
}

/// Decode a checked swizzle. The semantic checks already enforce a single
/// alphabet and verify each lane against its vector.
pub(crate) fn swizzle<const GLSL: bool>(name: &str) -> Option<([u8; 4], u8)> {
    if !(1..=4).contains(&name.len()) { return None; }
    let mut lanes = [0; 4];
    for (lane, ch) in lanes.iter_mut().zip(name.bytes()) {
        *lane = match ch {
            b'x' | b'r' => 0,
            b'y' | b'g' => 1,
            b'z' | b'b' => 2,
            b'w' | b'a' => 3,
            b's' if GLSL => 0,
            b't' if GLSL => 1,
            b'p' if GLSL => 2,
            b'q' if GLSL => 3,
            _ => return None,
        };
    }
    Some((lanes, name.len() as u8))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loop_step_precedes_only_this_loops_continues() {
        let nested = Stmt::Loop(vec![Stmt::Continue]);
        let body = vec![Stmt::If(2, vec![Stmt::Continue], vec![nested])];
        let stmt = loop_stmt(vec![Stmt::Expr(1)], body, vec![Stmt::Expr(3)]);
        let Stmt::Loop(block) = stmt else { panic!("expected loop") };
        let [Stmt::Expr(1), Stmt::If(2, yes, no), Stmt::Expr(3)] = &block[..] else {
            panic!("condition and step must enclose the body");
        };
        assert!(matches!(&yes[..], [Stmt::Expr(3), Stmt::Continue]));
        assert!(matches!(&no[..], [Stmt::Loop(inner)] if matches!(&inner[..], [Stmt::Continue])));
    }
}
