//! Assignments: `=`, the compound and logical operators, `++` and `--`.

use super::expr::binary_opcode;
use super::*;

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

    pub(super) fn assign(&mut self, op: Option<BinOp>, target: ExprId, value: ExprId) -> CResult<()> {
        let ast = self.ast;
        match (ast.expr(target), op) {
            (Expr::Ident(name), op) => {
                // A reference a `with` object may hold is resolved once,
                // before the right-hand side runs. In strict mode, an
                // unqualified global target is also checked before RHS runs
                // (`undeclared = (this.undeclared = 5)` still throws ReferenceError).
                let with = self.with_reference(*name)?;
                let strict_global = op.is_none()
                    && with.is_none()
                    && self.f().strict
                    && matches!(self.chain.resolve(*name), Resolved::Global);
                if let Some(i) = with {
                    self.emit(Op::ResolveWith(i));
                } else if strict_global {
                    self.emit(Op::ResolveGlobal(*name));
                }
                match (op, with) {
                    (None, _) => {
                        if self.ast.parenthesized.contains(&target.0) {
                            self.expr(value)?;
                        } else {
                            self.expr_named(value, *name)?;
                        }
                    }
                    (Some(op), with) => {
                        match with {
                            Some(i) => drop(self.emit(Op::GetResolved(i))),
                            None => self.load_ident(*name)?,
                        }
                        self.expr(value)?;
                        self.emit(binary_opcode(op));
                    }
                }
                match with {
                    Some(i) => drop(self.emit(Op::SetResolved(i))),
                    None if strict_global => drop(self.emit(Op::SetGlobalResolved(*name))),
                    None => self.store_ident(*name)?,
                }
            }
            (Expr::SuperMember(k), op) => {
                self.compile_this();
                if let Some(bin) = op {
                    self.emit(Op::Dup);
                    self.emit(Op::GetSuperProp(*k));
                    self.expr(value)?;
                    self.emit(binary_opcode(bin));
                } else {
                    self.expr(value)?;
                }
                self.emit(Op::SetSuperProp(*k));
            }
            (Expr::SuperIndex(k), op) => {
                self.compile_this();
                self.expr(*k)?;
                self.emit(Op::GetSuperBase);
                if let Some(bin) = op {
                    self.emit(Op::GetSuperElem(true));
                    self.expr(value)?;
                    self.emit(binary_opcode(bin));
                } else {
                    self.expr(value)?;
                }
                self.emit(Op::SetSuperElem);
            }
            (Expr::Member(obj, name), op) => {
                self.expr(*obj)?;
                if let Some(op) = op {
                    self.emit(Op::Dup);
                    self.emit_get_prop(*name);
                    self.expr(value)?;
                    self.emit(binary_opcode(op));
                } else {
                    self.expr(value)?;
                }
                self.emit_set_prop(*name);
            }
            (Expr::Index(obj, key), op) => {
                self.expr(*obj)?;
                self.expr(*key)?;
                if let Some(op) = op {
                    self.elem_key_once(*key);
                    self.emit(Op::Dup2);
                    self.emit(self.element_op(*key, false));
                    self.expr(value)?;
                    self.emit(binary_opcode(op));
                } else {
                    self.expr(value)?;
                }
                self.emit(self.element_op(*key, true));
            }
            (Expr::Call(..), _) if !self.f().strict => {
                self.expr(target)?;
                self.emit(Op::Pop);
                self.emit(Op::ThrowInvalidLhs);
            }
            _ => return self.err("Invalid left-hand side in assignment"),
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

    pub(super) fn logical_assign(&mut self, op: LogOp, target: ExprId, rhs: ExprId) -> CResult<()> {
        let expr = self.ast.expr(target);
        let (cleanup, store) = match expr {
            Expr::Ident(n) => match self.with_reference(*n)? {
                Some(i) => {
                    self.emit(Op::ResolveWith(i));
                    self.emit(Op::GetResolved(i));
                    (1, Some(Op::SetResolved(i)))
                }
                None => {
                    self.load_ident(*n)?;
                    (0, None)
                }
            },
            Expr::SuperMember(k) | Expr::Member(_, k) => {
                let sup = matches!(expr, Expr::SuperMember(_));
                if let Expr::Member(base, _) = expr {
                    self.expr(*base)?;
                } else {
                    self.compile_this();
                }
                self.emit(Op::Dup);
                if sup {
                    self.emit(Op::GetSuperProp(*k));
                    (1, Some(Op::SetSuperProp(*k)))
                } else {
                    self.emit_get_prop(*k);
                    let set_op = self.alloc_ic(*k).map_or(Op::SetProp(*k), Op::SetPropIC);
                    (1, Some(set_op))
                }
            }
            Expr::SuperIndex(k) => {
                self.compile_this();
                self.expr(*k)?;
                self.emit(Op::GetSuperBase);
                self.emit(Op::GetSuperElem(true));
                (3, Some(Op::SetSuperElem))
            }
            Expr::Index(base, k) => {
                self.expr(*base)?;
                self.expr(*k)?;
                self.elem_key_once(*k);
                self.emit(Op::Dup2);
                self.emit(self.element_op(*k, false));
                (2, Some(self.element_op(*k, true)))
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
        match expr {
            Expr::Ident(n) if !self.ast.parenthesized.contains(&target.0) => self.expr_named(rhs, *n)?,
            _ => self.expr(rhs)?,
        }
        if let Some(store) = store {
            self.emit(store);
        } else if let Expr::Ident(n) = expr {
            self.store_ident(*n)?;
        }
        let end = self.emit(Op::Jump(0));
        self.patch(skip);
        for _ in 0..cleanup {
            self.emit(Op::Swap);
            self.emit(Op::Pop);
        }
        self.patch(end);
        Ok(())
    }
}
