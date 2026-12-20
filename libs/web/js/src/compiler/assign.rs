//! Assignments: `=`, the compound and logical operators, `++` and `--`.

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum WriteKind {
    Assign,
    FromLocal,
    Compound,
    Logical,
    Update,
}

/// The write left after evaluating the reference. Named properties in
/// ordinary assignments allocate their store IC after the right-hand side.
pub(super) enum Store {
    Ident(Atom),
    Member(Atom),
    ThisMember(Atom),
    Ready(VOp),
}

enum AssignPost {
    Write(Store, Option<BinOp>),
    Logical { store: Store, skip: usize, cleanup: u8 },
    CondEnd(usize),
}

impl Compiler<'_> {
    /// Compiles `id` whose result is discarded, emitting `IncLocal` / `DecLocal`
    /// directly for `i++` / `i--` / `++i` / `--i` on plain initialized locals.
    pub(super) fn expr_discard(&mut self, id: ExprId) -> CResult<()> {
        let ast = self.ast;
        match ast.expr(id) {
            Expr::Update(inc, _prefix, target) => {
                if let Expr::Ident(name) = ast.expr(*target) {
                    if let Resolved::Local {
                        slot,
                        kind: BindingKind::Param | BindingKind::Var | BindingKind::Let | BindingKind::Function,
                        check_tdz: false,
                    } = self.resolve(*name)?
                    {
                        self.emit(if *inc { VOp::IncLocal(slot) } else { VOp::DecLocal(slot) });
                        return Ok(());
                    }
                }
                self.update(*inc, true, *target)?;
                self.emit(VOp::Pop);
            }
            Expr::Assign(..) => {
                self.assign_chain(id, true)?;
                self.emit(VOp::Pop);
            }
            Expr::Seq(items) => {
                for &e in items {
                    self.expr_discard(e)?;
                }
            }
            _ => {
                self.expr(id)?;
                self.emit(VOp::Pop);
            }
        }
        Ok(())
    }

    /// The dynamic-variable index of `name` when a `with` object or an
    /// `eval` variable environment in scope may bind it: such a reference
    /// is resolved once, before the value it takes is evaluated
    /// (`ResolveWith`), and written through what it resolved to.
    pub(super) fn with_reference(&mut self, name: Atom) -> CResult<Option<u16>> {
        match self.resolve(name)? {
            Resolved::Dynamic(var) => Ok(Some(self.dynamic_index(var)?)),
            _ => Ok(None),
        }
    }

    /// Prepare a reference once, reading its value for a read-modify-write.
    /// The count is the number of saved operands to drop on a logical skip.
    /// A sloppy call target throws at runtime, leaving no write to emit.
    fn prepare_store(&mut self, target: ExprId, kind: WriteKind) -> CResult<Option<(Store, u8)>> {
        let ast = self.ast;
        let read = !matches!(kind, WriteKind::Assign | WriteKind::FromLocal);
        let reference = match *ast.expr(target) {
            // A saved value has no right-hand expression left to evaluate.
            Expr::Ident(name) if kind == WriteKind::FromLocal => (Store::Ident(name), 0),
            Expr::Ident(name) => {
                // Both forms resolve before the right-hand side can change the binding.
                if let Some(i) = self.with_reference(name)? {
                    self.emit(VOp::ResolveWith(i));
                    if read {
                        self.emit(VOp::GetResolved(i));
                    }
                    (Store::Ready(VOp::SetResolved(i)), 1)
                } else if !read && self.f().strict && matches!(self.resolve(name)?, Resolved::Global) {
                    self.emit(VOp::ResolveGlobal(name));
                    (Store::Ready(VOp::SetGlobalResolved(name)), 1)
                } else {
                    if read {
                        self.load_ident(name)?;
                    }
                    (Store::Ident(name), 0)
                }
            }
            Expr::SuperMember(key) => {
                self.compile_this()?;
                if read {
                    self.emit(VOp::Dup);
                    self.emit(VOp::GetSuperProp(key));
                }
                (Store::Ready(VOp::SetSuperProp(key)), 1)
            }
            Expr::SuperIndex(key) => {
                self.compile_this()?;
                self.expr(key)?;
                self.emit(VOp::GetSuperBase);
                if read {
                    self.emit(VOp::GetSuperElem(true));
                }
                (Store::Ready(VOp::SetSuperElem), 3)
            }
            Expr::Member(obj, name) if matches!(kind, WriteKind::Assign | WriteKind::Compound)
                && matches!(ast.expr(obj), Expr::This) && self.plain_this() =>
            {
                if read {
                    self.compile_this()?;
                    self.emit_get_prop(name);
                }
                (Store::ThisMember(name), 0)
            }
            Expr::Member(obj, name) => {
                self.expr(obj)?;
                if read {
                    self.emit(VOp::Dup);
                    self.emit_get_prop(name);
                }
                let store = if kind == WriteKind::Logical {
                    Store::Ready(self.set_prop_op(name))
                } else {
                    Store::Member(name)
                };
                (store, 1)
            }
            Expr::Index(obj, key) => {
                self.expr(obj)?;
                self.expr(key)?;
                if read {
                    self.elem_key_once(key)?;
                    self.emit(VOp::Dup2);
                    self.emit(self.element_op(key, false));
                }
                (Store::Ready(self.element_op(key, true)), 2)
            }
            Expr::Call(..) if !self.f().strict => {
                self.expr(target)?;
                if kind == WriteKind::FromLocal {
                    self.emit(VOp::Pop);
                }
                self.emit(VOp::ThrowInvalidLhs);
                return Ok(None);
            }
            _ => unreachable!("validated assignment target"),
        };
        Ok(Some(reference))
    }

    pub(super) fn finish_store(&mut self, store: Store, discard: bool) -> CResult<()> {
        match store {
            Store::Ident(name) => self.store_ident(name)?,
            Store::Member(name) => {
                self.f().em.drop_stored = discard;
                self.emit_set_prop(name);
            }
            Store::ThisMember(name) => {
                self.f().em.drop_stored = discard;
                match self.alloc_ic(name) {
                    Some(ic) => self.emit(VOp::SetThisPropIC(ic)),
                    None => {
                        self.compile_this()?;
                        self.emit(VOp::Swap);
                        self.emit(VOp::SetProp(name))
                    }
                };
            }
            Store::Ready(op) => {
                if matches!(op, VOp::SetElem) {
                    self.f().em.drop_stored = discard;
                }
                self.emit(op);
            }
        }
        Ok(())
    }

    /// Assigns a saved value to a loop or destructuring target.
    pub(super) fn assign_from_local(&mut self, target: ExprId, slot: u16) -> CResult<()> {
        if let Some((store, _)) = self.prepare_store(target, WriteKind::FromLocal)? {
            self.emit(VOp::GetLocal(slot));
            self.finish_store(store, false)?;
        }
        self.emit(VOp::Pop);
        Ok(())
    }

    /// `++x`, `x++` and their decrements. The postfix forms park the old
    /// value in a temporary.
    pub(super) fn update(&mut self, inc: bool, prefix: bool, target: ExprId) -> CResult<()> {
        if !prefix {
            if let Some(slot) = self.steppable_local(target)? {
                self.emit(VOp::PostUpdate(slot, inc));
                return Ok(());
            }
        }
        let old = if prefix { None } else { Some(self.temp()?) };
        if let Some((store, _)) = self.prepare_store(target, WriteKind::Update)? {
            if let Some(slot) = old {
                self.emit(VOp::ToNumeric);
                self.emit(VOp::SetLocal(slot));
            }
            self.emit(if inc { VOp::Inc } else { VOp::Dec });
            self.finish_store(store, false)?;
        }
        if let Some(slot) = old {
            self.emit(VOp::Pop);
            self.emit(VOp::GetLocal(slot));
            self.chain.free_temp(slot);
        }
        Ok(())
    }

    /// Converts a computed key once, before a read-modify-write of `o[k]`;
    /// a nullish base throws before the key's `toString` runs. A key whose
    /// conversion runs no code can convert at both ends.
    fn elem_key_once(&mut self, key: ExprId) -> CResult<()> {
        let plain = match self.ast.expr(key) {
            Expr::PrivateKey(_) | Expr::Num(_) | Expr::Update(..) => true,
            Expr::Ident(name) => match self.steppable_local(key)? {
                Some(slot) => self.primitive_local(*name, slot),
                None => false,
            },
            _ => false,
        };
        if !plain {
            self.emit(VOp::ToElemKey);
        }
        Ok(())
    }

    /// `this` is the frame's own receiver, which no code can change.
    fn plain_this(&mut self) -> bool {
        let direct_root = self.is_script() && matches!(self.mode, CompileMode::DirectEval(_));
        let f = self.f();
        !f.is_arrow && !f.is_derived_ctor && !direct_root
    }

    /// `a` and `b` both read the same initialised local.
    fn same_local(&mut self, a: ExprId, b: ExprId) -> CResult<bool> {
        let (Expr::Ident(x), Expr::Ident(y)) = (self.ast.expr(a), self.ast.expr(b)) else { return Ok(false) };
        Ok(x == y && matches!(self.resolve(*x)?, Resolved::Local { check_tdz: false, .. }))
    }

    /// Compiles any right-leaning chain of `Assign`, `LogicalAssign`, and `Cond`
    /// iteratively in O(1) native stack, preserving left-to-right reference
    /// resolution, short-circuiting, jump-patching order, and ECMA-262
    /// `NamedEvaluation`. `discard`: the result is not used.
    pub(super) fn assign_chain(&mut self, mut cur: ExprId, discard: bool) -> CResult<()> {
        let ast = self.ast;
        let mut post = Vec::new();
        let mut pending_name = None;
        let target_name = |target| match *ast.expr(target) {
            Expr::Ident(name) if !ast.parenthesized.contains(target) => Some(name),
            _ => None,
        };

        loop {
            match ast.expr(cur) {
                Expr::Cond(test, then, other) => {
                    let (test, then, other) = (*test, *then, *other);
                    pending_name = None;
                    let end = if self.same_local(test, then)? {
                        // `x ? x : y` is `x || y`.
                        self.expr(then)?;
                        self.emit(VOp::Dup);
                        let end = self.emit(VOp::JumpIfTrue);
                        self.emit(VOp::Pop);
                        end
                    } else {
                        let skip = self.jump_unless(test)?;
                        self.expr(then)?;
                        let end = self.f().em.jump();
                        self.patch_all(skip);
                        end
                    };
                    post.push(AssignPost::CondEnd(end));
                    cur = other;
                }
                Expr::Assign(op, target, value) => {
                    let (op, target, value) = (*op, *target, *value);
                    let kind = if op.is_none() { WriteKind::Assign } else { WriteKind::Compound };
                    // On an invalid LHS, still patch enclosing CondEnd / Logical jumps.
                    let Some((store, _)) = self.prepare_store(target, kind)? else { break };
                    pending_name = if op.is_none() { target_name(target) } else { None };
                    post.push(AssignPost::Write(store, op));
                    cur = value;
                }
                Expr::LogicalAssign(op, target, rhs) => {
                    let (op, target, rhs) = (*op, *target, *rhs);
                    let Some((store, cleanup)) = self.prepare_store(target, WriteKind::Logical)? else { break };
                    let skip = self.short_circuit(op);
                    pending_name = target_name(target);
                    post.push(AssignPost::Logical { store, skip, cleanup });
                    cur = rhs;
                }
                _ => {
                    match pending_name {
                        Some(name) => self.expr_named(cur, name)?,
                        None => self.expr(cur)?,
                    }
                    break;
                }
            }
        }

        while let Some(step) = post.pop() {
            match step {
                AssignPost::CondEnd(end) => self.patch(end),
                AssignPost::Write(store, op) => {
                    if let Some(op) = op {
                        self.emit(VOp::Binary(op));
                    }
                    self.finish_store(store, discard && post.is_empty())?;
                }
                AssignPost::Logical { store, skip, cleanup } => {
                    self.finish_store(store, false)?;
                    let end = self.f().em.jump();
                    self.patch(skip);
                    for _ in 0..cleanup {
                        self.emit(VOp::Nip);
                    }
                    self.patch(end);
                }
            }
        }
        Ok(())
    }
}
