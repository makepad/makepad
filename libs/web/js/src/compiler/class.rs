use super::*;

impl Compiler<'_> {
    pub(super) fn private_key(&mut self, name: Atom) -> CResult<()> {
        match self.chain.resolve_static(name) {
            Resolved::Local { slot, .. } => self.emit(Op::GetLocal(slot)),
            Resolved::Upvalue { index, .. } => self.emit(Op::GetUpvalueRaw(index)),
            _ => return self.err(format!("Private member {} is not declared", self.atoms.to_rc(name))),
        };
        Ok(())
    }

    pub(super) fn element_op(&self, key: ExprId, store: bool) -> Op {
        match (self.ast.expr(key), store) {
            (Expr::PrivateKey(_), true) => Op::SetPrivate,
            (Expr::PrivateKey(_), false) => Op::GetPrivate,
            (_, true) => Op::SetElem,
            (_, false) => Op::GetElem,
        }
    }

    pub(super) fn class_init(&mut self, init: &ClassInit) -> CResult<()> {
        self.compile_this();
        match *init {
            ClassInit::Brand(key) => {
                self.private_key(key)?;
                self.emit(Op::PushUndefined);
                self.emit(Op::DefinePrivate);
            }
            ClassInit::Field { key, computed, private, value } => {
                if private {
                    self.private_key(key)?;
                } else if let Some(binding) = computed {
                    self.load_ident(binding)?;
                } else {
                    self.emit(Op::PushKey(key));
                }
                if let Some(e) = value {
                    self.expr_named(e, key)?;
                } else {
                    self.emit(Op::PushUndefined);
                }
                self.emit(if private { Op::DefinePrivate } else { Op::DefineField });
            }
            ClassInit::Method { key, saved, kind } => {
                self.private_key(key)?;
                self.load_ident(saved)?;
                self.emit(Op::DefinePrivateAccessor(member_kind(kind)));
            }
            ClassInit::Block(binding) => {
                self.load_ident(binding)?;
                self.emit(Op::Swap);
                self.emit(Op::Call(0));
            }
        }
        Ok(())
    }

    pub(super) fn class(&mut self, id: ClassNodeId, name_hint: Option<Atom>) -> CResult<()> {
        let node = self.ast.class(id);
        self.push_scope();
        let inner = if let Some(name) = node.name {
            let slot = self.declare(name, BindingKind::Const)?;
            self.emit(Op::PushHole);
            self.emit(Op::SetLocal(slot));
            self.emit(Op::Pop);
            Some((name, slot))
        } else {
            None
        };
        if let Some(sup) = node.superclass {
            self.expr(sup)?;
        }
        for name in node.brands.into_iter().flatten() {
            let slot = self.declare(name, BindingKind::Const)?;
            self.emit(Op::NewPrivateKey(name));
            self.emit(Op::SetLocal(slot));
            self.emit(Op::Pop);
            self.chain.mark_initialized(name);
        }
        for m in &node.members {
            if m.private && self.chain.declared_here(m.key).is_none() {
                let slot = self.declare(m.key, BindingKind::Const)?;
                self.emit(Op::NewPrivateKey(m.key));
                self.emit(Op::SetLocal(slot));
                self.emit(Op::Pop);
                self.chain.mark_initialized(m.key);
            }
            if let Some(key) = m.saved {
                self.declare(key, BindingKind::Const)?;
            }
        }
        let name = node.name.or(name_hint);
        self.closure(node.ctor, name)?;
        self.emit(Op::MakeClass(name.unwrap_or(Atom::EMPTY), node.superclass.is_some()));
        for m in &node.members {
            if m.is_static {
                self.emit(Op::Swap);
            }
            if let Some(k) = m.computed {
                self.expr(k)?;
                self.emit(Op::ToPropertyKey);
            }
            if let Some(f) = m.func {
                self.closure(f, None)?;
                if m.saved.is_some() {
                    self.emit(Op::SetHome);
                } else if m.computed.is_some() {
                    self.emit(Op::DefineComputedMethod(member_kind(m.kind)));
                } else {
                    self.emit(Op::DefineMethod(m.key, member_kind(m.kind)));
                }
            }
            if let Some(key) = m.saved {
                self.init_binding(key, VarKind::Const)?;
            }
            if m.is_static {
                self.emit(Op::Swap);
            }
        }
        if let Some(f) = node.initializers[0] {
            self.closure(f, None)?;
            self.emit(Op::SetHome);
            self.emit(Op::AttachFieldInit);
        }
        self.emit(Op::Pop);
        if let Some((name, slot)) = inner {
            self.emit(Op::SetLocal(slot));
            self.chain.mark_initialized(name);
        }
        if let Some(f) = node.initializers[1] {
            self.closure(f, None)?;
            self.emit(Op::SetHome);
            self.emit(Op::Swap);
            self.emit(Op::Call(0));
        }
        self.pop_scope();
        Ok(())
    }
}
fn member_kind(kind: MemberKind) -> u8 {
    match kind {
        MemberKind::Method => 0,
        MemberKind::Get => 1,
        MemberKind::Set => 2,
    }
}
