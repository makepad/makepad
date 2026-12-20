use super::*;

impl Compiler<'_> {
    pub(super) fn private_key(&mut self, name: Atom) -> CResult<()> {
        match self.resolve_static(name)? {
            Resolved::Local { slot, .. } => self.emit(VOp::GetLocal(slot)),
            Resolved::Upvalue { index, .. } => self.emit(VOp::GetUpvalueRaw(index)),
            _ => return self.err("Internal error: missing private binding"),
        };
        Ok(())
    }

    pub(super) fn element_op(&self, key: ExprId, store: bool) -> VOp {
        match (self.ast.expr(key), store) {
            (Expr::PrivateKey(_), true) => VOp::SetPrivate,
            (Expr::PrivateKey(_), false) => VOp::GetPrivate,
            (_, true) => VOp::SetElem,
            (_, false) => VOp::GetElem,
        }
    }

    pub(super) fn class_init(&mut self, init: &ClassInit) -> CResult<()> {
        self.compile_this()?;
        match *init {
            ClassInit::Brand(key) => {
                self.private_key(key)?;
                self.emit(VOp::PushUndefined);
                self.emit(VOp::DefinePrivate);
            }
            ClassInit::Field { key, computed, private, value, init_fn } => {
                if private {
                    self.private_key(key)?;
                } else if let Some(binding) = computed {
                    self.load_ident(binding)?;
                } else {
                    self.emit(VOp::PushKey(key));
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
                    self.emit(VOp::PushUndefined);
                }
                if let Some(inits) = init_fn {
                    self.compile_this()?;
                    self.load_ident(inits)?;
                    self.emit(VOp::RunDecorInitializers);
                }
                self.emit(if private { VOp::DefinePrivate } else { VOp::DefineField(named) });
            }
            ClassInit::Method { key, saved, kind } => {
                self.private_key(key)?;
                self.load_ident(saved)?;
                self.emit(VOp::DefinePrivateAccessor(member_kind(kind)));
            }
            ClassInit::Block(binding) => {
                self.load_ident(binding)?;
                self.emit(VOp::Swap);
                self.emit(VOp::Call(Some(0)));
            }
        }
        Ok(())
    }

    pub(super) fn class(&mut self, id: ClassNodeId, name_hint: Option<Atom>) -> CResult<()> {
        let was_strict = self.f().strict;
        let strict_start = self.ir_len();
        self.f().strict = true;
        let res = self.class_body(id, name_hint);
        self.f().strict = was_strict;
        if !was_strict {
            let strict_end = self.ir_len();
            if strict_end > strict_start {
                self.f().strict_ranges.push((strict_start, strict_end));
            }
        }
        res
    }

    fn declare_private_key(&mut self, name: Atom) -> CResult<()> {
        let slot = self.declare(name, BindingKind::Const)?;
        self.emit(VOp::NewPrivateKey(name));
        self.save_local(slot);
        self.chain.mark_initialized(name);
        Ok(())
    }

    fn decorator_slots(&mut self, decorators: &[ExprId]) -> CResult<Vec<u16>> {
        let mut slots = Vec::with_capacity(decorators.len());
        for &decorator in decorators {
            self.expr(decorator)?;
            let slot = self.save_temp()?;
            slots.push(slot);
        }
        Ok(slots)
    }

    fn class_body(&mut self, id: ClassNodeId, name_hint: Option<Atom>) -> CResult<()> {
        let node = self.ast.class(id);
        let has_decs = !node.decorators.is_empty() || node.members.iter().any(|m| !m.decorators.is_empty());
        self.push_scope();
        let extra_inits = if has_decs {
            let slot = self.temp()?;
            self.emit(VOp::NewArray(0));
            self.save_local(slot);
            Some(slot)
        } else {
            None
        };
        let cls_dec_slots = self.decorator_slots(&node.decorators)?;
        let inner = if let Some(name) = node.name {
            let slot = self.declare(name, BindingKind::Const)?;
            self.emit(VOp::PushHole);
            self.save_local(slot);
            Some((name, slot))
        } else {
            None
        };
        if let Some(sup) = node.superclass {
            self.expr(sup)?;
        }
        for name in node.brands.into_iter().flatten() {
            self.declare_private_key(name)?;
        }
        for m in &node.members {
            if m.private && self.chain.declared_here(m.key).is_none() {
                self.declare_private_key(m.key)?;
            }
            if let Some(storage) = m.storage {
                self.declare_private_key(storage)?;
            }
            for key in [m.saved, m.saved_set, m.init_fn].into_iter().flatten() {
                self.declare(key, BindingKind::Const)?;
            }
        }
        let name = node.name.or(name_hint);
        self.closure(node.ctor, name)?;
        self.emit(VOp::MakeClass(node.superclass.is_some()));
        for m in &node.members {
            let m_dec_slots = self.decorator_slots(&m.decorators)?;
            if m.is_static {
                self.emit(VOp::Swap);
            }
            let comp_slot = if let Some(k) = m.computed {
                self.expr(k)?;
                self.emit(VOp::ToPropertyKey);
                if m.kind == MemberKind::Accessor || !m_dec_slots.is_empty() {
                    let s = self.temp()?;
                    self.emit(VOp::SetLocal(s));
                    Some(s)
                } else {
                    None
                }
            } else {
                None
            };
            let decorate = |c: &mut Self, kind: u8, inits: u16| {
                let flags = kind | (u8::from(m.is_static) << 3) | (u8::from(m.private) << 4);
                for &slot in m_dec_slots.iter().rev() {
                    c.emit(VOp::GetLocal(slot));
                    c.emit(match comp_slot {
                        Some(s) => VOp::GetLocal(s),
                        None => VOp::PushKey(m.key),
                    });
                    c.emit(VOp::GetLocal(inits));
                    c.emit(VOp::ApplyDecorator(flags));
                }
            };
            if m.kind == MemberKind::Accessor {
                let getter = m.func.unwrap();
                let setter = m.setter.unwrap();
                if comp_slot.is_some() {
                    self.emit(VOp::Pop);
                }
                let decorated = if m_dec_slots.is_empty() {
                    None
                } else {
                    let inits_arr = self.temp()?;
                    self.emit(VOp::NewArray(0));
                    self.save_local(inits_arr);
                    self.emit(VOp::NewObject);
                    self.closure(getter, None)?;
                    self.emit_define_prop(Atom::GET);
                    self.closure(setter, None)?;
                    self.emit_define_prop(Atom::SET);
                    decorate(self, 5, inits_arr);
                    let res = self.save_temp()?;
                    if let Some(key) = m.init_fn {
                        self.emit(VOp::GetLocal(inits_arr));
                        self.init_binding(key, VarKind::Const)?;
                    }
                    self.chain.free_temp(inits_arr);
                    Some(res)
                };
                let saved = m.saved.zip(m.saved_set);
                for (field, method, kind) in [(Atom::GET, getter, 1), (Atom::SET, setter, 2)] {
                    if let (None, Some(key)) = (saved, comp_slot) {
                        self.emit(VOp::GetLocal(key));
                    }
                    if let Some(res) = decorated {
                        self.emit(VOp::GetLocal(res));
                        self.emit(VOp::GetProp(field));
                    } else {
                        self.closure(method, None)?;
                    }
                    if let Some((get, set)) = saved {
                        self.emit(VOp::SetHome);
                        self.init_binding(if field == Atom::GET { get } else { set }, VarKind::Const)?;
                    } else if comp_slot.is_some() {
                        self.emit(VOp::DefineComputedMethod(kind));
                    } else {
                        self.emit(VOp::DefineMethod(m.key, kind));
                    }
                }
                if let Some(res) = decorated {
                    self.chain.free_temp(res);
                }
            } else if let Some(f) = m.func {
                self.closure(f, None)?;
                let kind = member_kind(m.kind);
                if !m_dec_slots.is_empty() {
                    // Method, getter and setter follow the class in decorator kind order.
                    decorate(self, kind + 1, extra_inits.unwrap());
                }
                if let Some(key) = m.saved {
                    self.emit(VOp::SetHome);
                    self.init_binding(key, VarKind::Const)?;
                } else if m.computed.is_some() {
                    self.emit(VOp::DefineComputedMethod(kind));
                } else {
                    self.emit(VOp::DefineMethod(m.key, kind));
                }
            } else {
                if let Some(key) = m.saved {
                    self.init_binding(key, VarKind::Const)?;
                }
                if !m_dec_slots.is_empty() {
                    self.emit(VOp::NewArray(0));
                    decorate(self, 4, extra_inits.unwrap());
                    if let Some(key) = m.init_fn {
                        self.init_binding(key, VarKind::Const)?;
                    } else {
                        self.emit(VOp::Pop);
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
                self.emit(VOp::Swap);
            }
        }
        if let Some(f) = node.initializers[0] {
            self.closure(f, None)?;
            self.emit(VOp::SetHome);
            self.emit(VOp::AttachFieldInit);
        }
        self.emit(VOp::Pop);
        if !cls_dec_slots.is_empty() {
            for &slot in cls_dec_slots.iter().rev() {
                self.emit(VOp::GetLocal(slot));
                if let Some(n) = name {
                    self.emit(VOp::PushKey(n));
                } else {
                    self.emit(VOp::PushUndefined);
                }
                self.emit(VOp::GetLocal(extra_inits.unwrap()));
                self.emit(VOp::ApplyDecorator(0));
            }
        }
        if let Some((name, slot)) = inner {
            self.emit(VOp::SetLocal(slot));
            self.chain.mark_initialized(name);
        }
        if let Some(f) = node.initializers[1] {
            self.closure(f, None)?;
            self.emit(VOp::SetHome);
            self.emit(VOp::Swap);
            self.emit(VOp::Call(Some(0)));
        }
        if let Some(inits) = extra_inits {
            self.emit(VOp::Dup);
            self.emit(VOp::PushUndefined);
            self.emit(VOp::Swap);
            self.emit(VOp::GetLocal(inits));
            self.emit(VOp::RunDecorInitializers);
            self.emit(VOp::Pop);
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
