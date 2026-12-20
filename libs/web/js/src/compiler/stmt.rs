//! Statements: blocks, loops, `switch`, `try` and the abrupt exits that
//! cross `finally` blocks.

use super::*;
use crate::reg_bytecode::Opcode;

/// A counted loop's fused back edge, stepping local `index`.
struct Counted {
    index: u16,
    until: Until,
}

/// What a counted loop compares its index with.
enum Until {
    /// `--index >= 0`
    Zero,
    /// `++index op r`, `r` a local that holds the bound.
    Local(Opcode, u16),
    /// `++index op e`, `e` evaluated before each step.
    Expr(Opcode, ExprId),
}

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
                self.emit(VOp::ToObject);
                let env_slot = self.save_temp()?;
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
                    self.save_local(slot);
                } else {
                    self.expr_discard(*e)?;
                }
            }
            Stmt::VarDecl(kind, decls) => {
                for (p, init) in decls {
                    // `var x = init`: the binding is resolved before `init` runs.
                    if let (VarKind::Var, Pattern::Name(n), Some(e)) = (*kind, p, init) {
                        if let Some(i) = self.with_reference(*n)? {
                            self.emit(VOp::ResolveWith(i));
                            self.expr_named(*e, *n)?;
                            self.emit(VOp::SetResolved(i));
                            self.emit(VOp::Pop);
                            continue;
                        }
                    }
                    match init {
                        Some(e) => self.expr_named(*e, p.name().unwrap_or(Atom::EMPTY))?,
                        None if *kind == VarKind::Var => continue,
                        None => {
                            self.emit(VOp::PushUndefined);
                        }
                    }
                    self.using_add(*kind);
                    self.bind_pattern(p, Some(*kind))?;
                }
            }
            Stmt::ClassDecl(c) => {
                self.class(*c, None)?;
                if let Some(name) = ast.class(*c).name {
                    self.init_binding(name, VarKind::Let)?;
                } else {
                    self.emit(VOp::Pop);
                }
            }
            Stmt::Return(value) => {
                if let Some(e) = value {
                    let e = self.return_early(*e)?;
                    if self.can_tail_call() {
                        self.expr_tail(e)?;
                        return Ok(());
                    }
                    self.expr(e)?;
                } else {
                    self.emit(VOp::PushUndefined);
                }
                if self.f().async_generator && value.is_some() {
                    self.emit(VOp::Await);
                }
                self.emit_exit(Exit::Return);
            }
            Stmt::If(..) => {
                let mut ends = Vec::new();
                let mut next = Some(id);
                while let Some(cur) = next {
                    let Stmt::If(test, then, other) = *ast.stmt(cur) else {
                        self.stmt(cur)?;
                        break;
                    };
                    self.set_line(ast.stmt_lines[cur.0 as usize]);
                    self.reset_completion();
                    let skip = self.jump_unless(test)?;
                    self.stmt(then)?;
                    if other.is_some() {
                        ends.push(self.f().em.jump());
                    }
                    self.patch_all(skip);
                    next = other;
                }
                self.patch_all(ends);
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
                if let Some(counter) = self.count_down(*test)? {
                    // `while (--n >= 0)`: the test is the back edge, entered once from the top.
                    let enter = self.f().em.jump();
                    let start = self.here();
                    self.push_breakable(labels, true, true);
                    self.stmt(*body)?;
                    self.patch(enter);
                    let cont = self.f().em.ir.len() as u32;
                    self.f().em.count_down_back(counter, start);
                    self.pop_breakable(Some(cont));
                    return Ok(());
                }
                let start = self.here();
                let exit = self.jump_unless(*test)?;
                self.push_breakable(labels, true, true);
                self.stmt(*body)?;
                let cont = self.here();
                self.jump_back(start);
                self.patch_all(exit);
                self.pop_breakable(Some(cont));
            }
            Stmt::DoWhile(body, test) => {
                self.reset_completion();
                let start = self.here();
                self.push_breakable(labels, true, true);
                self.stmt(*body)?;
                let cont = self.here();
                let exit = self.jump_unless(*test)?;
                self.jump_back(start);
                self.patch_all(exit);
                self.pop_breakable(Some(cont));
            }
            Stmt::For { init: Some(ForInit::Decl(decl)), test, update, body }
                if matches!(ast.stmt(*decl), Stmt::VarDecl(kind, _) if kind.using().is_some()) =>
            {
                self.for_using(labels, *decl, *test, *update, *body)?
            }
            Stmt::For { init, test, update, body } => self.for_loop(labels, init, *test, *update, *body)?,
            Stmt::ForOf { awaiting, head, object, body } => {
                self.reset_completion();
                self.for_of(labels, head, *object, *body, *awaiting)?
            }
            Stmt::ForIn { head, object, body } => {
                self.reset_completion();
                self.for_in(labels, head, *object, *body)?
            }
            Stmt::Break(label) => self.jump_out(*label, false),
            Stmt::Continue(label) => self.jump_out(*label, true),
            Stmt::Throw(e) => {
                self.expr(*e)?;
                self.emit(VOp::Throw);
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

    /// `return a && b` / `return a || b` with a comparison `a` and nothing
    /// to unwind: returns `a`'s result from its own branch. Gives the operand
    /// still to return.
    fn return_early(&mut self, mut e: ExprId) -> CResult<ExprId> {
        let ast = self.ast;
        if self.f().async_generator || self.f().control.iter().any(|c| !matches!(c, Control::Breakable { .. })) {
            return Ok(e);
        }
        while let Expr::Logical(op @ (LogOp::And | LogOp::Or), left, right) = *ast.expr(e) {
            if !matches!(ast.expr(left), Expr::Unary(UnOp::Not, _))
                && !matches!(ast.expr(left), Expr::Binary(op, ..) if super::expr::is_comparison(*op))
            {
                break;
            }
            let settled = op == LogOp::Or;
            let next = self.jump_when(left, !settled)?;
            self.emit(if settled { VOp::PushTrue } else { VOp::PushFalse });
            self.emit(VOp::Return);
            self.patch_all(next);
            e = right;
        }
        Ok(e)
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
                self.f().em.set_jump(at, cont);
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
                        self.emit(VOp::GetLocal(fin_comp));
                        self.save_local(outer_comp);
                    }
                }
                Control::Try => self.try_leave(),
                Control::Iterator { slot, loop_control, awaiting } => {
                    let (slot, awaiting) = (*slot, *awaiting);
                    let continuing =
                        matches!(exit, Exit::Jump { target, is_continue: true } if target == *loop_control);
                    self.try_leave();
                    if !continuing {
                        self.emit(VOp::GetLocal(slot));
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
                    self.try_leave();
                    if exit == Exit::Return {
                        self.save_local(value);
                    }
                    self.emit(VOp::PushI32(code));
                    self.save_local(kind);
                    let at = self.f().em.jump();
                    if let Control::Finally { entries, .. } = &mut self.f().control[i] {
                        entries.push(at);
                    }
                    return;
                }
            }
        }
        match exit {
            Exit::Return => {
                self.emit(VOp::Return);
            }
            Exit::Jump { target, is_continue } => {
                let Control::Breakable { scope_depth, .. } = self.f().control[target] else { unreachable!() };
                if let Some(slot) = self.chain.first_slot_at(scope_depth) {
                    self.emit(VOp::CloseUpvalue(slot));
                }
                let at = self.f().em.jump();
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

    fn jump_out(&mut self, label: Option<Atom>, is_continue: bool) {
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
        let target = found.expect("validated jump target");
        self.emit_exit(Exit::Jump { target, is_continue });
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
        let counted = match (test, update) {
            (Some(t), Some(u)) => self.counted(t, u)?,
            _ => None,
        };
        if let Some(Counted { index, until }) = counted {
            // The update and test form the back edge; the first test guards the entry.
            let line = self.f().line;
            let exit = self.jump_unless(test.expect("counted test"))?;
            let start = self.here();
            self.push_breakable(labels, true, true);
            self.stmt(body)?;
            let cont = self.here();
            let close = per_iteration.map(|slot| (self.emit(VOp::CloseUpvalue(slot)), slot));
            let op = match until {
                Until::Zero => None,
                Until::Local(op, bound) => {
                    self.emit(VOp::GetLocal(bound));
                    Some(op)
                }
                Until::Expr(op, bound) => {
                    self.set_line(line);
                    self.expr(bound)?;
                    Some(op)
                }
            };
            match op {
                Some(op) => self.f().em.count_up_back(op, index, start),
                None => self.f().em.count_down_back(index, start),
            }
            self.patch_all(exit);
            self.pop_breakable(Some(cont));
            self.finish_for_scope(close);
            return Ok(());
        }
        let start = self.here();
        let exit = match test {
            Some(t) => self.jump_unless(t)?,
            None => Vec::new(),
        };
        self.push_breakable(labels, true, true);
        self.stmt(body)?;
        let cont = self.here();
        // Each iteration gets fresh copies of the loop's `let` bindings
        // before `update` runs (ECMA-262 §14.7.4.3 `CreatePerIterationEnvironment`).
        let close = per_iteration.map(|slot| (self.emit(VOp::CloseUpvalue(slot)), slot));
        if let Some(u) = update {
            self.expr_discard(u)?;
        }
        self.jump_back(start);
        self.patch_all(exit);
        self.pop_breakable(Some(cont));
        self.finish_for_scope(close);
        Ok(())
    }

    /// Leaves a `for` statement's scope; `close` is the per-iteration
    /// `CloseUpvalue`, dropped when nothing captured the bindings.
    fn finish_for_scope(&mut self, close: Option<(usize, u16)>) {
        let scope = self.chain.pop_scope();
        if scope.locals.iter().any(|l| l.captured) {
            self.emit(VOp::CloseUpvalue(scope.first_slot));
        } else if let Some((at, _)) = close {
            self.f().em.cancel(at);
        }
    }

    /// A local `++` / `--` can write in place: an initialised, mutable
    /// local binding.
    pub(super) fn steppable_local(&mut self, e: ExprId) -> CResult<Option<u16>> {
        let Expr::Ident(name) = self.ast.expr(e) else { return Ok(None) };
        Ok(match self.resolve(*name)? {
            Resolved::Local {
                slot,
                kind: BindingKind::Param | BindingKind::Var | BindingKind::Let | BindingKind::Function,
                check_tdz: false,
            } => Some(slot),
            _ => None,
        })
    }

    /// `for (..; i < n; i++)` (or `<=`, `++i`) on a steppable local `i`: the
    /// update and test as one `IncJmpBack*`, with `n` an initialised local, a
    /// number literal (copied to a temporary first) or an expression the back
    /// edge evaluates again. `i += 1` is not one: it concatenates a string.
    /// Also `for (..; i >= 0; i--)` as `DecJmpBackGe0`.
    fn counted(&mut self, test: ExprId, update: ExprId) -> CResult<Option<Counted>> {
        let ast = self.ast;
        let (Expr::Binary(cmp, lhs, rhs), Expr::Update(up, _, target)) = (ast.expr(test), ast.expr(update)) else {
            return Ok(None);
        };
        let (Expr::Ident(a), Expr::Ident(b)) = (ast.expr(*lhs), ast.expr(*target)) else { return Ok(None) };
        if a != b {
            return Ok(None);
        }
        let Some(index) = self.steppable_local(*target)? else { return Ok(None) };
        let op = match (cmp, up) {
            (BinOp::Lt, true) => Opcode::IncJmpBackLt,
            (BinOp::Le, true) => Opcode::IncJmpBackLe,
            (BinOp::Ge, false) if matches!(ast.expr(*rhs), Expr::Num(n) if *n == 0.0) => {
                return Ok(Some(Counted { index, until: Until::Zero }));
            }
            _ => return Ok(None),
        };
        let until = match ast.expr(*rhs) {
            Expr::Num(_) => {
                let slot = self.temp()?;
                self.expr(*rhs)?;
                self.save_local(slot);
                Until::Local(op, slot)
            }
            Expr::Ident(n) if n == a => return Ok(None),
            Expr::Ident(n) => match self.resolve(*n)? {
                Resolved::Local { slot, check_tdz: false, .. } => Until::Local(op, slot),
                _ if self.steps_unseen(*a, index) => Until::Expr(op, *rhs),
                _ => return Ok(None),
            },
            _ if self.steps_unseen(*a, index) && self.repeatable(*rhs, *a) => Until::Expr(op, *rhs),
            _ => return Ok(None),
        };
        Ok(Some(Counted { index, until }))
    }

    /// Whether a loop bound can be evaluated before local `name` (in `slot`)
    /// is stepped instead of after: the step runs no code, no other code
    /// reads the local, and no handler here sees it when the bound throws.
    fn steps_unseen(&mut self, name: Atom, slot: u16) -> bool {
        self.primitive_local(name, slot)
            && !self.f().control.iter().any(|c| matches!(c, Control::Try | Control::Finally { .. }))
    }

    /// Local `name` (in `slot`) is written by this function only, and always
    /// with a value whose conversions run no code.
    pub(super) fn primitive_local(&mut self, name: Atom, slot: u16) -> bool {
        let dynamic = self.f().dynamic;
        !self.chain.slot_shared(slot, dynamic) && self.chain.primitive_name(name)
    }

    /// A loop bound small and plain enough to compile twice, not reading
    /// `index`.
    fn repeatable(&self, bound: ExprId, index: Atom) -> bool {
        let mut work = vec![bound];
        let mut budget = 12;
        while let Some(e) = work.pop() {
            budget -= 1;
            if budget == 0 {
                return false;
            }
            match self.ast.expr(e) {
                Expr::Ident(n) if *n == index => return false,
                Expr::Ident(_) | Expr::This | Expr::Num(_) | Expr::Str(_) => {}
                Expr::Member(o, _) => work.push(*o),
                Expr::Index(a, b) | Expr::Binary(_, a, b) => work.extend([*a, *b]),
                Expr::Unary(UnOp::Neg | UnOp::Pos | UnOp::BitNot, x) => work.push(*x),
                Expr::Call(callee, args, _) => {
                    work.push(*callee);
                    work.extend(args.iter().copied());
                }
                _ => return false,
            }
        }
        true
    }

    /// `while (--n >= 0)` on a steppable local `n`.
    fn count_down(&mut self, test: ExprId) -> CResult<Option<u16>> {
        let ast = self.ast;
        let Expr::Binary(BinOp::Ge, lhs, rhs) = ast.expr(test) else { return Ok(None) };
        let (Expr::Update(false, true, target), Expr::Num(zero)) = (ast.expr(*lhs), ast.expr(*rhs)) else {
            return Ok(None);
        };
        if *zero != 0.0 {
            return Ok(None);
        }
        self.steppable_local(*target)
    }

    /// The closures a loop head made keep the loop's lexical bindings from
    /// `slot` as they are now (a `for` statement's as declared, the others
    /// in their TDZ): the iterations get copies of their own.
    pub(super) fn split_loop_bindings(&mut self, slot: Option<u16>) {
        if let Some(slot) = slot.filter(|_| self.chain.scope_captured()) {
            self.emit(VOp::CloseUpvalue(slot));
        }
    }

    pub(super) fn for_in(&mut self, labels: Vec<Atom>, head: &ForInHead, object: ExprId, body: StmtId) -> CResult<()> {
        self.push_scope();
        // `ForInNext` reads its state `[object, keys, index]` in place.
        let object_slot = self.temp()?;
        let keys = self.temp()?;
        let index = self.temp()?;
        debug_assert!(keys == object_slot + 1 && index == object_slot + 2);
        // The head's lexical names are in their TDZ while `object` runs.
        let mut per_iteration = None;
        if let ForInHead::Decl(kind @ (VarKind::Let | VarKind::Const), name) = head {
            let bk = if *kind == VarKind::Const { BindingKind::Const } else { BindingKind::Let };
            per_iteration = Some(self.chain.next_slot());
            self.declare_pattern(name, bk)?;
        }
        if let ForInHead::VarInit(name, init) = head {
            if let Some(i) = self.with_reference(*name)? {
                self.emit(VOp::ResolveWith(i));
                self.expr_named(*init, *name)?;
                self.emit(VOp::SetResolved(i));
            } else {
                self.expr_named(*init, *name)?;
                self.store_ident(*name)?;
            }
            self.emit(VOp::Pop);
        }
        self.expr(object)?;
        self.split_loop_bindings(per_iteration);
        self.emit(VOp::SetLocal(object_slot));
        self.emit(VOp::ForInInit);
        self.save_local(keys);
        self.emit(VOp::PushI32(0));
        self.save_local(index);
        let start = self.here();
        let exit = self.f().em.for_in_next(object_slot);
        match head {
            ForInHead::Decl(kind, p) => self.bind_pattern(p, Some(*kind))?,
            ForInHead::VarInit(n, _) => self.bind_pattern(&Pattern::Name(*n), Some(VarKind::Var))?,
            ForInHead::Pattern(p) => self.bind_pattern(p, None)?,
            ForInHead::Target(target) => {
                let key = self.save_temp()?;
                self.assign_from_local(*target, key)?;
                self.chain.free_temp(key);
            }
        }
        self.push_breakable(labels, true, true);
        self.stmt(body)?;
        let cont = self.here();
        if let Some(slot) = per_iteration {
            self.emit(VOp::CloseUpvalue(slot));
        }
        self.jump_back(start);
        self.patch(exit);
        self.pop_breakable(Some(cont));
        self.pop_scope();
        Ok(())
    }

    pub(super) fn switch(&mut self, labels: Vec<Atom>, disc: ExprId, cases: &[SwitchCase]) -> CResult<()> {
        self.chain.push_scope(true);
        let value = self.temp()?;
        self.expr(disc)?;
        self.save_local(value);
        self.reset_completion();
        let all: Vec<StmtId> = cases.iter().flat_map(|c| c.body.iter().copied()).collect();
        self.hoist(&all)?;
        let mut entries = Vec::new();
        for case in cases {
            if let Some(test) = case.test {
                self.emit(VOp::GetLocal(value));
                self.expr(test)?;
                self.emit(VOp::Binary(BinOp::StrictEq));
                entries.push(Some(self.emit(VOp::JumpIfTrue)));
            } else {
                entries.push(None);
            }
        }
        let to_default = self.f().em.jump();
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
            let at = self.try_begin(Handler::Catch);
            self.f().control.push(Control::Try);
            self.reset_completion();
            self.stmt(block)?;
            self.f().control.pop();
            self.try_end();
            let done = self.f().em.jump();
            self.handler_here(at);
            // Locals of the scopes the throw abandoned leave the stack.
            self.emit(VOp::CloseUpvalue(slot_mark));
            self.chain.push_catch_scope(param.is_some_and(|p| p.name().is_some()));
            if let Some(p) = param {
                self.declare_pattern(p, BindingKind::Let)?;
                self.bind_pattern(p, Some(VarKind::Let))?;
            } else {
                self.emit(VOp::Pop);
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
        let at = self.try_begin(Handler::FinallyIn { value, kind });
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
        self.try_end();
        self.emit(VOp::PushI32(0));
        self.save_local(kind);
        let normal = self.f().em.jump();
        // The handler receives the completion in `value` and `kind`.
        self.handler_here(at);
        self.patch(normal);
        for at in entries {
            self.patch(at);
        }
        self.emit(VOp::CloseUpvalue(slot_mark));
        // A `finally` block's values replace the completion only on an abrupt
        // `break`/`continue` out of the finalizer (ECMA-262 §14.15.3).
        let outer_comp = self.f().completion;
        let fin_comp = match outer_comp {
            Some(outer) => {
                let slot = self.temp()?;
                self.emit(VOp::PushUndefined);
                self.save_local(slot);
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
        self.emit(VOp::GetLocal(kind));
        let done = self.emit(VOp::JumpIfFalse);
        self.emit(VOp::GetLocal(kind));
        self.emit(VOp::PushI32(1));
        self.emit(VOp::Binary(BinOp::StrictEq));
        let not_throw = self.emit(VOp::JumpIfFalse);
        self.emit(VOp::GetLocal(value));
        self.emit(VOp::Throw);
        self.patch(not_throw);
        for (index, exit) in exits.into_iter().enumerate() {
            self.emit(VOp::GetLocal(kind));
            self.emit(VOp::PushI32(3 + index as i32));
            self.emit(VOp::Binary(BinOp::StrictEq));
            let next = self.emit(VOp::JumpIfFalse);
            self.emit_exit(exit);
            self.patch(next);
        }
        self.emit(VOp::GetLocal(value));
        self.emit_exit(Exit::Return);
        self.patch(done);
        self.chain.free_temp(value);
        self.chain.free_temp(kind);
        Ok(())
    }
}
