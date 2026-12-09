//! Parsing one function again for its deferred compile (`lazy.rs`).
//!
//! The parser resumes in the source the function was first read from, at
//! the token its first parse resumed at, with the context that parse had
//! there: the AST it builds is the function's first AST, byte offsets and
//! lines included. Only the function's own subtree is read: the lexer ends
//! at the function's last byte.

use super::*;
use crate::bytecode::FunctionBytecode;
use crate::lazy::{LazyBody, LP_MODULE, LP_NO_IN, LP_OWN_NAME, LP_STRICT, LP_SUPER_PROP};
use crate::regexp::CompiledRegExp;
use std::sync::atomic::{AtomicBool, Ordering};

/// A deferred parse's own state (`Parser::reparse`).
pub(super) struct Reparse<'a> {
    /// The `funcs` depth of the functions nested in the one parsed again.
    /// The deferred compile replays them (`replay_kid`) and never reads
    /// their AST.
    kid_depth: usize,
    /// What a regular expression literal in one of them holds instead of
    /// its program: the first parse compiled and checked it already.
    kid_regex: Option<Rc<CompiledRegExp>>,
    /// The host's abort flag (`Vm::wait_cancel`), read once per function.
    cancel: Option<&'a AtomicBool>,
}

impl Parser<'_> {
    /// The value of a regular expression literal nested in a function of
    /// the one a deferred parse reads (`None`: compile the literal).
    pub(super) fn kid_regex(&mut self) -> Option<Rc<CompiledRegExp>> {
        let depth = self.funcs.len();
        let r = self.reparse.as_mut().filter(|r| depth >= r.kid_depth)?;
        let empty = || crate::regexp::compile_js(crate::wtf16::JsStr::Utf8(""), "").expect("the empty pattern compiles");
        Some(r.kid_regex.get_or_insert_with(empty).clone())
    }

    /// The host stopped the deferred parse.
    pub(super) fn cancelled(&self) -> bool {
        self.reparse.as_ref().and_then(|r| r.cancel).is_some_and(|c| c.load(Ordering::Relaxed))
    }
}

/// Parses the function of `stub` again from `text`, its source, where the
/// stub's span starts at byte `start`. It stops early once `cancel` is set.
pub(crate) fn parse_lazy(
    text: &Rc<str>,
    start: u32,
    stub: &FunctionBytecode,
    body: &LazyBody,
    atoms: &mut AtomTable,
    cancel: Option<&AtomicBool>,
) -> PResult<(Ast, FuncNodeId)> {
    let info = body.parse;
    let has = |bit: u8| info.flags & bit != 0;
    let in_module = has(LP_MODULE);
    let end = stub.source().map_or(0, |s| s.end);
    // Offsets stay those of the whole text; what follows the function is
    // not read (`f = () => {} || g` ends at `}`).
    let bounded = text.get(..end as usize).unwrap_or(&text[..]);
    let mut lx = Lexer::new_with_surrogates(bounded, &[], false, !in_module);
    lx.seek(info.resume_at as usize, info.resume_line);
    let mut p = Parser::from_lexer(lx, atoms, text.clone())?;
    p.in_module = in_module;
    p.no_in = has(LP_NO_IN);
    // The enclosing function's context, as far as the function's own parse
    // reads it; `return` needs a function context below the function's own.
    p.funcs.push(FnCtx { strict: has(LP_STRICT), super_prop: has(LP_SUPER_PROP), ..FnCtx::default() });
    // The function's own context is one deeper, its children's two.
    p.reparse = Some(Reparse { kid_depth: p.funcs.len() + 2, kid_regex: None, cancel });
    let id = if stub.kind == FuncKind::Arrow {
        let e = p.assign()?;
        match p.ast.expr(e) {
            Expr::Function(f) => *f,
            _ => return p.err("Deferred arrow function did not parse as one"),
        }
    } else {
        let name = has(LP_OWN_NAME).then_some(stub.name);
        p.function_flags(name, stub.kind, false, stub.is_async(), stub.is_generator(), info.line, start as usize)?
    };
    match p.ast.func_source(id) {
        Some(FnSource::Span { start: s, end: e, .. }) if s == start && e == end && p.ast.func(id).kind == stub.kind => {}
        _ => return p.err("Deferred function source span mismatch"),
    }
    Ok((p.ast, id))
}
