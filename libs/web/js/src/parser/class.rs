//! Class bodies: elements, methods, fields, private names and the
//! synthesized initializer functions.

use super::*;

impl Parser<'_> {
    pub(super) fn method_prefix(&mut self) -> PResult<(bool, bool)> {
        let is_async = self.is_contextual(Atom::ASYNC)
            && !self.peek()?.nl_before
            && !matches!(
                self.peek()?.tok,
                Tok::Punct(P::LParen | P::Assign | P::Semi | P::RBrace | P::Colon | P::Comma)
            );
        if is_async {
            self.advance()?;
        }
        Ok((is_async, self.eat_p(P::Star)?))
    }

    /// Parses `@decorator` prefixes before a class or class element.
    pub(super) fn parse_decorators(&mut self) -> PResult<Vec<ExprId>> {
        let mut out = Vec::new();
        while self.eat_p(P::At)? {
            let line = self.tok.line;
            if matches!(self.tok.tok, Tok::Eof) {
                return self.err("Invalid or unexpected token '@'");
            }
            let expr = if self.eat_p(P::LParen)? {
                let e = self.expression()?;
                self.expect_p(P::RParen)?;
                e
            } else {
                let name = self.ident()?;
                let mut e = self.ast.add_expr(Expr::Ident(name), line);
                while self.eat_p(P::Dot)? {
                    let dot_line = self.tok.line;
                    if let Tok::PrivateIdent(p) = self.tok.tok {
                        self.advance()?;
                        let k = self.ast.add_expr(Expr::PrivateKey(p), dot_line);
                        e = self.ast.add_expr(Expr::Index(e, k), dot_line);
                    } else {
                        let prop = self.property_name()?;
                        e = self.ast.add_expr(Expr::Member(e, prop), dot_line);
                    }
                }
                if self.is_p(P::LParen) {
                    let args = self.arguments()?;
                    e = self.ast.add_expr(Expr::Call(e, args), line);
                }
                e
            };
            out.push(expr);
        }
        Ok(out)
    }

    /// A class, the `class` keyword (at byte `start`) already consumed. All
    /// of a class is strict code, its name and heritage included.
    pub(super) fn class(&mut self, need_name: bool, start: usize) -> PResult<ClassNodeId> {
        self.class_decorated(need_name, start, Vec::new())
    }

    pub(super) fn class_decorated(
        &mut self,
        need_name: bool,
        start: usize,
        decorators: Vec<ExprId>,
    ) -> PResult<ClassNodeId> {
        self.enter()?;
        let prev_strict = std::mem::replace(&mut self.ctx().strict, true);
        let r = self.class_inner(need_name, start, decorators);
        self.ctx().strict = prev_strict;
        self.depth -= 1;
        r
    }

    fn synthesize_auto_accessor(&mut self, key: Atom, storage: Atom, line: u32) -> (FuncNodeId, FuncNodeId) {
        let this_g = self.ast.add_expr(Expr::This, line);
        let pk_g = self.ast.add_expr(Expr::PrivateKey(storage), line);
        let get_e = self.ast.add_expr(Expr::Index(this_g, pk_g), line);
        let ret_s = self.ast.add_stmt(Stmt::Return(Some(get_e)), line);
        let getter = self.ast.add_func(FuncNode {
            class_initializer: false,
            is_async: false,
            is_generator: false,
            name: Some(key),
            params: Vec::new(),
            body: vec![ret_s],
            kind: FuncKind::Method,
            strict: true,
            var_names: Vec::new(),
            uses_arguments: false,
            param_has_direct_eval: false,
            body_has_direct_eval: false,
            captures_receiver: false,
            implicit_super: false,
            line,
        });
        let val_atom = self.atoms.intern("v");
        let this_s = self.ast.add_expr(Expr::This, line);
        let pk_s = self.ast.add_expr(Expr::PrivateKey(storage), line);
        let lhs = self.ast.add_expr(Expr::Index(this_s, pk_s), line);
        let rhs = self.ast.add_expr(Expr::Ident(val_atom), line);
        let set_e = self.ast.add_expr(Expr::Assign(None, lhs, rhs), line);
        let set_s = self.ast.add_stmt(Stmt::Expr(set_e), line);
        let setter = self.ast.add_func(FuncNode {
            class_initializer: false,
            is_async: false,
            is_generator: false,
            name: Some(key),
            params: vec![Pattern::Name(val_atom)],
            body: vec![set_s],
            kind: FuncKind::Method,
            strict: true,
            var_names: Vec::new(),
            uses_arguments: false,
            param_has_direct_eval: false,
            body_has_direct_eval: false,
            captures_receiver: false,
            implicit_super: false,
            line,
        });
        (getter, setter)
    }

    fn class_inner(&mut self, need_name: bool, start: usize, decorators: Vec<ExprId>) -> PResult<ClassNodeId> {
        let line = self.tok.line;
        let name = match self.tok.tok {
            Tok::Ident(_) => Some(self.binding_ident()?),
            _ if need_name => return self.unexpected(),
            _ => None,
        };
        let superclass = if self.eat_kw(Kw::Extends)? { Some(self.left_hand_side()?) } else { None };
        if superclass.is_some_and(|e| self.is_bare_arrow(e)) {
            return self.err("A class heritage cannot be an arrow function");
        }
        let ctor_kind = if superclass.is_some() { FuncKind::DerivedConstructor } else { FuncKind::ClassConstructor };
        self.expect_p(P::LBrace)?;
        let mut ctor = None;
        let mut members = Vec::new();
        let mut contexts: [FnCtx; 2] = Default::default();
        let mut actions: [Vec<ClassInit>; 2] = Default::default();
        let mut methods: [Vec<ClassInit>; 2] = Default::default();
        let mut private = std::collections::HashMap::new();
        while !self.eat_p(P::RBrace)? {
            if self.eat_p(P::Semi)? {
                continue;
            }
            let elem_decorators = self.parse_decorators()?;
            let mut is_static = false;
            if self.is_contextual(Atom::STATIC)
                && !matches!(self.peek()?.tok, Tok::Punct(P::LParen | P::Assign | P::Semi | P::RBrace))
            {
                self.advance()?;
                is_static = true;
            }
            let saved = self.atoms.intern(&format!("<class element {}>", members.len()));
            let target = usize::from(is_static);
            let elem_start = self.tok.start;
            let elem_line = self.tok.line;
            if is_static && self.is_p(P::LBrace) {
                if !elem_decorators.is_empty() {
                    return self.err("Static blocks cannot be decorated");
                }
                let func = self.function_body(
                    None,
                    Vec::new(),
                    FuncKind::Method,
                    FnCtx { strict: true, in_initializer: true, await_reserved: true, super_prop: true, ..Default::default() },
                    line,
                    elem_start,
                )?;
                actions[1].push(ClassInit::Block(saved));
                members.push(ClassMember {
                    key: Atom::EMPTY,
                    computed: None,
                    is_static,
                    kind: MemberKind::Method,
                    private: false,
                    saved: Some(saved),
                    saved_set: None,
                    storage: None,
                    init_fn: None,
                    func: Some(func),
                    setter: None,
                    decorators: Vec::new(),
                });
                continue;
            }
            let (is_async, star) = self.method_prefix()?;
            let mut kind = MemberKind::Method;
            for (word, k) in [(Atom::GET, MemberKind::Get), (Atom::SET, MemberKind::Set)] {
                if !is_async
                    && !star
                    && self.is_contextual(word)
                    && !matches!(self.peek()?.tok, Tok::Punct(P::LParen | P::Assign | P::Semi | P::RBrace | P::Star))
                {
                    self.advance()?;
                    kind = k;
                    break;
                }
            }
            if !is_async
                && !star
                && kind == MemberKind::Method
                && self.is_contextual(Atom::ACCESSOR)
                && !self.peek()?.nl_before
                && !matches!(self.peek()?.tok, Tok::Punct(P::LParen | P::Assign | P::Semi | P::RBrace | P::Star))
            {
                self.advance()?;
                kind = MemberKind::Accessor;
            }
            let is_private = matches!(self.tok.tok, Tok::PrivateIdent(_));
            let (key, computed) = if let Tok::PrivateIdent(k) = self.tok.tok {
                self.advance()?;
                (k, None)
            } else {
                self.property_key()?
            };
            if is_private {
                let mask = match kind {
                    MemberKind::Get => 1,
                    MemberKind::Set => 2,
                    _ => 3,
                };
                let (prev_static, bits) = private.entry(key).or_insert((is_static, 0));
                if *prev_static != is_static || *bits & mask != 0 || &*self.atoms.to_rc(key) == "#constructor" {
                    return self.err("Invalid or duplicate private name");
                }
                *bits |= mask;
            }
            if is_static && key == Atom::PROTOTYPE {
                return self.err("Invalid static member name");
            }
            if kind == MemberKind::Accessor {
                if self.is_p(P::LParen) || (!is_private && key == Atom::CONSTRUCTOR) {
                    return self.err("Invalid accessor field definition");
                }
                let value = if self.eat_p(P::Assign)? {
                    self.funcs.push(FnCtx { strict: true, in_initializer: true, super_prop: true, ..Default::default() });
                    let value = self.assign()?;
                    let ctx = self.funcs.pop().unwrap();
                    contexts[target].captures_receiver |= ctx.captures_receiver;
                    contexts[target].has_direct_eval |= ctx.has_direct_eval;
                    Some(value)
                } else {
                    None
                };
                self.consume_semi()?;
                let storage = self.atoms.intern(&format!("#<accessor {}>", members.len()));
                let (getter, setter) = self.synthesize_auto_accessor(key, storage, elem_line);
                let init_fn = (!elem_decorators.is_empty())
                    .then(|| self.atoms.intern(&format!("<decor init {}>", members.len())));
                actions[target].push(ClassInit::Field { key: storage, computed: None, private: true, value, init_fn });
                let (saved_get, saved_set) = if is_private {
                    let sg = saved;
                    let ss = self.atoms.intern(&format!("<class element {} set>", members.len()));
                    methods[target].push(ClassInit::Method { key, saved: sg, kind: MemberKind::Get });
                    methods[target].push(ClassInit::Method { key, saved: ss, kind: MemberKind::Set });
                    (Some(sg), Some(ss))
                } else {
                    (None, None)
                };
                members.push(ClassMember {
                    key,
                    computed,
                    is_static,
                    kind: MemberKind::Accessor,
                    private: is_private,
                    saved: saved_get,
                    saved_set,
                    storage: Some(storage),
                    init_fn,
                    func: Some(getter),
                    setter: Some(setter),
                    decorators: elem_decorators,
                });
            } else if !self.is_p(P::LParen) {
                if is_async || star || kind != MemberKind::Method || key == Atom::CONSTRUCTOR {
                    return self.err("Invalid field definition");
                }
                let value = if self.eat_p(P::Assign)? {
                    self.funcs.push(FnCtx { strict: true, in_initializer: true, super_prop: true, ..Default::default() });
                    let value = self.assign()?;
                    let ctx = self.funcs.pop().unwrap();
                    contexts[target].captures_receiver |= ctx.captures_receiver;
                    contexts[target].has_direct_eval |= ctx.has_direct_eval;
                    Some(value)
                } else {
                    None
                };
                self.consume_semi()?;
                let saved = computed.map(|_| saved);
                let init_fn = (!elem_decorators.is_empty())
                    .then(|| self.atoms.intern(&format!("<decor init {}>", members.len())));
                actions[target].push(ClassInit::Field { key, computed: saved, private: is_private, value, init_fn });
                members.push(ClassMember {
                    key,
                    computed,
                    is_static,
                    kind,
                    private: is_private,
                    saved,
                    saved_set: None,
                    storage: None,
                    init_fn,
                    func: None,
                    setter: None,
                    decorators: elem_decorators,
                });
            } else if key == Atom::CONSTRUCTOR && !is_static {
                if ctor.is_some() || is_async || star || kind != MemberKind::Method || !elem_decorators.is_empty() {
                    return self.err("Invalid or duplicate constructor");
                }
                ctor = Some(self.function(name, ctor_kind, true, elem_start)?);
            } else {
                let func = self.function_flags(Some(key), FuncKind::Method, true, is_async, star, line, elem_start)?;
                let params = &self.ast.func(func).params;
                if kind == MemberKind::Get && !params.is_empty()
                    || kind == MemberKind::Set
                        && (params.len() != 1 || matches!(params.first(), Some(Pattern::Rest(_))))
                {
                    return self.err("Invalid accessor parameters");
                }
                if is_private {
                    methods[target].push(ClassInit::Method { key, saved, kind });
                }
                members.push(ClassMember {
                    key,
                    computed,
                    is_static,
                    kind,
                    private: is_private,
                    saved: is_private.then_some(saved),
                    saved_set: None,
                    storage: None,
                    init_fn: None,
                    func: Some(func),
                    setter: None,
                    decorators: elem_decorators,
                });
            }
        }
        let mut initializers = [None; 2];
        let mut brands = [None; 2];
        for (i, (mut body_actions, fields)) in methods.into_iter().zip(actions).enumerate() {
            if body_actions.is_empty() && fields.is_empty() {
                continue;
            }
            if !body_actions.is_empty() {
                let name = self.atoms.intern(if i == 0 { "<instance brand>" } else { "<static brand>" });
                brands[i] = Some(name);
                body_actions.insert(0, ClassInit::Brand(name));
            }
            body_actions.extend(fields);
            let mut body = Vec::new();
            for action in body_actions {
                let expr = self.ast.add_expr(Expr::ClassInit(action), line);
                body.push(self.ast.add_stmt(Stmt::Expr(expr), line));
            }
            let this = self.ast.add_expr(Expr::This, line);
            body.push(self.ast.add_stmt(Stmt::Return(Some(this)), line));
            initializers[i] = Some(self.ast.add_func(FuncNode {
                class_initializer: true,
                is_async: false,
                is_generator: false,
                name: None,
                params: Vec::new(),
                body,
                kind: FuncKind::Method,
                strict: true,
                var_names: Vec::new(),
                uses_arguments: false,
                param_has_direct_eval: false,
                body_has_direct_eval: contexts[i].has_direct_eval,
                captures_receiver: contexts[i].captures_receiver,
                implicit_super: false,
                line,
            }));
        }
        let ctor = match ctor {
            Some(c) => c,
            None => self.ast.add_func(FuncNode {
                class_initializer: false,
                is_async: false,
                is_generator: false,
                name,
                params: Vec::new(),
                body: Vec::new(),
                kind: ctor_kind,
                strict: true,
                var_names: Vec::new(),
                uses_arguments: superclass.is_some(),
                param_has_direct_eval: false,
                body_has_direct_eval: false,
                captures_receiver: false,
                implicit_super: superclass.is_some(),
                line,
            }),
        };
        // A class constructor's source text is the whole class: a span, no copy.
        if self.lx.source().is_char_boundary(start) && start <= self.prev_end {
            self.ast.set_func_span(ctor, self.source_index, start, self.prev_end);
        }
        Ok(self.ast.add_class(ClassNode { name, superclass, ctor, members, initializers, brands, decorators }))
    }
}
