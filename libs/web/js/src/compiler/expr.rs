use super::*;

// ---- expressions ----

pub(super) fn is_comparison(op: BinOp) -> bool {
    use BinOp::*;
    matches!(op, Eq | Neq | StrictEq | StrictNeq | Lt | Le | Gt | Ge | Instanceof | In)
}

impl Compiler<'_> {
    /// Keep the left value on a short circuit, otherwise discard it before the right side.
    pub(super) fn short_circuit(&mut self, op: LogOp) -> usize {
        self.emit(VOp::Dup);
        let skip = self.emit(match op {
            LogOp::And => VOp::JumpIfFalse,
            LogOp::Or => VOp::JumpIfTrue,
            LogOp::Nullish => VOp::JumpIfNotNullish,
        });
        self.emit(VOp::Pop);
        skip
    }

    /// Jumps when `test` is false; the result is the jumps to patch.
    pub(super) fn jump_unless(&mut self, test: ExprId) -> CResult<Vec<usize>> {
        self.jump_when(test, false)
    }

    /// Jumps when the truth of `test` is `when` and falls through otherwise:
    /// `!`, `&&` and `||` branch directly, without making their values. The
    /// result is the jumps to patch.
    pub(super) fn jump_when(&mut self, test: ExprId, when: bool) -> CResult<Vec<usize>> {
        // `out[0]` are the jumps of `test`; the others fall through past the
        // operand pair that opened them.
        enum Step { Branch(ExprId, bool, usize), Land(usize) }
        let ast = self.ast;
        let mut out: Vec<Vec<usize>> = vec![Vec::new()];
        let mut work = vec![Step::Branch(test, when, 0)];
        while let Some(step) = work.pop() {
            match step {
                Step::Land(list) => {
                    let jumps = std::mem::take(&mut out[list]);
                    self.patch_all(jumps);
                }
                Step::Branch(e, when, list) => match *ast.expr(e) {
                    Expr::Unary(UnOp::Not, x) => work.push(Step::Branch(x, !when, list)),
                    Expr::Logical(op @ (LogOp::And | LogOp::Or), left, right) => {
                        // The left operand's value that decides the result.
                        let settles = op == LogOp::Or;
                        if settles == when {
                            work.push(Step::Branch(right, when, list));
                            work.push(Step::Branch(left, when, list));
                        } else {
                            out.push(Vec::new());
                            let past = out.len() - 1;
                            work.push(Step::Land(past));
                            work.push(Step::Branch(right, when, list));
                            work.push(Step::Branch(left, settles, past));
                        }
                    }
                    _ => {
                        self.expr(e)?;
                        let at = self.emit(if when { VOp::JumpIfTrue } else { VOp::JumpIfFalse });
                        out[list].push(at);
                    }
                },
            }
        }
        Ok(out.swap_remove(0))
    }

    fn number(&mut self, n: f64) {
        let i = n as i32;
        if i as f64 == n && (i != 0 || n.is_sign_positive()) {
            self.emit(VOp::PushI32(i));
        } else {
            let at = self.f().em.num_const(n);
            self.emit(VOp::PushConst(at));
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

    pub(super) fn compile_this(&mut self) -> CResult<()> {
        let direct_root = self.is_script() && matches!(self.mode, CompileMode::DirectEval(_));
        if self.f().is_arrow || direct_root {
            match self.resolve_static(Atom::THIS)? {
                Resolved::Upvalue { index, .. } => {
                    self.emit(VOp::GetUpvalueRaw(index));
                }
                _ => {
                    self.emit(VOp::PushThisRaw);
                }
            }
            self.emit(VOp::CheckThis);
        } else if self.f().is_derived_ctor {
            let slot = self.f().this_slot.expect("derived constructor this");
            self.emit(VOp::GetLocal(slot));
            self.emit(VOp::CheckThis);
        } else {
            self.emit(VOp::PushThis);
        }
        Ok(())
    }

    pub(super) fn expr(&mut self, id: ExprId) -> CResult<()> {
        let ast = self.ast;
        match ast.expr(id) {
            Expr::Num(n) => self.number(*n),
            Expr::BigInt(text) if text.len() > crate::bigint::JsBigInt::EAGER_DECIMAL_DIGITS && !text.starts_with('0') => {
                // Radix conversion is quadratic: a long literal converts at run time, under fuel.
                let at = self.str_const(text);
                self.emit(VOp::PushConst(at));
                self.emit(VOp::BigIntFromStr);
            }
            Expr::BigInt(text) => {
                let value = crate::bigint::JsBigInt::parse_literal(text).unwrap_or_default();
                let id = self.heap.alloc_bigint(value);
                let constants = &mut self.f().em.consts;
                constants.push(crate::value::JsValue::from_bigint(id));
                let at = constants.len() as u32 - 1;
                self.emit(VOp::PushConst(at));
            }
            Expr::RegExp(re) => {
                let regexps = &mut self.f().em.regexps;
                let index = regexps.len() as u32;
                regexps.push(re.clone());
                self.emit(VOp::NewRegExp(index));
            }
            Expr::Str(s) => {
                let at = self.str_const(s);
                self.emit(VOp::PushConst(at));
            }
            Expr::StrUtf16(u) => {
                let id = self.heap.alloc_utf16(u);
                let constants = &mut self.f().em.consts;
                constants.push(crate::value::JsValue::from_str_id(id));
                let at = constants.len() as u32 - 1;
                self.emit(VOp::PushConst(at));
            }
            Expr::ImportMeta => { self.emit(VOp::ImportMeta); }
            Expr::DynamicImport(spec, options, phase) => {
                self.expr(*spec)?;
                if let Some(e) = options { self.expr(*e)?; }
                let phase_bits = match phase {
                    crate::module::ImportPhase::Evaluation => 0,
                    crate::module::ImportPhase::Defer => 1,
                    crate::module::ImportPhase::Source => 2,
                };
                let flags = u8::from(options.is_some()) | (phase_bits << 1);
                self.emit(VOp::DynamicImport(flags));
            }
            Expr::Await(e) => {
                self.expr(*e)?;
                self.emit(VOp::Await);
            }
            Expr::Yield(value, delegate) => {
                if let Some(e) = value {
                    self.expr(*e)?;
                } else {
                    self.emit(VOp::PushUndefined);
                }
                if *delegate {
                    self.yield_star()?;
                } else {
                    if self.f().async_generator {
                        self.emit(VOp::Await);
                    }
                    self.emit(VOp::Yield);
                }
            }
            Expr::ClassInit(init) => self.class_init(init)?,
            Expr::PrivateKey(name) => self.private_key(*name)?,
            Expr::HasPrivate(name, rhs) => {
                self.private_key(*name)?;
                self.expr(*rhs)?;
                self.emit(VOp::HasPrivate);
            }
            Expr::Ident(name) => self.load_ident(*name)?,
            Expr::This => self.compile_this()?,
            Expr::Null => {
                self.emit(VOp::PushNull);
            }
            Expr::True => {
                self.emit(VOp::PushTrue);
            }
            Expr::False => {
                self.emit(VOp::PushFalse);
            }
            Expr::NewTarget => {
                if self.f().is_arrow || self.is_script() {
                    if let Resolved::Upvalue { index, .. } = self.resolve_static(Atom::NEW_TARGET)? {
                        self.emit(VOp::GetUpvalueRaw(index));
                        return Ok(());
                    }
                }
                self.emit(VOp::PushNewTarget);
            }
            Expr::PatternAssign(p, v) => {
                self.expr(*v)?;
                self.emit(VOp::Dup);
                self.bind_pattern(p, None)?;
            }
            Expr::Spread(_) => unreachable!("spread is emitted by its container"),
            Expr::Array(items) if items.iter().flatten().any(|e| matches!(ast.expr(*e), Expr::Spread(_))) => {
                self.emit(VOp::NewArray(0));
                for e in items {
                    self.array_item(*e)?;
                }
            }
            Expr::Array(items) => {
                for item in items {
                    match item {
                        Some(e) => self.expr(*e)?,
                        None => {
                            self.emit(VOp::PushHole);
                        }
                    }
                }
                self.emit(VOp::NewArray(items.len() as u32));
            }
            Expr::Object(props) => {
                self.emit(VOp::NewObject);
                for p in props {
                    if let Some(key) = p.computed {
                        self.expr(key)?;
                        self.emit(VOp::ToPropertyKey);
                    }
                    match p.kind {
                        PropKind::CoverInit(..) => unreachable!("cover initializers only occur in patterns"),
                        PropKind::Spread(v) => {
                            self.expr(v)?;
                            self.emit(VOp::CopyDataProps(0));
                        }

                        PropKind::Prototype(v) => {
                            self.expr(v)?;
                            self.emit(VOp::SetPrototype);
                        }
                        PropKind::Value(v) => {
                            if p.computed.is_some() {
                                // NamedEvaluation by the runtime key.
                                self.expr(v)?;
                                let anonymous = match ast.expr(v) {
                                    Expr::Function(f) => ast.func(*f).name.is_none(),
                                    Expr::Class(c) => ast.class(*c).name.is_none(),
                                    _ => false,
                                };
                                self.emit(VOp::DefineComputedProp(anonymous));
                            } else {
                                self.expr_named(v, p.key)?;
                                self.emit_define_prop(p.key);
                            }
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
                                VOp::DefineComputedMethod(kind)
                            } else {
                                VOp::DefineMethod(p.key, kind)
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
                enum Step { Eval(ExprId), Emit(BinOp) }
                let mut work = vec![Step::Eval(id)];
                while let Some(step) = work.pop() {
                    match step {
                        Step::Emit(op) => { self.emit(VOp::Binary(op)); }
                        Step::Eval(eid) => match *ast.expr(eid) {
                            Expr::Binary(op, left, right) => {
                                work.push(Step::Emit(op));
                                work.push(Step::Eval(right));
                                work.push(Step::Eval(left));
                            }
                            _ => self.expr(eid)?,
                        },
                    }
                }
            }
            Expr::Template(lit) if lit.tag.is_none() => {
                for (i, chunk) in lit.cooked.iter().enumerate() {
                    if i > 0 {
                        self.expr(lit.values[i - 1])?;
                        self.emit(VOp::ToString);
                        self.emit(VOp::Binary(BinOp::Add));
                    }
                    let k = match chunk.as_ref().expect("cooked untagged template") {
                        crate::wtf16::LiteralStr::Utf8(s) => self.str_const(s),
                        crate::wtf16::LiteralStr::Utf16(u) => {
                            let id = self.heap.alloc_utf16(u);
                            let constants = &mut self.f().em.consts;
                            constants.push(crate::value::JsValue::from_str_id(id));
                            constants.len() as u32 - 1
                        }
                    };
                    self.emit(VOp::PushConst(k));
                    if i > 0 {
                        self.emit(VOp::Binary(BinOp::Add));
                    }
                }
            }
            Expr::OptionalChain { base, parts } => self.optional_chain(*base, parts, false, false)?,
            Expr::Logical(..) => {
                enum Step { Eval(ExprId), Branch(LogOp, ExprId), Patch(usize) }
                let mut work = vec![Step::Eval(id)];
                while let Some(step) = work.pop() {
                    match step {
                        Step::Eval(eid) => match *ast.expr(eid) {
                            Expr::Logical(op, left, right) => {
                                work.push(Step::Branch(op, right));
                                work.push(Step::Eval(left));
                            }
                            _ => self.expr(eid)?,
                        },
                        Step::Branch(op, right) => {
                            let skip = self.short_circuit(op);
                            work.push(Step::Patch(skip));
                            work.push(Step::Eval(right));
                        }
                        Step::Patch(skip) => self.patch(skip),
                    }
                }
            }
            Expr::Assign(..) | Expr::LogicalAssign(..) | Expr::Cond(..) => self.assign_chain(id, false)?,
            Expr::Member(..) | Expr::Index(..) | Expr::Call(..) | Expr::Template(_) => {
                self.compile_postfix(id)?;
            }
            Expr::New(callee, args, span) => {
                self.expr(*callee)?;
                self.emit(VOp::Dup);
                let argc = self.call_args(args)?;
                self.set_line(ast.expr_lines[id.0 as usize]);
                self.note_callee(*callee, *span);
                self.emit(VOp::Construct(argc));
            }
            Expr::SuperMember(name) => {
                self.compile_this()?;
                self.emit(VOp::GetSuperProp(*name));
            }
            Expr::SuperIndex(key) => {
                self.compile_this()?;
                self.expr(*key)?;
                self.emit(VOp::GetSuperBase);
                self.emit(VOp::GetSuperElem(false));
            }
            Expr::SuperCall(args) => {
                self.emit_super_call(Some(args), ast.expr_lines[id.0 as usize])?;
            }
            Expr::Seq(items) => {
                if let Some((&last, init)) = items.split_last() {
                    for &e in init {
                        self.expr_discard(e)?;
                    }
                    self.expr(last)?;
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
                    self.emit(VOp::ArraySpread);
                } else {
                    self.expr(e)?;
                    self.emit(VOp::ArrayPush);
                }
            }
            None => {
                self.emit(VOp::ArrayPushHole);
            }
        }
        Ok(())
    }

    pub(super) fn emit_super_call(&mut self, args: Option<&[ExprId]>, line: u32) -> CResult<()> {
        self.set_line(line);
        let ctor = self.resolve_static(Atom::ACTIVE_CTOR)?;
        let target = self.resolve_static(Atom::NEW_TARGET)?;
        let receiver = self.resolve_static(Atom::THIS)?;
        self.emit_load_static(&ctor);
        self.emit(VOp::GetSuperCtor);
        self.emit_load_static(&target);
        match args {
            Some(args) => {
                let n = self.call_args(args)?;
                self.set_line(line);
                self.emit(VOp::SuperCall(n));
            }
            None => {
                self.emit(VOp::SuperCallForward);
            }
        }
        self.emit(match receiver {
            Resolved::Local { slot, .. } => VOp::BindThisLocal(slot),
            Resolved::Upvalue { index, .. } => VOp::BindThisUpvalue(index),
            _ => unreachable!("derived receiver"),
        });
        self.emit_load_static(&ctor);
        self.emit(VOp::InitInstanceFields);
        Ok(())
    }

    fn emit_load_static(&mut self, binding: &Resolved) {
        self.emit(match *binding {
            Resolved::Local { slot, .. } => VOp::GetLocal(slot),
            Resolved::Upvalue { index, .. } => VOp::GetUpvalueRaw(index),
            _ => unreachable!("derived constructor binding"),
        });
    }

    fn call_args(&mut self, args: &[ExprId]) -> CResult<Option<u16>> {
        if args.iter().any(|e| matches!(self.ast.expr(*e), Expr::Spread(_))) {
            self.emit(VOp::NewArray(0));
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
                    match self.resolve(*name)? {
                        Resolved::Global => {
                            self.emit(VOp::TypeofGlobal(*name));
                            return Ok(());
                        }
                        Resolved::Dynamic(var) => {
                            let i = self.dynamic_index(var)?;
                            self.emit(VOp::TypeofDynamic(i));
                            return Ok(());
                        }
                        _ => {}
                    }
                }
                self.expr(operand)?;
                self.emit(VOp::Typeof);
            }
            UnOp::Delete => match ast.expr(operand) {
                Expr::OptionalChain { base, parts } => self.optional_chain(*base, parts, true, false)?,
                Expr::SuperMember(_) | Expr::SuperIndex(_) => {
                    self.compile_this()?;
                    if let Expr::SuperIndex(k) = ast.expr(operand) {
                        self.expr(*k)?;
                        self.emit(VOp::Pop);
                    }
                    self.emit(VOp::DeleteSuper);
                }
                Expr::Member(obj, name) => {
                    self.expr(*obj)?;
                    self.emit(VOp::DeleteProp(*name));
                }
                Expr::Index(obj, key) => {
                    self.expr(*obj)?;
                    self.expr(*key)?;
                    self.emit(VOp::DeleteElem);
                }
                Expr::Ident(name) => {
                    match self.resolve(*name)? {
                        Resolved::Global => {
                            self.emit(VOp::DeleteGlobal(*name));
                        }
                        Resolved::Dynamic(var) => {
                            let i = self.dynamic_index(var)?;
                            self.emit(VOp::DeleteDynamic(i));
                        }
                        _ => {
                            self.emit(VOp::PushFalse);
                        }
                    }
                }
                _ => {
                    self.expr(operand)?;
                    self.emit(VOp::Pop);
                    self.emit(VOp::PushTrue);
                }
            },
            UnOp::Void => {
                self.expr(operand)?;
                self.emit(VOp::Pop);
                self.emit(VOp::PushUndefined);
            }
            UnOp::Neg => {
                if let Expr::Num(n) = ast.expr(operand) {
                    self.number(-*n);
                } else {
                    self.expr(operand)?;
                    self.emit(VOp::Neg);
                }
            }
            UnOp::Pos | UnOp::Not | UnOp::BitNot => {
                self.expr(operand)?;
                self.emit(match op {
                    UnOp::Pos => VOp::Pos,
                    UnOp::Not => VOp::Not,
                    _ => VOp::BitNot,
                });
            }
        }
        Ok(())
    }

    fn compile_postfix(&mut self, id: ExprId) -> CResult<()> {
        enum PostfixTarget {
            Plain,
            Method(Atom),
            Index(ExprId),
        }
        enum PostfixStep<'a> {
            Member(Atom),
            Index(ExprId),
            Call { target: PostfixTarget, id: ExprId, callee: ExprId, args: &'a [ExprId], span: Span },
            Tag { target: PostfixTarget, lit: &'a TemplateLit },
        }
        let ast = self.ast;
        let split_target = |t: ExprId| match ast.expr(t) {
            Expr::Member(obj, name) => Some((PostfixTarget::Method(*name), *obj)),
            Expr::Index(obj, key) => Some((PostfixTarget::Index(*key), *obj)),
            Expr::Call(..) => Some((PostfixTarget::Plain, t)),
            Expr::Template(lit) if lit.tag.is_some() => Some((PostfixTarget::Plain, t)),
            _ => None,
        };
        let mut steps = Vec::new();
        let mut cur = id;
        loop {
            match ast.expr(cur) {
                Expr::Member(obj, name) => {
                    steps.push(PostfixStep::Member(*name));
                    cur = *obj;
                }
                Expr::Index(obj, key) => {
                    steps.push(PostfixStep::Index(*key));
                    cur = *obj;
                }
                Expr::Call(callee, args, span) => match split_target(*callee) {
                    Some((target, next)) => {
                        steps.push(PostfixStep::Call { target, id: cur, callee: *callee, args, span: *span });
                        cur = next;
                    }
                    None => {
                        self.compile_call(cur, *callee, args, *span, false)?;
                        break;
                    }
                },
                Expr::Template(lit) if lit.tag.is_some() => match split_target(lit.tag.expect("tagged template").0) {
                    Some((target, next)) => {
                        steps.push(PostfixStep::Tag { target, lit });
                        cur = next;
                    }
                    None => {
                        self.compile_tagged_template(lit, false)?;
                        break;
                    }
                },
                _ => {
                    self.expr(cur)?;
                    break;
                }
            }
        }
        let emit_target = |c: &mut Self, target: PostfixTarget| -> CResult<()> {
            match target {
                PostfixTarget::Plain => { c.emit(VOp::PushUndefined); }
                PostfixTarget::Method(name) => { c.emit_get_method(name); }
                PostfixTarget::Index(key) => {
                    c.emit(VOp::Dup);
                    c.expr(key)?;
                    c.emit(c.element_op(key, false));
                    c.emit(VOp::Swap);
                }
            }
            Ok(())
        };
        for step in steps.into_iter().rev() {
            match step {
                PostfixStep::Member(name) => { self.emit_get_prop(name); }
                PostfixStep::Index(key) => {
                    self.expr(key)?;
                    self.emit(self.element_op(key, false));
                }
                PostfixStep::Call { target, id, callee, args, span } => {
                    emit_target(self, target)?;
                    self.finish_call(id, callee, args, span, false)?;
                }
                PostfixStep::Tag { target, lit } => {
                    emit_target(self, target)?;
                    self.finish_tagged_template(lit, false)?;
                }
            }
        }
        Ok(())
    }

    fn call_target(&mut self, callee: ExprId) -> CResult<()> {
        match self.ast.expr(callee) {
            Expr::OptionalChain { base, parts } => self.optional_chain(*base, parts, false, true)?,
            Expr::Member(obj, name) => {
                self.expr(*obj)?;
                self.emit_get_method(*name);
            }
            Expr::Index(obj, key) => {
                self.expr(*obj)?;
                self.emit(VOp::Dup);
                self.expr(*key)?;
                self.emit(self.element_op(*key, false));
                self.emit(VOp::Swap);
            }
            Expr::SuperIndex(key) => {
                self.compile_this()?;
                self.emit(VOp::Dup);
                self.expr(*key)?;
                self.emit(VOp::GetSuperBase);
                self.emit(VOp::GetSuperElem(false));
                self.emit(VOp::Swap);
            }
            Expr::SuperMember(name) => {
                self.compile_this()?;
                self.emit(VOp::Dup);
                self.emit(VOp::GetSuperProp(*name));
                self.emit(VOp::Swap);
            }
            Expr::Ident(name) => {
                match self.resolve(*name)? {
                    Resolved::Dynamic(var) if self.chain.has_with_env(&var) => {
                        // A call through a `with` object passes it as `this`.
                        let i = self.dynamic_index(var)?;
                        self.emit(VOp::GetDynamicCall(i));
                    }
                    _ => {
                        self.expr(callee)?;
                        self.emit(VOp::PushUndefined);
                    }
                }
            }
            _ => {
                self.expr(callee)?;
                self.emit(VOp::PushUndefined);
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
        // Only a call consumes a reference's receiver. Keep it off the
        // operand stack so every short-circuit branch has the same depth.
        let mut receiver = if matches!(parts.first(), Some((_, ChainPart::Call(..)))) {
            self.call_target(base)?;
            Some(self.save_temp()?)
        } else {
            self.expr(base)?;
            None
        };
        let mut short = Vec::new();
        for (i, (optional, part)) in parts.iter().enumerate() {
            if *optional {
                self.emit(VOp::Dup);
                short.push(self.emit(VOp::JumpIfNullish));
            }
            let remove = delete && i + 1 == parts.len();
            let called = match parts.get(i + 1) {
                Some((_, next)) => matches!(next, ChainPart::Call(..)),
                None => with_this,
            };
            if called && !matches!(part, ChainPart::Call(..)) {
                let slot = self.temp()?;
                self.emit(VOp::SetLocal(slot));
                receiver = Some(slot);
            }
            match part {
                ChainPart::Member(k) => {
                    if remove {
                        self.emit(VOp::DeleteProp(*k));
                    } else {
                        self.emit_get_prop(*k);
                    }
                }
                ChainPart::Index(k) => {
                    self.expr(*k)?;
                    self.emit(if remove { VOp::DeleteElem } else { self.element_op(*k, false) });
                }
                ChainPart::Call(args, span) => {
                    self.emit(receiver.map_or(VOp::PushUndefined, VOp::GetLocal));
                    let argc = self.call_args(args)?;
                    self.note_chain_callee(base, &parts[..i], *span);
                    self.emit(VOp::Call(argc));
                    if let Some(slot) = receiver.take() {
                        self.chain.free_temp(slot);
                    }
                    if remove {
                        self.emit(VOp::Pop);
                        self.emit(VOp::PushTrue);
                    }
                }
            }
        }
        if with_this {
            self.emit(receiver.map_or(VOp::PushUndefined, VOp::GetLocal));
        }
        let end = self.f().em.jump();
        for j in short {
            self.patch(j);
        }
        self.emit(VOp::Pop);
        self.emit(if delete { VOp::PushTrue } else { VOp::PushUndefined });
        if with_this {
            self.emit(VOp::PushUndefined);
        }
        self.patch(end);
        if let Some(slot) = receiver {
            self.chain.free_temp(slot);
        }
        Ok(())
    }

    pub(super) fn can_tail_call(&mut self) -> bool {
        let f = self.f();
        f.strict
            && f.in_function
            && !f.is_generator
            && !f.is_async
            && !f.is_derived_ctor
            && f.using.is_empty()
            && !f.control.iter().any(|c| matches!(c, Control::Try | Control::Finally { .. } | Control::Iterator { .. }))
    }

    pub(super) fn expr_tail(&mut self, mut id: ExprId) -> CResult<()> {
        let ast = self.ast;
        let mut short_returns = Vec::new();
        loop {
            self.set_line(ast.expr_lines[id.0 as usize]);
            match ast.expr(id) {
                Expr::Logical(op, left, right) => {
                    let (op, left, right) = (*op, *left, *right);
                    self.expr(left)?;
                    short_returns.push(self.short_circuit(op));
                    id = right;
                }
                Expr::Cond(test, then, other) => {
                    let (test, then, other) = (*test, *then, *other);
                    let skip = self.jump_unless(test)?;
                    self.expr_tail(then)?;
                    self.patch_all(skip);
                    id = other;
                }
                Expr::Seq(items) if !items.is_empty() => {
                    let last = items.len() - 1;
                    for &e in &items[..last] {
                        self.expr_discard(e)?;
                    }
                    id = items[last];
                }
                // A tail call is a terminator: it returns the callee's result.
                Expr::Call(callee, args, span) => {
                    self.compile_call(id, *callee, args, *span, true)?;
                    break;
                }
                Expr::Template(lit) if lit.tag.is_some() => {
                    self.compile_tagged_template(lit, true)?;
                    break;
                }
                _ => {
                    self.expr(id)?;
                    self.emit(VOp::Return);
                    break;
                }
            }
        }
        if !short_returns.is_empty() {
            for skip in short_returns {
                self.patch(skip);
            }
            self.emit(VOp::Return);
        }
        Ok(())
    }

    fn compile_call(&mut self, id: ExprId, callee: ExprId, args: &[ExprId], span: Span, tail: bool) -> CResult<()> {
        self.call_target(callee)?;
        self.finish_call(id, callee, args, span, tail)
    }

    fn finish_call(&mut self, id: ExprId, callee: ExprId, args: &[ExprId], span: Span, tail: bool) -> CResult<()> {
        let ast = self.ast;
        if let Some(slot) = self.forwarded_arguments(callee, args)? {
            self.expr(args[0])?;
            self.emit(VOp::GetLocal(slot));
            self.set_line(ast.expr_lines[id.0 as usize]);
            self.note_callee(callee, span);
            self.emit(VOp::ForwardCall(slot));
            if tail {
                self.emit(VOp::Return);
            }
            return Ok(());
        }
        let argc = self.call_args(args)?;
        self.set_line(ast.expr_lines[id.0 as usize]);
        if matches!(ast.expr(callee), Expr::Ident(Atom::EVAL)) {
            let in_function = self.f().in_function;
            let allow = self.f().allow_super_call;
            let mut site = self.chain.snapshot_eval_bindings(in_function, allow).map_err(|_| self.upvalue_error())?;
            site.module_id = self.module_id;
            site.class_initializer = self.f().class_initializer;
            let i = self.f().eval_sites.len();
            if i > u16::MAX as usize || site.envs.len() + site.bindings.len() > u16::MAX as usize {
                return self.err("Too many eval bindings or sites");
            }
            self.f().eval_sites.push(site);
            self.emit(VOp::DirectEval { site: i as u16, argc, tail });
        } else {
            self.note_callee(callee, span);
            self.emit(if tail { VOp::TailCall(argc) } else { VOp::Call(argc) });
        }
        Ok(())
    }

    /// The local of the `arguments` object when the call is an `f.apply(this, arguments)`
    /// that can do without it.
    fn forwarded_arguments(&mut self, callee: ExprId, args: &[ExprId]) -> CResult<Option<u16>> {
        let ast = self.ast;
        let Some(slot) = self.f().lazy_arguments else { return Ok(None) };
        let (Expr::Member(_, Atom::APPLY), [_, list]) = (ast.expr(callee), args) else { return Ok(None) };
        let forwarded = matches!(ast.expr(*list), Expr::Ident(Atom::ARGUMENTS))
            && matches!(self.resolve(Atom::ARGUMENTS)?, Resolved::Local { slot: at, .. } if at == slot);
        Ok(forwarded.then_some(slot))
    }

    fn compile_tagged_template(&mut self, lit: &TemplateLit, tail: bool) -> CResult<()> {
        self.call_target(lit.tag.expect("tagged template").0)?;
        self.finish_tagged_template(lit, tail)
    }

    fn finish_tagged_template(&mut self, lit: &TemplateLit, tail: bool) -> CResult<()> {
        let (tag, span) = lit.tag.expect("tagged template");
        let c = lit.cooked
            .iter()
            .map(|s| {
                s.as_ref().map(|lit| match lit {
                    crate::wtf16::LiteralStr::Utf8(s) => self.heap.alloc_string(s.clone()),
                    crate::wtf16::LiteralStr::Utf16(u) => self.heap.alloc_utf16(u),
                })
            })
            .collect();
        let r = lit.raw.iter().map(|s| self.heap.alloc_string(s.clone())).collect();
        let site = self.f().template_sites.len() as u32;
        self.f().template_sites.push((c, r));
        self.emit(VOp::TaggedTemplate(site));
        let argc = self
            .args(&lit.values)?
            .checked_add(1)
            .ok_or_else(|| ParseError { message: "Too many tag arguments".into(), line: self.f().line })?;
        self.note_callee(tag, span);
        self.emit(if tail { VOp::TailCall(Some(argc)) } else { VOp::Call(Some(argc)) });
        Ok(())
    }
}
