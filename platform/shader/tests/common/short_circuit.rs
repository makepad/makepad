use makepad_shader::makepad_live_id::{id, LiveId};
use makepad_shader::shader_ir::*;

pub fn module(op: BinOp, read: bool, nested: bool) -> IrModule {
    let mut m = IrModule::new();
    let array = m.ty(IrTy::Array(TY_F32, 0));
    m.globals.push(IrGlobal { kind: IrGlobalKind::Io(IrIo::Storage(false)), name: id!(buf), ty: array, binding: None });
    let mut f = IrFunction::new("guard".into(), TY_BOOL);
    for name in [id!(i), id!(n)] {
        f.params.push(IrParam { name, shadow: 0, ty: TY_U32, inout: false });
    }
    let i = f.expr(ExprKind::Param(0), TY_U32);
    let n = f.expr(ExprKind::Param(1), TY_U32);
    let a = f.expr(ExprKind::Binary(BinOp::Ge, i, n), TY_BOOL);
    let b = if read {
        let buf = f.expr(ExprKind::Global(0), array);
        let load = f.expr(ExprKind::Index(buf, i), TY_F32);
        let zero = f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32);
        f.expr(ExprKind::Binary(BinOp::Gt, load, zero), TY_BOOL)
    } else { f.expr(ExprKind::Binary(BinOp::Lt, i, n), TY_BOOL) };
    let b = if nested { f.expr(ExprKind::Binary(op, a, b), TY_BOOL) } else { b };
    let result = f.expr(ExprKind::Binary(op, a, b), TY_BOOL);
    f.body.push(Stmt::Return(result));
    m.functions.push(f);
    let mut entry = IrFunction::new("main".into(), TY_VOID);
    entry.entry = Some(IrEntry { stage: IrStage::Compute, inputs: vec![], outputs: vec![] });
    let i = entry.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
    let call = entry.expr(ExprKind::Call(0, vec![i, i]), TY_BOOL);
    entry.body.push(Stmt::Expr(call));
    m.functions.push(entry);
    m
}

/// `guard(i, n)` as `i >= n <op> rhs`, with the right operand `case`.
pub fn with_rhs(op: BinOp, case: &str) -> IrModule {
    let mut m = module(op, false, false);
    let vec2 = m.vec_ty(2, IrScalar::F32);
    let f = &mut m.functions[0];
    let i = f.expr(ExprKind::Param(0), TY_U32);
    let n = f.expr(ExprKind::Param(1), TY_U32);
    let x = f.expr(ExprKind::Convert(i), TY_F32);
    let y = f.expr(ExprKind::Convert(n), TY_F32);
    let one = f.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32);
    let zero = f.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
    let rhs = match case {
        "a > b" => f.expr(ExprKind::Binary(BinOp::Gt, n, i), TY_BOOL),
        "dot" => {
            let v = f.expr(ExprKind::Construct(vec![x, y]), vec2);
            let d = f.expr(ExprKind::Builtin(Builtin::Dot, vec![v, v]), TY_F32);
            f.expr(ExprKind::Binary(BinOp::Lt, d, one), TY_BOOL)
        }
        "float division" => {
            let q = f.expr(ExprKind::Binary(BinOp::Div, x, y), TY_F32);
            f.expr(ExprKind::Binary(BinOp::Gt, q, one), TY_BOOL)
        }
        "odd" => {
            let two = f.expr(ExprKind::Lit(IrLit::U32(2)), TY_U32);
            let r = f.expr(ExprKind::Binary(BinOp::Rem, i, two), TY_U32);
            f.expr(ExprKind::Binary(BinOp::Ne, r, zero), TY_BOOL)
        }
        "integer division" => {
            let q = f.expr(ExprKind::Binary(BinOp::Div, i, n), TY_U32);
            f.expr(ExprKind::Binary(BinOp::Gt, q, zero), TY_BOOL)
        }
        _ => unreachable!(),
    };
    let a = f.expr(ExprKind::Binary(BinOp::Ge, i, n), TY_BOOL);
    let result = f.expr(ExprKind::Binary(op, a, rhs), TY_BOOL);
    f.body[0] = Stmt::Return(result);
    m
}
