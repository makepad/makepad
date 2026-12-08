//! Assignments: `=`, the compound and logical operators, `++` and `--`.

use super::expr::binary_opcode;
use super::*;

enum AssignPost {
    Ident { name: Atom, op: Option<BinOp>, with: Option<u16>, strict_global: bool },
    SuperMember { key: Atom, op: Option<BinOp> },
    SuperIndex { op: Option<BinOp> },
    Member { name: Atom, op: Option<BinOp> },
    Index { key: ExprId, op: Option<BinOp> },
    Logical { ident: Option<Atom>, store: Option<Op>, skip: usize, cleanup: u8 },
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
                    self.validate_identifier(*name)?;
                    if let Resolved::Local {
                        slot,
                        kind: BindingKind::Param | BindingKind::Var | BindingKind::Let | BindingKind::Function,
                        check_tdz: false,
                    } = self.chain.resolve(*name)
                    {
                        self.emit(if *inc { Op::IncLocal(slot) } else { Op::DecLocal(slot) });
                        return Ok(());
                    }
                }
                self.expr(id)?;
                self.emit(Op::Pop);
            }
            Expr::Seq(items) => {
                for &e in items {
                    self.expr_discard(e)?;
                }
            }
            _ => {
                self.expr(id)?;
                self.emit(Op::Pop);
            }
        }
        Ok(())
    }

    /// The dynamic-variable index of `name` when a `with` object or an
    /// `eval` variable environment in scope may bind it: such a reference
    /// is resolved once, before the value it takes is evaluated
    /// (`ResolveWith`), and written through what it resolved to.
    pub(super) fn with_reference(&mut self, name: Atom) -> CResult<Option<u16>> {
        self.validate_identifier(name)?;
        match self.chain.resolve(name) {
            Resolved::Dynamic(var) => Ok(Some(self.dynamic_index(var)?)),
            _ => Ok(None),
        }
    }

    /// `++x`, `x++` and their decrements. The postfix forms park the old
    /// value in a temporary.
    pub(super) fn update(&mut self, inc: bool, prefix: bool, target: ExprId) -> CResult<()> {
        let ast = self.ast;
        let step = if inc { Op::Inc } else { Op::Dec };
        let old = if prefix { None } else { Some(self.temp()?) };
        let save_old = |c: &mut Self| {
            if let Some(slot) = old {
                c.emit(Op::ToNumeric);
                c.emit(Op::SetLocal(slot));
            }
        };
        match ast.expr(target) {
            Expr::Ident(name) => match self.with_reference(*name)? {
                Some(i) => {
                    self.emit(Op::ResolveWith(i));
                    self.emit(Op::GetResolved(i));
                    save_old(self);
                    self.emit(step);
                    self.emit(Op::SetResolved(i));
                }
                None => {
                    self.load_ident(*name)?;
                    save_old(self);
                    self.emit(step);
                    self.store_ident(*name)?;
                }
            },
            Expr::Member(obj, name) => {
                self.expr(*obj)?;
                self.emit(Op::Dup);
                self.emit_get_prop(*name);
                save_old(self);
                self.emit(step);
                self.emit_set_prop(*name);
            }
            Expr::Index(obj, key) => {
                self.expr(*obj)?;
                self.expr(*key)?;
                self.elem_key_once(*key);
                self.emit(Op::Dup2);
                self.emit(self.element_op(*key, false));
                save_old(self);
                self.emit(step);
                self.emit(self.element_op(*key, true));
            }
            Expr::SuperMember(key) => {
                self.compile_this();
                self.emit(Op::Dup);
                self.emit(Op::GetSuperProp(*key));
                save_old(self);
                self.emit(step);
                self.emit(Op::SetSuperProp(*key));
            }
            Expr::SuperIndex(key) => {
                self.compile_this();
                self.expr(*key)?;
                self.emit(Op::GetSuperBase);
                self.emit(Op::GetSuperElem(true));
                save_old(self);
                self.emit(step);
                self.emit(Op::SetSuperElem);
            }
            Expr::Call(..) if !self.f().strict => {
                self.expr(target)?;
                self.emit(Op::Pop);
                self.emit(Op::ThrowInvalidLhs);
            }
            _ => return self.err("Invalid left-hand side expression in increment or decrement"),
        }
        if let Some(slot) = old {
            self.emit(Op::Pop);
            self.emit(Op::GetLocal(slot));
            self.chain.free_temp(slot);
        }
        Ok(())
    }

    /// Converts a computed key once, before a read-modify-write of `o[k]`;
    /// a nullish base throws before the key's `toString` runs.
    fn elem_key_once(&mut self, key: ExprId) {
        if !matches!(self.ast.expr(key), Expr::PrivateKey(_)) {
            self.emit(Op::ToElemKey);
        }
    }

    /// Compiles any right-leaning chain of `Assign`, `LogicalAssign`, and `Cond`
    /// iteratively in O(1) native stack, preserving left-to-right reference
    /// resolution, short-circuiting, jump-patching order, and ECMA-262
    /// `NamedEvaluation`.
    pub(super) fn assign_chain(&mut self, mut cur: ExprId) -> CResult<()> {
        let ast = self.ast;
        let mut post = Vec::new();
        let mut pending_name: Option<Atom> = None;

        loop {
            match ast.expr(cur) {
                Expr::Cond(test, then, other) => {
                    let (test, then, other) = (*test, *then, *other);
                    pending_name = None;
                    self.expr(test)?;
                    let skip = self.emit(Op::JumpIfFalse(0));
                    self.expr(then)?;
                    let end = self.emit(Op::Jump(0));
                    self.patch(skip);
                    post.push(AssignPost::CondEnd(end));
                    cur = other;
                }
                Expr::Assign(op, target, value) => {
                    let (op, target, value) = (*op, *target, *value);
                    pending_name = None;
                    match ast.expr(target) {
                        Expr::Ident(name) => {
                            let name = *name;
                            // Resolve `with` bindings and strict-mode undeclared globals
                            // before evaluating the RHS.
                            let with = self.with_reference(name)?;
                            let strict_global = op.is_none()
                                && with.is_none()
                                && self.f().strict
                                && matches!(self.chain.resolve(name), Resolved::Global);
                            if let Some(i) = with {
                                self.emit(Op::ResolveWith(i));
                            } else if strict_global {
                                self.emit(Op::ResolveGlobal(name));
                            }
                            if op.is_some() {
                                match with {
                                    Some(i) => { self.emit(Op::GetResolved(i)); }
                                    None => self.load_ident(name)?,
                                }
                            } else if !ast.parenthesized.contains(&target.0) {
                                pending_name = Some(name);
                            }
                            post.push(AssignPost::Ident { name, op, with, strict_global });
                        }
                        Expr::SuperMember(key) => {
                            let key = *key;
                            self.compile_this();
                            if op.is_some() {
                                self.emit(Op::Dup);
                                self.emit(Op::GetSuperProp(key));
                            }
                            post.push(AssignPost::SuperMember { key, op });
                        }
                        Expr::SuperIndex(key) => {
                            let key = *key;
                            self.compile_this();
                            self.expr(key)?;
                            self.emit(Op::GetSuperBase);
                            if op.is_some() {
                                self.emit(Op::GetSuperElem(true));
                            }
                            post.push(AssignPost::SuperIndex { op });
                        }
                        Expr::Member(obj, name) => {
                            let (obj, name) = (*obj, *name);
                            self.expr(obj)?;
                            if op.is_some() {
                                self.emit(Op::Dup);
                                self.emit_get_prop(name);
                            }
                            post.push(AssignPost::Member { name, op });
                        }
                        Expr::Index(obj, key) => {
                            let (obj, key) = (*obj, *key);
                            self.expr(obj)?;
                            self.expr(key)?;
                            if op.is_some() {
                                self.elem_key_once(key);
                                self.emit(Op::Dup2);
                                self.emit(self.element_op(key, false));
                            }
                            post.push(AssignPost::Index { key, op });
                        }
                        Expr::Call(..) if !self.f().strict => {
                            self.expr(target)?;
                            self.emit(Op::Pop);
                            self.emit(Op::ThrowInvalidLhs);
                            // Break (not return) so enclosing CondEnd / Logical jumps patch.
                            break;
                        }
                        _ => return self.err("Invalid left-hand side in assignment"),
                    }
                    cur = value;
                }
                Expr::LogicalAssign(op, target, rhs) => {
                    let (op, target, rhs) = (*op, *target, *rhs);
                    let (cleanup, store, ident) = match ast.expr(target) {
                        Expr::Ident(n) => {
                            let n = *n;
                            match self.with_reference(n)? {
                                Some(i) => {
                                    self.emit(Op::ResolveWith(i));
                                    self.emit(Op::GetResolved(i));
                                    (1, Some(Op::SetResolved(i)), Some(n))
                                }
                                None => {
                                    self.load_ident(n)?;
                                    (0, None, Some(n))
                                }
                            }
                        }
                        Expr::SuperMember(k) => {
                            let k = *k;
                            self.compile_this();
                            self.emit(Op::Dup);
                            self.emit(Op::GetSuperProp(k));
                            (1, Some(Op::SetSuperProp(k)), None)
                        }
                        Expr::Member(base, k) => {
                            let (base, k) = (*base, *k);
                            self.expr(base)?;
                            self.emit(Op::Dup);
                            self.emit_get_prop(k);
                            let set_op = self.alloc_ic(k).map_or(Op::SetProp(k), Op::SetPropIC);
                            (1, Some(set_op), None)
                        }
                        Expr::SuperIndex(k) => {
                            let k = *k;
                            self.compile_this();
                            self.expr(k)?;
                            self.emit(Op::GetSuperBase);
                            self.emit(Op::GetSuperElem(true));
                            (3, Some(Op::SetSuperElem), None)
                        }
                        Expr::Index(base, k) => {
                            let (base, k) = (*base, *k);
                            self.expr(base)?;
                            self.expr(k)?;
                            self.elem_key_once(k);
                            self.emit(Op::Dup2);
                            self.emit(self.element_op(k, false));
                            (2, Some(self.element_op(k, true)), None)
                        }
                        _ => return self.err("Invalid assignment target"),
                    };
                    self.emit(Op::Dup);
                    let skip = self.emit(match op {
                        LogOp::And => Op::JumpIfFalse(0),
                        LogOp::Or => Op::JumpIfTrue(0),
                        LogOp::Nullish => Op::JumpIfNotNullish(0),
                    });
                    self.emit(Op::Pop);
                    pending_name = ident.filter(|_| !ast.parenthesized.contains(&target.0));
                    post.push(AssignPost::Logical { ident, store, skip, cleanup });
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
                AssignPost::Ident { name, op, with, strict_global } => {
                    if let Some(op) = op {
                        self.emit(binary_opcode(op));
                    }
                    match with {
                        Some(i) => { self.emit(Op::SetResolved(i)); }
                        None if strict_global => { self.emit(Op::SetGlobalResolved(name)); }
                        None => self.store_ident(name)?,
                    }
                }
                AssignPost::SuperMember { key, op } => {
                    if let Some(bin) = op {
                        self.emit(binary_opcode(bin));
                    }
                    self.emit(Op::SetSuperProp(key));
                }
                AssignPost::SuperIndex { op } => {
                    if let Some(bin) = op {
                        self.emit(binary_opcode(bin));
                    }
                    self.emit(Op::SetSuperElem);
                }
                AssignPost::Member { name, op } => {
                    if let Some(bin) = op {
                        self.emit(binary_opcode(bin));
                    }
                    self.emit_set_prop(name);
                }
                AssignPost::Index { key, op } => {
                    if let Some(bin) = op {
                        self.emit(binary_opcode(bin));
                    }
                    self.emit(self.element_op(key, true));
                }
                AssignPost::Logical { ident, store, skip, cleanup } => {
                    if let Some(store) = store {
                        self.emit(store);
                    } else if let Some(n) = ident {
                        self.store_ident(n)?;
                    }
                    let end = self.emit(Op::Jump(0));
                    self.patch(skip);
                    for _ in 0..cleanup {
                        self.emit(Op::Swap);
                        self.emit(Op::Pop);
                    }
                    self.patch(end);
                }
            }
        }
        Ok(())
    }
}
