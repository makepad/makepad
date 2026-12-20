#![forbid(unsafe_code)]

//! Folds array sizes inside function bodies to integer literals, so later
//! stages never need the block-scoped constants those sizes may name.

use std::collections::HashMap;

use crate::glsl_ast::*;
use crate::glsl_check_reflect::{collect_consts, eval_const_i64};
use crate::glsl_keywords::{builtin_int_const, BUILTIN_INT_CONSTS};

type Consts = HashMap<String, i64>;

/// The integer constants visible at global scope: built-in limits and global `const`s.
pub(crate) fn global_consts(unit: &GlslUnit, es3: bool, draw_buffers: bool) -> Consts {
    let mut consts: Consts = BUILTIN_INT_CONSTS
        .iter()
        .filter_map(|name| Some((name.to_string(), builtin_int_const(name, es3, draw_buffers)?)))
        .collect();
    collect_consts(unit, &mut consts);
    consts
}

pub(crate) fn fold_local_array_sizes(unit: &mut GlslUnit, consts: &Consts) {
    for decl in &mut unit.decls {
        let GlslDecl::Function(func) = decl else { continue };
        let Some(body) = &mut func.body else { continue };
        let mut env = consts.clone();
        for p in &func.params {
            env.remove(&p.name);
        }
        fold_stmts(body, &mut env);
    }
}

fn fold_stmts(stmts: &mut [GlslStmt], env: &mut Consts) {
    for s in stmts {
        fold_stmt(s, env);
    }
}

fn fold_scoped(stmt: &mut GlslStmt, env: &Consts) {
    let mut inner = env.clone();
    fold_stmt(stmt, &mut inner);
}

fn fold_stmt(stmt: &mut GlslStmt, env: &mut Consts) {
    match stmt {
        GlslStmt::Block(list) => {
            let mut inner = env.clone();
            fold_stmts(list, &mut inner);
        }
        GlslStmt::VarDecl(vars) => {
            for v in vars {
                fold_len(&mut v.ty.array_len, env);
                if let Some(init) = &mut v.init {
                    fold_expr(init, env);
                }
                let value = if v.qualifiers.is_const { v.init.as_ref().and_then(|i| eval_const_i64(i, env)) } else { None };
                match value {
                    Some(value) => env.insert(v.name.clone(), value),
                    None => env.remove(&v.name),
                };
            }
        }
        GlslStmt::Expr(e) => fold_expr(e, env),
        GlslStmt::If { cond, then_br, else_br } => {
            fold_expr(cond, env);
            fold_scoped(then_br, env);
            if let Some(e) = else_br {
                fold_scoped(e, env);
            }
        }
        GlslStmt::For { init, cond, step, body } => {
            let mut inner = env.clone();
            if let Some(i) = init {
                fold_stmt(i, &mut inner);
            }
            for e in cond.iter_mut().chain(step.iter_mut()) {
                fold_expr(e, &inner);
            }
            fold_scoped(body, &inner);
        }
        GlslStmt::While { cond, body } | GlslStmt::DoWhile { body, cond } => {
            fold_expr(cond, env);
            fold_scoped(body, env);
        }
        GlslStmt::Switch { expr, cases } => {
            fold_expr(expr, env);
            let mut inner = env.clone();
            for case in cases {
                fold_stmts(&mut case.stmts, &mut inner);
            }
        }
        GlslStmt::Return(Some(e)) => fold_expr(e, env),
        GlslStmt::Return(None) | GlslStmt::Empty | GlslStmt::Precision(..) | GlslStmt::Break | GlslStmt::Continue | GlslStmt::Discard => {}
    }
}

fn fold_len(len: &mut Option<Box<GlslExpr>>, env: &Consts) {
    let Some(len) = len else { return };
    if let Some(value) = eval_const_i64(len, env) {
        len.kind = GlslExprKind::IntLit(value);
    }
}

fn fold_expr(expr: &mut GlslExpr, env: &Consts) {
    expr.visit_values_mut(|kind| {
        if let GlslExprKind::ArrayCtor { len, .. } = kind {
            fold_len(len, env);
        }
    });
}
