#![forbid(unsafe_code)]

//! Writes the functions of a checked module (`wgsl_sema`) without pointers, textures or
//! samplers as values: each such name becomes the variable it stands for.
//!
//! A backend has no pointer into a storage buffer it reads word by word, nor a texture it can
//! hold in a variable. WGSL makes every one of them known when the shader is compiled, so
//! `let p = &a[i]` names the place `a[i]` (with `i` read once), and a function taking a pointer
//! or a handle is written once per place or handle its callers pass. Only whole function
//! variables are still passed by pointer.

use std::collections::{HashMap, HashSet};

use makepad_web_types::GpuError;

use crate::glsl_ast::AstBudget;
use crate::glsl_lex::Span;
use crate::wgsl_ast::*;
use crate::wgsl_check::{resolve_wgsl_type, WgslType};
use crate::wgsl_lower_expr::has_runtime_array_or_atomic;
use crate::wgsl_sema::ModuleDecls;
use crate::ShaderCompileLimits;

/// How much larger than a module's limit its functions may grow.
const MAX_GROWTH: usize = 4;

enum Param {
    Value,
    Pointer(WgslType),
    Handle,
}

enum Step {
    Field(String),
    /// An index the place keeps: a literal or a module constant.
    Index(WgslExpr),
    /// An index each call passes.
    Passed,
}

enum Root {
    Global(String),
    /// A function variable, by its order among those the call passes.
    Local(usize, WgslType),
}

/// What a call passes for one parameter.
enum Arg {
    /// The parameter stays as declared.
    Kept,
    Handle(String),
    Place(Root, Vec<Step>),
}

/// What a name of the source stands for in the function being written.
#[derive(Clone)]
enum Name {
    /// A variable, constant or value, by its name in the written function.
    Is(String),
    /// A pointer to this place.
    Place(WgslExpr),
    /// A texture or sampler variable.
    Handle(String),
}

#[derive(Default)]
struct Body {
    scopes: Vec<HashMap<String, Name>>,
    /// Every name the written function declares: none shadows another, so that a place can be
    /// written wherever its pointer is used.
    used: HashSet<String>,
    /// The function variables (and pointer parameters) with their store types when known.
    vars: HashMap<String, Option<WgslType>>,
    /// Immutable `u32` values holding indices.
    indices: HashSet<String>,
    /// Phony assignments keeping the variables a call passes in use, for the next statement.
    uses: Vec<WgslStmt>,
}

struct Job {
    source: usize,
    name: String,
    args: Vec<Arg>,
}

struct Expander<'a> {
    decls: &'a ModuleDecls<'a>,
    fns: &'a [WgslFnDecl],
    index: HashMap<&'a str, usize>,
    params: Vec<Vec<Param>>,
    constants: HashSet<&'a str>,
    /// The module's names, and those of the functions written for it.
    taken: HashSet<String>,
    made: HashMap<(usize, String), String>,
    jobs: Vec<Job>,
    budget: AstBudget,
}

fn fail<T>(span: Span, msg: impl std::fmt::Display) -> Result<T, GpuError> {
    Err(GpuError::ShaderCompile(format!("WGSL line {}:{}: {msg}", span.line, span.col)))
}

fn ident(name: &str, span: Span) -> WgslExpr {
    WgslExpr { kind: WgslExprKind::Ident(name.into()), span }
}

fn address(place: WgslExpr) -> WgslExpr {
    let span = place.span;
    WgslExpr { kind: WgslExprKind::Unary(WgslUnaryOp::AddrOf, Box::new(place)), span }
}

fn u32_expr() -> WgslTypeExpr {
    WgslTypeExpr::Named("u32".into())
}

/// `index` as a `u32`.
fn as_u32(index: WgslExpr) -> WgslExpr {
    let span = index.span;
    WgslExpr { kind: WgslExprKind::TypeCall { ty: u32_expr(), args: vec![index] }, span }
}

pub(crate) fn expand_functions(ast: &mut WgslAst, decls: &ModuleDecls<'_>, limits: &ShaderCompileLimits) -> Result<(), GpuError> {
    let fns = std::mem::take(&mut ast.functions);
    let constants: HashSet<&str> = ast.consts.iter().map(|c| c.name.as_str()).chain(ast.overrides.iter().map(|o| o.name.as_str())).collect();
    let taken = constants.iter().copied()
        .chain(ast.globals.iter().map(|g| g.name.as_str()))
        .chain(fns.iter().map(|f| f.name.as_str()))
        .chain(decls.aliases.keys().chain(decls.struct_map.keys()).map(String::as_str))
        .map(str::to_string)
        .collect();
    let param = |p: &WgslParam| match resolve_wgsl_type(&p.ty, decls.aliases, decls.struct_map, decls.consts) {
        Ok(WgslType::Ptr(_, store)) => Param::Pointer(*store),
        Ok(WgslType::Texture { .. } | WgslType::StorageTexture { .. } | WgslType::Sampler(_)) => Param::Handle,
        _ => Param::Value,
    };
    let mut x = Expander {
        decls,
        fns: &fns,
        index: fns.iter().enumerate().map(|(i, f)| (f.name.as_str(), i)).collect(),
        params: fns.iter().map(|f| f.params.iter().map(param).collect()).collect(),
        constants,
        taken,
        made: HashMap::new(),
        jobs: Vec::new(),
        budget: AstBudget::new(limits.max_ast_nodes.saturating_mul(MAX_GROWTH), limits.max_nesting_depth),
    };
    // A function that can stand on its own is written once as it is, called or not.
    for i in 0..fns.len() {
        let alone = x.params[i].iter().all(|p| match p {
            Param::Value => true,
            Param::Pointer(t) => !has_runtime_array_or_atomic(t, decls.structs),
            Param::Handle => false,
        });
        if alone {
            x.kept(i);
        }
    }
    let mut out = Vec::with_capacity(fns.len());
    let mut next = std::mem::take(&mut x.jobs);
    while !next.is_empty() {
        for job in next {
            out.push(x.function(job)?);
        }
        next = std::mem::take(&mut x.jobs);
    }
    ast.functions = out;
    Ok(())
}

impl<'a> Expander<'a> {
    /// The function `source` with the parameters it declares.
    fn kept(&mut self, source: usize) -> String {
        let name = self.fns[source].name.clone();
        if self.made.insert((source, String::new()), name.clone()).is_none() {
            let args = self.fns[source].params.iter().map(|_| Arg::Kept).collect();
            self.jobs.push(Job { source, name: name.clone(), args });
        }
        name
    }

    fn function(&mut self, job: Job) -> Result<WgslFnDecl, GpuError> {
        let f = &self.fns[job.source];
        let mut b = Body { scopes: vec![HashMap::new()], ..Default::default() };
        let mut params = Vec::with_capacity(f.params.len());
        let mut roots = Vec::new();
        for (i, (p, arg)) in f.params.iter().zip(job.args).enumerate() {
            let at = p.span;
            let name = match arg {
                Arg::Handle(g) => Name::Handle(g),
                Arg::Kept => {
                    let name = self.fresh(&mut b, &p.name);
                    params.push(WgslParam { name: name.clone(), ..p.clone() });
                    if let Param::Pointer(t) = &self.params[job.source][i] {
                        b.vars.insert(name.clone(), Some(t.clone()));
                        Name::Place(ident(&name, at))
                    } else {
                        Name::Is(name)
                    }
                }
                Arg::Place(root, steps) => {
                    let mut place = match root {
                        Root::Global(g) => ident(&g, at),
                        Root::Local(k, ty) => {
                            if k == roots.len() {
                                let Some(te) = type_expr(&ty, self.decls.structs) else {
                                    return fail(at, format!("cannot pass a pointer to a variable of type {ty:?}"));
                                };
                                let name = self.fresh(&mut b, &p.name);
                                let ptr = WgslTypeExpr::Ptr(WgslAddrSpace::Function, Box::new(te));
                                params.push(WgslParam { attrs: Vec::new(), name: name.clone(), ty: ptr, span: at });
                                b.vars.insert(name.clone(), Some(ty));
                                roots.push(name);
                            }
                            ident(&roots[k], at)
                        }
                    };
                    for step in steps {
                        let kind = match step {
                            Step::Field(f) => WgslExprKind::Field(Box::new(place), f),
                            Step::Index(i) => WgslExprKind::Index(Box::new(place), Box::new(i)),
                            Step::Passed => {
                                let name = self.fresh(&mut b, "mp_index");
                                params.push(WgslParam { attrs: Vec::new(), name: name.clone(), ty: u32_expr(), span: at });
                                b.indices.insert(name.clone());
                                WgslExprKind::Index(Box::new(place), Box::new(ident(&name, at)))
                            }
                        };
                        place = WgslExpr { kind, span: at };
                    }
                    Name::Place(place)
                }
            };
            b.scopes[0].insert(p.name.clone(), name);
        }
        let body = self.stmts(&mut b, &f.body)?;
        Ok(WgslFnDecl {
            attrs: f.attrs.clone(),
            name: job.name,
            params,
            ret_attrs: f.ret_attrs.clone(),
            ret_ty: f.ret_ty.clone(),
            body,
            span: f.span,
        })
    }

    /// A name like `name` that no declaration in reach has.
    fn fresh(&self, b: &mut Body, name: &str) -> String {
        // The checker's own names start with the two underscores WGSL names cannot.
        let base = name.strip_prefix("__").map_or(name.to_string(), |n| format!("mp_{n}"));
        let mut new = base.clone();
        let mut n = 1;
        while self.taken.contains(&new) || b.used.contains(&new) {
            new = format!("{base}_{n}");
            n += 1;
        }
        b.used.insert(new.clone());
        new
    }

    fn declare(&self, b: &mut Body, name: &str) -> String {
        let new = self.fresh(b, name);
        self.bind(b, name, Name::Is(new.clone()));
        new
    }

    fn bind(&self, b: &mut Body, name: &str, to: Name) {
        if let Some(scope) = b.scopes.last_mut() {
            scope.insert(name.to_string(), to);
        }
    }

    fn stmts(&mut self, b: &mut Body, list: &[WgslStmt]) -> Result<Vec<WgslStmt>, GpuError> {
        let mut out = Vec::with_capacity(list.len());
        for s in list {
            self.stmt(b, s, &mut out)?;
        }
        Ok(out)
    }

    fn block(&mut self, b: &mut Body, list: &[WgslStmt]) -> Result<Vec<WgslStmt>, GpuError> {
        // What the enclosing statement uses comes before it, not inside.
        let uses = std::mem::take(&mut b.uses);
        b.scopes.push(HashMap::new());
        let out = self.stmts(b, list);
        b.scopes.pop();
        b.uses = uses;
        out
    }

    /// One statement as a single one.
    fn one(&mut self, b: &mut Body, s: &WgslStmt) -> Result<Option<Box<WgslStmt>>, GpuError> {
        let mut out = Vec::new();
        self.stmt(b, s, &mut out)?;
        Ok(match out.len() {
            0 => None,
            1 => out.pop().map(Box::new),
            _ => Some(Box::new(WgslStmt::Block(out))),
        })
    }

    fn stmt(&mut self, b: &mut Body, s: &WgslStmt, out: &mut Vec<WgslStmt>) -> Result<(), GpuError> {
        self.budget.node()?;
        let new = match s {
            WgslStmt::Block(list) => WgslStmt::Block(self.block(b, list)?),
            WgslStmt::Let { name, ty, init } => {
                if let Some(place) = self.pointer(b, init)? {
                    let place = self.pin(b, place, out);
                    self.note_use(b, &place);
                    self.bind(b, name, Name::Place(place));
                    out.append(&mut b.uses);
                    return Ok(());
                }
                if let Some(g) = self.handle(b, init) {
                    out.push(WgslStmt::PhonyAssign(ident(&g, init.span)));
                    self.bind(b, name, Name::Handle(g));
                    return Ok(());
                }
                let init = self.expr(b, init)?;
                WgslStmt::Let { name: self.declare(b, name), ty: ty.clone(), init }
            }
            WgslStmt::Const { name, ty, init } => {
                let init = self.expr(b, init)?;
                WgslStmt::Const { name: self.declare(b, name), ty: ty.clone(), init }
            }
            WgslStmt::Var { name, ty, init, store } => {
                let init = self.optional(b, init.as_ref())?;
                let name = self.declare(b, name);
                b.vars.insert(name.clone(), store.clone());
                WgslStmt::Var { name, ty: ty.clone(), init, store: store.clone() }
            }
            WgslStmt::Assign { lhs, op, rhs } => WgslStmt::Assign { lhs: self.expr(b, lhs)?, op: *op, rhs: self.expr(b, rhs)? },
            WgslStmt::PhonyAssign(e) => WgslStmt::PhonyAssign(self.expr(b, e)?),
            WgslStmt::ConstAssert(e) => WgslStmt::ConstAssert(e.clone()),
            WgslStmt::IncDec { target, is_inc } => WgslStmt::IncDec { target: self.expr(b, target)?, is_inc: *is_inc },
            WgslStmt::Expr(e) => WgslStmt::Expr(self.expr(b, e)?),
            WgslStmt::If { cond, then_body, else_body } => WgslStmt::If {
                cond: self.expr(b, cond)?,
                then_body: self.block(b, then_body)?,
                else_body: self.block(b, else_body)?,
            },
            WgslStmt::Switch { expr, cases } => {
                let expr = self.expr(b, expr)?;
                let mut new = Vec::with_capacity(cases.len());
                for c in cases {
                    let selectors = c.selectors.iter().map(|s| self.expr(b, s)).collect::<Result<_, _>>()?;
                    new.push(WgslSwitchCase { selectors, is_default: c.is_default, body: self.block(b, &c.body)? });
                }
                WgslStmt::Switch { expr, cases: new }
            }
            WgslStmt::For { init, cond, update, body } => {
                b.scopes.push(HashMap::new());
                let mut head = Vec::new();
                if let Some(i) = init { self.stmt(b, i, &mut head)?; }
                let cond = self.optional(b, cond.as_ref())?;
                let update = match update {
                    Some(u) => self.one(b, u)?,
                    None => None,
                };
                let body = self.block(b, body)?;
                b.scopes.pop();
                // More than one statement goes before the loop: no name repeats in a function.
                let init = if head.len() == 1 { head.pop().map(Box::new) } else { None };
                let new = WgslStmt::For { init, cond, update, body };
                if head.is_empty() {
                    new
                } else {
                    head.push(new);
                    WgslStmt::Block(head)
                }
            }
            WgslStmt::While { cond, body } => WgslStmt::While { cond: self.expr(b, cond)?, body: self.block(b, body)? },
            WgslStmt::Loop { body, continuing, break_if } => {
                let uses = std::mem::take(&mut b.uses);
                b.scopes.push(HashMap::new());
                let body = self.stmts(b, body)?;
                b.scopes.push(HashMap::new());
                let continuing = self.stmts(b, continuing)?;
                let break_if = self.optional(b, break_if.as_ref())?;
                b.scopes.truncate(b.scopes.len() - 2);
                b.uses.extend(uses);
                WgslStmt::Loop { body, continuing, break_if }
            }
            WgslStmt::Return(e) => WgslStmt::Return(self.optional(b, e.as_ref())?),
            WgslStmt::Break => WgslStmt::Break,
            WgslStmt::Continue => WgslStmt::Continue,
            WgslStmt::Discard => WgslStmt::Discard,
        };
        out.append(&mut b.uses);
        out.push(new);
        Ok(())
    }

    fn optional(&mut self, b: &mut Body, e: Option<&WgslExpr>) -> Result<Option<WgslExpr>, GpuError> {
        e.map(|e| self.expr(b, e)).transpose()
    }

    fn lookup<'b>(&self, b: &'b Body, name: &str) -> Option<&'b Name> {
        b.scopes.iter().rev().find_map(|s| s.get(name))
    }

    /// The place `e` points to, when it is a pointer.
    fn pointer(&mut self, b: &mut Body, e: &WgslExpr) -> Result<Option<WgslExpr>, GpuError> {
        match &e.kind {
            WgslExprKind::Unary(WgslUnaryOp::AddrOf, place) => self.expr(b, place).map(Some),
            WgslExprKind::Ident(n) => match self.lookup(b, n) {
                Some(Name::Place(p)) => {
                    let place = p.clone();
                    self.charge(&place)?;
                    Ok(Some(place))
                }
                _ => Ok(None),
            },
            _ => Ok(None),
        }
    }

    /// The texture or sampler variable `e` names.
    fn handle(&self, b: &Body, e: &WgslExpr) -> Option<String> {
        let WgslExprKind::Ident(n) = &e.kind else { return None };
        match self.lookup(b, n) {
            Some(Name::Handle(g)) => Some(g.clone()),
            Some(_) => None,
            None => self.decls.globals.iter().any(|g| g.space == WgslAddrSpace::Handle && g.name == *n).then(|| n.clone()),
        }
    }

    /// Counts a copied place against the module's size.
    fn charge(&mut self, mut place: &WgslExpr) -> Result<(), GpuError> {
        while let WgslExprKind::Field(base, _) | WgslExprKind::Index(base, _) = &place.kind {
            self.budget.node()?;
            place = base;
        }
        self.budget.node()
    }

    /// `place` with its indices read now: a pointer keeps the element it was made for.
    fn pin(&self, b: &mut Body, place: WgslExpr, out: &mut Vec<WgslStmt>) -> WgslExpr {
        let span = place.span;
        let kind = match place.kind {
            WgslExprKind::Field(base, f) => WgslExprKind::Field(Box::new(self.pin(b, *base, out)), f),
            WgslExprKind::Index(base, i) => {
                let base = self.pin(b, *base, out);
                let i = if self.is_static(&i) || self.is_index(b, &i) {
                    *i
                } else {
                    let name = self.fresh(b, "mp_index");
                    b.indices.insert(name.clone());
                    out.push(WgslStmt::Let { name: name.clone(), ty: Some(u32_expr()), init: as_u32(*i) });
                    ident(&name, span)
                };
                WgslExprKind::Index(Box::new(base), Box::new(i))
            }
            kind => kind,
        };
        WgslExpr { kind, span }
    }

    fn is_static(&self, i: &WgslExpr) -> bool {
        match &i.kind {
            WgslExprKind::AbstractInt(_) | WgslExprKind::I32Lit(_) | WgslExprKind::U32Lit(_) => true,
            WgslExprKind::Ident(n) => self.constants.contains(n.as_str()),
            _ => false,
        }
    }

    fn is_index(&self, b: &Body, i: &WgslExpr) -> bool {
        matches!(&i.kind, WgslExprKind::Ident(n) if b.indices.contains(n))
    }

    /// Keeps the module variable a pointer into it was made from in use, as the source does.
    fn note_use(&self, b: &mut Body, place: &WgslExpr) {
        let mut root = place;
        while let WgslExprKind::Field(base, _) | WgslExprKind::Index(base, _) = &root.kind {
            root = base;
        }
        if matches!(&root.kind, WgslExprKind::Ident(n) if !b.vars.contains_key(n)) {
            b.uses.push(WgslStmt::PhonyAssign(address(root.clone())));
        }
    }

    fn expr(&mut self, b: &mut Body, e: &WgslExpr) -> Result<WgslExpr, GpuError> {
        self.budget.node()?;
        let span = e.span;
        let kind = match &e.kind {
            WgslExprKind::Ident(n) => match self.lookup(b, n).cloned() {
                Some(Name::Is(n) | Name::Handle(n)) => WgslExprKind::Ident(n),
                Some(Name::Place(place)) => {
                    self.charge(&place)?;
                    return Ok(address(place));
                }
                None => WgslExprKind::Ident(n.clone()),
            },
            WgslExprKind::Unary(WgslUnaryOp::Deref, p) => {
                return match self.pointer(b, p)? {
                    Some(place) => Ok(place),
                    None => fail(span, "cannot tell what this pointer points to"),
                };
            }
            WgslExprKind::Unary(op, a) => WgslExprKind::Unary(*op, Box::new(self.expr(b, a)?)),
            WgslExprKind::Binary(op, l, r) => WgslExprKind::Binary(*op, Box::new(self.expr(b, l)?), Box::new(self.expr(b, r)?)),
            WgslExprKind::Call { callee, args } => match self.index.get(callee.as_str()) {
                Some(&f) => self.call(b, f, args)?,
                None => WgslExprKind::Call { callee: callee.clone(), args: self.exprs(b, args)? },
            },
            WgslExprKind::TypeCall { ty, args } => WgslExprKind::TypeCall { ty: ty.clone(), args: self.exprs(b, args)? },
            WgslExprKind::Bitcast { ty, arg } => WgslExprKind::Bitcast { ty: ty.clone(), arg: Box::new(self.expr(b, arg)?) },
            WgslExprKind::Index(base, i) => WgslExprKind::Index(Box::new(self.composite(b, base)?), Box::new(self.expr(b, i)?)),
            WgslExprKind::Field(base, f) => WgslExprKind::Field(Box::new(self.composite(b, base)?), f.clone()),
            literal => literal.clone(),
        };
        Ok(WgslExpr { kind, span })
    }

    fn exprs(&mut self, b: &mut Body, list: &[WgslExpr]) -> Result<Vec<WgslExpr>, GpuError> {
        list.iter().map(|e| self.expr(b, e)).collect()
    }

    /// What a member or element is taken of: a pointer's place, or the value itself.
    fn composite(&mut self, b: &mut Body, base: &WgslExpr) -> Result<WgslExpr, GpuError> {
        match self.pointer(b, base)? {
            Some(place) => Ok(place),
            None => self.expr(b, base),
        }
    }

    /// A call of function `f`, written for what `args` points at.
    fn call(&mut self, b: &mut Body, f: usize, args: &[WgslExpr]) -> Result<WgslExprKind, GpuError> {
        let mut passed = Vec::with_capacity(args.len());
        let mut shape = Vec::with_capacity(args.len());
        let mut key = String::new();
        let mut roots: Vec<String> = Vec::new();
        let mut kept = true;
        for (i, arg) in args.iter().enumerate() {
            let store = match self.params[f].get(i) {
                Some(Param::Handle) => {
                    let Some(g) = self.handle(b, arg) else { return fail(arg.span, "cannot tell which texture or sampler this is") };
                    kept = false;
                    b.uses.push(WgslStmt::PhonyAssign(ident(&g, arg.span)));
                    key.push_str(&format!("{g};"));
                    shape.push(Arg::Handle(g));
                    continue;
                }
                Some(Param::Pointer(store)) => store.clone(),
                _ => {
                    passed.push(self.expr(b, arg)?);
                    key.push(';');
                    shape.push(Arg::Kept);
                    continue;
                }
            };
            let Some(place) = self.pointer(b, arg)? else { return fail(arg.span, "cannot tell what this pointer points to") };
            let mut path = Vec::new();
            let mut at = place;
            let root = loop {
                at = match at.kind {
                    WgslExprKind::Field(base, f) => {
                        path.push(Step::Field(f));
                        *base
                    }
                    WgslExprKind::Index(base, i) => {
                        path.push(Step::Index(*i));
                        *base
                    }
                    WgslExprKind::Ident(n) => break n,
                    _ => return fail(arg.span, "cannot tell what this pointer points to"),
                };
            };
            let root = match b.vars.get(&root).cloned() {
                None => {
                    kept = false;
                    b.uses.push(WgslStmt::PhonyAssign(address(ident(&root, arg.span))));
                    key.push_str(&root);
                    Root::Global(root)
                }
                Some(ty) => {
                    let known = roots.iter().position(|r| *r == root);
                    kept &= known.is_none() && path.is_empty();
                    let Some(ty) = ty.or_else(|| path.is_empty().then_some(store)) else {
                        return fail(arg.span, format!("'{root}' needs a declared type to point into it"));
                    };
                    let k = known.unwrap_or(roots.len());
                    key.push_str(&format!("{k}:{ty:?}"));
                    if known.is_none() {
                        passed.push(address(ident(&root, arg.span)));
                        roots.push(root);
                    }
                    Root::Local(k, ty)
                }
            };
            let mut steps = Vec::with_capacity(path.len());
            for step in path.into_iter().rev() {
                steps.push(match step {
                    Step::Index(i) if !self.is_static(&i) => {
                        key.push_str("[]");
                        passed.push(if self.is_index(b, &i) { i } else { as_u32(i) });
                        Step::Passed
                    }
                    step => {
                        match &step {
                            Step::Field(f) => key.push_str(&format!(".{f}")),
                            Step::Index(i) => key.push_str(&format!("[{:?}]", i.kind)),
                            Step::Passed => {}
                        }
                        step
                    }
                });
            }
            key.push(';');
            shape.push(Arg::Place(root, steps));
        }
        let callee = if kept {
            self.kept(f)
        } else if let Some(name) = self.made.get(&(f, key.clone())) {
            name.clone()
        } else {
            let base = &self.fns[f].name;
            let name = (1..).map(|n| format!("{base}_{n}")).find(|n| !self.taken.contains(n)).unwrap_or_default();
            self.taken.insert(name.clone());
            self.made.insert((f, key), name.clone());
            self.jobs.push(Job { source: f, name: name.clone(), args: shape });
            name
        };
        Ok(WgslExprKind::Call { callee, args: passed })
    }
}
