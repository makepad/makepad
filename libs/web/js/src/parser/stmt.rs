//! Statements: the directive prologue, statement lists (where declarations
//! may appear), single statements, declarations and the `for` family.

use super::*;

/// Where a statement stands: a StatementListItem admits declarations; the
/// body of a loop, `with` or `if` is a single Statement.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StmtPos {
    List,
    /// A labelled item of a statement list: a sloppy plain function
    /// declaration is allowed (Annex B.3.2).
    LabelledInList,
    Single,
    /// An `if` branch: a sloppy plain function declaration is allowed as if
    /// it were in a block (Annex B.3.4).
    IfBranch,
}

impl Parser<'_> {
    /// Reads the directive prologue: a leading `"use strict"` makes the
    /// current function strict, and an octal escape in an earlier directive
    /// is then an early error.
    pub(super) fn directives(&mut self) -> PResult<Vec<StmtId>> {
        let mut body = Vec::new();
        let mut prologue_err: Option<(&'static str, u32)> = None;
        while matches!(self.tok.tok, Tok::Str(_)) {
            let strict = self.tok.literal_use_strict;
            let pending = self.tok.strict_error.map(|m| (m, self.tok.line));
            let stmt = self.statement_list_item()?;
            body.push(stmt);
            let Stmt::Expr(expr) = *self.ast.stmt(stmt) else { break };
            if !matches!(self.ast.expr(expr), Expr::Str(_)) {
                break;
            }
            prologue_err = prologue_err.or(pending);
            self.ctx().strict |= strict;
            self.ctx().strict_directive |= strict;
            if let (true, Some((msg, line))) = (self.ctx().strict, prologue_err) {
                return Err(ParseError { message: msg.into(), line });
            }
        }
        Ok(body)
    }

    // ---- statements ----

    /// `let` starting a lexical declaration rather than naming a variable.
    fn is_let_decl_start(&mut self) -> PResult<bool> {
        Ok(self.is_contextual(Atom::LET) && matches!(self.peek()?.tok, Tok::Ident(_) | Tok::Punct(P::LBrace | P::LBracket)))
    }

    /// `using x` or `await using x` starting a declaration: the binding name
    /// follows on the same line. `await using` needs a token past the
    /// parser's one of lookahead, read from a copy of the lexer.
    fn using_decl_start(&mut self) -> PResult<bool> {
        let named = |t: &Token| !t.nl_before && matches!(t.tok, Tok::Ident(_));
        if self.is_contextual(Atom::USING) {
            return Ok(named(self.peek()?));
        }
        if !(self.is_contextual(Atom::AWAIT) && self.ctx().is_async) {
            return Ok(false);
        }
        let next = self.peek()?;
        if next.nl_before || next.escaped || next.tok != Tok::Ident(Atom::USING) {
            return Ok(false);
        }
        let mut ahead = self.lx.clone();
        Ok(ahead.next_token(self.atoms).is_ok_and(|t| named(&t)))
    }

    /// The early error of a `using` declaration right in a statement list
    /// that cannot hold one: a script's top level or a `case` clause.
    pub(super) fn no_using(&self, stmt: StmtId, place: &str) -> PResult<()> {
        match self.ast.stmt(stmt) {
            Stmt::VarDecl(kind, _) if kind.using().is_some() => {
                self.err(format!("A using declaration is not allowed {place}"))
            }
            _ => Ok(()),
        }
    }

    fn is_async_function_start(&mut self) -> PResult<bool> {
        Ok(self.is_contextual(Atom::ASYNC)
            && !self.peek()?.nl_before
            && matches!(self.peek()?.tok, Tok::Keyword(Kw::Function, _)))
    }

    /// A StatementListItem: a statement or a declaration.
    pub(super) fn statement_list_item(&mut self) -> PResult<StmtId> {
        self.statement_at(StmtPos::List)
    }

    /// A Statement in a single-statement position (a loop or `with` body).
    pub(super) fn statement(&mut self) -> PResult<StmtId> {
        self.statement_at(StmtPos::Single)
    }

    fn statement_at(&mut self, pos: StmtPos) -> PResult<StmtId> {
        self.enter()?;
        let r = self.statement_inner(pos);
        self.depth -= 1;
        r
    }

    /// A function declaration, `function` (or `async function`) next.
    fn function_declaration(&mut self, pos: StmtPos) -> PResult<StmtId> {
        let (line, start) = (self.tok.line, self.tok.start);
        let is_async = self.is_contextual(Atom::ASYNC);
        if is_async {
            self.advance()?;
        }
        self.expect_kw(Kw::Function)?;
        let star = self.eat_p(P::Star)?;
        if pos != StmtPos::List {
            // Annex B.3.2 / B.3.4: only a plain sloppy function may stand here.
            if self.ctx().strict || pos == StmtPos::Single || is_async || star {
                return self.err("Function declarations are not allowed in a single-statement context");
            }
        }
        let name = self.ident()?;
        let f = self.function_flags(Some(name), FuncKind::Normal, Form::Declaration, is_async, star, line, start)?;
        let decl = self.ast.add_stmt(Stmt::FuncDecl(f), line);
        if pos == StmtPos::IfBranch {
            return Ok(self.ast.add_stmt(Stmt::Block(vec![decl]), line));
        }
        Ok(decl)
    }

    fn statement_inner(&mut self, pos: StmtPos) -> PResult<StmtId> {
        let line = self.tok.line;
        let list = pos == StmtPos::List;
        if self.is_let_decl_start()? {
            if !list && !(self.peek()?.nl_before && !matches!(self.peek()?.tok, Tok::Punct(P::LBracket))) {
                return self.err("Lexical declaration cannot appear in a single-statement context");
            }
            if list {
                let s = self.var_decl()?;
                self.consume_semi()?;
                return Ok(s);
            }
        }
        if self.is_async_function_start()? || self.is_kw(Kw::Function) {
            return self.function_declaration(pos);
        }
        if list && self.using_decl_start()? {
            let s = self.var_decl()?;
            self.consume_semi()?;
            return Ok(s);
        }
        let stmt = match self.tok.tok.clone() {
            Tok::Punct(P::LBrace) => return self.block(),
            Tok::Punct(P::At) => {
                if !list {
                    return self.err("Lexical declaration cannot appear in a single-statement context");
                }
                let start = self.tok.start;
                let decs = self.parse_decorators()?;
                self.expect_kw(Kw::Class)?;
                Stmt::ClassDecl(self.class_decorated(true, start, decs)?)
            }
            Tok::Punct(P::Semi) => {
                self.advance()?;
                Stmt::Empty
            }
            Tok::Keyword(kw, _) => match kw {
                Kw::Const | Kw::Class if !list => {
                    return self.err("Lexical declaration cannot appear in a single-statement context");
                }
                Kw::Var | Kw::Const => {
                    let s = self.var_decl()?;
                    self.consume_semi()?;
                    return Ok(s);
                }
                Kw::Class => {
                    let start = self.tok.start;
                    self.advance()?;
                    Stmt::ClassDecl(self.class(true, start)?)
                }
                Kw::If => return self.if_statement(),
                Kw::For => return self.for_statement(),
                Kw::While => {
                    self.advance()?;
                    self.expect_p(P::LParen)?;
                    let test = self.expression()?;
                    self.expect_p(P::RParen)?;
                    Stmt::While(test, self.statement()?)
                }
                Kw::Do => {
                    self.advance()?;
                    let body = self.statement()?;
                    self.expect_kw(Kw::While)?;
                    self.expect_p(P::LParen)?;
                    let test = self.expression()?;
                    self.expect_p(P::RParen)?;
                    self.eat_p(P::Semi)?;
                    Stmt::DoWhile(body, test)
                }
                Kw::With => {
                    if self.ctx().strict {
                        return self.err("Strict mode code may not include a with statement");
                    }
                    self.advance()?;
                    self.expect_p(P::LParen)?;
                    let object = self.expression()?;
                    self.expect_p(P::RParen)?;
                    self.ctx().uses.dynamic = true;
                    let old = std::mem::replace(&mut self.ctx().mode, Mode::Eager);
                    let body = self.statement()?;
                    self.ctx().mode = old;
                    Stmt::With(object, body)
                }
                Kw::Return => {
                    if self.ctx().in_initializer {
                        return self.err("Illegal return statement");
                    }
                    self.advance()?;
                    if self.funcs.len() < 2 {
                        return self.err("Illegal return statement");
                    }
                    let has_value =
                        !(self.is_p(P::Semi) || self.is_p(P::RBrace) || self.tok.tok == Tok::Eof || self.tok.nl_before);
                    let value = if has_value { Some(self.expression()?) } else { None };
                    self.consume_semi()?;
                    Stmt::Return(value)
                }
                Kw::Break | Kw::Continue => {
                    self.advance()?;
                    let label = match self.tok.tok {
                        Tok::Ident(_) if !self.tok.nl_before => Some(self.ident()?),
                        _ => None,
                    };
                    self.consume_semi()?;
                    if kw == Kw::Break {
                        Stmt::Break(label)
                    } else {
                        Stmt::Continue(label)
                    }
                }
                Kw::Throw => {
                    self.advance()?;
                    if self.tok.nl_before {
                        return self.err("Illegal newline after throw");
                    }
                    let value = self.expression()?;
                    self.consume_semi()?;
                    Stmt::Throw(value)
                }
                Kw::Try => {
                    self.advance()?;
                    let block = self.block()?;
                    let mut param = None;
                    let mut handler = None;
                    if self.eat_kw(Kw::Catch)? {
                        if self.eat_p(P::LParen)? {
                            param = Some(self.binding_pattern()?);
                            self.expect_p(P::RParen)?;
                        }
                        handler = Some(self.block()?);
                    }
                    let finalizer = if self.eat_kw(Kw::Finally)? { Some(self.block()?) } else { None };
                    if handler.is_none() && finalizer.is_none() {
                        return self.err("Missing catch or finally after try");
                    }
                    Stmt::Try { block, param, handler, finalizer }
                }
                Kw::Switch => {
                    self.advance()?;
                    self.expect_p(P::LParen)?;
                    let disc = self.expression()?;
                    self.expect_p(P::RParen)?;
                    self.expect_p(P::LBrace)?;
                    let mut cases = Vec::new();
                    let mut has_default = false;
                    while !self.eat_p(P::RBrace)? {
                        let test = if self.eat_kw(Kw::Default)? {
                            if has_default {
                                return self.err("More than one default clause in switch statement");
                            }
                            has_default = true;
                            None
                        } else {
                            self.expect_kw(Kw::Case)?;
                            Some(self.expression()?)
                        };
                        self.expect_p(P::Colon)?;
                        let mut body = Vec::new();
                        while !(self.is_kw(Kw::Case) || self.is_kw(Kw::Default) || self.is_p(P::RBrace)) {
                            let item = self.statement_list_item()?;
                            self.no_using(item, "in a case clause")?;
                            body.push(item);
                        }
                        cases.push(SwitchCase { test, body });
                    }
                    Stmt::Switch(disc, cases)
                }
                Kw::Debugger => {
                    self.advance()?;
                    self.consume_semi()?;
                    Stmt::Empty
                }
                _ => return self.expression_statement(),
            },
            Tok::Ident(label) if matches!(self.peek()?.tok, Tok::Punct(P::Colon)) => {
                self.check_ident_ref(label, self.tok.escaped, line)?;
                if self.ctx().labels.contains(&label) {
                    return self.err("Label already declared");
                }
                self.advance()?;
                self.advance()?;
                let inner = if matches!(pos, StmtPos::List | StmtPos::LabelledInList) {
                    StmtPos::LabelledInList
                } else {
                    StmtPos::Single
                };
                self.ctx().labels.push(label);
                let body = self.statement_at(inner);
                self.ctx().labels.pop();
                Stmt::Labeled(label, body?)
            }
            _ => return self.expression_statement(),
        };
        Ok(self.ast.add_stmt(stmt, line))
    }

    fn if_statement(&mut self) -> PResult<StmtId> {
        let mut branches = Vec::new();
        let mut tail = None;
        loop {
            let line = self.tok.line;
            self.expect_kw(Kw::If)?;
            self.expect_p(P::LParen)?;
            let test = self.expression()?;
            self.expect_p(P::RParen)?;
            let then = self.statement_at(StmtPos::IfBranch)?;
            branches.push((line, test, then));
            if !self.eat_kw(Kw::Else)? {
                break;
            }
            if !self.is_kw(Kw::If) {
                tail = Some(self.statement_at(StmtPos::IfBranch)?);
                break;
            }
        }
        let mut current = tail;
        while let Some((line, test, then)) = branches.pop() {
            current = Some(self.ast.add_stmt(Stmt::If(test, then, current), line));
        }
        Ok(current.expect("at least one if branch"))
    }

    pub(super) fn expression_statement(&mut self) -> PResult<StmtId> {
        let line = self.tok.line;
        let e = self.expression()?;
        self.consume_semi()?;
        Ok(self.ast.add_stmt(Stmt::Expr(e), line))
    }

    pub(super) fn block(&mut self) -> PResult<StmtId> {
        let line = self.tok.line;
        self.expect_p(P::LBrace)?;
        let mut body = Vec::new();
        while !self.eat_p(P::RBrace)? {
            if self.tok.tok == Tok::Eof {
                return self.unexpected();
            }
            body.push(self.statement_list_item()?);
        }
        Ok(self.ast.add_stmt(Stmt::Block(body), line))
    }

    pub(super) fn var_kind(&mut self) -> PResult<VarKind> {
        let kind = match self.tok.tok {
            Tok::Keyword(Kw::Var, _) => VarKind::Var,
            Tok::Ident(Atom::LET) if !self.tok.escaped => VarKind::Let,
            Tok::Keyword(Kw::Const, _) => VarKind::Const,
            Tok::Ident(Atom::USING) => VarKind::Using,
            // `await using`, as `using_decl_start` found it.
            Tok::Ident(Atom::AWAIT) => {
                self.ctx().saw_tla |= self.ctx().is_module_top;
                self.advance()?;
                VarKind::AwaitUsing
            }
            _ => return self.unexpected(),
        };
        self.advance()?;
        Ok(kind)
    }

    pub(super) fn binding_pattern(&mut self) -> PResult<Pattern> {
        if self.is_p(P::LBrace) || self.is_p(P::LBracket) {
            let e = if self.is_p(P::LBrace) { self.object_literal()? } else { self.array_literal()? };
            self.expr_to_pattern(e, true)
        } else {
            Ok(Pattern::Name(self.binding_ident()?))
        }
    }

    pub(super) fn binding_name(&mut self, kind: VarKind) -> PResult<Pattern> {
        let p = self.binding_pattern()?;
        for &name in p.bound_names(&mut Vec::new()) {
            if kind == VarKind::Var {
                self.declare_var(name);
            } else if name == Atom::LET {
                return self.err("let is disallowed as a lexically bound name");
            }
        }
        Ok(p)
    }

    /// `var a = 1, b` without the terminating semicolon.
    pub(super) fn var_decl(&mut self) -> PResult<StmtId> {
        let line = self.tok.line;
        let kind = self.var_kind()?;
        let first = self.binding_name(kind)?;
        self.var_decl_rest(kind, first, line)
    }

    pub(super) fn var_decl_rest(&mut self, kind: VarKind, first: Pattern, line: u32) -> PResult<StmtId> {
        let mut decls = Vec::new();
        let mut name = first;
        loop {
            let init = if self.eat_p(P::Assign)? { Some(self.assign()?) } else { None };
            if kind.using().is_some() && name.name().is_none() {
                return self.err("A using declaration cannot have a binding pattern");
            }
            if init.is_none() && (!matches!(kind, VarKind::Var | VarKind::Let) || name.name().is_none()) {
                return self.err("Missing initializer in const declaration");
            }
            decls.push((name, init));
            if !self.eat_p(P::Comma)? {
                break;
            }
            name = self.binding_name(kind)?;
        }
        Ok(self.ast.add_stmt(Stmt::VarDecl(kind, decls), line))
    }

    pub(super) fn for_statement(&mut self) -> PResult<StmtId> {
        let line = self.tok.line;
        self.advance()?;
        let awaiting = self.is_contextual(Atom::AWAIT);
        if awaiting {
            self.ctx().saw_tla |= self.ctx().is_module_top;
            if !self.ctx().is_async {
                return self.err("for await outside async function");
            }
            self.advance()?;
        }
        self.expect_p(P::LParen)?;
        let mut init = None;
        // `for (using of ...` is a for-of loop over `using` unless `of` is
        // followed by `=`, in which case it is a C-style `for (using of = ...)`.
        let using = self.using_decl_start()?
            && !(self.is_contextual(Atom::USING)
                && matches!(self.peek()?.tok, Tok::Ident(Atom::OF))
                && !{
                    let mut ahead = self.lx.clone();
                    ahead.next_token(self.atoms).is_ok_and(|t| t.tok == Tok::Punct(P::Assign))
                });
        if self.is_kw(Kw::Var) || self.is_kw(Kw::Const) || self.is_let_decl_start()? || using {
            let decl_line = self.tok.line;
            let kind = self.var_kind()?;
            let name = self.binding_name(kind)?;
            if self.eat_kw(Kw::In)? {
                if awaiting || using {
                    return self.err(if using { "A using declaration cannot head a for-in loop" } else { "Expected of in for await" });
                }
                return self.for_in(ForInHead::Decl(kind, name), line);
            }
            if self.is_contextual(Atom::OF) {
                self.advance()?;
                let object = self.assign()?;
                self.expect_p(P::RParen)?;
                let body = self.statement()?;
                return Ok(self
                    .ast
                    .add_stmt(Stmt::ForOf { awaiting, head: ForInHead::Decl(kind, name), object, body }, line));
            }
            self.no_in = true;
            if !self.funcs.last().is_some_and(|f| f.strict)
                && !awaiting
                && kind == VarKind::Var
                && name.name().is_some()
                && self.is_p(P::Assign)
            {
                let ident = name.name().unwrap();
                self.advance()?;
                let first_init = self.assign();
                self.no_in = false;
                let first_init = first_init?;
                if self.eat_kw(Kw::In)? {
                    return self.for_in(ForInHead::VarInit(ident, first_init), line);
                }
                self.no_in = true;
                let mut decls = vec![(name, Some(first_init))];
                while self.eat_p(P::Comma)? {
                    let next_name = self.binding_name(kind)?;
                    let next_init = if self.eat_p(P::Assign)? { Some(self.assign()?) } else { None };
                    decls.push((next_name, next_init));
                }
                self.no_in = false;
                init = Some(ForInit::Decl(self.ast.add_stmt(Stmt::VarDecl(kind, decls), decl_line)));
            } else {
                let decl = self.var_decl_rest(kind, name, decl_line);
                self.no_in = false;
                init = Some(ForInit::Decl(decl?));
            }
        } else if !self.is_p(P::Semi) {
            self.no_in = true;
            let e = self.expression();
            self.no_in = false;
            let e = e?;
            if self.eat_kw(Kw::In)? {
                let head = self.for_target(e)?;
                if awaiting {
                    return self.err("Expected of in for await");
                }
                return self.for_in(head, line);
            }
            if self.is_contextual(Atom::OF) {
                if !awaiting
                    && matches!(self.ast.expr(e), Expr::Ident(Atom::ASYNC))
                    && !self.ast.parenthesized.contains(e)
                    && self.escaped_ident != Some(e)
                {
                    return self.err("The left-hand side of a for-of loop may not be 'async'");
                }
                self.advance()?;
                let object = self.assign()?;
                self.expect_p(P::RParen)?;
                let body = self.statement()?;
                let head = self.for_target(e)?;
                return Ok(self.ast.add_stmt(Stmt::ForOf { awaiting, head, object, body }, line));
            }
            init = Some(ForInit::Expr(e));
        }
        if awaiting {
            return self.err("Expected of in for await");
        }
        self.expect_p(P::Semi)?;
        let test = if self.is_p(P::Semi) { None } else { Some(self.expression()?) };
        self.expect_p(P::Semi)?;
        let update = if self.is_p(P::RParen) { None } else { Some(self.expression()?) };
        self.expect_p(P::RParen)?;
        let body = self.statement()?;
        Ok(self.ast.add_stmt(Stmt::For { init, test, update, body }, line))
    }

    pub(super) fn for_target(&self, e: ExprId) -> PResult<ForInHead> {
        match self.ast.expr(e) {
            Expr::Array(_) | Expr::Object(_) if !self.ast.parenthesized.contains(e) => {
                Ok(ForInHead::Pattern(self.expr_to_pattern(e, false)?))
            }
            Expr::Ident(n) => {
                self.check_simple_target(*n)?;
                Ok(ForInHead::Target(e))
            }
            Expr::Index(..) | Expr::Member(..) | Expr::SuperIndex(_) | Expr::SuperMember(_) => {
                Ok(ForInHead::Target(e))
            }
            Expr::Call(..) if !self.funcs.last().is_some_and(|f| f.strict) => Ok(ForInHead::Target(e)),
            _ => self.err("Invalid left-hand side in loop"),
        }
    }

    pub(super) fn for_in(&mut self, head: ForInHead, line: u32) -> PResult<StmtId> {
        let object = self.expression()?;
        self.expect_p(P::RParen)?;
        let body = self.statement()?;
        Ok(self.ast.add_stmt(Stmt::ForIn { head, object, body }, line))
    }
}
