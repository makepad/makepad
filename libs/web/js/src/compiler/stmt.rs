//! Statements: blocks, loops, `switch`, `try` and the abrupt exits that
//! cross `finally` blocks.

use super::*;

impl Compiler<'_> {
    // ---- statements ----

    pub(super) fn block(&mut self, stmts: &[StmtId]) -> CResult<()> {
        self.push_scope();
        self.hoist(stmts)?;
        self.stmt_list(stmts)?;
        self.pop_scope();
        Ok(())
    }

    pub(super) fn stmt(&mut self, id: StmtId) -> CResult<()> {
        let ast = self.ast;
        self.set_line(ast.stmt_lines[id.0 as usize]);
        let labels = std::mem::take(&mut self.labels);
        match ast.stmt(id) {
            Stmt::Empty => {}
            Stmt::FuncDecl(f) => {
                if self.f().annex_b_fns.contains(&id.0) {
                    if let Some(name) = ast.func(*f).name {
                        self.annex_b_store(name)?;
                    }
                }
            }
            Stmt::With(obj, body) => {
                self.push_scope();
                self.expr(*obj)?;
                self.emit(Op::ToObject);
                let env_slot = self.temp()?;
                self.emit(Op::SetLocal(env_slot));
                self.emit(Op::Pop);
                self.f().dynamic = true;
                self.chain.set_dynamic_env(env_slot, true);
                self.reset_completion();
                if labels.is_empty() {
                    self.stmt(*body)?;
                } else {
                    self.push_breakable(labels, false, false);
                    self.stmt(*body)?;
                    self.pop_breakable(None);
                }
                self.pop_scope();
            }
            Stmt::ExportDefault(e) => {
                self.expr_named(*e, Atom::DEFAULT)?;
                self.init_binding(Atom::STAR_DEFAULT, VarKind::Let)?;
            }
            Stmt::Expr(e) => {
                if let (true, Some(slot)) = (self.is_script(), self.f().completion) {
                    self.expr(*e)?;
                    self.emit(Op::SetLocal(slot));
                    self.emit(Op::Pop);
                } else {
                    self.expr_discard(*e)?;
                }
            }
            Stmt::VarDecl(kind, decls) => {
                if *kind == VarKind::Var {
                    let mut names = Vec::new();
                    for (p, _) in decls {
                        p.names(&mut names);
                    }
                    for n in names {
                        self.check_var_collision(n)?;
                    }
                }
                for (p, init) in decls {
                    // `var x = init`: the binding is resolved before `init` runs.
                    if let (VarKind::Var, Pattern::Name(n), Some(e)) = (*kind, p, init) {
                        if let Some(i) = self.with_reference(*n)? {
                            self.emit(Op::ResolveWith(i));
                            self.expr_named(*e, *n)?;
                            self.emit(Op::SetResolved(i));
                            self.emit(Op::Pop);
                            continue;
                        }
                    }
                    match init {
                        Some(e) => self.expr_named(*e, p.name().unwrap_or(Atom::EMPTY))?,
                        None if *kind == VarKind::Var => continue,
                        None => {
                            self.emit(Op::PushUndefined);
                        }
                    }
                    self.using_add(*kind)?;
                    self.bind_pattern(p, Some(*kind))?;
                }
            }
            Stmt::ClassDecl(c) => {
                self.class(*c, None)?;
                if let Some(name) = ast.class(*c).name {
                    self.init_binding(name, VarKind::Let)?;
                } else {
                    self.emit(Op::Pop);
                }
            }
            Stmt::Return(value) => {
                if let Some(e) = value {
                    if self.can_tail_call() {
                        self.expr_tail(*e)?;
                        return Ok(());
                    }
                    self.expr(*e)?;
                } else {
                    self.emit(Op::PushUndefined);
                }
                if self.f().async_generator && value.is_some() {
                    self.emit(Op::Await);
                }
                self.emit_exit(Exit::Return);
            }
            Stmt::If(..) => {
                let mut ends = Vec::new();
                let mut cur = id;
                while let Stmt::If(test, then, other) = *ast.stmt(cur) {
                    self.set_line(ast.stmt_lines[cur.0 as usize]);
                    self.expr(test)?;
                    self.reset_completion();
                    let skip = self.emit(Op::JumpIfFalse(0));
                    self.stmt(then)?;
                    if let Some(other) = other {
                        ends.push(self.emit(Op::Jump(0)));
                        self.patch(skip);
                        cur = other;
                        if !matches!(ast.stmt(cur), Stmt::If(..)) {
                            self.stmt(cur)?;
                            break;
                        }
                    } else {
                        self.patch(skip);
                        break;
                    }
                }
                for end in ends { self.patch(end); }
            }
            Stmt::Block(stmts) => {
                if labels.is_empty() {
                    self.block(stmts)?;
                } else {
                    self.push_breakable(labels, false, false);
                    self.block(stmts)?;
                    self.pop_breakable(None);
                }
            }
            Stmt::While(test, body) => {
                self.reset_completion();
                let start = self.here();
                self.emit(Op::CheckFuel);
                self.expr(*test)?;
                let exit = self.emit(Op::JumpIfFalse(0));
                self.push_breakable(labels, true, true);
                self.stmt(*body)?;
                let cont = self.here();
                self.emit(Op::Jump(start));
                self.patch(exit);
                self.pop_breakable(Some(cont));
            }
            Stmt::DoWhile(body, test) => {
                self.reset_completion();
                let start = self.here();
                self.emit(Op::CheckFuel);
                self.push_breakable(labels, true, true);
                self.stmt(*body)?;
                let cont = self.here();
                self.expr(*test)?;
                self.emit(Op::JumpIfTrue(start));
                self.pop_breakable(Some(cont));
            }
            Stmt::For { init: Some(ForInit::Decl(decl)), test, update, body }
                if matches!(ast.stmt(*decl), Stmt::VarDecl(kind, _) if kind.using().is_some()) =>
            {
                self.for_using(labels, *decl, *test, *update, *body)?
            }
            Stmt::For { init, test, update, body } => self.for_loop(labels, init, *test, *update, *body)?,
            Stmt::ForOf { awaiting, head, object, body } => {
                self.check_head_collision(head)?;
                self.reset_completion();
                self.for_of(labels, head, *object, *body, *awaiting)?
            }
            Stmt::ForIn { head, object, body } => {
                self.check_head_collision(head)?;
                self.reset_completion();
                self.for_in(labels, head, *object, *body)?
            }
            Stmt::Break(label) => self.jump_out(*label, false)?,
            Stmt::Continue(label) => self.jump_out(*label, true)?,
            Stmt::Throw(e) => {
                self.expr(*e)?;
                self.emit(Op::Throw);
            }
            Stmt::Try { block, param, handler, finalizer } => {
                self.try_stmt(*block, param.as_ref(), *handler, *finalizer)?
            }
            Stmt::Switch(disc, cases) => self.switch(labels, *disc, cases)?,
            Stmt::Labeled(label, body) => {
                let mut labels = labels;
                labels.push(*label);
                let is_target = matches!(
                    ast.stmt(*body),
                    Stmt::Block(_)
                        | Stmt::While(..)
                        | Stmt::DoWhile(..)
                        | Stmt::For { .. }
                        | Stmt::ForIn { .. }
                        | Stmt::ForOf { .. }
                        | Stmt::Switch(..)
                        | Stmt::Labeled(..)
                );
                if is_target {
                    self.labels = labels;
                    self.stmt(*body)?;
                } else {
                    self.push_breakable(labels, false, false);
                    self.stmt(*body)?;
                    self.pop_breakable(None);
                }
            }
        }
        Ok(())
    }

    /// `for (var x in/of ...)` must not redeclare a lexical binding.
    fn check_head_collision(&mut self, head: &ForInHead) -> CResult<()> {
        match head {
            ForInHead::Decl(VarKind::Var, p) => {
                let mut names = Vec::new();
                p.names(&mut names);
                for n in names {
                    self.check_var_collision(n)?;
                }
            }
            ForInHead::VarInit(n, _) => self.check_var_collision(*n)?,
            _ => {}
        }
        Ok(())
    }

    pub(super) fn push_breakable(&mut self, labels: Vec<Atom>, is_loop: bool, plain_break: bool) {
        let scope_depth = self.chain.scope_depth();
        self.f().control.push(Control::Breakable {
            labels,
            is_loop,
            plain_break,
            breaks: Vec::new(),
            continues: Vec::new(),
            scope_depth,
        });
    }

    /// Ends a breakable region: `break` lands here, `continue` at `cont`.
    pub(super) fn pop_breakable(&mut self, cont: Option<u32>) {
        let Some(Control::Breakable { breaks, continues, .. }) = self.f().control.pop() else { return };
        for at in breaks {
            self.patch(at);
        }
        if let Some(cont) = cont {
            for at in continues {
                self.f().ops[at] = Op::Jump(cont);
            }
        }
    }

    /// Runs any finalizers between the current pc and this abrupt completion.
    /// A finalizer records each distinct jump destination for its epilogue.
    pub(super) fn emit_exit(&mut self, exit: Exit) {
        let limit = match exit {
            Exit::Return => 0,
            Exit::Jump { target, .. } => target + 1,
        };
        for i in (limit..self.f().control.len()).rev() {
            match &mut self.f().control[i] {
                Control::Breakable { .. } => {}
                Control::FinallyBody { outer_comp, fin_comp } => {
                    if matches!(exit, Exit::Jump { .. }) {
                        let (outer_comp, fin_comp) = (*outer_comp, *fin_comp);
                        self.emit(Op::GetLocal(fin_comp));
                        self.emit(Op::SetLocal(outer_comp));
                        self.emit(Op::Pop);
                    }
                }
                Control::Try => {
                    self.emit(Op::PopTry);
                }
                Control::Iterator { slot, loop_control, awaiting } => {
                    let (slot, awaiting) = (*slot, *awaiting);
                    let continuing =
                        matches!(exit, Exit::Jump { target, is_continue: true } if target == *loop_control);
                    self.emit(Op::PopTry);
                    if !continuing {
                        self.emit(Op::GetLocal(slot));
                        self.close_iterator(awaiting, false);
                    }
                }
                Control::Finally { kind, value, exits, .. } => {
                    let (kind, value) = (*kind, *value);
                    let code = if exit == Exit::Return {
                        2
                    } else {
                        let index = exits.iter().position(|e| *e == exit).unwrap_or_else(|| {
                            exits.push(exit);
                            exits.len() - 1
                        });
                        3 + index as i32
                    };
                    self.emit(Op::PopTry);
                    if exit == Exit::Return {
                        self.emit(Op::SetLocal(value));
                        self.emit(Op::Pop);
                    }
                    self.emit(Op::PushI32(code));
                    self.emit(Op::SetLocal(kind));
                    self.emit(Op::Pop);
                    let at = self.emit(Op::Jump(0));
                    if let Control::Finally { entries, .. } = &mut self.f().control[i] {
                        entries.push(at);
                    }
                    return;
                }
            }
        }
        match exit {
            Exit::Return => {
                self.emit(Op::Return);
            }
            Exit::Jump { target, is_continue } => {
                let Control::Breakable { scope_depth, .. } = self.f().control[target] else { unreachable!() };
                if let Some(slot) = self.chain.first_slot_at(scope_depth) {
                    self.emit(Op::CloseUpvalue(slot));
                }
                let at = self.emit(Op::Jump(0));
                if let Control::Breakable { breaks, continues, .. } = &mut self.f().control[target] {
                    if is_continue {
                        continues.push(at)
                    } else {
                        breaks.push(at)
                    }
                }
            }
        }
    }

    pub(super) fn jump_out(&mut self, label: Option<Atom>, is_continue: bool) -> CResult<()> {
        let found = self.f().control.iter().rposition(|c| match c {
            Control::Breakable { labels, is_loop, plain_break, .. } => match label {
                Some(l) => labels.contains(&l) && (*is_loop || !is_continue),
                None => {
                    if is_continue {
                        *is_loop
                    } else {
                        *plain_break
                    }
                }
            },
            _ => false,
        });
        let Some(target) = found else {
            return match (label, is_continue) {
                (Some(l), _) => self.err(format!("Undefined label '{}'", self.atoms.to_rc(l))),
                (None, true) => self.err("Illegal continue statement: no surrounding iteration statement"),
                (None, false) => self.err("Illegal break statement"),
            };
        };
        self.emit_exit(Exit::Jump { target, is_continue });
        Ok(())
    }

    pub(super) fn for_loop(
        &mut self,
        labels: Vec<Atom>,
        init: &Option<ForInit>,
        test: Option<ExprId>,
        update: Option<ExprId>,
        body: StmtId,
    ) -> CResult<()> {
        let ast = self.ast;
        self.push_scope();
        let mut per_iteration = None;
        match init {
            Some(ForInit::Decl(decl)) => {
                if matches!(ast.stmt(*decl), Stmt::VarDecl(kind, _) if *kind != VarKind::Var) {
                    per_iteration = Some(self.chain.next_slot());
                    self.hoist(std::slice::from_ref(decl))?;
                }
                self.stmt(*decl)?;
                self.split_loop_bindings(per_iteration);
            }
            Some(ForInit::Expr(e)) => {
                self.expr_discard(*e)?;
            }
            None => {}
        }
        self.reset_completion();
        let start = self.here();
        self.emit(Op::CheckFuel);
        let exit = match test {
            Some(t) => {
                self.expr(t)?;
                Some(self.emit(Op::JumpIfFalse(0)))
            }
            None => None,
        };
        self.push_breakable(labels, true, true);
        self.stmt(body)?;
        let cont = self.here();
        // Each iteration gets fresh copies of the loop's `let` bindings
        // before `update` runs (ECMA-262 §14.7.4.3 `CreatePerIterationEnvironment`).
        let close = per_iteration.map(|slot| (self.emit(Op::CloseUpvalue(slot)), slot));
        if let Some(u) = update {
            self.expr_discard(u)?;
        }
        self.emit(Op::Jump(start));
        if let Some(exit) = exit {
            self.patch(exit);
        }
        self.pop_breakable(Some(cont));
        let scope = self.chain.pop_scope();
        if scope.locals.iter().any(|l| l.captured) {
            self.emit(Op::CloseUpvalue(scope.first_slot));
        } else if let Some((at, _)) = close {
            self.f().ops[at] = Op::Nop;
        }
        Ok(())
    }

    /// The closures a loop head made keep the loop's lexical bindings from
    /// `slot` as they are now (a `for` statement's as declared, the others
    /// in their TDZ): the iterations get copies of their own.
    pub(super) fn split_loop_bindings(&mut self, slot: Option<u16>) {
        if let Some(slot) = slot.filter(|_| self.chain.scope_captured()) {
            self.emit(Op::CloseUpvalue(slot));
        }
    }

    pub(super) fn for_in(&mut self, labels: Vec<Atom>, head: &ForInHead, object: ExprId, body: StmtId) -> CResult<()> {
        self.push_scope();
        let keys = self.temp()?;
        let object_slot = self.temp()?;
        let index = self.temp()?;
        // The head's lexical names are in their TDZ while `object` runs.
        let mut per_iteration = None;
        if let ForInHead::Decl(kind @ (VarKind::Let | VarKind::Const), name) = head {
            let bk = if *kind == VarKind::Const { BindingKind::Const } else { BindingKind::Let };
            per_iteration = Some(self.chain.next_slot());
            self.declare_pattern(name, bk)?;
        }
        if let ForInHead::VarInit(name, init) = head {
            if let Some(i) = self.with_reference(*name)? {
                self.emit(Op::ResolveWith(i));
                self.expr_named(*init, *name)?;
                self.emit(Op::SetResolved(i));
            } else {
                self.expr_named(*init, *name)?;
                self.store_ident(*name)?;
            }
            self.emit(Op::Pop);
        }
        self.expr(object)?;
        self.split_loop_bindings(per_iteration);
        self.emit(Op::SetLocal(object_slot));
        self.emit(Op::ForInInit);
        self.emit(Op::SetLocal(keys));
        self.emit(Op::Pop);
        self.emit(Op::PushI32(0));
        self.emit(Op::SetLocal(index));
        self.emit(Op::Pop);
        let start = self.here();
        self.emit(Op::CheckFuel);
        self.emit(Op::GetLocal(object_slot));
        self.emit(Op::GetLocal(keys));
        self.emit(Op::GetLocal(index));
        let exit = self.emit(Op::ForInNext(0));
        self.emit(Op::SetLocal(index));
        self.emit(Op::Pop);
        match head {
            ForInHead::Decl(kind, p) => self.bind_pattern(p, Some(*kind))?,
            ForInHead::VarInit(n, _) => self.bind_pattern(&Pattern::Name(*n), Some(VarKind::Var))?,
            ForInHead::Pattern(p) => self.bind_pattern(p, None)?,
            ForInHead::Target(target) => {
                let key = self.temp()?;
                self.emit(Op::SetLocal(key));
                self.emit(Op::Pop);
                self.assign_from_local(*target, key)?;
                self.chain.free_temp(key);
            }
        }
        self.push_breakable(labels, true, true);
        self.stmt(body)?;
        let cont = self.here();
        if let Some(slot) = per_iteration {
            self.emit(Op::CloseUpvalue(slot));
        }
        self.emit(Op::Jump(start));
        self.patch(exit);
        self.pop_breakable(Some(cont));
        self.pop_scope();
        Ok(())
    }

    pub(super) fn switch(&mut self, labels: Vec<Atom>, disc: ExprId, cases: &[SwitchCase]) -> CResult<()> {
        self.chain.push_scope(true);
        let value = self.temp()?;
        self.expr(disc)?;
        self.emit(Op::SetLocal(value));
        self.emit(Op::Pop);
        self.reset_completion();
        let all: Vec<StmtId> = cases.iter().flat_map(|c| c.body.iter().copied()).collect();
        self.hoist(&all)?;
        let mut entries = Vec::new();
        for case in cases {
            if let Some(test) = case.test {
                self.emit(Op::GetLocal(value));
                self.expr(test)?;
                self.emit(Op::StrictEq);
                entries.push(Some(self.emit(Op::JumpIfTrue(0))));
            } else {
                entries.push(None);
            }
        }
        let to_default = self.emit(Op::Jump(0));
        self.push_breakable(labels, false, true);
        let mut default_seen = false;
        for (case, entry) in cases.iter().zip(entries) {
            match entry {
                Some(at) => self.patch(at),
                None => {
                    default_seen = true;
                    self.patch(to_default);
                }
            }
            for &s in &case.body {
                self.stmt(s)?;
            }
        }
        if !default_seen {
            self.patch(to_default);
        }
        self.pop_breakable(None);
        self.pop_scope();
        Ok(())
    }

    pub(super) fn try_stmt(
        &mut self,
        block: StmtId,
        param: Option<&Pattern>,
        handler: Option<StmtId>,
        finalizer: Option<StmtId>,
    ) -> CResult<()> {
        let outer = match finalizer {
            Some(fin) => Some((self.finally_enter()?, fin)),
            None => None,
        };
        let slot_mark = self.chain.next_slot();
        if let Some(handler) = handler {
            let at = self.emit(Op::PushCatch(0));
            self.f().control.push(Control::Try);
            self.reset_completion();
            self.stmt(block)?;
            self.f().control.pop();
            self.emit(Op::PopTry);
            let done = self.emit(Op::Jump(0));
            self.patch(at);
            // Locals of the scopes the throw abandoned leave the stack.
            self.emit(Op::CloseUpvalue(slot_mark));
            self.chain.push_catch_scope(param.is_some_and(|p| p.name().is_some()));
            if let Some(p) = param {
                let mut catch_names = Vec::new();
                p.names(&mut catch_names);
                if let Stmt::Block(body) = self.ast.stmt(handler) {
                    for (n, _) in lexical_decls(self.ast, body) {
                        if catch_names.contains(&n) {
                            return self.err(format!("Identifier '{}' has already been declared", self.atoms.to_rc(n)));
                        }
                    }
                }
                self.declare_pattern(p, BindingKind::Let)?;
                self.bind_pattern(p, Some(VarKind::Let))?;
            } else {
                self.emit(Op::Pop);
            }
            self.reset_completion();
            self.stmt(handler)?;
            self.pop_scope();
            self.patch(done);
        } else {
            self.reset_completion();
            self.stmt(block)?;
        }
        if let Some((at, fin)) = outer {
            self.finally_leave(at, slot_mark, |c, _, _| c.stmt(fin))?;
        }
        Ok(())
    }

    /// Opens a region whose every exit runs a finalizer: the two temporaries
    /// hold the pending completion (0 normal, 1 throw, 2 return, 3.. a jump)
    /// and its value.
    pub(super) fn finally_enter(&mut self) -> CResult<usize> {
        let kind = self.temp()?;
        let value = self.temp()?;
        let at = self.emit(Op::PushFinally(0));
        self.f().control.push(Control::Finally { kind, value, entries: Vec::new(), exits: Vec::new() });
        Ok(at)
    }

    /// Closes the region `finally_enter` opened at `at`: emits the finalizer
    /// (`fin` gets the completion's kind and value slots) and then resumes
    /// the pending completion.
    pub(super) fn finally_leave(
        &mut self,
        at: usize,
        slot_mark: u16,
        fin: impl FnOnce(&mut Self, u16, u16) -> CResult<()>,
    ) -> CResult<()> {
        let Some(Control::Finally { kind, value, entries, exits }) = self.f().control.pop() else { unreachable!() };
        self.emit(Op::PopTry);
        self.emit(Op::PushI32(0));
        self.emit(Op::SetLocal(kind));
        self.emit(Op::Pop);
        let normal = self.emit(Op::Jump(0));
        self.patch(at);
        self.emit(Op::SetLocal(kind));
        self.emit(Op::Pop);
        self.emit(Op::SetLocal(value));
        self.emit(Op::Pop);
        self.patch(normal);
        for at in entries {
            self.patch(at);
        }
        self.emit(Op::CloseUpvalue(slot_mark));
        // A `finally` block's values replace the completion only on an abrupt
        // `break`/`continue` out of the finalizer (ECMA-262 §14.15.3).
        let outer_comp = self.f().completion;
        let fin_comp = match outer_comp {
            Some(outer) => {
                let slot = self.temp()?;
                self.emit(Op::PushUndefined);
                self.emit(Op::SetLocal(slot));
                self.emit(Op::Pop);
                self.f().completion = Some(slot);
                self.f().control.push(Control::FinallyBody { outer_comp: outer, fin_comp: slot });
                Some(slot)
            }
            None => None,
        };
        let r = fin(self, kind, value);
        if let Some(slot) = fin_comp {
            self.f().control.pop();
            self.f().completion = outer_comp;
            self.chain.free_temp(slot);
        }
        r?;
        self.emit(Op::GetLocal(kind));
        let done = self.emit(Op::JumpIfFalse(0));
        self.emit(Op::GetLocal(kind));
        self.emit(Op::PushI32(1));
        self.emit(Op::StrictEq);
        let not_throw = self.emit(Op::JumpIfFalse(0));
        self.emit(Op::GetLocal(value));
        self.emit(Op::Throw);
        self.patch(not_throw);
        for (index, exit) in exits.into_iter().enumerate() {
            self.emit(Op::GetLocal(kind));
            self.emit(Op::PushI32(3 + index as i32));
            self.emit(Op::StrictEq);
            let next = self.emit(Op::JumpIfFalse(0));
            self.emit_exit(exit);
            self.patch(next);
        }
        self.emit(Op::GetLocal(value));
        self.emit_exit(Exit::Return);
        self.patch(done);
        self.chain.free_temp(value);
        self.chain.free_temp(kind);
        Ok(())
    }
}
