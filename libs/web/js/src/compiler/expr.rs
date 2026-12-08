use super::*;

/// Default flags of a property written in an object literal.
const LITERAL_FLAGS: u8 = PropFlags::DEFAULT.0;

// ---- expressions ----

pub(super) fn binary_opcode(op: BinOp) -> Op {
    match op {
        BinOp::Add => Op::Add,
        BinOp::Sub => Op::Sub,
        BinOp::Mul => Op::Mul,
        BinOp::Div => Op::Div,
        BinOp::Rem => Op::Rem,
        BinOp::Pow => Op::Pow,
        BinOp::BitAnd => Op::BitAnd,
        BinOp::BitOr => Op::BitOr,
        BinOp::BitXor => Op::BitXor,
        BinOp::Shl => Op::Shl,
        BinOp::Shr => Op::Shr,
        BinOp::UShr => Op::UShr,
        BinOp::Eq => Op::Eq,
        BinOp::Neq => Op::Neq,
        BinOp::StrictEq => Op::StrictEq,
        BinOp::StrictNeq => Op::StrictNeq,
        BinOp::Lt => Op::Lt,
        BinOp::Le => Op::Le,
        BinOp::Gt => Op::Gt,
        BinOp::Ge => Op::Ge,
        BinOp::Instanceof => Op::Instanceof,
        BinOp::In => Op::In,
    }
}

impl Compiler<'_> {
    fn number(&mut self, n: f64) {
        let i = n as i32;
        if i as f64 == n && (i != 0 || n.is_sign_positive()) {
            self.emit(Op::PushI32(i));
        } else {
            let f = self.f();
            f.consts.push(ConstEntry::Num(n));
            let at = f.consts.len() as u32 - 1;
            self.emit(Op::PushConst(at));
        }
    }

    /// Compiles `e`; an anonymous function or class takes `name`.
    pub(super) fn expr_named(&mut self, e: ExprId, name: Atom) -> CResult<()> {
        let ast = self.ast;
        match ast.expr(e) {
            Expr::Function(f) if ast.func(*f).name.is_none() => self.closure(*f, Some(name)),
            Expr::Class(c) if ast.class(*c).name.is_none() => self.class(*c, Some(name)),
            _ => self.expr(e),
        }
    }

    pub(super) fn compile_this(&mut self) {
        let direct_root = self.is_script() && matches!(self.mode, CompileMode::DirectEval(_));
        if self.f().is_arrow || direct_root {
            match self.chain.resolve_static(Atom::THIS) {
                Resolved::Upvalue { index, .. } => {
                    self.emit(Op::GetUpvalueRaw(index));
                }
                _ => {
                    self.emit(Op::PushThisRaw);
                }
            }
            self.emit(Op::CheckThis);
        } else if self.f().is_derived_ctor {
            let slot = self.f().this_slot.expect("derived constructor this");
            self.emit(Op::GetLocal(slot));
            self.emit(Op::CheckThis);
        } else {
            self.emit(Op::PushThis);
        }
    }

    pub(super) fn expr(&mut self, id: ExprId) -> CResult<()> {
        let ast = self.ast;
        match ast.expr(id) {
            Expr::Num(n) => self.number(*n),
            Expr::BigInt(text) if text.len() > crate::bigint::JsBigInt::EAGER_DECIMAL_DIGITS && !text.starts_with('0') => {
                // Radix conversion is quadratic: a long literal converts at run time, under fuel.
                let at = self.str_const(text);
                self.emit(Op::PushConst(at));
                self.emit(Op::BigIntFromStr);
            }
            Expr::BigInt(text) => {
                let value = crate::bigint::JsBigInt::parse_literal(text).unwrap_or_default();
                let id = self.heap.alloc_bigint(value);
                let constants = &mut self.f().consts;
                constants.push(ConstEntry::BigInt(id));
                let at = constants.len() as u32 - 1;
                self.emit(Op::PushConst(at));
            }
            Expr::RegExp(re) => {
                let constants = &mut self.f().consts;
                let index = constants.len() as u32;
                constants.push(ConstEntry::RegExp(re.clone()));
                self.emit(Op::NewRegExp(index));
            }
            Expr::Str(s) => {
                let at = self.str_const(s);
                self.emit(Op::PushConst(at));
            }
            Expr::ImportMeta => { self.emit(Op::ImportMeta); }
            Expr::DynamicImport(spec, options) => {
                self.expr(*spec)?;
                if let Some(e) = options { self.expr(*e)?; }
                self.emit(Op::DynamicImport(options.is_some()));
            }
            Expr::Await(e) => {
                if !self.f().is_async || self.f().binding_params {
                    return self.err("await outside an async function body");
                }
                self.expr(*e)?;
                self.emit(Op::Await);
            }
            Expr::Yield(value, delegate) => {
                if !self.f().is_generator || self.f().binding_params {
                    return self.err("yield outside a generator body");
                }
                if let Some(e) = value {
                    self.expr(*e)?;
                } else {
                    self.emit(Op::PushUndefined);
                }
                if *delegate {
                    self.yield_star()?;
                } else {
                    if self.f().async_generator {
                        self.emit(Op::Await);
                    }
                    self.emit(Op::Yield);
                }
            }
            Expr::ClassInit(init) => self.class_init(init)?,
            Expr::PrivateKey(name) => self.private_key(*name)?,
            Expr::HasPrivate(name, rhs) => {
                self.private_key(*name)?;
                self.expr(*rhs)?;
                self.emit(Op::HasPrivate);
            }
            Expr::Ident(name) => self.load_ident(*name)?,
            Expr::This => self.compile_this(),
            Expr::Null => {
                self.emit(Op::PushNull);
            }
            Expr::True => {
                self.emit(Op::PushTrue);
            }
            Expr::False => {
                self.emit(Op::PushFalse);
            }
            Expr::NewTarget => {
                if !self.f().in_function {
                    return self.err("new.target outside a function");
                }
                match self.chain.resolve_static(Atom::NEW_TARGET) {
                    Resolved::Upvalue { index, .. } if self.f().is_arrow || self.is_script() => {
                        self.emit(Op::GetUpvalueRaw(index));
                    }
                    _ => {
                        self.emit(Op::PushNewTarget);
                    }
                }
            }
            Expr::PatternAssign(p, v) => {
                self.expr(*v)?;
                self.emit(Op::Dup);
                self.bind_pattern(p, None)?;
            }
            Expr::Spread(_) => return self.err("Unexpected spread expression"),
            Expr::Array(items) if items.iter().flatten().any(|e| matches!(ast.expr(*e), Expr::Spread(_))) => {
                self.emit(Op::NewArray(0));
                for e in items {
                    self.array_item(*e)?;
                }
            }
            Expr::Array(items) => {
                for item in items {
                    match item {
                        Some(e) => self.expr(*e)?,
                        None => {
                            self.emit(Op::PushHole);
                        }
                    }
                }
                self.emit(Op::NewArray(items.len() as u32));
            }
            Expr::Object(props) => {
                self.emit(Op::NewObject);
                for p in props {
                    if let Some(key) = p.computed {
                        self.expr(key)?;
                        self.emit(Op::ToPropertyKey);
                    }
                    match p.kind {
                        PropKind::CoverInit(..) => return self.err("Invalid shorthand property initializer"),
                        PropKind::Spread(v) => {
                            self.expr(v)?;
                            self.emit(Op::CopyDataProps(0));
                        }

                        PropKind::Prototype(v) => {
                            self.expr(v)?;
                            self.emit(Op::SetPrototype);
                        }
                        PropKind::Value(v) => {
                            let op = if p.computed.is_some() {
                                // NamedEvaluation by the runtime key.
                                self.expr(v)?;
                                let anonymous = match ast.expr(v) {
                                    Expr::Function(f) => ast.func(*f).name.is_none(),
                                    Expr::Class(c) => ast.class(*c).name.is_none(),
                                    _ => false,
                                };
                                Op::DefineComputedProp(LITERAL_FLAGS | if anonymous { 0x80 } else { 0 })
                            } else {
                                self.expr_named(v, p.key)?;
                                Op::DefineProp(p.key, LITERAL_FLAGS)
                            };
                            self.emit(op);
                        }
                        PropKind::Method(f) | PropKind::Get(f) | PropKind::Set(f) => {
                            self.closure(f, None)?;
                            let kind = 0x80
                                | match p.kind {
                                    PropKind::Get(_) => 1,
                                    PropKind::Set(_) => 2,
                                    _ => 0,
                                };
                            self.emit(if p.computed.is_some() {
                                Op::DefineComputedMethod(kind)
                            } else {
                                Op::DefineMethod(p.key, kind)
                            });
                        }
                    }
                }
            }
            Expr::Function(f) => self.closure(*f, None)?,
            Expr::Class(c) => self.class(*c, None)?,
            Expr::Unary(op, operand) => self.unary(*op, *operand)?,
            Expr::Update(inc, prefix, target) => self.update(*inc, *prefix, *target)?,
            Expr::Binary(..) => {
                // A long `a + b + c + ...` chain leans left; walk its spine in
                // a loop so the native stack stays flat.
                let mut spine = Vec::new();
                let mut cur = id;
                while let Expr::Binary(op, left, right) = ast.expr(cur) {
                    spine.push((*op, *right));
                    cur = *left;
                }
                self.expr(cur)?;
                for (op, right) in spine.into_iter().rev() {
                    self.expr(right)?;
                    self.emit(binary_opcode(op));
                }
            }
            Expr::Template { tag, cooked, raw, values } => {
                if let Some(tag) = tag {
                    self.call_target(*tag)?;
                    let c = cooked.iter().map(|s| s.as_ref().map(|s| self.heap.alloc_string(s.clone()))).collect();
                    let r = raw.iter().map(|s| self.heap.alloc_string(s.clone())).collect();
                    let site = self.f().template_sites.len() as u32;
                    self.f().template_sites.push((c, r));
                    self.emit(Op::TaggedTemplate(site));
                    let argc = self
                        .args(values)?
                        .checked_add(1)
                        .ok_or_else(|| ParseError { message: "Too many tag arguments".into(), line: self.f().line })?;
                    self.note_callee(*tag);
                    self.emit(Op::Call(argc));
                } else {
                    for (i, chunk) in cooked.iter().enumerate() {
                        if i > 0 {
                            self.expr(values[i - 1])?;
                            self.emit(Op::ToString);
                            self.emit(Op::Add);
                        }
                        let k = self.str_const(chunk.as_ref().expect("cooked untagged template"));
                        self.emit(Op::PushConst(k));
                        if i > 0 {
                            self.emit(Op::Add);
                        }
                    }
                }
            }
            Expr::OptionalChain { base, parts } => self.optional_chain(*base, parts, false, false)?,
            Expr::LogicalAssign(op, target, rhs) => self.logical_assign(*op, *target, *rhs)?,
            Expr::Logical(op, left, right) => {
                self.expr(*left)?;
                self.emit(Op::Dup);
                let skip = match op {
                    LogOp::Nullish => self.emit(Op::JumpIfNotNullish(0)),
                    LogOp::And => self.emit(Op::JumpIfFalse(0)),
                    LogOp::Or => self.emit(Op::JumpIfTrue(0)),
                };
                self.emit(Op::Pop);
                self.expr(*right)?;
                self.patch(skip);
            }
            Expr::Assign(op, target, value) => self.assign(*op, *target, *value)?,
            Expr::Cond(test, then, other) => {
                self.expr(*test)?;
                let skip = self.emit(Op::JumpIfFalse(0));
                self.expr(*then)?;
                let end = self.emit(Op::Jump(0));
                self.patch(skip);
                self.expr(*other)?;
                self.patch(end);
            }
            Expr::Call(callee, args) => {
                self.call_target(*callee)?;
                let argc = self.call_args(args)?;
                self.set_line(ast.expr_lines[id.0 as usize]);
                if matches!(ast.expr(*callee), Expr::Ident(Atom::EVAL)) {
                    let in_function = self.f().in_function;
                    let allow = self.f().allow_super_call;
                    let mut site = self.chain.snapshot_eval_bindings(in_function, allow);
                    site.module_id = self.module_id;
                    site.class_initializer = self.f().class_initializer;
                    let i = self.f().eval_sites.len();
                    if i > u16::MAX as usize || site.envs.len() + site.bindings.len() > u16::MAX as usize {
                        return self.err("Too many eval bindings or sites");
                    }
                    self.f().eval_sites.push(site);
                    self.emit(argc.map_or(Op::DirectEvalSpread(i as u16), |n| Op::DirectEval(i as u16, n)));
                } else {
                    self.note_callee(*callee);
                    self.emit(argc.map_or(Op::CallSpread, Op::Call));
                }
            }
            Expr::New(callee, args) => {
                self.expr(*callee)?;
                self.emit(Op::PushUndefined);
                let argc = self.call_args(args)?;
                self.set_line(ast.expr_lines[id.0 as usize]);
                self.note_callee(*callee);
                self.emit(argc.map_or(Op::ConstructSpread, Op::Construct));
            }
            Expr::Member(obj, name) => {
                self.expr(*obj)?;
                self.emit(Op::GetProp(*name));
            }
            Expr::Index(obj, key) => {
                self.expr(*obj)?;
                self.expr(*key)?;
                self.emit(self.element_op(*key, false));
            }
            Expr::SuperMember(name) => {
                self.compile_this();
                self.emit(Op::GetSuperProp(*name));
            }
            Expr::SuperIndex(key) => {
                self.compile_this();
                self.expr(*key)?;
                self.emit(Op::ToPropertyKey);
                self.emit(Op::GetSuperElem);
            }
            Expr::SuperCall(args) => {
                self.emit_super_call(Some(args), ast.expr_lines[id.0 as usize])?;
            }
            Expr::Seq(items) => {
                for (i, e) in items.iter().enumerate() {
                    if i > 0 {
                        self.emit(Op::Pop);
                    }
                    self.expr(*e)?;
                }
            }
        }
        Ok(())
    }

    fn array_item(&mut self, item: Option<ExprId>) -> CResult<()> {
        match item {
            Some(e) => {
                if let Expr::Spread(v) = self.ast.expr(e) {
                    self.expr(*v)?;
                    self.emit(Op::ArraySpread);
                } else {
                    self.expr(e)?;
                    self.emit(Op::ArrayPush);
                }
            }
            None => {
                self.emit(Op::ArrayPushHole);
            }
        }
        Ok(())
    }

    pub(super) fn emit_super_call(&mut self, args: Option<&[ExprId]>, line: u32) -> CResult<()> {
        self.set_line(line);
        if !self.f().allow_super_call {
            return self.err("'super' keyword unexpected here");
        }
        let ctor = self.chain.resolve_static(Atom::ACTIVE_CTOR);
        let target = self.chain.resolve_static(Atom::NEW_TARGET);
        let receiver = self.chain.resolve_static(Atom::THIS);
        self.emit_load_static(&ctor);
        self.emit(Op::GetSuperCtor);
        self.emit_load_static(&target);
        match args {
            Some(args) => {
                let n = self.call_args(args)?;
                self.set_line(line);
                self.emit(n.map_or(Op::SuperCallSpread, Op::SuperCall));
            }
            None => {
                self.emit(Op::SuperCallForward);
            }
        }
        self.emit(match receiver {
            Resolved::Local { slot, .. } => Op::BindThisLocal(slot),
            Resolved::Upvalue { index, .. } => Op::BindThisUpvalue(index),
            _ => unreachable!("derived receiver"),
        });
        self.emit_load_static(&ctor);
        self.emit(Op::InitInstanceFields);
        Ok(())
    }

    fn emit_load_static(&mut self, binding: &Resolved) {
        self.emit(match *binding {
            Resolved::Local { slot, .. } => Op::GetLocal(slot),
            Resolved::Upvalue { index, .. } => Op::GetUpvalueRaw(index),
            _ => unreachable!("derived constructor binding"),
        });
    }

    fn call_args(&mut self, args: &[ExprId]) -> CResult<Option<u16>> {
        if args.iter().any(|e| matches!(self.ast.expr(*e), Expr::Spread(_))) {
            self.emit(Op::NewArray(0));
            for e in args {
                self.array_item(Some(*e))?;
            }
            Ok(None)
        } else {
            self.args(args).map(Some)
        }
    }

    fn args(&mut self, args: &[ExprId]) -> CResult<u16> {
        let Ok(argc) = u16::try_from(args.len()) else {
            return self.err("Too many arguments in a call");
        };
        for &a in args {
            self.expr(a)?;
        }
        Ok(argc)
    }

    fn unary(&mut self, op: UnOp, operand: ExprId) -> CResult<()> {
        let ast = self.ast;
        match op {
            UnOp::Typeof => {
                if let Expr::Ident(name) = ast.expr(operand) {
                    self.validate_identifier(*name)?;
                    match self.chain.resolve(*name) {
                        Resolved::Global => {
                            self.emit(Op::TypeofGlobal(*name));
                            return Ok(());
                        }
                        Resolved::Dynamic(var) => {
                            let i = self.dynamic_index(var)?;
                            self.emit(Op::TypeofDynamic(i));
                            return Ok(());
                        }
                        _ => {}
                    }
                }
                self.expr(operand)?;
                self.emit(Op::Typeof);
            }
            UnOp::Delete => match ast.expr(operand) {
                Expr::OptionalChain { base, parts } => self.optional_chain(*base, parts, true, false)?,
                Expr::SuperMember(_) | Expr::SuperIndex(_) => {
                    self.compile_this();
                    if let Expr::SuperIndex(k) = ast.expr(operand) {
                        self.expr(*k)?;
                        self.emit(Op::Pop);
                    }
                    self.emit(Op::DeleteSuper);
                }
                Expr::Member(obj, name) => {
                    self.expr(*obj)?;
                    self.emit(Op::DeleteProp(*name));
                }
                Expr::Index(obj, key) => {
                    self.expr(*obj)?;
                    self.expr(*key)?;
                    if matches!(ast.expr(*key), Expr::PrivateKey(_)) {
                        return self.err("Cannot delete a private member");
                    }
                    self.emit(Op::DeleteElem);
                }
                Expr::Ident(name) => {
                    if self.f().strict {
                        return self.err("Delete of an unqualified identifier in strict mode");
                    }
                    match self.chain.resolve(*name) {
                        Resolved::Global => {
                            self.emit(Op::DeleteGlobal(*name));
                        }
                        Resolved::Dynamic(var) => {
                            let i = self.dynamic_index(var)?;
                            self.emit(Op::DeleteDynamic(i));
                        }
                        _ => {
                            self.emit(Op::PushFalse);
                        }
                    }
                }
                _ => {
                    self.expr(operand)?;
                    self.emit(Op::Pop);
                    self.emit(Op::PushTrue);
                }
            },
            UnOp::Void => {
                self.expr(operand)?;
                self.emit(Op::Pop);
                self.emit(Op::PushUndefined);
            }
            UnOp::Neg => {
                if let Expr::Num(n) = ast.expr(operand) {
                    self.number(-*n);
                } else {
                    self.expr(operand)?;
                    self.emit(Op::Neg);
                }
            }
            UnOp::Pos | UnOp::Not | UnOp::BitNot => {
                self.expr(operand)?;
                self.emit(match op {
                    UnOp::Pos => Op::Pos,
                    UnOp::Not => Op::Not,
                    _ => Op::BitNot,
                });
            }
        }
        Ok(())
    }

    fn call_target(&mut self, callee: ExprId) -> CResult<()> {
        match self.ast.expr(callee) {
            Expr::OptionalChain { base, parts } => self.optional_chain(*base, parts, false, true)?,
            Expr::Member(obj, name) => {
                self.expr(*obj)?;
                self.emit(Op::Dup);
                self.emit(Op::GetProp(*name));
                self.emit(Op::Swap);
            }
            Expr::Index(obj, key) => {
                self.expr(*obj)?;
                self.emit(Op::Dup);
                self.expr(*key)?;
                self.emit(self.element_op(*key, false));
                self.emit(Op::Swap);
            }
            Expr::SuperIndex(key) => {
                self.compile_this();
                self.emit(Op::Dup);
                self.expr(*key)?;
                self.emit(Op::ToPropertyKey);
                self.emit(Op::GetSuperElem);
                self.emit(Op::Swap);
            }
            Expr::SuperMember(name) => {
                self.compile_this();
                self.emit(Op::Dup);
                self.emit(Op::GetSuperProp(*name));
                self.emit(Op::Swap);
            }
            Expr::Ident(name) => {
                self.validate_identifier(*name)?;
                match self.chain.resolve(*name) {
                    Resolved::Dynamic(var) if self.chain.has_with_env(&var) => {
                        // A call through a `with` object passes it as `this`.
                        let i = self.dynamic_index(var)?;
                        self.emit(Op::GetDynamicCall(i));
                    }
                    _ => {
                        self.expr(callee)?;
                        self.emit(Op::PushUndefined);
                    }
                }
            }
            _ => {
                self.expr(callee)?;
                self.emit(Op::PushUndefined);
            }
        }
        Ok(())
    }

    fn optional_chain(
        &mut self,
        base: ExprId,
        parts: &[(bool, ChainPart)],
        delete: bool,
        with_this: bool,
    ) -> CResult<()> {
        let receiver = self.temp()?;
        self.emit(Op::PushUndefined);
        self.emit(Op::SetLocal(receiver));
        self.emit(Op::Pop);
        match (self.ast.expr(base), parts.first()) {
            (Expr::Member(obj, k), Some((_, ChainPart::Call(_)))) => {
                self.expr(*obj)?;
                self.emit(Op::SetLocal(receiver));
                self.emit(Op::GetProp(*k));
            }
            (Expr::Index(obj, k), Some((_, ChainPart::Call(_)))) => {
                self.expr(*obj)?;
                self.emit(Op::SetLocal(receiver));
                self.expr(*k)?;
                self.emit(self.element_op(*k, false));
            }
            (Expr::SuperIndex(k), Some((_, ChainPart::Call(_)))) => {
                self.compile_this();
                self.emit(Op::SetLocal(receiver));
                self.expr(*k)?;
                self.emit(Op::ToPropertyKey);
                self.emit(Op::GetSuperElem);
            }
            (Expr::SuperMember(k), Some((_, ChainPart::Call(_)))) => {
                self.compile_this();
                self.emit(Op::SetLocal(receiver));
                self.emit(Op::GetSuperProp(*k));
            }
            (Expr::OptionalChain { base, parts: inner }, Some((_, ChainPart::Call(_)))) => {
                self.optional_chain(*base, inner, false, true)?;
                self.emit(Op::SetLocal(receiver));
                self.emit(Op::Pop);
            }
            _ => self.expr(base)?,
        }
        let mut short = Vec::new();
        for (i, (optional, part)) in parts.iter().enumerate() {
            if *optional {
                self.emit(Op::Dup);
                short.push(self.emit(Op::JumpIfNullish(0)));
            }
            let remove = delete && i + 1 == parts.len();
            match part {
                ChainPart::Member(k) => {
                    self.emit(Op::SetLocal(receiver));
                    self.emit(if remove { Op::DeleteProp(*k) } else { Op::GetProp(*k) });
                }
                ChainPart::Index(k) => {
                    self.emit(Op::SetLocal(receiver));
                    self.expr(*k)?;
                    if remove && matches!(self.ast.expr(*k), Expr::PrivateKey(_)) {
                        return self.err("Cannot delete a private member");
                    }
                    self.emit(if remove { Op::DeleteElem } else { self.element_op(*k, false) });
                }
                ChainPart::Call(args) => {
                    self.emit(Op::GetLocal(receiver));
                    let argc = self.call_args(args)?;
                    self.note_chain_callee(base, &parts[..i]);
                    self.emit(argc.map_or(Op::CallSpread, Op::Call));
                    if remove {
                        self.emit(Op::Pop);
                        self.emit(Op::PushTrue);
                    }
                    self.emit(Op::PushUndefined);
                    self.emit(Op::SetLocal(receiver));
                    self.emit(Op::Pop);
                }
            }
        }
        if with_this {
            self.emit(Op::GetLocal(receiver));
        }
        let end = self.emit(Op::Jump(0));
        for j in short {
            self.patch(j);
        }
        self.emit(Op::Pop);
        self.emit(if delete { Op::PushTrue } else { Op::PushUndefined });
        if with_this {
            self.emit(Op::PushUndefined);
        }
        self.patch(end);
        self.chain.free_temp(receiver);
        Ok(())
    }
}
