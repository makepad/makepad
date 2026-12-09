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
            ClassInit::Field { key, computed, private, value, init_fn } => {
                if private {
                    self.private_key(key)?;
                } else if let Some(binding) = computed {
                    self.load_ident(binding)?;
                } else {
                    self.emit(Op::PushKey(key));
                }
                let mut named = false;
                if let Some(e) = value {
                    if !private && computed.is_some() {
                        named = match self.ast.expr(e) {
                            Expr::Function(f) => self.ast.func(*f).name.is_none(),
                            Expr::Class(c) => self.ast.class(*c).name.is_none(),
                            _ => false,
                        };
                        self.expr(e)?;
                    } else {
                        self.expr_named(e, key)?;
                    }
                } else {
                    self.emit(Op::PushUndefined);
                }
                if let Some(inits) = init_fn {
                    self.compile_this();
                    self.load_ident(inits)?;
                    self.emit(Op::RunDecorInitializers);
                }
                self.emit(if private { Op::DefinePrivate } else { Op::DefineField(named) });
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
        let was_strict = self.f().strict;
        let strict_start = self.f().ops.len() as u32;
        self.f().strict = true;
        let res = self.class_body(id, name_hint);
        self.f().strict = was_strict;
        if !was_strict {
            let strict_end = self.f().ops.len() as u32;
            if strict_end > strict_start {
                self.f().strict_ranges.push((strict_start, strict_end));
            }
        }
        res
    }

    fn class_body(&mut self, id: ClassNodeId, name_hint: Option<Atom>) -> CResult<()> {
        let node = self.ast.class(id);
        let has_decs = !node.decorators.is_empty() || node.members.iter().any(|m| !m.decorators.is_empty());
        self.push_scope();
        let extra_inits = if has_decs {
            let slot = self.temp()?;
            self.emit(Op::NewArray(0));
            self.emit(Op::SetLocal(slot));
            self.emit(Op::Pop);
            Some(slot)
        } else {
            None
        };
        let mut cls_dec_slots = Vec::with_capacity(node.decorators.len());
        for &d in &node.decorators {
            self.expr(d)?;
            let slot = self.temp()?;
            self.emit(Op::SetLocal(slot));
            self.emit(Op::Pop);
            cls_dec_slots.push(slot);
        }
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
            if let Some(storage) = m.storage {
                let slot = self.declare(storage, BindingKind::Const)?;
                self.emit(Op::NewPrivateKey(storage));
                self.emit(Op::SetLocal(slot));
                self.emit(Op::Pop);
                self.chain.mark_initialized(storage);
            }
            if let Some(key) = m.saved {
                self.declare(key, BindingKind::Const)?;
            }
            if let Some(key) = m.saved_set {
                self.declare(key, BindingKind::Const)?;
            }
            if let Some(key) = m.init_fn {
                self.declare(key, BindingKind::Const)?;
            }
        }
        let name = node.name.or(name_hint);
        self.closure(node.ctor, name)?;
        self.emit(Op::MakeClass(name.unwrap_or(Atom::EMPTY), node.superclass.is_some()));
        for m in &node.members {
            let mut m_dec_slots = Vec::with_capacity(m.decorators.len());
            for &d in &m.decorators {
                self.expr(d)?;
                let slot = self.temp()?;
                self.emit(Op::SetLocal(slot));
                self.emit(Op::Pop);
                m_dec_slots.push(slot);
            }
            if m.is_static {
                self.emit(Op::Swap);
            }
            let comp_slot = if let Some(k) = m.computed {
                self.expr(k)?;
                self.emit(Op::ToPropertyKey);
                if m.kind == MemberKind::Accessor || !m_dec_slots.is_empty() {
                    let s = self.temp()?;
                    self.emit(Op::SetLocal(s));
                    Some(s)
                } else {
                    None
                }
            } else {
                None
            };
            let push_dec_name = |c: &mut Self| {
                if let Some(s) = comp_slot {
                    c.emit(Op::GetLocal(s));
                } else {
                    c.emit(Op::PushKey(m.key));
                }
            };
            let dec_bits = |kind_code: u8| -> u8 {
                kind_code | (u8::from(m.is_static) << 3) | (u8::from(m.private) << 4)
            };
            if m.kind == MemberKind::Accessor {
                let getter = m.func.unwrap();
                let setter = m.setter.unwrap();
                if comp_slot.is_some() {
                    self.emit(Op::Pop);
                }
                if !m_dec_slots.is_empty() {
                    let inits_arr = self.temp()?;
                    self.emit(Op::NewArray(0));
                    self.emit(Op::SetLocal(inits_arr));
                    self.emit(Op::Pop);
                    self.emit(Op::NewObject);
                    self.closure(getter, None)?;
                    self.emit_define_prop(Atom::GET, PropFlags::DEFAULT.0);
                    self.closure(setter, None)?;
                    self.emit_define_prop(Atom::SET, PropFlags::DEFAULT.0);
                    for &slot in m_dec_slots.iter().rev() {
                        self.emit(Op::GetLocal(slot));
                        push_dec_name(self);
                        self.emit(Op::GetLocal(inits_arr));
                        self.emit(Op::ApplyDecorator(dec_bits(5)));
                    }
                    let res = self.temp()?;
                    self.emit(Op::SetLocal(res));
                    self.emit(Op::Pop);
                    if let Some(key) = m.init_fn {
                        self.emit(Op::GetLocal(inits_arr));
                        self.init_binding(key, VarKind::Const)?;
                    }
                    self.chain.free_temp(inits_arr);
                    if let (Some(sg), Some(ss)) = (m.saved, m.saved_set) {
                        self.emit(Op::GetLocal(res));
                        self.emit(Op::GetProp(Atom::GET));
                        self.emit(Op::SetHome);
                        self.init_binding(sg, VarKind::Const)?;
                        self.emit(Op::GetLocal(res));
                        self.emit(Op::GetProp(Atom::SET));
                        self.emit(Op::SetHome);
                        self.init_binding(ss, VarKind::Const)?;
                    } else if let Some(cs) = comp_slot {
                        self.emit(Op::GetLocal(cs));
                        self.emit(Op::GetLocal(res));
                        self.emit(Op::GetProp(Atom::GET));
                        self.emit(Op::DefineComputedMethod(1));
                        self.emit(Op::GetLocal(cs));
                        self.emit(Op::GetLocal(res));
                        self.emit(Op::GetProp(Atom::SET));
                        self.emit(Op::DefineComputedMethod(2));
                    } else {
                        self.emit(Op::GetLocal(res));
                        self.emit(Op::GetProp(Atom::GET));
                        self.emit(Op::DefineMethod(m.key, 1));
                        self.emit(Op::GetLocal(res));
                        self.emit(Op::GetProp(Atom::SET));
                        self.emit(Op::DefineMethod(m.key, 2));
                    }
                    self.chain.free_temp(res);
                } else if let (Some(sg), Some(ss)) = (m.saved, m.saved_set) {
                    self.closure(getter, None)?;
                    self.emit(Op::SetHome);
                    self.init_binding(sg, VarKind::Const)?;
                    self.closure(setter, None)?;
                    self.emit(Op::SetHome);
                    self.init_binding(ss, VarKind::Const)?;
                } else if let Some(cs) = comp_slot {
                    self.emit(Op::GetLocal(cs));
                    self.closure(getter, None)?;
                    self.emit(Op::DefineComputedMethod(1));
                    self.emit(Op::GetLocal(cs));
                    self.closure(setter, None)?;
                    self.emit(Op::DefineComputedMethod(2));
                } else {
                    self.closure(getter, None)?;
                    self.emit(Op::DefineMethod(m.key, 1));
                    self.closure(setter, None)?;
                    self.emit(Op::DefineMethod(m.key, 2));
                }
            } else if let Some(f) = m.func {
                self.closure(f, None)?;
                if !m_dec_slots.is_empty() {
                    let kind_code = match m.kind {
                        MemberKind::Get => 2,
                        MemberKind::Set => 3,
                        _ => 1,
                    };
                    for &slot in m_dec_slots.iter().rev() {
                        self.emit(Op::GetLocal(slot));
                        push_dec_name(self);
                        self.emit(Op::GetLocal(extra_inits.unwrap()));
                        self.emit(Op::ApplyDecorator(dec_bits(kind_code)));
                    }
                }
                if m.saved.is_some() {
                    self.emit(Op::SetHome);
                } else if m.computed.is_some() {
                    self.emit(Op::DefineComputedMethod(member_kind(m.kind)));
                } else {
                    self.emit(Op::DefineMethod(m.key, member_kind(m.kind)));
                }
                if let Some(key) = m.saved {
                    self.init_binding(key, VarKind::Const)?;
                }
            } else {
                if let Some(key) = m.saved {
                    self.init_binding(key, VarKind::Const)?;
                }
                if !m_dec_slots.is_empty() {
                    self.emit(Op::NewArray(0));
                    for &slot in m_dec_slots.iter().rev() {
                        self.emit(Op::GetLocal(slot));
                        push_dec_name(self);
                        self.emit(Op::GetLocal(extra_inits.unwrap()));
                        self.emit(Op::ApplyDecorator(dec_bits(4)));
                    }
                    if let Some(key) = m.init_fn {
                        self.init_binding(key, VarKind::Const)?;
                    } else {
                        self.emit(Op::Pop);
                    }
                }
            }
            if let Some(s) = comp_slot {
                self.chain.free_temp(s);
            }
            for s in m_dec_slots.into_iter().rev() {
                self.chain.free_temp(s);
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
        if !cls_dec_slots.is_empty() {
            for &slot in cls_dec_slots.iter().rev() {
                self.emit(Op::GetLocal(slot));
                if let Some(n) = name {
                    self.emit(Op::PushKey(n));
                } else {
                    self.emit(Op::PushUndefined);
                }
                self.emit(Op::GetLocal(extra_inits.unwrap()));
                self.emit(Op::ApplyDecorator(0));
            }
        }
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
        if let Some(inits) = extra_inits {
            self.emit(Op::Dup);
            self.emit(Op::PushUndefined);
            self.emit(Op::Swap);
            self.emit(Op::GetLocal(inits));
            self.emit(Op::RunDecorInitializers);
            self.emit(Op::Pop);
            self.chain.free_temp(inits);
        }
        for s in cls_dec_slots.into_iter().rev() {
            self.chain.free_temp(s);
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
        MemberKind::Accessor => 0,
    }
}
