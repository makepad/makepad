//! `using` and `await using`: a statement list that declares one runs inside
//! a `finally` region whose finalizer disposes the list's resources, last
//! declared first.
//!
//! The resources live in an internal array held in a frame local, so they
//! are rooted and survive a generator's or async function's suspension.
//!
//! ```text
//!     UsingInit(list)
//!     try     { <init>; UsingAdd(list); bind ... the rest of the list }
//!     finally {
//!      L: PushCatch(H); DisposeNext(list) -> value, tag
//!         tag 0: leave;  tag 2: Await;  Pop; PopTry; Jump L
//!      H: DisposeMerge(kind, value); Jump L
//!     }
//! ```
//!
//! A throw while disposing lands in `H`, which folds it into the region's
//! pending completion: a pending throw becomes the `suppressed` of a
//! `SuppressedError`, anything else is replaced by the throw.

use super::*;

impl Compiler<'_> {
    /// Compiles a statement list in the current scope. A list without a
    /// `using` declaration emits its statements and nothing else.
    pub(super) fn stmt_list(&mut self, stmts: &[StmtId]) -> CResult<()> {
        let ast = self.ast;
        let declares = |&s: &StmtId| matches!(ast.stmt(s), Stmt::VarDecl(kind, _) if kind.using().is_some());
        if !stmts.iter().any(declares) {
            return stmts.iter().try_for_each(|&s| self.stmt(s));
        }
        self.using_region(|c| stmts.iter().try_for_each(|&s| c.stmt(s)))
    }

    /// Runs `body` with a fresh resource list; every way out of it disposes
    /// the resources `body` added.
    pub(super) fn using_region(&mut self, body: impl FnOnce(&mut Self) -> CResult<()>) -> CResult<()> {
        let list = self.temp()?;
        self.emit(Op::UsingInit(list));
        let at = self.finally_enter()?;
        let slot_mark = self.chain.next_slot();
        self.f().using.push(list);
        let compiled = body(self);
        self.f().using.pop();
        compiled?;
        self.finally_leave(at, slot_mark, |c, kind, value| {
            c.dispose_loop(list, kind, value);
            Ok(())
        })?;
        self.chain.free_temp(list);
        Ok(())
    }

    /// After the initializer of a `using` declaration: records the value on
    /// top of the stack, which stays there for the binding.
    pub(super) fn using_add(&mut self, kind: VarKind) -> CResult<()> {
        let Some(is_async) = kind.using() else { return Ok(()) };
        let Some(&list) = self.f().using.last() else {
            return self.err("A using declaration is not allowed here");
        };
        self.emit(Op::UsingAdd(list, is_async));
        Ok(())
    }

    /// `for (using x = e; test; update) body`: the head's resources live for
    /// the whole loop, as in `{ using x = e; for (; test; update) body }`.
    pub(super) fn for_using(
        &mut self,
        labels: Vec<Atom>,
        decl: StmtId,
        test: Option<ExprId>,
        update: Option<ExprId>,
        body: StmtId,
    ) -> CResult<()> {
        self.push_scope();
        self.hoist(std::slice::from_ref(&decl))?;
        self.using_region(|c| {
            c.stmt(decl)?;
            c.for_loop(labels, &None, test, update, body)
        })?;
        self.pop_scope();
        Ok(())
    }

    /// The finalizer of a `using` region. `kind` and `value` are the slots of
    /// the region's pending completion.
    fn dispose_loop(&mut self, list: u16, kind: u16, value: u16) {
        let can_await = self.f().is_async;
        let start = self.here();
        self.emit(Op::CheckFuel);
        let handler = self.emit(Op::PushCatch(0));
        self.emit(Op::DisposeNext(list));
        self.emit(Op::Dup);
        let finished = self.emit(Op::JumpIfFalse(0));
        if can_await {
            self.emit(Op::PushI32(2));
            self.emit(Op::StrictEq);
            let no_await = self.emit(Op::JumpIfFalse(0));
            self.emit(Op::Await);
            self.patch(no_await);
        } else {
            self.emit(Op::Pop);
        }
        self.emit(Op::Pop);
        self.emit(Op::PopTry);
        self.emit(Op::Jump(start));
        self.patch(handler);
        self.emit(Op::DisposeMerge(kind, value));
        self.emit(Op::Jump(start));
        self.patch(finished);
        self.emit(Op::Pop);
        self.emit(Op::Pop);
        self.emit(Op::PopTry);
    }
}
