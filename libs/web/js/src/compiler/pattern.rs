use super::*;

impl Compiler<'_> {
    pub(super) fn for_of(
        &mut self,
        labels: Vec<Atom>,
        head: &ForInHead,
        source: ExprId,
        body: StmtId,
        awaiting: bool,
    ) -> CResult<()> {
        self.push_scope();
        let iter = self.temp()?;
        let next = self.temp()?;
        let item = self.temp()?;
        let binding = match head {
            ForInHead::Decl(kind, name) if *kind != VarKind::Var => {
                let slot = self.chain.next_slot();
                self.declare_pattern(name, if *kind == VarKind::Let { BindingKind::Let } else { BindingKind::Const })?;
                Some(slot)
            }
            _ => None,
        };
        self.expr(source)?;
        self.split_loop_bindings(binding);
        self.emit(if awaiting { Op::GetAsyncIterator } else { Op::GetIterator });
        self.emit(Op::SetLocal(next));
        self.emit(Op::Pop);
        self.emit(Op::SetLocal(iter));
        self.emit(Op::Pop);
        let start = self.here();
        self.emit(Op::CheckFuel);
        self.emit(Op::GetLocal(iter));
        self.emit(Op::GetLocal(next));
        if awaiting {
            self.emit(Op::Dup2);
            self.emit(Op::Swap);
            self.emit(Op::Call(0));
            self.emit(Op::Await);
            self.emit(Op::CheckIteratorObject);
            self.emit(Op::Dup);
            self.emit_get_prop(Atom::DONE);
            let finished = self.emit(Op::JumpIfTrue(0));
            self.emit_get_prop(Atom::VALUE);
            self.emit(Op::PushFalse);
            let join = self.emit(Op::Jump(0));
            self.patch(finished);
            self.emit(Op::Pop);
            self.emit(Op::PushUndefined);
            self.emit(Op::PushTrue);
            self.patch(join);
        } else {
            self.emit(Op::IteratorNext);
        }
        let done = self.emit(Op::JumpIfTrue(0));
        self.emit(Op::SetLocal(item));
        for _ in 0..3 {
            self.emit(Op::Pop);
        }

        self.push_breakable(labels, true, true);
        let loop_control = self.f().control.len() - 1;
        let handler = self.emit(Op::PushFinally(0));
        self.f().control.push(Control::Iterator { slot: iter, loop_control, awaiting });
        match head {
            // `for (using x of ...)`: each iteration disposes its own value.
            ForInHead::Decl(kind, name) if kind.using().is_some() => self.using_region(|c| {
                c.emit(Op::GetLocal(item));
                c.using_add(*kind)?;
                c.bind_pattern(name, Some(*kind))?;
                c.stmt(body)
            })?,
            ForInHead::Decl(kind, name) => {
                self.emit(Op::GetLocal(item));
                self.bind_pattern(name, Some(*kind))?;
                self.stmt(body)?;
            }
            ForInHead::Pattern(p) => {
                self.emit(Op::GetLocal(item));
                self.bind_pattern(p, None)?;
                self.stmt(body)?;
            }
            ForInHead::Target(target) => {
                self.assign_from_local(*target, item)?;
                self.stmt(body)?;
            }
            ForInHead::VarInit(..) => return self.err("Invalid for-of loop initializer"),
        }
        self.f().control.pop();
        self.emit(Op::PopTry);
        let cont = self.here();
        if let Some(slot) = binding {
            self.emit(Op::CloseUpvalue(slot));
        }
        self.emit(Op::Jump(start));

        self.patch(handler);
        self.emit(Op::PushI32(1));
        self.emit(Op::StrictEq);
        let returning = self.emit(Op::JumpIfFalse(0));
        self.emit(Op::GetLocal(iter));
        self.close_iterator(awaiting, true);
        self.emit(Op::Throw);
        self.patch(returning);
        self.emit(Op::GetLocal(iter));
        self.close_iterator(awaiting, false);
        self.emit_exit(Exit::Return);

        self.patch(done);
        for _ in 0..3 {
            self.emit(Op::Pop);
        }
        self.pop_breakable(Some(cont));
        self.pop_scope();
        Ok(())
    }

    /// `target = <local slot>` as a statement (the `for-in` loop variable).
    pub(super) fn assign_from_local(&mut self, target: ExprId, slot: u16) -> CResult<()> {
        let ast = self.ast;
        match ast.expr(target) {
            Expr::Ident(name) => {
                self.emit(Op::GetLocal(slot));
                self.store_ident(*name)?;
            }
            Expr::Member(obj, name) => {
                self.expr(*obj)?;
                self.emit(Op::GetLocal(slot));
                self.emit_set_prop(*name);
            }
            Expr::Index(obj, key) => {
                self.expr(*obj)?;
                self.expr(*key)?;
                self.emit(Op::GetLocal(slot));
                self.emit(self.element_op(*key, true));
            }
            Expr::SuperMember(name) => {
                self.compile_this();
                self.emit(Op::GetLocal(slot));
                self.emit(Op::SetSuperProp(*name));
            }
            Expr::SuperIndex(key) => {
                self.compile_this();
                self.expr(*key)?;
                self.emit(Op::GetSuperBase);
                self.emit(Op::GetLocal(slot));
                self.emit(Op::SetSuperElem);
            }
            Expr::Call(..) if !self.f().strict => {
                self.expr(target)?;
                self.emit(Op::Pop);
                self.emit(Op::ThrowInvalidLhs);
            }
            _ => return self.err("Invalid left-hand side in for-in loop"),
        }
        self.emit(Op::Pop);
        Ok(())
    }
}

/// The reference of a destructuring target, evaluated into temporaries
/// before the value it takes was read.
enum TargetRef {
    /// `obj.name` or `obj[key]`: the object and the key.
    Member { target: ExprId, obj: u16, key: Option<u16> },
    /// `super.name` or `super[key]`: `this`, optional key and super base.
    Super { target: ExprId, this_slot: u16, key: Option<(u16, u16)> },
    /// A name a `with` object or an `eval` may bind: the dynamic variable,
    /// and the environment `ResolveWith` found for it.
    Dynamic { var: u16, env: u16, name: Atom },
}

impl Compiler<'_> {
    /// Evaluates the reference of the member target of an assignment
    /// element, when it has one: `DestructuringAssignmentTarget` runs before
    /// the element's value is read (ECMA-262 §13.15.5.5 and §13.15.5.6).
    fn pattern_target(&mut self, p: &Pattern, kind: Option<VarKind>) -> CResult<Option<TargetRef>> {
        let target = match p {
            Pattern::Target(t) => *t,
            Pattern::Default(inner, _) | Pattern::Rest(inner) => return self.pattern_target(inner, kind),
            Pattern::Name(n) if matches!(kind, None | Some(VarKind::Var)) => {
                let Some(var) = self.with_reference(*n)? else { return Ok(None) };
                self.emit(Op::ResolveWith(var));
                let env = self.temp()?;
                self.save_local(env);
                return Ok(Some(TargetRef::Dynamic { var, env, name: *n }));
            }
            _ => return Ok(None),
        };
        if kind.is_some() {
            return Ok(None);
        }
        let ast = self.ast;
        let (obj, key) = match ast.expr(target) {
            Expr::Member(obj, _) => (*obj, None),
            Expr::Index(obj, key) => (*obj, Some(*key)),
            Expr::SuperMember(_) => {
                self.compile_this();
                let this_slot = self.temp()?;
                self.save_local(this_slot);
                return Ok(Some(TargetRef::Super { target, this_slot, key: None }));
            }
            Expr::SuperIndex(key) => {
                let key = *key;
                self.compile_this();
                let this_slot = self.temp()?;
                self.save_local(this_slot);
                self.expr(key)?;
                let key_slot = self.temp()?;
                self.save_local(key_slot);
                self.emit(Op::GetSuperBase);
                let base_slot = self.temp()?;
                self.save_local(base_slot);
                return Ok(Some(TargetRef::Super { target, this_slot, key: Some((key_slot, base_slot)) }));
            }
            _ => return Ok(None),
        };
        self.expr(obj)?;
        let obj = self.temp()?;
        self.save_local(obj);
        let key = match key {
            Some(key) => {
                self.expr(key)?;
                let slot = self.temp()?;
                self.save_local(slot);
                Some(slot)
            }
            None => None,
        };
        Ok(Some(TargetRef::Member { target, obj, key }))
    }

    /// Binds the value on the stack to the element `p`; `target` is its
    /// reference when `pattern_target` evaluated one.
    fn bind_element(&mut self, p: &Pattern, kind: Option<VarKind>, target: Option<TargetRef>) -> CResult<()> {
        let Some(target) = target else { return self.bind_pattern(p, kind) };
        if let Pattern::Default(_, e) = p {
            let name = match target {
                TargetRef::Dynamic { name, .. } => name,
                TargetRef::Member { .. } | TargetRef::Super { .. } => Atom::EMPTY,
            };
            self.emit(Op::Dup);
            let present = self.emit(Op::JumpIfNotUndefined(0));
            self.emit(Op::Pop);
            self.expr_named(*e, name)?;
            self.patch(present);
        }
        let (target, obj, key) = match target {
            TargetRef::Member { target, obj, key } => (target, obj, key),
            TargetRef::Super { target, this_slot, key } => {
                let ast = self.ast;
                match (ast.expr(target), key) {
                    (Expr::SuperMember(name), None) => {
                        self.emit(Op::GetLocal(this_slot));
                        self.emit(Op::Swap);
                        self.emit(Op::SetSuperProp(*name));
                        self.emit(Op::Pop);
                        self.chain.free_temp(this_slot);
                    }
                    (Expr::SuperIndex(_), Some((key_slot, base_slot))) => {
                        let val = self.temp()?;
                        self.save_local(val);
                        self.emit(Op::GetLocal(this_slot));
                        self.emit(Op::GetLocal(key_slot));
                        self.emit(Op::GetLocal(base_slot));
                        self.emit(Op::GetLocal(val));
                        self.emit(Op::SetSuperElem);
                        self.emit(Op::Pop);
                        self.chain.free_temp(val);
                        self.chain.free_temp(base_slot);
                        self.chain.free_temp(key_slot);
                        self.chain.free_temp(this_slot);
                    }
                    _ => unreachable!("pattern_target super mismatch"),
                }
                return Ok(());
            }
            TargetRef::Dynamic { var, env, .. } => {
                self.emit(Op::GetLocal(env));
                self.emit(Op::Swap);
                self.emit(Op::SetResolved(var));
                self.emit(Op::Pop);
                self.chain.free_temp(env);
                return Ok(());
            }
        };
        self.emit(Op::GetLocal(obj));
        self.emit(Op::Swap);
        let ast = self.ast;
        match (ast.expr(target), key) {
            (Expr::Index(_, key_expr), Some(slot)) => {
                self.emit(Op::GetLocal(slot));
                self.emit(Op::Swap);
                self.emit(self.element_op(*key_expr, true));
                self.chain.free_temp(slot);
            }
            (Expr::Member(_, name), _) => drop(self.emit_set_prop(*name)),
            _ => unreachable!("pattern_target takes member targets"),
        }
        self.emit(Op::Pop);
        self.chain.free_temp(obj);
        Ok(())
    }

    pub(super) fn declare_pattern(&mut self, p: &Pattern, kind: BindingKind) -> CResult<()> {
        let mut names = Vec::new();
        p.names(&mut names);
        for n in names {
            if self.chain.declared_here(n).is_some() {
                return self.err("Duplicate binding name");
            }
            let slot = self.declare(n, kind)?;
            self.emit(Op::PushHole);
            self.save_local(slot);
        }
        Ok(())
    }

    fn save_local(&mut self, slot: u16) {
        self.emit(Op::SetLocal(slot));
        self.emit(Op::Pop);
    }

    pub(super) fn bind_pattern(&mut self, p: &Pattern, kind: Option<VarKind>) -> CResult<()> {
        match p {
            Pattern::Name(n) => {
                if let Some(k) = kind {
                    self.init_binding(*n, k)?;
                } else {
                    self.store_ident(*n)?;
                    self.emit(Op::Pop);
                }
            }
            Pattern::Target(t) => {
                let v = self.temp()?;
                self.save_local(v);
                self.assign_from_local(*t, v)?;
                self.chain.free_temp(v);
            }
            Pattern::Rest(inner) => self.bind_pattern(inner, kind)?,
            Pattern::Default(inner, e) => {
                self.emit(Op::Dup);
                let present = self.emit(Op::JumpIfNotUndefined(0));
                self.emit(Op::Pop);
                self.expr_named(*e, inner.name().unwrap_or(Atom::EMPTY))?;
                self.patch(present);
                self.bind_pattern(inner, kind)?;
            }
            Pattern::Object(props, rest) => {
                self.push_scope();
                self.emit(Op::CheckDefined);
                let obj = self.temp()?;
                self.save_local(obj);
                let mut exclude = Vec::new();
                for (k, expr, inner) in props {
                    self.emit(Op::GetLocal(obj));
                    if let Some(e) = expr {
                        self.expr(*e)?;
                        self.emit(Op::ToPropertyKey);
                        if rest.is_some() {
                            let slot = self.temp()?;
                            self.emit(Op::SetLocal(slot));
                            exclude.push(Op::GetLocal(slot));
                        }
                    }
                    let target = self.pattern_target(inner, kind)?;
                    if expr.is_some() {
                        self.emit(Op::GetElem);
                    } else {
                        self.emit_get_prop(*k);
                        exclude.push(Op::PushKey(*k));
                    }
                    self.bind_element(inner, kind, target)?;
                }
                if let Some(r) = rest {
                    let target = self.pattern_target(r, kind)?;
                    self.emit(Op::NewObject);
                    self.emit(Op::GetLocal(obj));
                    let Ok(count) = u16::try_from(exclude.len()) else {
                        return self.err("Too many excluded properties");
                    };
                    for op in exclude {
                        self.emit(op);
                    }
                    self.emit(Op::CopyDataProps(count));
                    self.bind_element(r, kind, target)?;
                }
                self.pop_scope();
            }
            Pattern::Array(items) => self.array_pattern(items, kind)?,
        }
        Ok(())
    }

    fn array_pattern(&mut self, items: &[Option<Pattern>], kind: Option<VarKind>) -> CResult<()> {
        self.push_scope();
        let it = self.temp()?;
        let next = self.temp()?;
        let done = self.temp()?;
        let val = self.temp()?;
        self.emit(Op::GetIterator);
        self.save_local(next);
        self.save_local(it);
        self.emit(Op::PushFalse);
        self.save_local(done);
        let handler = self.emit(Op::PushFinally(0));
        for part in items {
            let rest = matches!(part, Some(Pattern::Rest(_)));
            // A member target is evaluated before the iterator steps; when
            // that throws or returns, the handler closes the iterator.
            let target = match part {
                Some(p) => self.pattern_target(p, kind)?,
                None => None,
            };
            self.emit(Op::GetLocal(done));
            let ended = self.emit(Op::JumpIfTrue(0));
            self.emit(Op::PushTrue);
            self.save_local(done);
            self.emit(Op::GetLocal(it));
            self.emit(Op::GetLocal(next));
            if rest {
                self.emit(Op::IteratorRest);
            } else {
                self.emit(Op::IteratorNext);
                self.save_local(done);
                self.save_local(val);
                self.emit(Op::Pop);
                self.emit(Op::Pop);
                self.emit(Op::GetLocal(val));
            }
            let ready = self.emit(Op::Jump(0));
            self.patch(ended);
            self.emit(if rest { Op::NewArray(0) } else { Op::PushUndefined });
            self.patch(ready);
            if let Some(p) = part {
                self.bind_element(p, kind, target)?;
            } else {
                self.emit(Op::Pop);
            }
        }
        self.emit(Op::PopTry);
        self.close_pattern(it, done, false);
        let end = self.emit(Op::Jump(0));
        self.patch(handler);
        self.emit(Op::PushI32(1));
        self.emit(Op::StrictEq);
        let ret = self.emit(Op::JumpIfFalse(0));
        self.close_pattern(it, done, true);
        self.emit(Op::Throw);
        self.patch(ret);
        self.close_pattern(it, done, false);
        self.emit_exit(Exit::Return);
        self.patch(end);
        self.pop_scope();
        Ok(())
    }

    fn close_pattern(&mut self, it: u16, done: u16, throwing: bool) {
        self.emit(Op::GetLocal(done));
        let end = self.emit(Op::JumpIfTrue(0));
        self.emit(Op::GetLocal(it));
        self.emit(Op::IteratorClose(throwing));
        self.patch(end);
    }
}

impl Compiler<'_> {
    // The iterator is consumed. During a thrown completion, a close error
    // (including rejection of an asynchronous return) preserves the original throw.
    pub(super) fn close_iterator(&mut self, awaiting: bool, throwing: bool) {
        if !awaiting {
            self.emit(Op::IteratorClose(throwing));
            return;
        }
        let protect = throwing.then(|| self.emit(Op::PushCatch(0)));
        if throwing {
            self.emit(Op::Dup);
        }
        self.emit(Op::Dup);
        self.emit(Op::GetProp(Atom::RETURN));
        self.emit(Op::Dup);
        let missing = self.emit(Op::JumpIfNullish(0));
        self.emit(Op::Swap);
        self.emit(Op::Call(0));
        self.emit(Op::Await);
        self.emit(Op::CheckIteratorObject);
        self.emit(Op::Pop);
        let end = self.emit(Op::Jump(0));
        self.patch(missing);
        self.emit(Op::Pop);
        self.emit(Op::Pop);
        self.patch(end);
        if let Some(handler) = protect {
            self.emit(Op::Pop);
            self.emit(Op::PopTry);
            let normal = self.emit(Op::Jump(0));
            self.patch(handler);
            self.emit(Op::Pop);
            self.emit(Op::Pop);
            self.patch(normal);
        }
    }

    pub(super) fn yield_star(&mut self) -> CResult<()> {
        let awaiting = self.f().is_async;
        self.emit(if awaiting { Op::GetAsyncIterator } else { Op::GetIterator });
        let next = self.temp()?;
        let iter = self.temp()?;
        let kind = self.temp()?;
        let arg = self.temp()?;
        self.save_local(next);
        self.save_local(iter);
        self.emit(Op::PushUndefined);
        self.save_local(arg);
        self.emit(Op::PushI32(0));
        self.save_local(kind);
        let start = self.here();
        self.emit(Op::CheckFuel);
        self.emit(Op::GetLocal(kind));
        self.emit(Op::PushI32(1));
        self.emit(Op::StrictEq);
        let not_throw = self.emit(Op::JumpIfFalse(0));
        self.emit(Op::GetLocal(iter));
        self.emit(Op::GetProp(Atom::THROW));
        self.emit(Op::Dup);
        let has_throw = self.emit(Op::JumpIfNotNullish(0));
        self.emit(Op::Pop);
        self.emit(Op::GetLocal(iter));
        self.close_iterator(awaiting, false);
        self.emit(Op::MissingDelegateThrow);
        self.patch(has_throw);
        let call_throw = self.emit(Op::Jump(0));
        self.patch(not_throw);
        self.emit(Op::GetLocal(kind));
        self.emit(Op::PushI32(2));
        self.emit(Op::StrictEq);
        let use_next = self.emit(Op::JumpIfFalse(0));
        self.emit(Op::GetLocal(iter));
        self.emit(Op::GetProp(Atom::RETURN));
        self.emit(Op::Dup);
        let has_return = self.emit(Op::JumpIfNotNullish(0));
        self.emit(Op::Pop);
        self.emit(Op::GetLocal(arg));
        if awaiting {
            self.emit(Op::Await);
        }
        self.emit_exit(Exit::Return);
        self.patch(has_return);
        let call_return = self.emit(Op::Jump(0));
        self.patch(use_next);
        self.emit(Op::GetLocal(next));
        self.patch(call_throw);
        self.patch(call_return);
        self.emit(Op::GetLocal(iter));
        self.emit(Op::GetLocal(arg));
        self.emit(Op::Call(1));
        if awaiting {
            self.emit(Op::Await);
        }
        self.emit(Op::CheckIteratorObject);
        self.emit(Op::Dup);
        self.emit(Op::GetProp(Atom::DONE));
        let yield_result = self.emit(Op::JumpIfFalse(0));
        self.emit(Op::GetProp(Atom::VALUE));
        self.emit(Op::GetLocal(kind));
        self.emit(Op::PushI32(2));
        self.emit(Op::StrictEq);
        let end = self.emit(Op::JumpIfFalse(0));
        self.emit_exit(Exit::Return);
        self.patch(yield_result);
        if awaiting {
            self.emit(Op::GetProp(Atom::VALUE));
        }
        let result = self.temp()?;
        self.save_local(result);
        let handler = self.emit(Op::PushFinally(0));
        self.emit(Op::GetLocal(result));
        self.emit(if awaiting { Op::Yield } else { Op::YieldDelegate });
        self.emit(Op::PopTry);
        self.emit(Op::PushI32(0));
        self.patch(handler);
        self.save_local(kind);
        self.save_local(arg);
        self.emit(Op::Jump(start));
        self.patch(end);
        for slot in [result, arg, kind, iter, next] {
            self.chain.free_temp(slot);
        }
        Ok(())
    }
}
