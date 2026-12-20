#![forbid(unsafe_code)]

//! Samplers are bindings, not values: a sampler held in a struct is hoisted out of it. A
//! uniform of such a struct declares one sampler uniform per sampler it holds, named by its
//! access path (`u.s`, `u[1].s`); a function parameter of such a struct gains one sampler
//! parameter per sampler, and calls pass the matching paths of their argument. A struct left
//! without fields disappears, with the variables, parameters and arguments of its type.

use std::collections::HashMap;

use makepad_web_types::GpuError;

use crate::glsl_ast::*;
use crate::glsl_check_reflect::eval_const_i64;

#[derive(Clone, PartialEq)]
enum Seg {
    Field(String),
    Index(i64),
}

/// One sampler (or sampler array) inside a struct, by its path from the struct value.
#[derive(Clone)]
struct Leaf {
    path: Vec<Seg>,
    ty: GlslTypeSpec,
}

/// The samplers hoisted out of a struct type or out of a variable of it.
#[derive(Clone, Default)]
struct Hoist {
    leaves: Vec<Leaf>,
    /// Nothing but samplers was in it.
    empty: bool,
}

fn err(msg: &str) -> GpuError {
    GpuError::ShaderCompile(msg.into())
}

fn path_name(root: &str, path: &[Seg]) -> String {
    let mut name = root.to_string();
    for seg in path {
        match seg {
            Seg::Field(f) => {
                name.push('.');
                name.push_str(f);
            }
            Seg::Index(i) => name.push_str(&format!("[{i}]")),
        }
    }
    name
}

fn path_expr(root: &GlslExpr, path: &[Seg]) -> GlslExpr {
    let span = root.span;
    path.iter().fold(root.clone(), |e, seg| {
        let kind = match seg {
            Seg::Field(f) => GlslExprKind::Field(Box::new(e), f.clone()),
            Seg::Index(i) => GlslExprKind::Index(Box::new(e), Box::new(GlslExpr { kind: GlslExprKind::IntLit(*i), span })),
        };
        GlslExpr { kind, span }
    })
}

/// The samplers a variable of type `ty` holds, by their paths from the variable.
fn hoist_of(ty: &GlslTypeSpec, structs: &HashMap<String, Hoist>, consts: &HashMap<String, i64>) -> Result<Option<Hoist>, GpuError> {
    let GlslBaseType::Struct(name) = &ty.base else { return Ok(None) };
    let Some(inner) = structs.get(name) else { return Ok(None) };
    let Some(len) = &ty.array_len else { return Ok(Some(inner.clone())) };
    let len = eval_const_i64(len, consts)
        .filter(|n| (1..=4096).contains(n))
        .ok_or_else(|| err("an array of structs holding samplers needs a constant size"))?;
    let mut leaves = Vec::new();
    for i in 0..len {
        for leaf in &inner.leaves {
            let mut path = vec![Seg::Index(i)];
            path.extend(leaf.path.iter().cloned());
            leaves.push(Leaf { path, ty: leaf.ty.clone() });
        }
    }
    Ok(Some(Hoist { leaves, empty: inner.empty }))
}

pub(crate) fn hoist_struct_samplers(unit: &mut GlslUnit, consts: &HashMap<String, i64>) -> Result<(), GpuError> {
    let mut structs: HashMap<String, Hoist> = HashMap::new();
    // Per function name and arity: what each parameter hoists.
    let mut fns: HashMap<(String, usize), Vec<Option<Hoist>>> = HashMap::new();
    let mut decls = Vec::with_capacity(unit.decls.len());
    for mut decl in std::mem::take(&mut unit.decls) {
        match &mut decl {
            GlslDecl::StructDef(def) => {
                let mut hoist = Hoist::default();
                let mut kept = Vec::with_capacity(def.fields.len());
                for field in std::mem::take(&mut def.fields) {
                    if field.ty.base.is_sampler() {
                        hoist.leaves.push(Leaf { path: vec![Seg::Field(field.name.clone())], ty: field.ty.clone() });
                        continue;
                    }
                    let Some(inner) = hoist_of(&field.ty, &structs, consts)? else {
                        kept.push(field);
                        continue;
                    };
                    for leaf in inner.leaves {
                        let mut path = vec![Seg::Field(field.name.clone())];
                        path.extend(leaf.path);
                        hoist.leaves.push(Leaf { path, ty: leaf.ty });
                    }
                    if !inner.empty {
                        kept.push(field);
                    }
                }
                def.fields = kept;
                if hoist.leaves.is_empty() {
                    decls.push(decl);
                    continue;
                }
                hoist.empty = def.fields.is_empty();
                let empty = hoist.empty;
                structs.insert(def.name.clone(), hoist);
                if !empty {
                    decls.push(decl);
                }
            }
            GlslDecl::GlobalVar(var) => {
                let Some(hoist) = hoist_of(&var.ty, &structs, consts)? else {
                    decls.push(decl);
                    continue;
                };
                let samplers: Vec<GlslDecl> = hoist
                    .leaves
                    .iter()
                    .map(|leaf| {
                        GlslDecl::GlobalVar(GlslVarDecl {
                            qualifiers: var.qualifiers,
                            ty: leaf.ty.clone(),
                            name: path_name(&var.name, &leaf.path),
                            init: None,
                            span: var.span,
                        })
                    })
                    .collect();
                if !hoist.empty {
                    decls.push(decl);
                }
                decls.extend(samplers);
            }
            GlslDecl::Function(func) => {
                let mut hoists = Vec::with_capacity(func.params.len());
                let mut params = Vec::with_capacity(func.params.len());
                for param in std::mem::take(&mut func.params) {
                    let hoist = hoist_of(&param.ty, &structs, consts)?;
                    let samplers: Vec<GlslParam> = hoist
                        .iter()
                        .flat_map(|h| &h.leaves)
                        .map(|leaf| GlslParam {
                            dir: GlslParamDir::In,
                            is_const: false,
                            ty: leaf.ty.clone(),
                            name: path_name(&param.name, &leaf.path),
                            span: param.span,
                        })
                        .collect();
                    if !hoist.as_ref().is_some_and(|h| h.empty) {
                        params.push(param);
                    }
                    params.extend(samplers);
                    hoists.push(hoist);
                }
                func.params = params;
                if hoists.iter().any(Option::is_some) {
                    let same = |a: &Vec<Option<Hoist>>| {
                        a.iter().zip(&hoists).all(|(x, y)| match (x, y) {
                            (None, None) => true,
                            (Some(x), Some(y)) => {
                                x.empty == y.empty && x.leaves.len() == y.leaves.len() && x.leaves.iter().zip(&y.leaves).all(|(l, r)| l.path == r.path)
                            }
                            _ => false,
                        })
                    };
                    let key = (func.name.clone(), hoists.len());
                    if fns.get(&key).is_some_and(|prev| !same(prev)) {
                        return Err(err("overloads of a function taking structs that hold samplers must hold them alike"));
                    }
                    fns.insert(key, hoists);
                }
                decls.push(decl);
            }
            _ => decls.push(decl),
        }
    }
    unit.decls = decls;
    if fns.is_empty() {
        return Ok(());
    }
    for decl in &mut unit.decls {
        let GlslDecl::Function(func) = decl else { continue };
        for stmt in func.body.iter_mut().flatten() {
            visit_stmt(stmt, &mut |e| pass_samplers(e, &fns));
        }
    }
    Ok(())
}

/// Rewrites the calls under `expr` that pass structs holding samplers.
fn pass_samplers(expr: &mut GlslExpr, fns: &HashMap<(String, usize), Vec<Option<Hoist>>>) {
    expr.visit_values_mut(|kind| {
        let GlslExprKind::Call { callee, args } = kind else { return };
        let Some(hoists) = fns.get(&(callee.clone(), args.len())) else { return };
        let mut passed = Vec::with_capacity(args.len());
        for (arg, hoist) in std::mem::take(args).into_iter().zip(hoists) {
            let Some(hoist) = hoist else {
                passed.push(arg);
                continue;
            };
            let samplers: Vec<GlslExpr> = hoist.leaves.iter().map(|leaf| path_expr(&arg, &leaf.path)).collect();
            if !hoist.empty {
                passed.push(arg);
            }
            passed.extend(samplers);
        }
        *args = passed;
    });
}

fn visit_stmt(stmt: &mut GlslStmt, f: &mut dyn FnMut(&mut GlslExpr)) {
    match stmt {
        GlslStmt::Block(list) => list.iter_mut().for_each(|s| visit_stmt(s, f)),
        GlslStmt::VarDecl(vars) => vars.iter_mut().filter_map(|v| v.init.as_mut()).for_each(f),
        GlslStmt::Expr(e) | GlslStmt::Return(Some(e)) => f(e),
        GlslStmt::If { cond, then_br, else_br } => {
            f(cond);
            visit_stmt(then_br, f);
            if let Some(e) = else_br {
                visit_stmt(e, f);
            }
        }
        GlslStmt::For { init, cond, step, body } => {
            if let Some(i) = init {
                visit_stmt(i, f);
            }
            cond.iter_mut().chain(step.iter_mut()).for_each(&mut *f);
            visit_stmt(body, f);
        }
        GlslStmt::While { cond, body } | GlslStmt::DoWhile { body, cond } => {
            f(cond);
            visit_stmt(body, f);
        }
        GlslStmt::Switch { expr, cases } => {
            f(expr);
            for case in cases {
                case.stmts.iter_mut().for_each(|s| visit_stmt(s, f));
            }
        }
        GlslStmt::Return(None) | GlslStmt::Empty | GlslStmt::Precision(..) | GlslStmt::Break | GlslStmt::Continue | GlslStmt::Discard => {}
    }
}
