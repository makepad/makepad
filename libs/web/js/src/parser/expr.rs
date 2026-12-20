use super::*;

/// Binding power of a binary operator; higher binds tighter.
fn binary_op(tok: &Tok, no_in: bool) -> Option<(u8, Result<BinOp, LogOp>)> {
    let (prec, op) = match tok {
        Tok::Punct(p) => match p {
            P::Nullish => return Some((1, Err(LogOp::Nullish))),
            P::PipePipe => return Some((1, Err(LogOp::Or))),
            P::AmpAmp => return Some((2, Err(LogOp::And))),
            P::Pipe => (3, BinOp::BitOr),
            P::Caret => (4, BinOp::BitXor),
            P::Amp => (5, BinOp::BitAnd),
            P::EqEq => (6, BinOp::Eq),
            P::NotEq => (6, BinOp::Neq),
            P::EqEqEq => (6, BinOp::StrictEq),
            P::NotEqEq => (6, BinOp::StrictNeq),
            P::Lt => (7, BinOp::Lt),
            P::Gt => (7, BinOp::Gt),
            P::Le => (7, BinOp::Le),
            P::Ge => (7, BinOp::Ge),
            P::Shl => (8, BinOp::Shl),
            P::Shr => (8, BinOp::Shr),
            P::UShr => (8, BinOp::UShr),
            P::Plus => (9, BinOp::Add),
            P::Minus => (9, BinOp::Sub),
            P::Star => (10, BinOp::Mul),
            P::Slash => (10, BinOp::Div),
            P::Percent => (10, BinOp::Rem),
            P::StarStar => (11, BinOp::Pow),
            _ => return None,
        },
        Tok::Keyword(Kw::Instanceof, _) => (7, BinOp::Instanceof),
        Tok::Keyword(Kw::In, _) if !no_in => (7, BinOp::In),
        _ => return None,
    };
    Some((prec, Ok(op)))
}

fn assign_op(p: P) -> Option<Option<BinOp>> {
    Some(match p {
        P::Assign => None,
        P::PlusAssign => Some(BinOp::Add),
        P::MinusAssign => Some(BinOp::Sub),
        P::StarAssign => Some(BinOp::Mul),
        P::SlashAssign => Some(BinOp::Div),
        P::PercentAssign => Some(BinOp::Rem),
        P::StarStarAssign => Some(BinOp::Pow),
        P::ShlAssign => Some(BinOp::Shl),
        P::ShrAssign => Some(BinOp::Shr),
        P::UShrAssign => Some(BinOp::UShr),
        P::AmpAssign => Some(BinOp::BitAnd),
        P::PipeAssign => Some(BinOp::BitOr),
        P::CaretAssign => Some(BinOp::BitXor),
        _ => return None,
    })
}

enum AssignFrame {
    Cond { line: u32, test: ExprId, then: ExprId },
    Assign { line: u32, op: Option<BinOp>, target: ExprId },
    LogicalAssign { line: u32, op: LogOp, target: ExprId },
}

impl Parser<'_> {
    /// Expression: assignments separated by commas.
    pub(super) fn expression(&mut self) -> PResult<ExprId> {
        let line = self.tok.line;
        let first = self.assign()?;
        if !self.is_p(P::Comma) {
            return Ok(first);
        }
        let mut items = vec![first];
        while self.eat_p(P::Comma)? {
            items.push(self.assign()?);
        }
        Ok(self.ast.add_expr(Expr::Seq(items), line))
    }

    pub(super) fn assign(&mut self) -> PResult<ExprId> {
        self.enter()?;
        let r = self.assign_inner();
        self.depth -= 1;
        r
    }

    fn assign_inner(&mut self) -> PResult<ExprId> {
        let mut frames = Vec::new();
        let mut rhs = loop {
            let line = self.tok.line;
            if let Some(id) = self.seek_child(FuncKind::Arrow)? {
                break self.ast.add_expr(Expr::Function(id), line);
            }
            if self.is_contextual(Atom::YIELD) && self.ctx().is_generator {
                if self.ctx().in_params {
                    return self.err("yield in generator parameters");
                }
                self.advance()?;
                let bare = self.tok.nl_before
                    || matches!(
                        self.tok.tok,
                        Tok::Eof | Tok::Punct(P::Semi | P::Comma | P::RParen | P::RBracket | P::RBrace | P::Colon)
                    );
                let star = !bare && self.eat_p(P::Star)?;
                let value = if bare { None } else { Some(self.assign()?) };
                break self.ast.add_expr(Expr::Yield(value, star), line);
            }
            // `x => body`
            if let Tok::Ident(name) = self.tok.tok {
                if matches!(self.peek()?.tok, Tok::Punct(P::Arrow)) {
                    let start = self.tok.start;
                    self.check_ident_ref(name, self.tok.escaped, line)?;
                    if name == Atom::AWAIT {
                        self.ctx().await_idents += 1;
                    }
                    self.advance()?;
                    break self.arrow_flags(vec![Pattern::Name(name)], Uses::default(), line, false, start, self.ast.mark())?;
                }
            }
            let target = self.binary(0)?;
            if self.eat_p(P::Question)? {
                let saved_no_in = std::mem::replace(&mut self.no_in, false);
                let then = self.assign();
                self.no_in = saved_no_in;
                let then = then?;
                self.expect_p(P::Colon)?;
                frames.push(AssignFrame::Cond { line, test: target, then });
                continue;
            }
            let Tok::Punct(p) = self.tok.tok else { break target };
            let logical = match p {
                P::AndAssign => Some(LogOp::And),
                P::OrAssign => Some(LogOp::Or),
                P::NullishAssign => Some(LogOp::Nullish),
                _ => None,
            };
            let op = match assign_op(p) {
                Some(op) => op,
                None if logical.is_some() => None,
                None => break target,
            };
            if p == P::Assign
                && matches!(self.ast.expr(target), Expr::Array(_) | Expr::Object(_))
                && !self.ast.parenthesized.contains(target)
            {
                let pat = self.expr_to_pattern(target, false)?;
                self.advance()?;
                let rhs = self.assign()?;
                break self.ast.add_expr(Expr::PatternAssign(Box::new(pat), rhs), line);
            }
            if !matches!(
                self.ast.expr(target),
                Expr::Ident(_) | Expr::Member(..) | Expr::Index(..) | Expr::SuperMember(_) | Expr::SuperIndex(_)
            ) && !(logical.is_none()
                && !self.funcs.last().is_some_and(|f| f.strict)
                && matches!(self.ast.expr(target), Expr::Call(..)))
            {
                return self.err("Invalid left-hand side in assignment");
            }
            if let Expr::Ident(n) = self.ast.expr(target) {
                self.check_simple_target(*n)?;
            }
            self.advance()?;
            frames.push(match logical {
                Some(op) => AssignFrame::LogicalAssign { line, op, target },
                None => AssignFrame::Assign { line, op, target },
            });
        };
        while let Some(frame) = frames.pop() {
            rhs = match frame {
                AssignFrame::Cond { line, test, then } => self.ast.add_expr(Expr::Cond(test, then, rhs), line),
                AssignFrame::Assign { line, op, target } => self.ast.add_expr(Expr::Assign(op, target, rhs), line),
                AssignFrame::LogicalAssign { line, op, target } => {
                    self.ast.add_expr(Expr::LogicalAssign(op, target, rhs), line)
                }
            };
        }
        Ok(rhs)
    }

    /// Strict code may not assign `eval` or `arguments`.
    pub(super) fn check_simple_target(&self, n: Atom) -> PResult<()> {
        if self.funcs.last().is_some_and(|f| f.strict) && matches!(n, Atom::EVAL | Atom::ARGUMENTS) {
            return self.err("Unexpected eval or arguments in strict mode");
        }
        Ok(())
    }

    /// An arrow function written without parentheses around it: an
    /// assignment expression, so no operand or class heritage.
    pub(super) fn is_bare_arrow(&self, e: ExprId) -> bool {
        matches!(self.ast.expr(e), Expr::Function(f) if self.ast.func(*f).kind == FuncKind::Arrow) && !self.ast.parenthesized.contains(e)
    }

    fn arrow_flags(
        &mut self,
        params: Vec<Pattern>,
        uses: Uses,
        line: u32,
        is_async: bool,
        start: usize,
        mark: AstMark,
    ) -> PResult<ExprId> {
        use crate::lazy::{LP_NO_IN, LP_STRICT, LP_SUPER_PROP};
        if self.tok.nl_before {
            return self.err("Illegal newline before '=>'");
        }
        self.expect_p(P::Arrow)?;
        let (strict, super_prop) = (self.ctx().strict, self.ctx().super_prop);
        let flags = u8::from(strict) * LP_STRICT | u8::from(super_prop) * LP_SUPER_PROP | u8::from(self.no_in) * LP_NO_IN;
        let head = FunctionStart { mark, start, parse: LazyParse { resume_at: start as u32, resume_line: line, line, flags } };
        let ctx = FnCtx {
            is_async, strict, super_prop, uses, mode: self.child_mode(false),
            lexical: self.ctx().lexical & !LC_SELF_BINDING, ..FnCtx::default()
        };
        let Some(f) = self.function_body(None, params, FuncKind::Arrow, ctx, head)? else {
            // The cover grammar already consumed the parameters on the first
            // pass. Re-enter at the first token so defaults are eager too.
            let old = std::mem::replace(&mut self.ctx().mode, Mode::Eager);
            let result = self.assign_inner();
            self.ctx().mode = old;
            return result;
        };
        Ok(self.ast.add_expr(Expr::Function(f), line))
    }

    fn binary(&mut self, min_prec: u8) -> PResult<ExprId> {
        let line = self.tok.line;
        let parenthesized = self.is_p(P::LParen);
        let mut left = if let Tok::PrivateIdent(key) = self.tok.tok {
            if min_prec > 7 || self.no_in {
                return self.unexpected();
            }
            self.advance()?;
            self.expect_kw(Kw::In)?;
            let right = self.binary(8)?;
            if self.is_bare_arrow(right) {
                return self.err("An arrow function cannot be an operand");
            }
            self.ast.add_expr(Expr::HasPrivate(key, right), line)
        } else {
            self.unary()?
        };
        while let Some((prec, op)) = binary_op(&self.tok.tok, self.no_in) {
            if prec < min_prec {
                break;
            }
            self.advance()?;
            if op == Ok(BinOp::Pow) {
                if !parenthesized && matches!(self.ast.expr(left), Expr::Unary(..) | Expr::Await(_)) {
                    return self.err("Unary expression on the left of exponentiation");
                }
                let mut operands = vec![(line, left)];
                loop {
                    let op_line = self.tok.line;
                    let rhs_paren = self.is_p(P::LParen);
                    let rhs = self.unary()?;
                    if self.is_bare_arrow(rhs) {
                        return self.err("An arrow function cannot be an operand");
                    }
                    if self.is_p(P::StarStar) {
                        if !rhs_paren && matches!(self.ast.expr(rhs), Expr::Unary(..) | Expr::Await(_)) {
                            return self.err("Unary expression on the left of exponentiation");
                        }
                        self.advance()?;
                        operands.push((op_line, rhs));
                    } else {
                        let mut acc = rhs;
                        while let Some((op_line, lhs)) = operands.pop() {
                            acc = self.ast.add_expr(Expr::Binary(BinOp::Pow, lhs, acc), op_line);
                        }
                        left = acc;
                        break;
                    }
                }
                continue;
            }
            let right = self.binary(prec + 1)?;
            if self.is_bare_arrow(right) {
                // `a || () => {}`: an arrow function is an AssignmentExpression.
                return self.err("An arrow function cannot be an operand");
            }
            if let Err(current) = op {
                for child in [left, right] {
                    if let Expr::Logical(other, ..) = self.ast.expr(child) {
                        if !self.ast.parenthesized.contains(child)
                            && (current == LogOp::Nullish) != (*other == LogOp::Nullish)
                        {
                            return self.err("Cannot mix ?? with && or || without parentheses");
                        }
                    }
                }
            }
            left = match op {
                Ok(op) => self.ast.add_expr(Expr::Binary(op, left, right), line),
                Err(op) => self.ast.add_expr(Expr::Logical(op, left, right), line),
            };
        }
        Ok(left)
    }

    fn unary(&mut self) -> PResult<ExprId> {
        let line = self.tok.line;
        if self.is_contextual(Atom::AWAIT) && self.ctx().is_async {
            if self.ctx().in_params {
                return self.err("await in async parameters");
            }
            self.advance()?;
            let e = self.unary_operand()?;
            self.ctx().saw_tla |= self.ctx().is_module_top;
            return Ok(self.ast.add_expr(Expr::Await(e), line));
        }
        let op = match self.tok.tok {
            Tok::Punct(P::Bang) => UnOp::Not,
            Tok::Punct(P::Minus) => UnOp::Neg,
            Tok::Punct(P::Plus) => UnOp::Pos,
            Tok::Punct(P::Tilde) => UnOp::BitNot,
            Tok::Keyword(Kw::Typeof, _) => UnOp::Typeof,
            Tok::Keyword(Kw::Void, _) => UnOp::Void,
            Tok::Keyword(Kw::Delete, _) => UnOp::Delete,
            Tok::Punct(p @ (P::PlusPlus | P::MinusMinus)) => {
                self.advance()?;
                let target = self.unary_operand()?;
                self.check_update_target(target)?;
                return Ok(self.ast.add_expr(Expr::Update(p == P::PlusPlus, true, target), line));
            }
            _ => return self.postfix(),
        };
        self.advance()?;
        self.pife = matches!(op, UnOp::Not | UnOp::Pos | UnOp::Neg | UnOp::BitNot | UnOp::Void);
        let operand = self.unary_operand()?;
        Ok(self.ast.add_expr(Expr::Unary(op, operand), line))
    }

    fn unary_operand(&mut self) -> PResult<ExprId> {
        self.enter()?;
        let r = self.unary();
        self.depth -= 1;
        r
    }

    fn check_update_target(&self, target: ExprId) -> PResult<()> {
        if let Expr::Ident(n) = self.ast.expr(target) {
            self.check_simple_target(*n)?;
        }
        if matches!(
            self.ast.expr(target),
            Expr::Ident(_) | Expr::Member(..) | Expr::Index(..) | Expr::SuperMember(_) | Expr::SuperIndex(_)
        ) || (!self.funcs.last().is_some_and(|f| f.strict) && matches!(self.ast.expr(target), Expr::Call(..)))
        {
            Ok(())
        } else {
            self.err("Invalid left-hand side expression in increment or decrement")
        }
    }

    fn postfix(&mut self) -> PResult<ExprId> {
        let line = self.tok.line;
        let e = self.left_hand_side()?;
        if let Tok::Punct(p @ (P::PlusPlus | P::MinusMinus)) = self.tok.tok {
            if !self.tok.nl_before {
                self.check_update_target(e)?;
                self.advance()?;
                return Ok(self.ast.add_expr(Expr::Update(p == P::PlusPlus, false, e), line));
            }
        }
        Ok(e)
    }

    pub(super) fn element(&mut self) -> PResult<ExprId> {
        let line = self.tok.line;
        if self.eat_p(P::Ellipsis)? {
            let item = self.assign()?;
            Ok(self.ast.add_expr(Expr::Spread(item), line))
        } else {
            self.assign()
        }
    }

    pub(super) fn arguments(&mut self) -> PResult<Vec<ExprId>> {
        Ok(self.arguments_with_trailing()?.0)
    }

    fn arguments_with_trailing(&mut self) -> PResult<(Vec<ExprId>, bool)> {
        let mut trailing = false;
        self.expect_p(P::LParen)?;
        let saved_no_in = std::mem::replace(&mut self.no_in, false);
        let mut args = Vec::new();
        while !self.eat_p(P::RParen)? {
            args.push(self.element()?);
            if !self.is_p(P::RParen) {
                self.expect_p(P::Comma)?;
                trailing = self.is_p(P::RParen);
            }
        }
        self.no_in = saved_no_in;
        Ok((args, trailing))
    }

    /// Member accesses and calls.
    pub(super) fn left_hand_side(&mut self) -> PResult<ExprId> {
        let start = self.tok.start;
        let e = self.new_or_primary()?;
        self.member_tail(e, true, start)
    }

    /// Member accesses and calls after `e`, whose source starts at `start`.
    fn member_tail(&mut self, mut e: ExprId, allow_call: bool, start: usize) -> PResult<ExprId> {
        if self.is_bare_arrow(e) {
            return Ok(e);
        }
        loop {
            let line = self.tok.line;
            if matches!(self.tok.tok, Tok::Template { .. }) {
                if matches!(self.ast.expr(e), Expr::OptionalChain { .. }) && !self.ast.parenthesized.contains(e) {
                    return self.err("Tagged template in optional chain");
                }
                e = self.template(Some((e, Span::new(start, self.prev_end))))?;
            } else if self.is_p(P::QuestionDot) {
                if !allow_call {
                    return self.err("Optional chain cannot be the constructor of new");
                }
                let base = e;
                let mut parts = Vec::new();
                loop {
                    let callee_end = self.prev_end;
                    let optional = self.eat_p(P::QuestionDot)?;
                    let part = if self.is_p(P::LParen) {
                        ChainPart::Call(self.arguments()?, Span::new(start, callee_end))
                    } else if self.eat_p(P::LBracket)? {
                        let old = std::mem::replace(&mut self.no_in, false);
                        let key = self.expression()?;
                        self.no_in = old;
                        self.expect_p(P::RBracket)?;
                        ChainPart::Index(key)
                    } else if optional || self.eat_p(P::Dot)? {
                        if let Tok::PrivateIdent(name) = self.tok.tok {
                            self.advance()?;
                            ChainPart::Index(self.ast.add_expr(Expr::PrivateKey(name), line))
                        } else {
                            ChainPart::Member(self.property_name()?)
                        }
                    } else {
                        break;
                    };
                    parts.push((optional, part));
                }
                e = self.ast.add_expr(Expr::OptionalChain { base, parts }, line);
            } else if self.eat_p(P::Dot)? {
                e = if let Tok::PrivateIdent(name) = self.tok.tok {
                    self.advance()?;
                    let key = self.ast.add_expr(Expr::PrivateKey(name), line);
                    self.ast.add_expr(Expr::Index(e, key), line)
                } else {
                    if !matches!(self.tok.tok, Tok::Ident(_) | Tok::Keyword(..)) {
                        return self.unexpected();
                    }
                    let name = self.property_name()?;
                    self.ast.add_expr(Expr::Member(e, name), line)
                };
            } else if self.is_p(P::LBracket) {
                self.advance()?;
                let saved_no_in = std::mem::replace(&mut self.no_in, false);
                let key = self.expression()?;
                self.no_in = saved_no_in;
                self.expect_p(P::RBracket)?;
                e = self.index_expr(e, key, line);
            } else if allow_call && self.is_p(P::LParen) {
                let callee_span = Span::new(start, self.prev_end);
                let async_head = matches!(self.ast.expr(e), Expr::Ident(Atom::ASYNC))
                    && !self.tok.nl_before
                    && !self.ast.parenthesized.contains(e);
                let cover = async_head.then(|| {
                    let mut mark = self.ast.mark();
                    mark.exprs = e.0 as usize;
                    (mark, std::mem::take(&mut self.ctx().uses))
                });
                let awaits = self.ctx().await_idents;
                let (args, trailing) = self.arguments_with_trailing()?;
                if let Some((mark, old)) = cover {
                    if !self.is_p(P::Arrow) {
                        self.ctx().uses.merge(old);
                    } else {
                        if self.escaped_ident == Some(e) {
                            return self.err("Keyword must not contain escaped characters");
                        }
                        if self.ctx().await_idents != awaits {
                            return self.err("Unexpected await in async arrow parameters");
                        }
                        let uses = std::mem::replace(&mut self.ctx().uses, old);
                        let mut params = Vec::new();
                        for (i, &e) in args.iter().enumerate() {
                            let p = self.expr_to_pattern(e, true)?;
                            if matches!(p, Pattern::Rest(_)) && (trailing || i + 1 != args.len()) {
                                return self.err("Rest parameter must be last");
                            }
                            params.push(p);
                        }
                        return self.arrow_flags(params, uses, line, true, start, mark);
                    }
                }
                if matches!(self.ast.expr(e), Expr::Ident(Atom::EVAL)) {
                    let ctx = self.ctx();
                    ctx.uses.has_direct_eval = true;
                    ctx.uses.arguments += 1;
                    ctx.uses.reads_receiver = true;
                }
                if self.forwards_arguments(e, &args) {
                    self.ctx().uses.forwarded_arguments += 1;
                }
                e = self.ast.add_expr(Expr::Call(e, args, callee_span), line);
            } else {
                return Ok(e);
            }
        }
    }

    /// `obj[key]`, as a named member when the key is a literal.
    fn index_expr(&mut self, obj: ExprId, key: ExprId, line: u32) -> ExprId {
        let atom = match self.ast.expr(key) {
            Expr::Str(s) => Some(self.atoms.intern(s)),
            Expr::StrUtf16(u) => Some(self.atoms.intern_utf16(u)),
            Expr::Num(n) if *n >= 0.0 && n.fract() == 0.0 && *n < 2147483648.0 => Atom::from_index(*n as u32),
            _ => None,
        };
        match atom {
            Some(a) => self.ast.add_expr(Expr::Member(obj, a), line),
            None => self.ast.add_expr(Expr::Index(obj, key), line),
        }
    }

    fn new_or_primary(&mut self) -> PResult<ExprId> {
        if !self.is_kw(Kw::New) {
            return self.primary();
        }
        let line = self.tok.line;
        self.advance()?;
        if self.eat_p(P::Dot)? {
            let escaped = self.tok.escaped;
            let name = self.property_name()?;
            if escaped || &*self.atoms.to_rc(name) != "target" {
                return self.err("Unexpected token after 'new.'");
            }
            self.ctx().uses.reads_receiver = true;
            return Ok(self.ast.add_expr(Expr::NewTarget, line));
        }
        self.enter()?;
        let callee_start = self.tok.start;
        let callee = self.new_or_primary();
        self.depth -= 1;
        let callee = callee?;
        if matches!(self.ast.expr(callee), Expr::DynamicImport(..)) && !self.ast.parenthesized.contains(callee) {
            return self.err("Cannot use new with import()");
        }
        let callee = self.member_tail(callee, false, callee_start)?;
        let span = Span::new(callee_start, self.prev_end);
        let args = if self.is_p(P::LParen) { self.arguments()? } else { Vec::new() };
        Ok(self.ast.add_expr(Expr::New(callee, args, span), line))
    }

    /// `f.apply(this, arguments)`
    fn forwards_arguments(&self, callee: ExprId, args: &[ExprId]) -> bool {
        matches!(self.ast.expr(callee), Expr::Member(_, Atom::APPLY))
            && matches!(args, [_, list] if matches!(self.ast.expr(*list), Expr::Ident(Atom::ARGUMENTS)))
    }

    fn primary(&mut self) -> PResult<ExprId> {
        let (line, start) = (self.tok.line, self.tok.start);
        let pife = self.pife;
        let e = match self.tok.tok.clone() {
            Tok::Template { .. } => return self.template(None),
            Tok::Num(n) => Expr::Num(n),
            Tok::BigInt(s) => Expr::BigInt(s),
            Tok::Str(s) => Expr::Str(s),
            Tok::StrUtf16(u) => Expr::StrUtf16(u),
            Tok::Ident(a) => {
                if a == Atom::ARGUMENTS {
                    self.ctx().uses.arguments += 1;
                }
                if self.is_contextual(Atom::ASYNC) && !self.peek()?.nl_before {
                    if matches!(self.peek()?.tok, Tok::Keyword(Kw::Function, _)) {
                        self.advance()?;
                        self.advance()?;
                        let star = self.eat_p(P::Star)?;
                        let name = self.function_expr_name(true, star)?;
                        let f = self.function_flags(name, FuncKind::Normal, Form::Expression { pife }, true, star, line, start)?;
                        return Ok(self.ast.add_expr(Expr::Function(f), line));
                    }
                    if matches!(self.peek()?.tok, Tok::Ident(_)) {
                        let mut ahead = self.lx.clone();
                        if ahead.next_token(self.atoms).is_ok_and(|t| t.tok == Tok::Punct(P::Arrow)) {
                            self.advance()?;
                            let name = self.ident()?;
                            return self.arrow_flags(vec![Pattern::Name(name)], Uses::default(), line, true, start, self.ast.mark());
                        }
                    }
                }
                self.check_ident_ref(a, self.tok.escaped, line)?;
                if a == Atom::AWAIT {
                    self.ctx().await_idents += 1;
                }
                if self.tok.escaped {
                    self.advance()?;
                    let id = self.ast.add_expr(Expr::Ident(a), line);
                    self.escaped_ident = Some(id);
                    return Ok(id);
                }
                Expr::Ident(a)
            }
            Tok::Punct(P::At) => {
                let decs = self.parse_decorators()?;
                self.expect_kw(Kw::Class)?;
                let c = self.class_decorated(false, start, decs)?;
                return Ok(self.ast.add_expr(Expr::Class(c), line));
            }
            Tok::Keyword(kw, _) => match kw {
                Kw::Import => return self.import_expression(),
                Kw::This => {
                    self.ctx().uses.reads_receiver = true;
                    Expr::This
                }
                Kw::Null => Expr::Null,
                Kw::True => Expr::True,
                Kw::False => Expr::False,
                Kw::Function => {
                    self.advance()?;
                    let star = self.eat_p(P::Star)?;
                    let name = self.function_expr_name(false, star)?;
                    let f = self.function_flags(name, FuncKind::Normal, Form::Expression { pife }, false, star, line, start)?;
                    return Ok(self.ast.add_expr(Expr::Function(f), line));
                }
                Kw::Class => {
                    self.advance()?;
                    let c = self.class(false, start)?;
                    return Ok(self.ast.add_expr(Expr::Class(c), line));
                }
                Kw::Super => {
                    self.ctx().uses.reads_receiver = true;
                    self.advance()?;
                    if self.is_p(P::LParen) {
                        let args = self.arguments()?;
                        return Ok(self.ast.add_expr(Expr::SuperCall(args), line));
                    }
                    if !self.ctx().super_prop {
                        return self.err("'super' keyword unexpected here");
                    }
                    if self.eat_p(P::Dot)? {
                        let name = self.property_name()?;
                        return Ok(self.ast.add_expr(Expr::SuperMember(name), line));
                    }
                    if self.eat_p(P::LBracket)? {
                        let expr = self.expression()?;
                        self.expect_p(P::RBracket)?;
                        return Ok(self.ast.add_expr(Expr::SuperIndex(expr), line));
                    }
                    return self.err("'super' keyword unexpected here");
                }
                _ => return self.unexpected(),
            },
            Tok::Punct(P::LParen) => return self.paren_or_arrow(),
            Tok::Punct(P::LBracket) => return self.array_literal(),
            Tok::Punct(P::LBrace) => return self.object_literal(),
            Tok::Punct(P::Slash | P::SlashAssign) => {
                debug_assert!(self.peeked.is_none());
                let (pattern, flags) = self.lx.regex_literal(self.is_p(P::SlashAssign))?;
                self.tok.end = self.lx.pos();
                let js_pat = match &pattern {
                    crate::wtf16::LiteralStr::Utf8(s) => crate::wtf16::JsStr::Utf8(s),
                    crate::wtf16::LiteralStr::Utf16(u) => crate::wtf16::JsStr::Utf16(u),
                };
                Expr::RegExp(crate::regexp::compile_js(js_pat, &flags).map_err(|e| ParseError { message: e.message, line })?)
            }
            _ => return self.unexpected(),
        };
        self.advance()?;
        Ok(self.ast.add_expr(e, line))
    }

    fn template(&mut self, tag: Option<(ExprId, Span)>) -> PResult<ExprId> {
        let line = self.tok.line;
        let (mut cooked, mut raw, mut values) = (Vec::new(), Vec::new(), Vec::new());
        while let Tok::Template { cooked: text, raw: source, tail } = &self.tok.tok {
            if text.is_none() && tag.is_none() {
                return self.err("Invalid escape in template literal");
            }
            cooked.push(text.clone());
            raw.push(source.clone());
            let end = *tail;
            self.advance()?;
            if end {
                break;
            }
            let old = std::mem::replace(&mut self.no_in, false);
            values.push(self.expression()?);
            self.no_in = old;
            if !self.is_p(P::RBrace) {
                return self.unexpected();
            }
            debug_assert!(self.peeked.is_none());
            self.tok.tok = self.lx.template_chunk()?;
            self.tok.end = self.lx.pos();
            self.tok.end_line = self.lx.line();
        }
        let lit = TemplateLit { tag, cooked, raw, values };
        Ok(self.ast.add_expr(Expr::Template(Box::new(lit)), line))
    }

    fn paren_or_arrow(&mut self) -> PResult<ExprId> {
        let mark = self.ast.mark();
        let (line, start) = (self.tok.line, self.tok.start);
        self.expect_p(P::LParen)?;
        if self.eat_p(P::RParen)? {
            if !self.is_p(P::Arrow) {
                return self.unexpected();
            }
            return self.arrow_flags(Vec::new(), Uses::default(), line, false, start, mark);
        }
        let saved_no_in = std::mem::replace(&mut self.no_in, false);
        let saved = std::mem::take(&mut self.ctx().uses);
        let mut items = vec![self.element()?];
        let mut trailing = false;
        while self.eat_p(P::Comma)? {
            if self.is_p(P::RParen) {
                trailing = true;
                break;
            }
            items.push(self.element()?);
        }
        self.no_in = saved_no_in;
        self.expect_p(P::RParen)?;
        if self.is_p(P::Arrow) {
            let mut params = Vec::new();
            for (i, &e) in items.iter().enumerate() {
                let p = self.expr_to_pattern(e, true)?;
                if matches!(p, Pattern::Rest(_)) && (trailing || i + 1 != items.len()) {
                    return self.err("Rest parameter must be last");
                }
                params.push(p);
            }
            let uses = std::mem::replace(&mut self.ctx().uses, saved);
            return self.arrow_flags(params, uses, line, false, start, mark);
        }
        self.ctx().uses.merge(saved);
        if trailing {
            return self.err("Unexpected trailing comma");
        }
        let inner = if items.len() == 1 { items[0] } else { self.ast.add_expr(Expr::Seq(items), line) };
        self.ast.parenthesized.insert(inner);
        Ok(inner)
    }

    pub(super) fn expr_to_pattern(&self, e: ExprId, binding: bool) -> PResult<Pattern> {
        if self.ast.parenthesized.contains(e)
            && (binding
                || matches!(
                    self.ast.expr(e),
                    Expr::Array(_) | Expr::Object(_) | Expr::Assign(..) | Expr::PatternAssign(..) | Expr::Spread(_)
                ))
        {
            return self.err("Invalid destructuring target");
        }
        if self.rest_comma.contains(e) {
            return self.err("A rest element cannot be followed by a comma");
        }
        let pattern = match self.ast.expr(e) {
            Expr::Ident(n) => {
                self.check_simple_target(*n)?;
                Pattern::Name(*n)
            }
            Expr::Index(..) | Expr::Member(..) | Expr::SuperIndex(_) | Expr::SuperMember(_) if !binding => {
                Pattern::Target(e)
            }
            Expr::Assign(None, left, right) => {
                Pattern::Default(Box::new(self.expr_to_pattern(*left, binding)?), *right)
            }
            Expr::PatternAssign(p, v) => Pattern::Default(p.clone(), *v),
            Expr::Spread(v) => {
                let p = self.expr_to_pattern(*v, binding)?;
                if matches!(p, Pattern::Default(..) | Pattern::Rest(_)) {
                    return self.err("Invalid rest target");
                }
                Pattern::Rest(Box::new(p))
            }
            Expr::Array(a) => {
                let mut parts = Vec::new();
                for (i, e) in a.iter().enumerate() {
                    let p = e.map(|e| self.expr_to_pattern(e, binding)).transpose()?;
                    if matches!(p, Some(Pattern::Rest(_))) && i + 1 != a.len() {
                        return self.err("Rest element must be last");
                    }
                    parts.push(p);
                }
                Pattern::Array(parts)
            }
            Expr::Object(props) => {
                let mut out = Vec::new();
                let mut rest = None;
                for (i, prop) in props.iter().enumerate() {
                    let p = match prop.kind {
                        PropKind::CoverInit(n, v) => {
                            self.check_simple_target(n)?;
                            Pattern::Default(Box::new(Pattern::Name(n)), v)
                        }
                        PropKind::Value(v) | PropKind::Prototype(v) => self.expr_to_pattern(v, binding)?,
                        PropKind::Spread(v) => {
                            if i + 1 != props.len() {
                                return self.err("Rest property must be last");
                            }
                            let p = self.expr_to_pattern(v, binding)?;
                            if !matches!(p, Pattern::Name(_) | Pattern::Target(_)) {
                                return self.err("Invalid object rest target");
                            }
                            rest = Some(Box::new(p));
                            continue;
                        }
                        _ => return self.err("Invalid destructuring property"),
                    };
                    out.push((prop.key, prop.computed, p));
                }
                Pattern::Object(out, rest)
            }
            _ => return self.err("Invalid destructuring target"),
        };
        Ok(pattern)
    }

    pub(super) fn array_literal(&mut self) -> PResult<ExprId> {
        let line = self.tok.line;
        self.expect_p(P::LBracket)?;
        let saved_no_in = std::mem::replace(&mut self.no_in, false);
        let mut items = Vec::new();
        let mut rest_comma = false;
        while !self.eat_p(P::RBracket)? {
            if self.eat_p(P::Comma)? {
                items.push(None);
                continue;
            }
            let item = self.element()?;
            items.push(Some(item));
            if !self.is_p(P::RBracket) {
                self.expect_p(P::Comma)?;
                rest_comma |= matches!(self.ast.expr(item), Expr::Spread(_));
            }
        }
        self.no_in = saved_no_in;
        let id = self.ast.add_expr(Expr::Array(items), line);
        if rest_comma {
            self.rest_comma.insert(id);
        }
        Ok(id)
    }

    pub(super) fn object_literal(&mut self) -> PResult<ExprId> {
        let line = self.tok.line;
        self.expect_p(P::LBrace)?;
        let saved_no_in = std::mem::replace(&mut self.no_in, false);
        let mut props = Vec::new();
        let mut rest_comma = false;
        while !self.eat_p(P::RBrace)? {
            if self.eat_p(P::Ellipsis)? {
                let value = self.assign()?;
                props.push(PropDef { key: Atom::EMPTY, computed: None, kind: PropKind::Spread(value) });
                if !self.is_p(P::RBrace) {
                    self.expect_p(P::Comma)?;
                    rest_comma = true;
                }
                continue;
            }
            let (key_line, key_start) = (self.tok.line, self.tok.start);
            let (is_async, star) = self.method_prefix()?;
            let mut accessor = None;
            for (word, is_getter) in [(Atom::GET, true), (Atom::SET, false)] {
                if !is_async
                    && !star
                    && self.is_contextual(word)
                    && !matches!(self.peek()?.tok, Tok::Punct(P::Colon | P::LParen | P::Comma | P::RBrace))
                {
                    self.advance()?;
                    accessor = Some(is_getter);
                    break;
                }
            }
            let shorthand = matches!(self.tok.tok, Tok::Ident(_));
            let key_escaped = self.tok.escaped;
            let (key, computed) = self.property_key()?;
            if (is_async || star) && !self.is_p(P::LParen) {
                return self.err("Expected a method");
            }
            let kind = if let Some(is_getter) = accessor {
                let f = self.function_flags(Some(key), FuncKind::Method, Form::Declaration, is_async, star, key_line, key_start)?;
                if !self.ast.func(f).valid_accessor(is_getter) {
                    return self.err("Invalid accessor parameters");
                }
                if is_getter {
                    PropKind::Get(f)
                } else {
                    PropKind::Set(f)
                }
            } else if self.is_p(P::LParen) {
                let f = self.function_flags(Some(key), FuncKind::Method, Form::Declaration, is_async, star, key_line, key_start)?;
                PropKind::Method(f)
            } else if self.eat_p(P::Colon)? {
                let value = self.assign()?;
                if key == Atom::PROTO && computed.is_none() {
                    // Duplicate `__proto__` is allowed in an assignment pattern
                    // and rejected when checked as an object literal.
                    PropKind::Prototype(value)
                } else {
                    PropKind::Value(value)
                }
            } else if shorthand {
                self.check_ident_ref(key, key_escaped, key_line)?;
                if key == Atom::ARGUMENTS {
                    self.ctx().uses.arguments += 1;
                }
                if self.eat_p(P::Assign)? {
                    PropKind::CoverInit(key, self.assign()?)
                } else {
                    PropKind::Value(self.ast.add_expr(Expr::Ident(key), key_line))
                }
            } else {
                return self.unexpected();
            };
            props.push(PropDef { key, computed, kind });
            if !self.is_p(P::RBrace) {
                self.expect_p(P::Comma)?;
            }
        }
        self.no_in = saved_no_in;
        let id = self.ast.add_expr(Expr::Object(props), line);
        if rest_comma {
            self.rest_comma.insert(id);
        }
        Ok(id)
    }
}
