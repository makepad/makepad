//! Expand calls at their evaluation site. All expression and local IDs in a
//! frame belong to the destination function, including places bound to inout.
#[cfg(test)]
use crate::shader_ir::Builtin as Intrinsic;
use crate::shader_ir::*;
use makepad_live_id::LiveId;

type Result<T> = std::result::Result<T, String>;

struct Frame<'a> {
    src: &'a IrFunction,
    base: LocalId,
    params: Vec<ExprId>,
    // Expressions that emitted no statements can be reused as expression
    // nodes. Their reads still take place wherever the IR uses them.
    mapped: Vec<Option<ExprId>>,
    result: Option<ExprId>,
    returned: Option<ExprId>,
    callee: bool,
}

struct Inliner<'a> {
    m: &'a IrModule,
    dst: IrFunction,
    active: Vec<bool>,
    limit: usize,
}

impl Inliner<'_> {
    fn expr(&mut self, kind: ExprKind, ty: TyId) -> Result<ExprId> {
        if self.dst.exprs.len() >= self.limit {
            return Err(format!("expanded entry exceeds {} expressions", self.limit));
        }
        Ok(self.dst.expr(kind, ty))
    }

    fn local(&mut self, ty: TyId, mutable: bool, value: ExprId, stmts: &mut Vec<Stmt>) -> Result<ExprId> {
        let l = self.dst.local(LiveId(0), 0, ty, mutable, LocalKind::Temp);
        stmts.push(Stmt::Local(l, value));
        self.expr(ExprKind::Local(l), ty)
    }

    fn freeze_place(&mut self, p: ExprId, stmts: &mut Vec<Stmt>) -> Result<ExprId> {
        let e = self.dst.exprs[p as usize].clone();
        let kind = match e.kind {
            ExprKind::Index(base, i) => {
                let base = self.freeze_place(base, stmts)?;
                let i = self.local(self.dst.ty_of(i), false, i, stmts)?;
                ExprKind::Index(base, i)
            }
            ExprKind::Swizzle(base, lanes, n) => ExprKind::Swizzle(self.freeze_place(base, stmts)?, lanes, n),
            ExprKind::Field(base, f) => ExprKind::Field(self.freeze_place(base, stmts)?, f),
            _ => return Ok(p),
        };
        self.expr(kind, e.ty)
    }

    fn value(&mut self, frame: &mut Frame<'_>, id: ExprId, out: &mut Vec<Stmt>) -> Result<ExprId> {
        if id == NO_EXPR {
            return Ok(id);
        }
        if let Some(e) = frame.mapped[id as usize] {
            return Ok(e);
        }
        let Expr { ty, kind } = &frame.src.exprs[id as usize];
        let ty = *ty;
        let before = out.len();
        let kind = match kind.clone() {
            ExprKind::Local(l) => ExprKind::Local(frame.base + l),
            ExprKind::Param(p) if frame.callee => return Ok(frame.params[p as usize]),
            ExprKind::Deref(pointer) => {
                let p = self.value(frame, pointer, out)?;
                if let ExprKind::AddrOf(place) = self.dst.exprs[p as usize].kind {
                    return Ok(place);
                }
                ExprKind::Deref(p)
            }
            ExprKind::Call(fid, args) => {
                let callee = self.m.functions.get(fid as usize).ok_or("invalid callee")?;
                if self.active[fid as usize] {
                    return Err(format!("recursive call to {}", callee.name));
                }
                if args.len() != callee.params.len() {
                    return Err(format!("wrong argument count for {}", callee.name));
                }
                let mut params = Vec::new();
                for (p, arg) in callee.params.iter().zip(args) {
                    let v = self.value(frame, arg, out)?;
                    if p.inout {
                        let ExprKind::AddrOf(place) = self.dst.exprs[v as usize].kind else {
                            return Err(format!("inout parameter of {} needs a place", callee.name));
                        };
                        let place = self.freeze_place(place, out)?;
                        params.push(self.expr(ExprKind::AddrOf(place), p.ty)?);
                    } else {
                        params.push(self.local(p.ty, false, v, out)?);
                    }
                }
                let result = if ty == TY_VOID { None } else { Some(self.local(ty, true, NO_EXPR, out)?) };
                let mut child = self.frame(callee, params, true);
                child.result = result;
                self.active[fid as usize] = true;
                let mut body = self.stmts(&mut child, &callee.body, 0)?;
                self.active[fid as usize] = false;
                if let Some(flag) = child.returned {
                    let ExprKind::Local(l) = self.dst.exprs[flag as usize].kind else { unreachable!() };
                    let no = self.expr(ExprKind::Lit(IrLit::Bool(false)), TY_BOOL)?;
                    out.push(Stmt::Local(l, no));
                }
                body.push(Stmt::Break);
                out.push(Stmt::Loop(body));
                return match result {
                    Some(e) => Ok(e),
                    None => self.expr(ExprKind::Nop, TY_VOID),
                };
            }
            ExprKind::Binary(op @ (BinOp::LogicAnd | BinOp::LogicOr), a, b)
                if frame.src.needs_short_circuit(id) =>
            {
                let a = self.value(frame, a, out)?;
                let mut rhs = Vec::new();
                let b = self.value(frame, b, &mut rhs)?;
                if !rhs.is_empty() {
                    let dst = self.local(TY_BOOL, true, a, out)?;
                    rhs.push(Stmt::Assign(dst, b));
                    let (yes, no) = if op == BinOp::LogicAnd { (rhs, vec![]) } else { (vec![], rhs) };
                    out.push(Stmt::If(dst, yes, no));
                    return Ok(dst);
                }
                ExprKind::Binary(op, a, b)
            }
            mut kind => {
                let mut children = Vec::new();
                expr_children(&kind, &mut children);
                let mut expanded = Vec::with_capacity(children.len());
                for child in children {
                    let mut stmts = Vec::new();
                    let e = self.value(frame, child, &mut stmts)?;
                    expanded.push((e, stmts));
                }
                let last = expanded.iter().rposition(|(_, s)| !s.is_empty()).unwrap_or(0);
                let mut ids = Vec::with_capacity(expanded.len());
                for (i, (e, stmts)) in expanded.into_iter().enumerate() {
                    out.extend(stmts);
                    let e = if i < last && e != NO_EXPR && !matches!(self.dst.exprs[e as usize].kind, ExprKind::Nop) {
                        if (i == 0 && matches!(kind, ExprKind::Index(..)))
                            || matches!(kind, ExprKind::Builtin(op, _) if op.place_arg(i))
                        {
                            self.freeze_place(e, out)?
                        } else {
                            self.local(self.dst.ty_of(e), false, e, out)?
                        }
                    } else {
                        e
                    };
                    ids.push(e);
                }
                let mut it = ids.into_iter();
                let mut next = |slot: &mut ExprId| *slot = it.next().unwrap();
                use ExprKind::*;
                match &mut kind {
                    Field(a, _)
                    | Swizzle(a, ..)
                    | Unary(_, a)
                    | Convert(a)
                    | Bitcast(a)
                    | AddrOf(a)
                    | TexSize(a) => next(a),
                    Index(a, b) | Binary(_, a, b) | Range(a, b) => {
                        next(a);
                        next(b);
                    }
                    Select(a, b, c) | DepthClip(a, b, c) => {
                        next(a);
                        next(b);
                        next(c);
                    }
                    Construct(args) | Builtin(_, args) => args.iter_mut().for_each(next),
                    TexLoad(a, b, c, d) => {
                        next(a);
                        next(b);
                        next(c);
                        next(d);
                    }
                    Sample(s) => {
                        next(&mut s.tex);
                        next(&mut s.coord);
                        next(&mut s.lod);
                        next(&mut s.dx);
                        next(&mut s.dy);
                        next(&mut s.reference);
                    }
                    _ => {}
                }
                kind
            }
        };
        let e = self.expr(kind, ty)?;
        if out.len() == before {
            frame.mapped[id as usize] = Some(e);
        }
        Ok(e)
    }

    fn frame<'a>(&mut self, src: &'a IrFunction, params: Vec<ExprId>, callee: bool) -> Frame<'a> {
        let base = self.dst.locals.len() as LocalId;
        self.dst.locals.extend(src.locals.iter().cloned().map(|mut l| {
            l.index += base;
            l
        }));
        Frame { src, base, params, mapped: vec![None; src.exprs.len()], result: None, returned: None, callee }
    }

    fn stmts(&mut self, f: &mut Frame<'_>, src: &[Stmt], depth: usize) -> Result<Vec<Stmt>> {
        let mut out = Vec::new();
        for stmt in src {
            let stmt = match stmt {
                Stmt::Local(l, e) => Stmt::Local(f.base + l, self.value(f, *e, &mut out)?),
                Stmt::Expr(e) => Stmt::Expr(self.value(f, *e, &mut out)?),
                Stmt::Return(e) => {
                    let val = self.value(f, *e, &mut out)?;
                    if !f.callee {
                        Stmt::Return(val)
                    } else {
                        if let Some(dst) = f.result {
                            if val != NO_EXPR {
                                out.push(Stmt::Assign(dst, val));
                            }
                        } else if val != NO_EXPR && !matches!(self.dst.exprs[val as usize].kind, ExprKind::Nop) {
                            out.push(Stmt::Expr(val));
                        }
                        if depth != 0 {
                            let flag = if let Some(flag) = f.returned {
                                flag
                            } else {
                                let l = self.dst.local(LiveId(0), 0, TY_BOOL, true, LocalKind::Temp);
                                let flag = self.expr(ExprKind::Local(l), TY_BOOL)?;
                                f.returned = Some(flag);
                                flag
                            };
                            let yes = self.expr(ExprKind::Lit(IrLit::Bool(true)), TY_BOOL)?;
                            out.push(Stmt::Assign(flag, yes));
                        }
                        Stmt::Break
                    }
                }
                Stmt::Assign(a, b) | Stmt::CompoundAssign(a, _, b) => {
                    let p = self.value(f, *a, &mut out)?;
                    let mut rhs = Vec::new();
                    let v = self.value(f, *b, &mut rhs)?;
                    if rhs.is_empty() {
                        if let Stmt::CompoundAssign(_, op, _) = stmt {
                            Stmt::CompoundAssign(p, *op, v)
                        } else {
                            Stmt::Assign(p, v)
                        }
                    } else {
                        let p = self.freeze_place(p, &mut out)?;
                        let v = if let Stmt::CompoundAssign(_, op, _) = stmt {
                            let ty = self.dst.ty_of(p);
                            let old = self.local(ty, false, p, &mut out)?;
                            self.expr(ExprKind::Binary(*op, old, v), ty)?
                        } else {
                            v
                        };
                        out.extend(rhs);
                        Stmt::Assign(p, v)
                    }
                }
                Stmt::If(c, a, b) => {
                    Stmt::If(self.value(f, *c, &mut out)?, self.stmts(f, a, depth)?, self.stmts(f, b, depth)?)
                }
                Stmt::For(l, a, b, body) => {
                    let a = self.value(f, *a, &mut out)?;
                    let mut bound = Vec::new();
                    let b = self.value(f, *b, &mut bound)?;
                    let a =
                        if bound.is_empty() { a } else { self.local(self.dst.ty_of(a), false, a, &mut out)? };
                    out.extend(bound);
                    Stmt::For(f.base + l, a, b, self.stmts(f, body, depth + 1)?)
                }
                Stmt::Loop(body) => Stmt::Loop(self.stmts(f, body, depth + 1)?),
                other => other.clone(),
            };
            let loop_end = matches!(stmt, Stmt::For(..) | Stmt::Loop(_));
            out.push(stmt);
            if loop_end {
                if let Some(flag) = f.returned {
                    out.push(Stmt::If(flag, vec![Stmt::Break], vec![]));
                }
            }
        }
        Ok(out)
    }
}

/// Expand every reachable call and keep the original module intact on error.
pub fn inline_entry(m: &mut IrModule, entry: FuncId, max_exprs: usize) -> Result<()> {
    let src = m.functions.get(entry as usize).ok_or("invalid entry function")?;
    let mut dst = src.clone();
    dst.exprs.clear();
    dst.locals.clear();
    dst.body.clear();
    let mut pass = Inliner { m, dst, active: vec![false; m.functions.len()], limit: max_exprs };
    pass.active[entry as usize] = true;
    let mut frame = pass.frame(src, vec![], false);
    pass.dst.body = pass.stmts(&mut frame, &src.body, 0)?;
    m.functions[entry as usize] = pass.dst;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discarded_call_result_preserves_tail_effect() {
        let mut m = IrModule::new();
        let array = m.ty(IrTy::Array(TY_I32, 0));
        let buffer = m.global(IrGlobalKind::Io(IrIo::Storage(true)), LiveId(1), array);
        let mut main = IrFunction::new("main".into(), TY_I32);
        let base = main.expr(ExprKind::Global(buffer), array);
        let index = main.expr(ExprKind::Lit(IrLit::U32(0)), TY_U32);
        let place = main.expr(ExprKind::Index(base, index), TY_I32);
        let value = main.expr(ExprKind::Lit(IrLit::I32(1)), TY_I32);
        let effect = main.expr(ExprKind::Builtin(Intrinsic::AtomicMax, vec![place, value]), TY_I32);
        main.body.push(Stmt::Return(effect));
        m.functions.push(main);

        let entry = crate::shader_ir_compute::build_compute_entry(&mut m, 0);
        let wrapper = &mut m.functions[entry as usize];
        let [Stmt::Expr(call)] = wrapper.body[..] else { panic!("expected entry call") };
        assert_eq!(wrapper.ret, TY_VOID);
        assert_eq!(wrapper.ty_of(call), TY_I32, "call must have the callee's return type");

        // Exercise an explicitly discarded result as well as the typed wrapper.
        wrapper.exprs[call as usize].ty = TY_VOID;
        inline_entry(&mut m, entry, 100).unwrap();
        let f = &m.functions[entry as usize];
        let is_atomic_effect = |stmt: &Stmt| {
            let Stmt::Expr(e) = stmt else { return false };
            matches!(f.exprs[*e as usize].kind, ExprKind::Builtin(Intrinsic::AtomicMax, _))
        };
        assert!(
            f.body.iter().any(|stmt| matches!(stmt, Stmt::Loop(body) if body.iter().any(is_atomic_effect))),
            "the returned atomic must execute even when its value is discarded"
        );
    }

    #[test]
    fn inline_limits_and_nested_return() {
        let mut m = IrModule::new();
        let mut helper = IrFunction::new("helper".into(), TY_U32);
        let one = helper.expr(ExprKind::Lit(IrLit::U32(1)), TY_U32);
        helper.body = vec![Stmt::Loop(vec![Stmt::Return(one)]), Stmt::Return(one)];
        m.functions.push(helper);
        let mut entry = IrFunction::new("entry".into(), TY_VOID);
        let call = entry.expr(ExprKind::Call(0, vec![]), TY_U32);
        entry.body.push(Stmt::Expr(call));
        m.functions.push(entry);
        assert!(inline_entry(&mut m, 1, 1).unwrap_err().contains("exceeds"));
        inline_entry(&mut m, 1, 100).unwrap();
        assert!(m.functions[1].exprs.iter().all(|e| !matches!(e.kind, ExprKind::Call(..))));
        m.functions[0].exprs[one as usize].kind = ExprKind::Call(0, vec![]);
        assert!(inline_entry(&mut m, 0, 100).unwrap_err().contains("recursive"));
    }
}
