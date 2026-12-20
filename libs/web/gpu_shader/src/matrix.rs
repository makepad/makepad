#![forbid(unsafe_code)]

//! Matrix functions the shader backends lack, from the elements of an f32 matrix. `mat` is
//! read once per element, so it must be cheap and free of side effects.

use makepad_shader::shader_ir::*;

/// Result and any left/right operand conversions for a matrix product.
/// Only the non-matrix operand may need coercion. WGSL accepts abstract scalars.
pub(crate) fn product_types<const GLSL: bool>(
    m: &mut IrModule, left: TyId, right: TyId,
) -> Option<(TyId, Option<TyId>, Option<TyId>)> {
    let scalar = |ty: &IrTy| matches!(ty, IrTy::Scalar(_))
        || (!GLSL && matches!(ty, IrTy::AbstractFloat | IrTy::AbstractInt));
    Some(match (m.get(left), m.get(right)) {
        (&IrTy::Mat(cols, rows), IrTy::Vec(..)) => {
            (m.vec_ty(rows, IrScalar::F32), None, Some(m.vec_ty(cols, IrScalar::F32)))
        }
        (IrTy::Vec(..), &IrTy::Mat(cols, rows)) => {
            (m.vec_ty(cols, IrScalar::F32), Some(m.vec_ty(rows, IrScalar::F32)), None)
        }
        (&IrTy::Mat(_, rows), &IrTy::Mat(cols, _)) => (m.ty(IrTy::Mat(cols, rows)), None, None),
        (IrTy::Mat(..), ty) if scalar(ty) => (left, None, Some(TY_F32)),
        (ty, IrTy::Mat(..)) if scalar(ty) => (right, Some(TY_F32), None),
        _ => return None,
    })
}

/// Row `row` of column `col`.
pub(crate) fn element(m: &mut IrModule, f: &mut IrFunction, mat: ExprId, col: u8, row: u8) -> ExprId {
    let IrTy::Mat(_, rows) = *m.get(f.ty_of(mat)) else { unreachable!("an element of no matrix") };
    let column_ty = m.vec_ty(rows, IrScalar::F32);
    let col = f.expr(ExprKind::Lit(IrLit::U32(col.into())), TY_U32);
    let column = f.expr(ExprKind::Index(mat, col), column_ty);
    f.expr(ExprKind::Swizzle(column, [row, 0, 0, 0], 1), TY_F32)
}

/// Column-major scalar constructor, padding any missing entries with zero.
pub(crate) fn from_scalars(
    f: &mut IrFunction, ty: TyId, col_ty: TyId, cols: u8, rows: u8, values: &[ExprId],
) -> ExprId {
    let mut scalars = values.iter().copied();
    let columns = (0..cols).map(|_| {
        let lanes = (0..rows).map(|_| {
            scalars.next().unwrap_or_else(|| f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32))
        }).collect();
        f.expr(ExprKind::Construct(lanes), col_ty)
    }).collect();
    f.expr(ExprKind::Construct(columns), ty)
}

pub(crate) fn transpose(m: &mut IrModule, f: &mut IrFunction, mat: ExprId) -> ExprId {
    let IrTy::Mat(cols, rows) = *m.get(f.ty_of(mat)) else { return mat };
    let column_ty = m.vec_ty(cols, IrScalar::F32);
    let columns = (0..rows).map(|row| {
        let lanes = (0..cols).map(|col| element(m, f, mat, col, row)).collect();
        f.expr(ExprKind::Construct(lanes), column_ty)
    }).collect();
    let ty = m.ty(IrTy::Mat(rows, cols));
    f.expr(ExprKind::Construct(columns), ty)
}

/// `a * d - b * c`.
pub(crate) fn det2(f: &mut IrFunction, [a, b, c, d]: [ExprId; 4]) -> ExprId {
    let ad = f.expr(ExprKind::Binary(BinOp::Mul, a, d), TY_F32);
    let bc = f.expr(ExprKind::Binary(BinOp::Mul, b, c), TY_F32);
    f.expr(ExprKind::Binary(BinOp::Sub, ad, bc), TY_F32)
}

/// The determinant of a square matrix, by cofactors along its first columns.
pub(crate) fn determinant(m: &mut IrModule, f: &mut IrFunction, mat: ExprId) -> ExprId {
    let IrTy::Mat(n, _) = *m.get(f.ty_of(mat)) else { unreachable!("the determinant of no matrix") };
    let minor = |m: &mut IrModule, f: &mut IrFunction, cols: [u8; 2], rows: [u8; 2]| {
        let e = [(cols[0], rows[0]), (cols[0], rows[1]), (cols[1], rows[0]), (cols[1], rows[1])].map(|(c, r)| element(m, f, mat, c, r));
        det2(f, e)
    };
    // The factor each minor of the last two columns has, and whether it is subtracted.
    let terms: Vec<(ExprId, ExprId, bool)> = match n {
        2 => return minor(m, f, [0, 1], [0, 1]),
        3 => [(0, [1, 2]), (1, [0, 2]), (2, [0, 1])].into_iter()
            .map(|(row, rows)| (element(m, f, mat, 0, row), minor(m, f, [1, 2], rows), row == 1)).collect(),
        _ => [([0, 1], [2, 3], false), ([0, 2], [1, 3], true), ([0, 3], [1, 2], false), ([1, 2], [0, 3], false), ([1, 3], [0, 2], true), ([2, 3], [0, 1], false)]
            .into_iter().map(|(a, b, minus)| (minor(m, f, [0, 1], a), minor(m, f, [2, 3], b), minus)).collect(),
    };
    terms.into_iter().fold(None, |sum, (a, b, minus)| {
        let term = f.expr(ExprKind::Binary(BinOp::Mul, a, b), TY_F32);
        let Some(sum) = sum else { return Some(term) };
        Some(f.expr(ExprKind::Binary(if minus { BinOp::Sub } else { BinOp::Add }, sum, term), TY_F32))
    }).unwrap()
}
