use super::assign::Store;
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
        self.emit(if awaiting { VOp::GetAsyncIterator } else { VOp::GetIterator });
        self.save_local(next);
        self.save_local(iter);
        let start = self.here();
        self.emit(VOp::GetLocal(iter));
        self.emit(VOp::GetLocal(next));
        if awaiting {
            self.emit(VOp::Dup2);
            self.emit(VOp::Swap);
            self.emit(VOp::Call(Some(0)));
            self.emit(VOp::Await);
            self.emit(VOp::CheckIteratorObject);
            self.emit(VOp::Dup);
            self.emit_get_prop(Atom::DONE);
            let finished = self.emit(VOp::JumpIfTrue);
            self.emit_get_prop(Atom::VALUE);
            self.emit(VOp::PushFalse);
            let join = self.f().em.jump();
            self.patch(finished);
            self.emit(VOp::Pop);
            self.emit(VOp::PushUndefined);
            self.emit(VOp::PushTrue);
            self.patch(join);
        } else {
            self.emit(VOp::IteratorNext);
        }
        let done = self.emit(VOp::JumpIfTrue);
        self.emit(VOp::SetLocal(item));
        for _ in 0..3 {
            self.emit(VOp::Pop);
        }

        self.push_breakable(labels, true, true);
        let loop_control = self.f().control.len() - 1;
        let handler = self.try_begin(Handler::Finally);
        self.f().control.push(Control::Iterator { slot: iter, loop_control, awaiting });
        match head {
            // `for (using x of ...)`: each iteration disposes its own value.
            ForInHead::Decl(kind, name) if kind.using().is_some() => self.using_region(|c| {
                c.emit(VOp::GetLocal(item));
                c.using_add(*kind);
                c.bind_pattern(name, Some(*kind))?;
                c.stmt(body)
            })?,
            ForInHead::Decl(kind, name) => {
                self.emit(VOp::GetLocal(item));
                self.bind_pattern(name, Some(*kind))?;
                self.stmt(body)?;
            }
            ForInHead::Pattern(p) => {
                self.emit(VOp::GetLocal(item));
                self.bind_pattern(p, None)?;
                self.stmt(body)?;
            }
            ForInHead::Target(target) => {
                self.assign_from_local(*target, item)?;
                self.stmt(body)?;
            }
            ForInHead::VarInit(..) => unreachable!("initializer is only valid in for-in"),
        }
        self.f().control.pop();
        self.try_end();
        let cont = self.here();
        if let Some(slot) = binding {
            self.emit(VOp::CloseUpvalue(slot));
        }
        self.jump_back(start);

        self.handler_here(handler);
        self.emit(VOp::PushI32(1));
        self.emit(VOp::Binary(BinOp::StrictEq));
        let returning = self.emit(VOp::JumpIfFalse);
        self.emit(VOp::GetLocal(iter));
        self.close_iterator(awaiting, true);
        self.emit(VOp::Throw);
        self.patch(returning);
        self.emit(VOp::GetLocal(iter));
        self.close_iterator(awaiting, false);
        self.emit_exit(Exit::Return);

        self.patch(done);
        for _ in 0..3 {
            self.emit(VOp::Pop);
        }
        self.pop_breakable(Some(cont));
        self.pop_scope();
        Ok(())
    }
}

/// A destructuring reference saved before reading the element's value.
enum TargetRef {
    /// The receiver of a named property, or the environment found by `ResolveWith`.
    Receiver { slot: u16, store: Store },
    Element { obj: u16, key: u16, op: VOp },
    /// A computed `super` target also captures the base before the value is read.
    SuperElement { this: u16, key: u16, base: u16 },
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
                self.emit(VOp::ResolveWith(var));
                let slot = self.save_temp()?;
                return Ok(Some(TargetRef::Receiver { slot, store: Store::Ready(VOp::SetResolved(var)) }));
            }
            _ => return Ok(None),
        };
        if kind.is_some() {
            return Ok(None);
        }
        let reference = match *self.ast.expr(target) {
            Expr::Member(obj, name) => {
                self.expr(obj)?;
                TargetRef::Receiver { slot: self.save_temp()?, store: Store::Member(name) }
            }
            Expr::Index(obj, key) => {
                self.expr(obj)?;
                let obj = self.save_temp()?;
                self.expr(key)?;
                TargetRef::Element { obj, key: self.save_temp()?, op: self.element_op(key, true) }
            }
            Expr::SuperMember(name) => {
                self.compile_this()?;
                let slot = self.save_temp()?;
                TargetRef::Receiver { slot, store: Store::Ready(VOp::SetSuperProp(name)) }
            }
            Expr::SuperIndex(key) => {
                self.compile_this()?;
                let this = self.save_temp()?;
                self.expr(key)?;
                let key = self.save_temp()?;
                self.emit(VOp::GetSuperBase);
                TargetRef::SuperElement { this, key, base: self.save_temp()? }
            }
            _ => return Ok(None),
        };
        Ok(Some(reference))
    }

    fn default_value(&mut self, target: &Pattern, init: ExprId) -> CResult<()> {
        self.emit(VOp::Dup);
        let present = self.emit(VOp::JumpIfNotUndefined);
        self.emit(VOp::Pop);
        self.expr_named(init, target.name().unwrap_or(Atom::EMPTY))?;
        self.patch(present);
        Ok(())
    }

    /// Binds the value on the stack to the element `p`; `target` is its
    /// reference when `pattern_target` evaluated one.
    fn bind_element(&mut self, p: &Pattern, kind: Option<VarKind>, target: Option<TargetRef>) -> CResult<()> {
        let Some(target) = target else { return self.bind_pattern(p, kind) };
        if let Pattern::Default(inner, init) = p {
            self.default_value(inner, *init)?;
        }
        let (receiver, key, store) = match target {
            TargetRef::Receiver { slot, store } => (slot, None, store),
            TargetRef::Element { obj, key, op } => (obj, Some(key), Store::Ready(op)),
            TargetRef::SuperElement { this, key, base } => {
                let value = self.save_temp()?;
                for slot in [this, key, base, value] {
                    self.emit(VOp::GetLocal(slot));
                }
                self.emit(VOp::SetSuperElem);
                self.emit(VOp::Pop);
                for slot in [value, base, key, this] {
                    self.chain.free_temp(slot);
                }
                return Ok(());
            }
        };
        for slot in std::iter::once(receiver).chain(key) {
            self.emit(VOp::GetLocal(slot));
            self.emit(VOp::Swap);
        }
        self.finish_store(store, false)?;
        if let Some(slot) = key {
            self.chain.free_temp(slot);
        }
        self.emit(VOp::Pop);
        self.chain.free_temp(receiver);
        Ok(())
    }

    pub(super) fn declare_pattern(&mut self, p: &Pattern, kind: BindingKind) -> CResult<()> {
        for &n in p.bound_names(&mut Vec::new()) {
            let slot = self.declare(n, kind)?;
            self.emit(VOp::PushHole);
            self.save_local(slot);
        }
        Ok(())
    }

    pub(super) fn bind_pattern(&mut self, p: &Pattern, kind: Option<VarKind>) -> CResult<()> {
        match p {
            Pattern::Name(n) => {
                if let Some(k) = kind {
                    self.init_binding(*n, k)?;
                } else {
                    self.store_ident(*n)?;
                    self.emit(VOp::Pop);
                }
            }
            Pattern::Target(t) => {
                let v = self.save_temp()?;
                self.assign_from_local(*t, v)?;
                self.chain.free_temp(v);
            }
            Pattern::Rest(inner) => self.bind_pattern(inner, kind)?,
            Pattern::Default(inner, e) => {
                self.default_value(inner, *e)?;
                self.bind_pattern(inner, kind)?;
            }
            Pattern::Object(props, rest) => {
                self.push_scope();
                self.emit(VOp::CheckDefined);
                let obj = self.save_temp()?;
                let mut exclude = Vec::new();
                for (k, expr, inner) in props {
                    self.emit(VOp::GetLocal(obj));
                    if let Some(e) = expr {
                        self.expr(*e)?;
                        self.emit(VOp::ToPropertyKey);
                        if rest.is_some() {
                            let slot = self.temp()?;
                            self.emit(VOp::SetLocal(slot));
                            exclude.push(VOp::GetLocal(slot));
                        }
                    }
                    let target = self.pattern_target(inner, kind)?;
                    if expr.is_some() {
                        self.emit(VOp::GetElem);
                    } else {
                        self.emit_get_prop(*k);
                        exclude.push(VOp::PushKey(*k));
                    }
                    self.bind_element(inner, kind, target)?;
                }
                if let Some(r) = rest {
                    let target = self.pattern_target(r, kind)?;
                    self.emit(VOp::NewObject);
                    self.emit(VOp::GetLocal(obj));
                    let Ok(count) = u16::try_from(exclude.len()) else {
                        return self.err("Too many excluded properties");
                    };
                    for op in exclude {
                        self.emit(op);
                    }
                    self.emit(VOp::CopyDataProps(count));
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
        self.emit(VOp::GetIterator);
        self.save_local(next);
        self.save_local(it);
        self.emit(VOp::PushFalse);
        self.save_local(done);
        let handler = self.try_begin(Handler::Finally);
        for part in items {
            let rest = matches!(part, Some(Pattern::Rest(_)));
            // A member target is evaluated before the iterator steps; when
            // that throws or returns, the handler closes the iterator.
            let target = match part {
                Some(p) => self.pattern_target(p, kind)?,
                None => None,
            };
            self.emit(VOp::GetLocal(done));
            let ended = self.emit(VOp::JumpIfTrue);
            self.emit(VOp::PushTrue);
            self.save_local(done);
            self.emit(VOp::GetLocal(it));
            self.emit(VOp::GetLocal(next));
            if rest {
                self.emit(VOp::IteratorRest);
            } else {
                self.emit(VOp::IteratorNext);
                self.save_local(done);
                self.save_local(val);
                self.emit(VOp::Pop);
                self.emit(VOp::Pop);
                self.emit(VOp::GetLocal(val));
            }
            let ready = self.f().em.jump();
            self.patch(ended);
            self.emit(if rest { VOp::NewArray(0) } else { VOp::PushUndefined });
            self.patch(ready);
            if let Some(p) = part {
                self.bind_element(p, kind, target)?;
            } else {
                self.emit(VOp::Pop);
            }
        }
        self.try_end();
        self.close_pattern(it, done, false);
        let end = self.f().em.jump();
        self.handler_here(handler);
        self.emit(VOp::PushI32(1));
        self.emit(VOp::Binary(BinOp::StrictEq));
        let ret = self.emit(VOp::JumpIfFalse);
        self.close_pattern(it, done, true);
        self.emit(VOp::Throw);
        self.patch(ret);
        self.close_pattern(it, done, false);
        self.emit_exit(Exit::Return);
        self.patch(end);
        self.pop_scope();
        Ok(())
    }

    fn close_pattern(&mut self, it: u16, done: u16, throwing: bool) {
        self.emit(VOp::GetLocal(done));
        let end = self.emit(VOp::JumpIfTrue);
        self.emit(VOp::GetLocal(it));
        self.emit(VOp::IteratorClose(throwing));
        self.patch(end);
    }
}

impl Compiler<'_> {
    // The iterator is consumed. During a thrown completion, a close error
    // (including rejection of an asynchronous return) preserves the original throw.
    pub(super) fn close_iterator(&mut self, awaiting: bool, throwing: bool) {
        if !awaiting {
            self.emit(VOp::IteratorClose(throwing));
            return;
        }
        let protect = throwing.then(|| self.try_begin(Handler::Catch));
        if throwing {
            self.emit(VOp::Dup);
        }
        self.emit(VOp::Dup);
        self.emit(VOp::GetProp(Atom::RETURN));
        self.emit(VOp::Dup);
        let missing = self.emit(VOp::JumpIfNullish);
        self.emit(VOp::Swap);
        self.emit(VOp::Call(Some(0)));
        self.emit(VOp::Await);
        self.emit(VOp::CheckIteratorObject);
        self.emit(VOp::Pop);
        let end = self.f().em.jump();
        self.patch(missing);
        self.emit(VOp::Pop);
        self.emit(VOp::Pop);
        self.patch(end);
        if let Some(handler) = protect {
            self.emit(VOp::Pop);
            self.try_end();
            let normal = self.f().em.jump();
            self.handler_here(handler);
            self.emit(VOp::Pop);
            self.emit(VOp::Pop);
            self.patch(normal);
        }
    }

    pub(super) fn yield_star(&mut self) -> CResult<()> {
        let awaiting = self.f().is_async;
        self.emit(if awaiting { VOp::GetAsyncIterator } else { VOp::GetIterator });
        let next = self.temp()?;
        let iter = self.temp()?;
        let kind = self.temp()?;
        let arg = self.temp()?;
        self.save_local(next);
        self.save_local(iter);
        self.emit(VOp::PushUndefined);
        self.save_local(arg);
        self.emit(VOp::PushI32(0));
        self.save_local(kind);
        let start = self.here();
        self.emit(VOp::GetLocal(kind));
        self.emit(VOp::PushI32(1));
        self.emit(VOp::Binary(BinOp::StrictEq));
        let not_throw = self.emit(VOp::JumpIfFalse);
        self.emit(VOp::GetLocal(iter));
        self.emit(VOp::GetProp(Atom::THROW));
        self.emit(VOp::Dup);
        let has_throw = self.emit(VOp::JumpIfNotNullish);
        self.emit(VOp::Pop);
        self.emit(VOp::GetLocal(iter));
        self.close_iterator(awaiting, false);
        self.emit(VOp::MissingDelegateThrow);
        self.patch(has_throw);
        let call_throw = self.f().em.jump();
        self.patch(not_throw);
        self.emit(VOp::GetLocal(kind));
        self.emit(VOp::PushI32(2));
        self.emit(VOp::Binary(BinOp::StrictEq));
        let use_next = self.emit(VOp::JumpIfFalse);
        self.emit(VOp::GetLocal(iter));
        self.emit(VOp::GetProp(Atom::RETURN));
        self.emit(VOp::Dup);
        let has_return = self.emit(VOp::JumpIfNotNullish);
        self.emit(VOp::Pop);
        self.emit(VOp::GetLocal(arg));
        if awaiting {
            self.emit(VOp::Await);
        }
        self.emit_exit(Exit::Return);
        self.patch(has_return);
        let call_return = self.f().em.jump();
        self.patch(use_next);
        self.emit(VOp::GetLocal(next));
        self.patch(call_throw);
        self.patch(call_return);
        self.emit(VOp::GetLocal(iter));
        self.emit(VOp::GetLocal(arg));
        self.emit(VOp::Call(Some(1)));
        if awaiting {
            self.emit(VOp::Await);
        }
        self.emit(VOp::CheckIteratorObject);
        self.emit(VOp::Dup);
        self.emit(VOp::GetProp(Atom::DONE));
        let yield_result = self.emit(VOp::JumpIfFalse);
        self.emit(VOp::GetProp(Atom::VALUE));
        self.emit(VOp::GetLocal(kind));
        self.emit(VOp::PushI32(2));
        self.emit(VOp::Binary(BinOp::StrictEq));
        let end = self.emit(VOp::JumpIfFalse);
        self.emit_exit(Exit::Return);
        self.patch(yield_result);
        if awaiting {
            self.emit(VOp::GetProp(Atom::VALUE));
        }
        let result = self.save_temp()?;
        let handler = self.try_begin(Handler::Finally);
        self.emit(VOp::GetLocal(result));
        self.emit(if awaiting { VOp::Yield } else { VOp::YieldDelegate });
        self.try_end();
        self.emit(VOp::PushI32(0));
        self.handler_here(handler);
        self.save_local(kind);
        self.save_local(arg);
        self.jump_back(start);
        self.patch(end);
        for slot in [result, arg, kind, iter, next] {
            self.chain.free_temp(slot);
        }
        Ok(())
    }
}
