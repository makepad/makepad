#![forbid(unsafe_code)]

//! GLSL ES 1.00 Appendix A loop limits, which WebGL makes mandatory: a `for`
//! loop has one int or float index initialised from a constant, compared
//! against a constant, stepped by a constant, and never written in the body.

use makepad_web_types::GpuError;

use crate::glsl_ast::*;
use crate::glsl_check::GlslType;
use crate::glsl_check_sema::SemaCtx;
use crate::glsl_lex::Span;

impl SemaCtx {
    pub(super) fn is_const(&self, e: &GlslExpr) -> bool {
        crate::glsl_check_reflect::is_const_expr(
            e,
            !self.es3(),
            &|n| self.lookup_var(n).is_some_and(|x| x.is_const),
            &|f| self.funcs.contains_key(f),
        )
    }

    /// Whether `e` may index a sampler array: a constant expression, which in ES 1.00 may
    /// also use the indices of the enclosing loops.
    pub(super) fn is_sampler_index(&self, e: &GlslExpr) -> bool {
        crate::glsl_check_reflect::is_const_expr(
            e,
            !self.es3(),
            &|n| self.lookup_var(n).is_some_and(|x| x.is_const) || self.loop_indices.iter().any(|i| i == n),
            &|f| self.funcs.contains_key(f),
        )
    }

    /// Checks the header of an ES 1.00 `for` loop (already type-checked, its scope still
    /// open) and that `body` leaves the loop index alone. Returns the loop index.
    pub(super) fn check_limited_for(
        &self,
        init: Option<&GlslStmt>,
        cond: Option<&GlslExpr>,
        step: Option<&GlslExpr>,
        body: &GlslStmt,
    ) -> Result<String, GpuError> {
        let span = cond.map_or(Span::default(), |c| c.span);
        let index = match init {
            Some(GlslStmt::VarDecl(vars)) if vars.len() == 1 => &vars[0],
            _ => return Err(self.err(span, "'for' must declare exactly one loop index")),
        };
        let index_ty = self.lookup_var(&index.name).map(|v| &v.ty);
        if !matches!(index_ty, Some(GlslType::Int | GlslType::Float)) {
            return Err(self.err(index.span, "loop index must be int or float"));
        }
        if !index.init.as_ref().is_some_and(|e| self.is_const(e)) {
            return Err(self.err(index.span, "loop index must be initialised with a constant expression"));
        }
        let is_index = |e: &GlslExpr| matches!(&e.kind, GlslExprKind::Ident(n) if *n == index.name);
        let cond_ok = match cond.map(|c| &c.kind) {
            Some(GlslExprKind::Binary(op, lhs, rhs)) => {
                use GlslBinOp::*;
                matches!(op, Lt | Le | Gt | Ge | Eq | Ne) && is_index(lhs) && self.is_const(rhs)
            }
            _ => false,
        };
        if !cond_ok {
            return Err(self.err(span, "loop condition must compare the loop index with a constant expression"));
        }
        let step_ok = match step.map(|s| &s.kind) {
            Some(GlslExprKind::Unary(op, inner)) => {
                use GlslUnaryOp::*;
                matches!(op, PreInc | PreDec | PostInc | PostDec) && is_index(inner)
            }
            Some(GlslExprKind::Assign(GlslAssignOp::Add | GlslAssignOp::Sub, lhs, rhs)) => is_index(lhs) && self.is_const(rhs),
            _ => false,
        };
        if !step_ok {
            return Err(self.err(span, "loop step must increment or decrement the loop index by a constant"));
        }
        if self.stmt_writes(body, &index.name) {
            return Err(self.err(span, format!("loop index '{}' cannot be modified in the loop body", index.name)));
        }
        Ok(index.name.clone())
    }

    fn stmt_writes(&self, stmt: &GlslStmt, name: &str) -> bool {
        use GlslUnaryOp::*;
        ExprScope::Values.any_in(stmt, &mut |e| match &e.kind {
            GlslExprKind::Assign(_, lhs, _) => lhs.root_ident() == Some(name),
            GlslExprKind::Unary(PreInc | PreDec | PostInc | PostDec, inner) => inner.root_ident() == Some(name),
            GlslExprKind::Call { callee, args } => {
                let sigs = self.funcs.get(callee);
                args.iter().enumerate().any(|(k, a)| {
                    a.root_ident() == Some(name)
                        && sigs.is_some_and(|sigs| {
                            sigs.iter().any(|s| s.params.len() == args.len() && s.params[k].0 != GlslParamDir::In)
                        })
                })
            }
            _ => false,
        })
    }
}
