//! The desugarings rustc's AST lowering does before THIR exists: `while`, `for`, `?` and Relax's
//! builtin macros (`matches!`, `assert!`, the print and panic families). Each uses the scopes the
//! region tree (`region_scope.rs`) enters for the same construct.
use super::{Breakable, Cx};
use crate::ast::{self, ExprKind as A, List};
use crate::consts::ScalarInt;
use crate::lang_items::LangItem;
use crate::mir::build::thir::{Arm, Block, BlockSafety, Expr, ExprId, ExprKind, FieldPat, LetStmt, LocalVarId, MatchSource, OptPatId, OptScope, OptUserTy, Pat, PatId, PatKind, Stmt, StmtKind};
use crate::mir::build::BuildResult;
use crate::mir::{BorrowKind, FieldIdx, MutBorrowKind, Span, VariantIdx};
use crate::program::{DefId, DefKind};
use crate::region_scope::{Node, ScopeData, ScopeId, Synthetic};
use crate::typeck::Res;
use crate::types::{TyId, TyKind};

impl Cx<'_> {
    fn synthetic_scope(&self, e: ast::ExprId, which: Synthetic, data: ScopeData, span: Span) -> BuildResult<ScopeId> {
        match self.scope_of(Node::Synthetic(e.0, which), data) {
            Some(scope) => Ok(scope),
            None => self.unresolved(span, "scope of a desugaring"),
        }
    }

    /// `value` wrapped in the scope of its HIR node (every expression of rustc's HIR is).
    fn scope_wrap(&mut self, e: ast::ExprId, scope: ScopeId, value: ExprId) -> ExprId {
        let inner = &self.thir.exprs[value.0 as usize];
        let wrapped = Expr { kind: ExprKind::Scope { region_scope: scope, node: e.0, value }, ty: inner.ty, temp_scope: inner.temp_scope, bid: inner.bid, span: inner.span };
        self.push(wrapped)
    }

    fn lit_bool(&mut self, e: ast::ExprId, value: bool, span: Span) -> Expr {
        let lit = ScalarInt::try_from_uint(value as u128, 1).expect("one byte");
        let lit = self.thir.alloc_scalar(lit);
        self.mk_at(e, span, ExprKind::NonHirLiteral { lit, user_ty: OptUserTy::NONE }, self.bool_ty())
    }

    /// `ty` with its projections normalized (a field type).
    fn normalize(&self, ty: TyId) -> TyId {
        self.tcx().try_normalize_erasing_regions(self.prog(), self.root.cx.env, ty).unwrap_or(ty)
    }

    /// The return type of the trait method `def` at `args`.
    fn method_output(&self, def: DefId, args: &[TyId], span: Span) -> BuildResult<TyId> {
        let tcx = self.tcx();
        let Some(sig) = tcx.fn_sig(self.prog(), def) else { return self.unresolved(span, "method signature") };
        // (the signature's late-bound regions are erased first: the normalizer takes no escaping bound vars)
        let ret = tcx.tys.subst(sig.ret, args);
        Ok(tcx.try_normalize_erasing_late_bound_regions(self.prog(), self.root.cx.env, ret).unwrap_or_else(|_| tcx.tys.erase_regions(ret)))
    }

    /// The index of an enum's variant that is the lang item `item`.
    fn lang_variant(&self, adt: DefId, item: LangItem, span: Span) -> BuildResult<VariantIdx> {
        let (tcx, prog) = (self.tcx(), self.prog());
        let Some(variant) = tcx.lang_items.get(item) else { return self.unresolved(span, "variant lang item") };
        let _ = adt;
        Ok(VariantIdx(prog.def(variant).sub))
    }

    /// The pattern of `variant` of the enum `ty`, matching its first field against `field` if given.
    fn variant_pat(&mut self, ty: TyId, variant: VariantIdx, field: Option<PatId>, span: Span) -> BuildResult<PatId> {
        let TyKind::Adt(adt_def, args, _) = *self.tcx().tys.kind(ty) else { return self.unresolved(span, "ADT type") };
        let subpatterns = match field {
            Some(pattern) => self.thir.alloc_list(&[FieldPat { field: FieldIdx(0), pattern }]),
            None => List::EMPTY,
        };
        Ok(self.thir.alloc_pat(Pat { ty, span, kind: PatKind::Variant { adt_def, args, variant_index: variant, subpatterns } }))
    }

    // ---------------------------------------------------------------- while

    /// `while cond { body }` is `loop { if cond { body } else { break } }`.
    pub(super) fn while_expr(&mut self, e: ast::ExprId, row: ast::WhileRow, expr_ty: TyId) -> BuildResult<Expr> {
        let span = self.espan(e);
        let loop_scope = self.node_scope(Node::Expr(e.0), span)?;
        let iteration = self.synthetic_scope(e, Synthetic::Iteration, ScopeData::Node, span)?;
        let iteration_blocks = self.synthetic_scope(e, Synthetic::Iteration, ScopeData::Destruction, span)?;
        let unit = self.unit_ty();
        self.breakables.push(Breakable { label: row.label.get(), scope: loop_scope, is_block: false });
        let built = (|| -> BuildResult<ExprId> {
            let if_then_scope = match self.scope_of(Node::Block(row.body.0), ScopeData::IfThenRescope).or_else(|| self.scope_of(Node::Block(row.body.0), ScopeData::IfThen)) {
                Some(scope) => scope,
                None => return self.unresolved(span, "while-body scope"),
            };
            let cond = self.mirror_expr(row.cond)?;
            let then = self.block_expr(e, row.body, unit)?;
            // `else { break; }` as rustc's THIR has it: the `!` block and the statement's `break` are
            // each coerced to `()`
            let never = self.tcx().tys.never;
            let else_scope = self.synthetic_scope(e, Synthetic::WhileElse, ScopeData::Node, span)?;
            let else_block_scope = self.synthetic_scope(e, Synthetic::WhileElseBlock, ScopeData::Node, span)?;
            let break_stmt_scope = self.synthetic_scope(e, Synthetic::WhileBreak, ScopeData::Node, span)?;
            let break_scope = self.synthetic_scope(e, Synthetic::WhileBreakExpr, ScopeData::Node, span)?;
            let brk = self.push(Expr { kind: ExprKind::Break { label: loop_scope, value: None }, ty: never, temp_scope: OptScope::some(break_scope), bid: OptScope::NONE, span });
            let brk = self.push(Expr { kind: ExprKind::NeverToAny { source: brk }, ty: unit, temp_scope: OptScope::some(break_scope), bid: OptScope::NONE, span });
            let brk = self.scope_wrap(e, break_scope, brk);
            let stmt = self.thir.alloc_stmt(Stmt { kind: StmtKind::Expr { scope: break_stmt_scope, expr: brk } });
            let stmts = self.thir.alloc_list(&[stmt]);
            let else_block = self.thir.alloc_block(Block { targeted_by_break: false, region_scope: else_block_scope, span, stmts, expr: None, safety_mode: BlockSafety::Safe });
            let else_expr = self.push(Expr { kind: ExprKind::Block { block: else_block }, ty: never, temp_scope: OptScope::some(else_scope), bid: OptScope::NONE, span });
            let else_expr = self.push(Expr { kind: ExprKind::NeverToAny { source: else_expr }, ty: unit, temp_scope: OptScope::some(else_scope), bid: OptScope::NONE, span });
            let else_opt = Some(self.scope_wrap(e, else_scope, else_expr));
            let kind = self.if_kind(if_then_scope, cond, then, else_opt);
            let if_id = self.push(self.mk(e, kind, unit));
            let scoped = self.push(self.mk(e, ExprKind::Scope { region_scope: iteration, node: e.0, value: if_id }, unit));
            let block = self.thir.alloc_block(Block { targeted_by_break: false, region_scope: iteration_blocks, span, stmts: List::EMPTY, expr: Some(scoped), safety_mode: BlockSafety::Safe });
            Ok(self.push(self.mk(e, ExprKind::Block { block }, unit)))
        })();
        self.breakables.pop();
        Ok(self.mk(e, ExprKind::Loop { body: built? }, expr_ty))
    }

    // ---------------------------------------------------------------- for

    /// `for pat in head { body }` (rustc_ast_lowering lower_expr_for):
    /// `DropTemps(match IntoIterator::into_iter(head) { mut iter => loop { match Iterator::next(&mut iter) { None => break, Some(pat) => body } } })`
    pub(super) fn for_expr(&mut self, e: ast::ExprId, row: ast::ForRow, expr_ty: TyId) -> BuildResult<Expr> {
        let (tb, tcx) = (self.tb(), self.tcx());
        let span = self.espan(e);
        let unit = self.unit_ty();
        let never = tcx.tys.never;
        let (Some(&(into_def, into_args, iter_ty)), Some(&(next_def, next_args))) = (tb.for_into.get(&row.iter.0), tb.for_next.get(&row.iter.0)) else {
            return self.unresolved(span, "for-loop iterator facts");
        };
        let for_match = self.synthetic_scope(e, Synthetic::ForMatch, ScopeData::Node, span)?;
        let for_arm = self.synthetic_scope(e, Synthetic::ForArm, ScopeData::Node, span)?;
        let for_arm_blocks = self.synthetic_scope(e, Synthetic::ForArm, ScopeData::Destruction, span)?;
        let iteration = self.synthetic_scope(e, Synthetic::Iteration, ScopeData::Node, span)?;
        let for_body = self.synthetic_scope(e, Synthetic::ForBody, ScopeData::Node, span)?;
        let for_body_stmt = self.synthetic_scope(e, Synthetic::ForBody, ScopeData::Destruction, span)?;

        // `IntoIterator::into_iter(<head>)`
        let head = self.mirror_expr(row.iter)?;
        let head_span = self.espan(row.iter);
        let into_ty = self.fn_def_ty(into_def, tcx.tys.list(into_args));
        let fun = self.push(Expr { kind: ExprKind::ZstLiteral { user_ty: OptUserTy::NONE }, ty: into_ty, temp_scope: OptScope::some(for_match), bid: OptScope::NONE, span: head_span });
        let kind = self.call_kind(into_ty, fun, &[head], true, head_span);
        let into_call = self.push(Expr {
            kind,
            ty: iter_ty,
            temp_scope: OptScope::some(for_match), bid: OptScope::NONE,
            span: head_span,
        });
        let into_scope = self.synthetic_scope(e, Synthetic::ForIntoIter, ScopeData::Node, span)?;
        let into_call = self.scope_wrap(e, into_scope, into_call);

        // `mut iter`
        let iter_var = self.synthetic_binding(for_arm);
        let iter_pat = self.binding_pat(iter_var, "iter", iter_ty, true, head_span);
        let iter_pat = self.thir.alloc_pat(iter_pat);

        // `Iterator::next(&mut iter)`
        let opt_ty = self.method_output(next_def, tcx.tys.list(next_args), span)?;
        let next_ty = self.fn_def_ty(next_def, tcx.tys.list(next_args));
        let iter_ref = self.push(Expr { kind: ExprKind::VarRef { id: iter_var }, ty: iter_ty, temp_scope: OptScope::some(for_body_stmt), bid: OptScope::NONE, span: head_span });
        let ref_mut = self.ref_ty(true, iter_ty);
        let borrow = self.push(Expr { kind: ExprKind::Borrow { borrow_kind: BorrowKind::Mut { kind: MutBorrowKind::Default }, arg: iter_ref }, ty: ref_mut, temp_scope: OptScope::some(for_body_stmt), bid: OptScope::NONE, span: head_span });
        // the argument coerces to `&mut Self`: a (two-phase) reborrow of the borrow
        let deref = self.push(Expr { kind: ExprKind::Deref { arg: borrow }, ty: iter_ty, temp_scope: OptScope::some(for_body_stmt), bid: OptScope::NONE, span: head_span });
        let reborrow = self.push(Expr { kind: ExprKind::Borrow { borrow_kind: BorrowKind::Mut { kind: MutBorrowKind::TwoPhaseBorrow }, arg: deref }, ty: ref_mut, temp_scope: OptScope::some(for_body_stmt), bid: OptScope::NONE, span: head_span });
        let next_fun = self.push(Expr { kind: ExprKind::ZstLiteral { user_ty: OptUserTy::NONE }, ty: next_ty, temp_scope: OptScope::some(for_body_stmt), bid: OptScope::NONE, span: head_span });
        let kind = self.call_kind(next_ty, next_fun, &[reborrow], true, head_span);
        let next_call = self.push(Expr {
            kind,
            ty: opt_ty,
            temp_scope: OptScope::some(for_body_stmt), bid: OptScope::NONE,
            span: head_span,
        });
        let next_scope = self.synthetic_scope(e, Synthetic::ForNext, ScopeData::Node, span)?;
        let next_call = self.scope_wrap(e, next_scope, next_call);

        // `None => break`, `Some(<pat>) => <body>`
        self.breakables.push(Breakable { label: row.label.get(), scope: iteration, is_block: false });
        let arms = (|| -> BuildResult<[crate::mir::build::thir::ArmId; 2]> {
            let none_idx = self.lang_variant(DefId(0), LangItem::OptionNone, span)?;
            let some_idx = self.lang_variant(DefId(0), LangItem::OptionSome, span)?;
            let none_pat = self.variant_pat(opt_ty, none_idx, None, span)?;
            let brk = self.push(Expr { kind: ExprKind::Break { label: iteration, value: None }, ty: never, temp_scope: OptScope::some(for_body_stmt), bid: OptScope::NONE, span });
            let none_body = self.push(Expr { kind: ExprKind::NeverToAny { source: brk }, ty: unit, temp_scope: OptScope::some(for_body_stmt), bid: OptScope::NONE, span });
            let none_arm = self.thir.alloc_arm(Arm { pattern: none_pat, guard: None, body: none_body, node: e.0, scope: for_body, span });

            self.pat_hint = self.pat_span(row.pat).lo;
            let user_pat = self.lower_pattern(row.pat)?;
            let some_pat = self.variant_pat(opt_ty, some_idx, Some(user_pat), span)?;
            let body = self.block_expr(e, row.body, unit)?;
            let some_arm = self.thir.alloc_arm(Arm { pattern: some_pat, guard: None, body, node: e.0, scope: for_body, span });
            Ok([none_arm, some_arm])
        })();
        self.breakables.pop();
        let arms = self.thir.alloc_list(&arms?);
        let match_next = self.push(Expr {
            kind: ExprKind::Match { scrutinee: next_call, arms, match_source: MatchSource::ForLoopDesugar },
            ty: unit,
            temp_scope: OptScope::some(for_body_stmt), bid: OptScope::NONE,
            span,
        });
        let stmt = self.thir.alloc_stmt(Stmt { kind: StmtKind::Expr { scope: for_body_stmt, expr: match_next } });
        let stmts = self.thir.alloc_list(&[stmt]);
        let block = self.thir.alloc_block(Block { targeted_by_break: false, region_scope: for_arm_blocks, span, stmts, expr: None, safety_mode: BlockSafety::Safe });
        let loop_body = self.push(Expr { kind: ExprKind::Block { block }, ty: unit, temp_scope: OptScope::some(iteration), bid: OptScope::NONE, span });
        let loop_expr = self.push(Expr { kind: ExprKind::Loop { body: loop_body }, ty: unit, temp_scope: OptScope::some(iteration), bid: OptScope::NONE, span });
        let loop_scoped = self.push(Expr { kind: ExprKind::Scope { region_scope: iteration, node: e.0, value: loop_expr }, ty: unit, temp_scope: OptScope::some(iteration), bid: OptScope::NONE, span });

        // `mut iter => loop { .. }`
        let iter_arm = self.thir.alloc_arm(Arm { pattern: iter_pat, guard: None, body: loop_scoped, node: e.0, scope: for_arm, span });
        let arms = self.thir.alloc_list(&[iter_arm]);
        let outer = self.push(Expr {
            kind: ExprKind::Match { scrutinee: into_call, arms, match_source: MatchSource::ForLoopDesugar },
            ty: unit,
            temp_scope: self.temp_scope(e), bid: self.bid_scope(e),
            span,
        });
        let outer_scoped = self.push(Expr { kind: ExprKind::Scope { region_scope: for_match, node: e.0, value: outer }, ty: unit, temp_scope: self.temp_scope(e), bid: self.bid_scope(e), span });
        // `DropTemps(..)`
        Ok(self.mk(e, ExprKind::Use { source: outer_scoped }, expr_ty))
    }

    // ---------------------------------------------------------------- ?

    /// `expr?` (rustc_ast_lowering lower_expr_try):
    /// `match Try::branch(expr) { Continue(val) => val, Break(residual) => return FromResidual::from_residual(residual) }`
    pub(super) fn try_expr(&mut self, e: ast::ExprId, x: ast::ExprId, expr_ty: TyId) -> BuildResult<Expr> {
        let (tb, tcx, prog) = (self.tb(), self.tcx(), self.prog());
        let span = self.espan(e);
        let never = tcx.tys.never;
        let (Some(&(branch_def, branch_args, flow)), Some(&(from_def, from_args))) = (tb.try_branch.get(&e.0), tb.try_from_residual.get(&e.0)) else {
            return self.unresolved(span, "`?` facts");
        };
        let scope = self.node_scope(Node::Expr(e.0), span)?;
        let TyKind::Adt(flow_adt, flow_args, _) = *tcx.tys.kind(flow) else { return self.unresolved(span, "ControlFlow type") };
        let continue_idx = self.lang_variant(flow_adt, LangItem::ControlFlowContinue, span)?;
        let break_idx = self.lang_variant(flow_adt, LangItem::ControlFlowBreak, span)?;
        let field_ty = |variant: VariantIdx| tcx.field_ty(prog, self.root.cx.env, flow_adt, variant.0, 0, tcx.tys.list(flow_args));
        let (val_ty, residual_ty) = (field_ty(continue_idx), field_ty(break_idx));

        // `Try::branch(<expr>)`
        let arg = self.mirror_expr(x)?;
        let branch_ty = self.fn_def_ty(branch_def, tcx.tys.list(branch_args));
        let fun = self.push(self.mk(e, ExprKind::ZstLiteral { user_ty: OptUserTy::NONE }, branch_ty));
        let kind = self.call_kind(branch_ty, fun, &[arg], true, span);
        let scrutinee = self.push(self.mk(e, kind, flow));
        let branch_scope = self.synthetic_scope(e, Synthetic::TryBranch, ScopeData::Node, span)?;
        let scrutinee = self.scope_wrap(e, branch_scope, scrutinee);

        // `Continue(val) => val`
        let val_var = self.synthetic_binding(scope);
        let val_pat = self.binding_pat(val_var, "val", val_ty, false, span);
        let val_pat = self.thir.alloc_pat(val_pat);
        let continue_pat = self.variant_pat(flow, continue_idx, Some(val_pat), span)?;
        let val = self.push(self.mk(e, ExprKind::VarRef { id: val_var }, val_ty));
        let continue_arm = self.thir.alloc_arm(Arm { pattern: continue_pat, guard: None, body: val, node: e.0, scope, span });

        // `Break(residual) => return FromResidual::from_residual(residual)`
        let residual_var = self.synthetic_binding(scope);
        let residual_pat = self.binding_pat(residual_var, "residual", residual_ty, false, span);
        let residual_pat = self.thir.alloc_pat(residual_pat);
        let break_pat = self.variant_pat(flow, break_idx, Some(residual_pat), span)?;
        let residual = self.push(self.mk(e, ExprKind::VarRef { id: residual_var }, residual_ty));
        let from_ty = self.fn_def_ty(from_def, tcx.tys.list(from_args));
        let from_ret = self.method_output(from_def, tcx.tys.list(from_args), span)?;
        let from_fun = self.push(self.mk(e, ExprKind::ZstLiteral { user_ty: OptUserTy::NONE }, from_ty));
        let kind = self.call_kind(from_ty, from_fun, &[residual], true, span);
        let from_call = self.push(self.mk(e, kind, from_ret));
        let from_scope = self.synthetic_scope(e, Synthetic::TryFromResidual, ScopeData::Node, span)?;
        let from_call = self.scope_wrap(e, from_scope, from_call);
        // (`break` to the innermost `try` block, or `return`)
        let exit = match self.breakables.iter().rev().find(|b| b.is_block && b.label.is_none()) {
            Some(t) => ExprKind::Break { label: t.scope, value: Some(from_call) },
            None => ExprKind::Return { value: Some(from_call) },
        };
        let ret = self.push(self.mk(e, exit, never));
        let ret_any = self.push(self.mk(e, ExprKind::NeverToAny { source: ret }, expr_ty));
        let break_arm = self.thir.alloc_arm(Arm { pattern: break_pat, guard: None, body: ret_any, node: e.0, scope, span });

        let arms = self.thir.alloc_list(&[break_arm, continue_arm]);
        Ok(self.mk(e, ExprKind::Match { scrutinee, arms, match_source: MatchSource::TryDesugar }, expr_ty))
    }

    // ---------------------------------------------------------------- try blocks

    /// `try { stmts; tail }` (rustc_ast_lowering lower_expr_try_block): the block, which the `?`s
    /// inside break out of (try_expr), with `Try::from_output(tail)` as its tail
    /// (`from_output(())` without one).
    pub(super) fn try_block_expr(&mut self, e: ast::ExprId, b: ast::BlockId, expr_ty: TyId) -> BuildResult<Expr> {
        let (tb, tcx) = (self.tb(), self.tcx());
        let span = self.espan(e);
        let Some(&(from_def, from_args, _)) = tb.try_branch.get(&e.0) else { return self.unresolved(span, "`try` block facts") };
        let scope = self.node_scope(Node::Block(b.0), span)?;
        self.breakables.push(Breakable { label: None, scope, is_block: true });
        let block = self.mirror_block_with(b, BlockSafety::Safe, true);
        self.breakables.pop();
        let block = block?;
        let tail = match self.thir.blocks[block.0 as usize].expr {
            Some(t) => t,
            None => {
                let hi = self.ast().block(b).hi;
                let end = self.span(hi.saturating_sub(1), hi);
                self.push(self.mk_at(e, end, ExprKind::Tuple { fields: List::EMPTY }, self.unit_ty()))
            }
        };
        let from_ty = self.fn_def_ty(from_def, tcx.tys.list(from_args));
        let fun = self.push(self.mk(e, ExprKind::ZstLiteral { user_ty: OptUserTy::NONE }, from_ty));
        let kind = self.call_kind(from_ty, fun, &[tail], true, span);
        let call = self.push(self.mk(e, kind, expr_ty));
        let call_scope = self.synthetic_scope(e, Synthetic::TryFromOutput, ScopeData::Node, span)?;
        let call = self.scope_wrap(e, call_scope, call);
        self.thir.blocks[block.0 as usize].expr = Some(call);
        Ok(self.mk(e, ExprKind::Block { block }, expr_ty))
    }

    // ---------------------------------------------------------------- destructuring assignment

    /// `(a, b) = rhs` (rustc_ast_lowering lower_expr_assign):
    /// `{ let (lhs0, lhs1) = rhs; a = lhs0; b = lhs1; }`
    pub(super) fn destructuring_assign(&mut self, e: ast::ExprId, lhs: ast::ExprId, rhs: ast::ExprId, expr_ty: TyId) -> BuildResult<Expr> {
        let span = self.espan(e);
        let unit = self.unit_ty();
        let block_scope = self.synthetic_scope(e, Synthetic::AssignBlock, ScopeData::Node, span)?;
        let remainder_scope = self.synthetic_scope(e, Synthetic::AssignBlock, ScopeData::Remainder(0), span)?;
        let init_scope = self.synthetic_scope(e, Synthetic::AssignLet, ScopeData::Node, span)?;
        let rhs_ty = self.ety_adjusted(rhs)?;
        let initializer = self.mirror_expr(rhs)?;
        let mut leaves = Vec::new();
        let pattern = self.assignee_pat(lhs, rhs_ty, remainder_scope, &mut leaves)?;
        let row = self.thir.alloc_let(LetStmt { remainder_scope, init_scope, pattern, initializer: Some(initializer), else_block: None, node: e.0, span, super_: false });
        let stmts = self.thir.open_list();
        let stmt = self.thir.alloc_stmt(Stmt { kind: StmtKind::Let(row) });
        self.thir.push_elem(&stmts, stmt);
        for (leaf, var, ty) in leaves {
            let leaf_span = self.espan(leaf);
            let scope = self.synthetic_scope(leaf, Synthetic::Assignment, ScopeData::Node, leaf_span)?;
            let target = self.mirror_expr(leaf)?;
            // `a = lhs0` coerces `lhs0` to the assignee's type (typeck's ASSIGN_VALUE_KEY entry)
            let mut value = self.mk_at(leaf, leaf_span, ExprKind::VarRef { id: var }, ty);
            for adjustment in self.value_adjustments_at(leaf.0 | crate::typeck::ASSIGN_VALUE_KEY, ty) {
                value = self.apply_adjustment(leaf, value, adjustment, false)?;
            }
            let value = self.push(value);
            let assign = self.push(self.mk_at(leaf, leaf_span, ExprKind::Assign { lhs: target, rhs: value }, unit));
            let stmt = self.thir.alloc_stmt(Stmt { kind: StmtKind::Expr { scope, expr: assign } });
            self.thir.push_elem(&stmts, stmt);
        }
        let stmts = self.thir.close_list(stmts);
        let block = self.thir.alloc_block(Block { targeted_by_break: false, region_scope: block_scope, span, stmts, expr: None, safety_mode: BlockSafety::Safe });
        Ok(self.mk(e, ExprKind::Block { block }, expr_ty))
    }

    fn is_rest_assignee(&self, x: ast::ExprId) -> bool {
        let ast = self.ast();
        let x = super::strip_paren(ast, x);
        matches!(ast.expr(x).kind(), A::Range(ast::OptExprId::NONE, ast::OptExprId::NONE, false))
    }

    /// The pattern the assignee `a` of type `ty` destructures with; each plain assignee becomes a
    /// fresh by-value binding recorded in `leaves`.
    fn assignee_pat(&mut self, a: ast::ExprId, ty: TyId, scope: ScopeId, leaves: &mut Vec<(ast::ExprId, LocalVarId, TyId)>) -> BuildResult<PatId> {
        let (ast, tcx, prog) = (self.ast(), self.tcx(), self.prog());
        let span = self.espan(a);
        let kind = match ast.expr(a).kind() {
            // `(..)`: the empty tuple pattern with a rest, not an assignment to `..`
            A::Paren(x) if self.is_rest_assignee(x) => match *tcx.tys.kind(ty) {
                TyKind::Tuple(_) => PatKind::Leaf { subpatterns: List::EMPTY },
                _ => return self.unresolved(span, "tuple assignee of a non-tuple type"),
            },
            A::Paren(x) => return self.assignee_pat(x, ty, scope, leaves),
            A::Underscore => PatKind::Wild,
            A::Tuple(elems) => {
                let TyKind::Tuple(l) = *tcx.tys.kind(ty) else { return self.unresolved(span, "tuple assignee of a non-tuple type") };
                let tys = tcx.tys.list(l).to_vec();
                let xs = ast.list(elems);
                let rest = xs.iter().position(|&x| self.is_rest_assignee(x));
                let subpatterns = self.thir.open_list();
                for (i, &x) in xs.iter().enumerate() {
                    if Some(i) == rest {
                        continue;
                    }
                    let fi = match rest {
                        Some(r) if i > r => tys.len() - (xs.len() - i),
                        _ => i,
                    };
                    let Some(&ft) = tys.get(fi) else { return self.unresolved(span, "tuple assignee arity") };
                    let pattern = self.assignee_pat(x, ft, scope, leaves)?;
                    self.thir.push_elem(&subpatterns, FieldPat { field: FieldIdx(fi as u32), pattern });
                }
                PatKind::Leaf { subpatterns: self.thir.close_list(subpatterns) }
            }
            A::Array(elems) => {
                let (elem, array_len) = match *tcx.tys.kind(ty) {
                    TyKind::Slice(e) => (e, None),
                    TyKind::Array(e, len) => match len.try_to_target_usize(&tcx.tys) {
                        Some(len) => (e, Some(len)),
                        None => return self.unresolved(span, "array length of an assignee"),
                    },
                    _ => return self.unresolved(span, "array assignee of a non-sequence type"),
                };
                let xs = ast.list(elems);
                let rest = xs.iter().position(|&x| self.is_rest_assignee(x));
                let (before, after) = match rest {
                    Some(r) => (&xs[..r], &xs[r + 1..]),
                    None => (xs, &xs[..0]),
                };
                let prefix = self.thir.open_list();
                for &x in before {
                    let pat = self.assignee_pat(x, elem, scope, leaves)?;
                    self.thir.push_elem(&prefix, pat);
                }
                let prefix = self.thir.close_list(prefix);
                let suffix = self.thir.open_list();
                for &x in after {
                    let pat = self.assignee_pat(x, elem, scope, leaves)?;
                    self.thir.push_elem(&suffix, pat);
                }
                let suffix = self.thir.close_list(suffix);
                let slice = rest.map(|r| {
                    let fixed = (before.len() + after.len()) as u64;
                    let sub_ty = match array_len {
                        Some(n) => tcx.tys.intern(TyKind::Array(elem, tcx.tys.const_usize(n.saturating_sub(fixed)))),
                        None => tcx.tys.intern(TyKind::Slice(elem)),
                    };
                    let span = self.espan(xs[r]);
                    self.thir.alloc_pat(Pat { ty: sub_ty, span, kind: PatKind::Wild })
                });
                let slice = OptPatId::from(slice);
                match array_len {
                    None => PatKind::Slice { prefix, slice, suffix },
                    Some(_) => PatKind::Array { prefix, slice, suffix },
                }
            }
            A::Call(f, args) => {
                let Some(Res::Def(d)) = self.tb().res.get(&a.0).copied() else { return self.unresolved(span, "constructor assignee") };
                let _ = f;
                let TyKind::Adt(adt, gargs, _) = *tcx.tys.kind(ty) else { return self.unresolved(span, "constructor assignee of a non-ADT type") };
                let variant = if prog.def(d).kind == DefKind::Variant { prog.def(d).sub } else { 0 };
                let nf = self.adt_variant_fields(adt, variant);
                let xs = ast.list(args);
                let rest = xs.iter().position(|&x| self.is_rest_assignee(x));
                let subpatterns = self.thir.open_list();
                for (i, &x) in xs.iter().enumerate() {
                    if Some(i) == rest {
                        continue;
                    }
                    let fi = match rest {
                        Some(r) if i > r => nf - (xs.len() - i),
                        _ => i,
                    };
                    let ft = self.field_type(adt, variant, fi as u32, gargs);
                    let pattern = self.assignee_pat(x, ft, scope, leaves)?;
                    self.thir.push_elem(&subpatterns, FieldPat { field: FieldIdx(fi as u32), pattern });
                }
                let subpatterns = self.thir.close_list(subpatterns);
                return self.lower_variant_or_leaf(crate::typeck::user_types::UserTypeKey::Expr(a.0), ty, Some(d), subpatterns, span);
            }
            A::Struct(row) => {
                let Some(Res::Def(d)) = self.tb().res.get(&a.0).copied() else { return self.unresolved(span, "struct assignee") };
                let TyKind::Adt(adt, gargs, _) = *tcx.tys.kind(ty) else { return self.unresolved(span, "struct assignee of a non-ADT type") };
                let variant = if prog.def(d).kind == DefKind::Variant { prog.def(d).sub } else { 0 };
                let subpatterns = self.thir.open_list();
                for f in ast.list(ast.row(row).fields()) {
                    let Some(fi) = self.field_index(adt, variant, f.name) else { return self.unresolved(span, "unknown field in a struct assignee") };
                    let ft = self.field_type(adt, variant, fi, gargs);
                    let pattern = self.assignee_pat(f.expr, ft, scope, leaves)?;
                    self.thir.push_elem(&subpatterns, FieldPat { field: FieldIdx(fi), pattern });
                }
                let subpatterns = self.thir.close_list(subpatterns);
                return self.lower_variant_or_leaf(crate::typeck::user_types::UserTypeKey::Expr(a.0), ty, Some(d), subpatterns, span);
            }
            _ => {
                let var = self.synthetic_binding(scope);
                leaves.push((a, var, ty));
                let pat = self.binding_pat(var, "lhs", ty, false, span);
                return Ok(self.thir.alloc_pat(pat));
            }
        };
        Ok(self.thir.alloc_pat(Pat { ty, span, kind }))
    }

    fn field_type(&self, adt: DefId, variant: u32, field: u32, gargs: crate::types::TyList) -> TyId {
        let tcx = self.tcx();
        self.normalize(tcx.field_ty(self.prog(), self.root.cx.env, adt, variant, field, tcx.tys.list(gargs)))
    }

    // ---------------------------------------------------------------- await

    /// `x.await` (rustc_ast_lowering lower_expr_await):
    /// ```text
    /// match IntoFuture::into_future(<x>) {
    ///     mut __awaitee => loop {
    ///         match unsafe { Future::poll(Pin::new_unchecked(&mut __awaitee), get_context(task_context)) } {
    ///             Poll::Ready(result) => break result,
    ///             Poll::Pending => {}
    ///         }
    ///         task_context = yield ();
    ///     }
    /// }
    /// ```
    /// (the `unsafe` block carries no scope in Relax's tree and no safety checking runs on THIR).
    pub(super) fn await_expr(&mut self, e: ast::ExprId, x: ast::ExprId, expr_ty: TyId) -> BuildResult<Expr> {
        let tcx = self.tcx();
        let span = self.espan(e);
        let (unit, never) = (self.unit_ty(), tcx.tys.never);
        let Some(task_context) = self.task_context else { return self.unresolved(span, "await outside a coroutine") };
        let resume_ty = self.resume_ty(span)?;
        let item = |this: &Self, item: LangItem| match tcx.lang_items.get(item) {
            Some(def) => Ok(def),
            None => this.unresolved(span, "await lang item"),
        };
        let (into_future, poll, new_unchecked, get_context) = (
            item(self, LangItem::IntoFutureIntoFuture)?,
            item(self, LangItem::FuturePoll)?,
            item(self, LangItem::PinNewUnchecked)?,
            item(self, LangItem::GetContext)?,
        );
        let arm_scope = self.synthetic_scope(e, Synthetic::AwaitArm, ScopeData::Node, span)?;
        let loop_scope = self.synthetic_scope(e, Synthetic::AwaitLoop, ScopeData::Node, span)?;
        let body_scope = self.synthetic_scope(e, Synthetic::AwaitBody, ScopeData::Node, span)?;
        let poll_scope = self.synthetic_scope(e, Synthetic::AwaitPoll, ScopeData::Node, span)?;
        let ready_scope = self.synthetic_scope(e, Synthetic::AwaitReady, ScopeData::Node, span)?;
        let pending_scope = self.synthetic_scope(e, Synthetic::AwaitPending, ScopeData::Node, span)?;
        let yield_scope = self.synthetic_scope(e, Synthetic::AwaitYield, ScopeData::Node, span)?;

        // `IntoFuture::into_future(<x>)`
        let operand_ty = self.ety_adjusted(x)?;
        let operand = self.mirror_expr(x)?;
        let into_ty = self.fn_def_ty(into_future, &[operand_ty]);
        let awaitee_ty = self.method_output(into_future, &[operand_ty], span)?;
        let outer_temp = self.temp_scope(e);
        let fun = self.push(Expr { kind: ExprKind::ZstLiteral { user_ty: OptUserTy::NONE }, ty: into_ty, temp_scope: outer_temp, bid: OptScope::NONE, span });
        let kind = self.call_kind(into_ty, fun, &[operand], true, span);
        let scrutinee = self.push(Expr {
            kind,
            ty: awaitee_ty,
            temp_scope: outer_temp, bid: OptScope::NONE,
            span,
        });
        let into_scope = self.synthetic_scope(e, Synthetic::AwaitIntoFuture, ScopeData::Node, span)?;
        let scrutinee = self.scope_wrap(e, into_scope, scrutinee);

        // `mut __awaitee`
        let awaitee = self.synthetic_binding(arm_scope);
        let awaitee_pat = self.binding_pat(awaitee, "__awaitee", awaitee_ty, true, span);
        let awaitee_pat = self.thir.alloc_pat(awaitee_pat);

        // `Future::poll(Pin::new_unchecked(&mut __awaitee), get_context(task_context))`
        let at = OptScope::some(poll_scope);
        let ref_mut = self.ref_ty(true, awaitee_ty);
        let awaitee_ref = self.push(Expr { kind: ExprKind::VarRef { id: awaitee }, ty: awaitee_ty, temp_scope: at, bid: OptScope::NONE, span });
        let borrow = self.push(Expr { kind: ExprKind::Borrow { borrow_kind: BorrowKind::Mut { kind: MutBorrowKind::Default }, arg: awaitee_ref }, ty: ref_mut, temp_scope: at, bid: OptScope::NONE, span });
        let new_ty = self.fn_def_ty(new_unchecked, &[ref_mut]);
        let pinned_ty = self.method_output(new_unchecked, &[ref_mut], span)?;
        let new_fun = self.push(Expr { kind: ExprKind::ZstLiteral { user_ty: OptUserTy::NONE }, ty: new_ty, temp_scope: at, bid: OptScope::NONE, span });
        let kind = self.call_kind(new_ty, new_fun, &[borrow], true, span);
        let pinned = self.push(Expr { kind, ty: pinned_ty, temp_scope: at, bid: OptScope::NONE, span });
        let pinned_scope = self.synthetic_scope(e, Synthetic::AwaitNewUnchecked, ScopeData::Node, span)?;
        let pinned = self.scope_wrap(e, pinned_scope, pinned);
        let ctx_arg = self.push(Expr { kind: ExprKind::VarRef { id: task_context }, ty: resume_ty, temp_scope: at, bid: OptScope::NONE, span });
        let ctx_ty = self.fn_def_ty(get_context, &[]);
        let context_ty = self.method_output(get_context, &[], span)?;
        let ctx_fun = self.push(Expr { kind: ExprKind::ZstLiteral { user_ty: OptUserTy::NONE }, ty: ctx_ty, temp_scope: at, bid: OptScope::NONE, span });
        let kind = self.call_kind(ctx_ty, ctx_fun, &[ctx_arg], true, span);
        let context = self.push(Expr { kind, ty: context_ty, temp_scope: at, bid: OptScope::NONE, span });
        let context_scope = self.synthetic_scope(e, Synthetic::AwaitGetContext, ScopeData::Node, span)?;
        let context = self.scope_wrap(e, context_scope, context);
        let poll_ty = self.fn_def_ty(poll, &[awaitee_ty]);
        let poll_result_ty = self.method_output(poll, &[awaitee_ty], span)?;
        let poll_fun = self.push(Expr { kind: ExprKind::ZstLiteral { user_ty: OptUserTy::NONE }, ty: poll_ty, temp_scope: at, bid: OptScope::NONE, span });
        let kind = self.call_kind(poll_ty, poll_fun, &[pinned, context], true, span);
        let poll_call = self.push(Expr { kind, ty: poll_result_ty, temp_scope: at, bid: OptScope::NONE, span });
        let poll_call_scope = self.synthetic_scope(e, Synthetic::AwaitPollCall, ScopeData::Node, span)?;
        let poll_call = self.scope_wrap(e, poll_call_scope, poll_call);

        // `Poll::Ready(result) => break result`, `Poll::Pending => {}`
        let ready_idx = self.lang_variant(DefId(0), LangItem::PollReady, span)?;
        let pending_idx = self.lang_variant(DefId(0), LangItem::PollPending, span)?;
        let result = self.synthetic_binding(ready_scope);
        let result_pat = self.binding_pat(result, "result", expr_ty, false, span);
        let result_pat = self.thir.alloc_pat(result_pat);
        let ready_pat = self.variant_pat(poll_result_ty, ready_idx, Some(result_pat), span)?;
        let result_ref = self.push(Expr { kind: ExprKind::VarRef { id: result }, ty: expr_ty, temp_scope: OptScope::some(ready_scope), bid: OptScope::NONE, span });
        let brk = self.push(Expr { kind: ExprKind::Break { label: loop_scope, value: Some(result_ref) }, ty: never, temp_scope: OptScope::some(ready_scope), bid: OptScope::NONE, span });
        let ready_body = self.push(Expr { kind: ExprKind::NeverToAny { source: brk }, ty: unit, temp_scope: OptScope::some(ready_scope), bid: OptScope::NONE, span });
        let ready_arm = self.thir.alloc_arm(Arm { pattern: ready_pat, guard: None, body: ready_body, node: e.0, scope: ready_scope, span });
        let pending_pat = self.variant_pat(poll_result_ty, pending_idx, None, span)?;
        let pending_body = self.push(Expr { kind: ExprKind::Tuple { fields: List::EMPTY }, ty: unit, temp_scope: OptScope::some(pending_scope), bid: OptScope::NONE, span });
        let pending_arm = self.thir.alloc_arm(Arm { pattern: pending_pat, guard: None, body: pending_body, node: e.0, scope: pending_scope, span });
        let arms = self.thir.alloc_list(&[ready_arm, pending_arm]);
        let inner_match = self.push(Expr {
            kind: ExprKind::Match { scrutinee: poll_call, arms, match_source: MatchSource::AwaitDesugar },
            ty: unit,
            temp_scope: at, bid: OptScope::NONE,
            span,
        });
        let poll_stmt = self.thir.alloc_stmt(Stmt { kind: StmtKind::Expr { scope: poll_scope, expr: inner_match } });

        // `task_context = yield ();`
        let yt = OptScope::some(yield_scope);
        let unit_value = self.push(Expr { kind: ExprKind::Tuple { fields: List::EMPTY }, ty: unit, temp_scope: yt, bid: OptScope::NONE, span });
        let yielded = self.push(Expr { kind: ExprKind::Yield { value: unit_value }, ty: resume_ty, temp_scope: yt, bid: OptScope::NONE, span });
        let target = self.push(Expr { kind: ExprKind::VarRef { id: task_context }, ty: resume_ty, temp_scope: yt, bid: OptScope::NONE, span });
        let assign = self.push(Expr { kind: ExprKind::Assign { lhs: target, rhs: yielded }, ty: unit, temp_scope: yt, bid: OptScope::NONE, span });
        let yield_stmt = self.thir.alloc_stmt(Stmt { kind: StmtKind::Expr { scope: yield_scope, expr: assign } });

        // `loop { .. }`
        let stmts = self.thir.alloc_list(&[poll_stmt, yield_stmt]);
        let block = self.thir.alloc_block(Block { targeted_by_break: false, region_scope: body_scope, span, stmts, expr: None, safety_mode: BlockSafety::Safe });
        let loop_body = self.push(Expr { kind: ExprKind::Block { block }, ty: unit, temp_scope: OptScope::some(loop_scope), bid: OptScope::NONE, span });
        let loop_expr = self.push(Expr { kind: ExprKind::Loop { body: loop_body }, ty: expr_ty, temp_scope: OptScope::some(loop_scope), bid: OptScope::NONE, span });
        let loop_scoped = self.push(Expr { kind: ExprKind::Scope { region_scope: loop_scope, node: e.0, value: loop_expr }, ty: expr_ty, temp_scope: OptScope::some(arm_scope), bid: OptScope::NONE, span });

        // `mut __awaitee => loop { .. }`
        let awaitee_arm = self.thir.alloc_arm(Arm { pattern: awaitee_pat, guard: None, body: loop_scoped, node: e.0, scope: arm_scope, span });
        let arms = self.thir.alloc_list(&[awaitee_arm]);
        Ok(self.mk(e, ExprKind::Match { scrutinee, arms, match_source: MatchSource::AwaitDesugar }, expr_ty))
    }

    // ---------------------------------------------------------------- builtin macros

    pub(super) fn mac_expr(&mut self, e: ast::ExprId, m: ast::MacCall, expr_ty: TyId) -> BuildResult<Expr> {
        let (ast, file) = (self.ast(), self.file());
        let span = self.espan(e);
        let name = ast.segs(m.path.segs).last().map(|s| file.seg_text(*s)).unwrap_or("");
        if name == "cfg" {
            // rustc_builtin_macros cfg.rs expand_cfg: the literal the crate's cfg gives. Const
            // evaluation runs this body (array lengths, `const _: () = assert!(cfg!(..))`); MIR
            // building keeps both arms of an `if` on it, so borrowck still sees both.
            let prog = self.prog();
            let file = self.tb().file;
            let cfg = &prog.crates[prog.file_crate[file as usize] as usize].cfg;
            let on = crate::cfg::eval_tokens(prog.src(file), m.toks.lo as usize, m.toks.hi as usize, cfg);
            return Ok(self.lit_bool(e, on, span));
        }
        if m.args == ast::NO_MAC_ARGS {
            return self.unresolved(span, "macro without parsed arguments");
        }
        let margs = *ast.mac_arg(m.args);
        let xs: Vec<ast::ExprId> = ast.list(margs.exprs).to_vec();
        // `debug_assert*!(..)` is `if cfg!(debug_assertions) { assert*!(..) }`
        let debug = name.starts_with("debug_assert");
        let base = if debug { &name["debug_".len()..] } else { name };
        let inner_ty = if debug { self.unit_ty() } else { expr_ty };
        let inner = match base {
            "matches" => return self.matches_macro(e, &xs, margs.pat.get(), margs.guard.get(), expr_ty),
            "assert" => {
                let Some(&cond) = xs.first() else { return self.unresolved(span, "assert without a condition") };
                let branch = self.synthetic_scope(e, Synthetic::MacroBranch, ScopeData::Destruction, span)?;
                let branch_block = self.synthetic_scope(e, Synthetic::MacroBranch, ScopeData::Node, span)?;
                let stmt_scope = self.synthetic_scope(e, Synthetic::MacroStatement, ScopeData::Node, span)?;
                let cond = self.mirror_expr(cond)?;
                let not = self.push(self.mk(e, ExprKind::Unary { op: crate::mir::UnOp::Not, arg: cond }, self.bool_ty()));
                let unit = self.unit_ty();
                let then = self.fmt_block(e, &xs[1..], stmt_scope, branch_block, true, unit)?;
                let kind = self.if_kind(branch, not, then, None);
                self.mk(e, kind, inner_ty)
            }
            "assert_eq" | "assert_ne" => {
                let stmt_scope = self.synthetic_scope(e, Synthetic::MacroStatement, ScopeData::Node, span)?;
                let blocks = self.synthetic_scope(e, Synthetic::MacroStatement, ScopeData::Destruction, span)?;
                let block = self.fmt_block(e, &xs, stmt_scope, blocks, false, inner_ty)?;
                self.thir[block]
            }
            "print" | "println" | "eprint" | "eprintln" | "panic" | "unreachable" | "todo" | "unimplemented" => {
                let diverges = matches!(base, "panic" | "unreachable" | "todo" | "unimplemented");
                let stmt_scope = self.synthetic_scope(e, Synthetic::MacroStatement, ScopeData::Node, span)?;
                let blocks = self.synthetic_scope(e, Synthetic::MacroStatement, ScopeData::Destruction, span)?;
                let block = self.fmt_block(e, &xs, stmt_scope, blocks, diverges, inner_ty)?;
                self.thir[block]
            }
            "asm" | "naked_asm" => return Err(self.error(span, crate::mir::build::UnsupportedReason::InlineAsm)),
            _ => return self.not_built(span, "this builtin macro"),
        };
        if !debug {
            return Ok(inner);
        }
        let unit = self.unit_ty();
        let branch = self.synthetic_scope(e, Synthetic::DebugBranch, ScopeData::Destruction, span)?;
        let branch_block = self.synthetic_scope(e, Synthetic::DebugBranch, ScopeData::Node, span)?;
        // `cfg!(debug_assertions)`: the crate's value, so a release const skips the assertion
        let prog = self.prog();
        let on = prog.crates[prog.file_crate[self.tb().file as usize] as usize].cfg.holds("debug_assertions");
        let cond = self.lit_bool(e, on, span);
        let cond = self.push(cond);
        let inner = self.push(inner);
        let block = self.thir.alloc_block(Block { targeted_by_break: false, region_scope: branch_block, span, stmts: List::EMPTY, expr: Some(inner), safety_mode: BlockSafety::Safe });
        let then = self.push(self.mk(e, ExprKind::Block { block }, unit));
        let kind = self.if_kind(branch, cond, then, None);
        Ok(self.mk(e, kind, expr_ty))
    }

    /// `{ &arg; &arg; ..; <unreachable>? }`: the format arguments are borrowed (`format_args!` takes
    /// `&arg`), by statement; a string literal is not a place. A panicking macro ends in `Unreachable`.
    fn fmt_block(&mut self, e: ast::ExprId, args: &[ast::ExprId], stmt_scope: ScopeId, blocks: ScopeId, diverges: bool, ty: TyId) -> BuildResult<ExprId> {
        let (tb, ast) = (self.tb(), self.ast());
        let span = self.espan(e);
        let stmts = self.thir.open_list();
        let borrow_stmt = |this: &mut Self, arg: ExprId, arg_ty: TyId, arg_span: Span| {
            let ref_ty = this.ref_ty(false, arg_ty);
            let borrow = this.push(Expr { kind: ExprKind::Borrow { borrow_kind: BorrowKind::Shared, arg }, ty: ref_ty, temp_scope: OptScope::some(stmt_scope), bid: OptScope::NONE, span: arg_span });
            let _ = arg_span;
            let stmt = this.thir.alloc_stmt(Stmt { kind: StmtKind::Expr { scope: stmt_scope, expr: borrow } });
            this.thir.push_elem(&stmts, stmt);
        };
        for &x in args {
            if matches!(ast.expr(super::strip_paren(ast, x)).kind(), A::Lit(_)) {
                continue;
            }
            let arg_ty = self.ety_adjusted(x)?;
            let arg = self.mirror_expr(x)?;
            borrow_stmt(self, arg, arg_ty, self.espan(x));
        }
        // inline `{name}` arguments
        let named: Vec<(crate::program::Sym, crate::typeck::Res)> = tb.fmt_named.iter().filter(|((node, _), _)| *node == e.0).map(|((_, sym), res)| (*sym, *res)).collect();
        for (_, res) in named {
            if let crate::typeck::Res::Local(index) = res {
                let var = LocalVarId(index);
                let ty = tb.locals[index as usize].ty;
                let kind = if self.is_upvar(index) { ExprKind::UpvarRef { var } } else { ExprKind::VarRef { id: var } };
                let arg = self.push(Expr { kind, ty, temp_scope: OptScope::some(stmt_scope), bid: OptScope::NONE, span });
                borrow_stmt(self, arg, ty, span);
            }
        }
        let stmts = self.thir.close_list(stmts);
        let tail = if diverges {
            let never = self.tcx().tys.never;
            Some(self.push(Expr { kind: ExprKind::Unreachable, ty: never, temp_scope: OptScope::some(stmt_scope), bid: OptScope::NONE, span }))
        } else {
            None
        };
        let block = self.thir.alloc_block(Block { targeted_by_break: false, region_scope: blocks, span, stmts, expr: tail, safety_mode: BlockSafety::Safe });
        Ok(self.push(self.mk(e, ExprKind::Block { block }, ty)))
    }

    /// `matches!(x, pat if guard)` is `match x { pat if guard => true, _ => false }`.
    fn matches_macro(&mut self, e: ast::ExprId, xs: &[ast::ExprId], pat: Option<ast::PatId>, guard: Option<ast::ExprId>, expr_ty: TyId) -> BuildResult<Expr> {
        let span = self.espan(e);
        let (Some(&x), Some(pat)) = (xs.first(), pat) else { return self.unresolved(span, "matches! arguments") };
        let arm_scope = self.synthetic_scope(e, Synthetic::MacroArm, ScopeData::Node, span)?;
        let scrutinee_ty = self.ety_adjusted(x)?;
        let scrutinee = self.mirror_expr(x)?;
        self.pat_hint = span.lo;
        let pattern = self.lower_pattern(pat)?;
        let guard = match guard {
            Some(g) => Some(self.mirror_expr(g)?),
            None => None,
        };
        let yes = self.lit_bool(e, true, span);
        let yes = self.push(yes);
        let first = self.thir.alloc_arm(Arm { pattern, guard, body: yes, node: e.0, scope: arm_scope, span });
        let no = self.lit_bool(e, false, span);
        let no = self.push(no);
        let wild = self.thir.alloc_pat(Pat { ty: scrutinee_ty, span, kind: PatKind::Wild });
        let second = self.thir.alloc_arm(Arm { pattern: wild, guard: None, body: no, node: e.0, scope: arm_scope, span });
        let arms = self.thir.alloc_list(&[first, second]);
        Ok(self.mk(e, ExprKind::Match { scrutinee, arms, match_source: MatchSource::Normal }, expr_ty))
    }
}
