//! Skimming and first-call parsing share the normal grammar. The only
//! shortcut is over an already validated child at its recorded boundary.

use super::*;
use crate::bytecode::{FunctionBytecode, FN_ASYNC, FN_GENERATOR, FN_STRICT, FN_USES_ARGUMENTS};
use crate::lazy::{LazyBody, PreFunc, LP_HIDDEN_SOURCE, LP_MODULE, LP_NO_IN, LP_OWN_NAME, LP_STRICT, LP_SUPER_PROP};
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) struct Reparse<'a> {
    kids: &'a [Rc<PreFunc>],
    cancel: Option<&'a AtomicBool>,
}

impl Parser<'_> {
    pub(super) fn cancelled(&self) -> bool {
        self.reparse.as_ref().and_then(|r| r.cancel).is_some_and(|c| c.load(Ordering::Relaxed))
    }

    fn truncate(&mut self, mark: AstMark) {
        self.rest_comma.truncate(mark.exprs);
        if self.escaped_ident.is_some_and(|id| id.0 as usize >= mark.exprs) {
            self.escaped_ident = None;
        }
        self.ast.truncate(mark);
    }

    fn seek(&mut self, pos: u32, line: u32) -> PResult<()> {
        self.lx.seek(pos as usize, line);
        self.peeked = None;
        self.prev_end = pos as usize;
        self.prev_line = line;
        self.pife = false;
        self.tok = self.lx.next_token(self.atoms)?;
        Ok(())
    }

    pub(super) fn rewind(&mut self, mark: AstMark, pos: u32, line: u32) -> PResult<()> {
        self.truncate(mark);
        self.seek(pos, line)
    }

    pub(super) fn skim(
        &mut self,
        id: FuncNodeId,
        head: FunctionStart,
        lexical: u8,
        arrow_uses_arguments: bool,
        arrow_captures_receiver: bool,
    ) -> FuncNodeId {
        self.ast.peak_nodes = self.ast.peak_nodes();
        let mut node = self.ast.funcs.pop().unwrap();
        debug_assert_eq!(id.0 as usize, self.ast.funcs.len());
        let (params, _, _) = node.parsed();
        let param_count = params.len() as u16;
        let formal_length = params.iter().take_while(|p| !matches!(p, Pattern::Default(..) | Pattern::Rest(_))).count() as u16;
        let has_rest = matches!(params.last(), Some(Pattern::Rest(_)));
        let flags = node.bytecode_flags(has_rest);
        let FuncCode::Parsed { free, .. } = node.code else { unreachable!() };
        let mut kids = Vec::new();
        for child in &self.ast.funcs[head.mark.funcs..] {
            let FuncCode::Skipped(pre) = &child.code else { continue };
            if child.class_initializer || matches!(child.kind, FuncKind::ClassConstructor | FuncKind::DerivedConstructor) {
                // Class setup compiles with its class. Only its nested functions
                // can be skipped when that class is read again.
                kids.extend_from_slice(&pre.kids);
            } else {
                kids.push(pre.clone());
            }
        }
        let mut parse = head.parse;
        parse.flags |= u8::from(self.in_module) * LP_MODULE;
        parse.flags |= u8::from(self.ast.hidden_source) * LP_HIDDEN_SOURCE;
        node.code = FuncCode::Skipped(Rc::new(PreFunc {
            parse, start: head.start as u32, end: self.prev_end as u32, end_line: self.prev_line,
            name: node.name, kind: node.kind, param_count, formal_length, has_rest, flags, ctx: lexical,
            arrow_uses_arguments, arrow_captures_receiver, free, kids: kids.into_boxed_slice(),
        }));
        self.truncate(head.mark);
        self.ast.add_func(node)
    }

    /// The key of a method was parsed by its parent. The parameter list,
    /// including any functions in its defaults, belongs to the method.
    pub(super) fn seek_child(&mut self, kind: FuncKind) -> PResult<Option<FuncNodeId>> {
        let Some(r) = &mut self.reparse else { return Ok(None) };
        let Some((pre, rest)) = r.kids.split_first() else { return Ok(None) };
        if pre.parse.resume_at as usize != self.tok.start || kind != pre.kind {
            return Ok(None);
        }
        let pre = pre.clone();
        r.kids = rest;
        if self.cancelled() {
            return self.err("Deferred parse cancelled");
        }
        self.seek(pre.end, pre.end_line)?;
        self.ctx().uses.arguments += u32::from(pre.arrow_uses_arguments);
        self.ctx().uses.captures_receiver |= pre.arrow_captures_receiver;
        let has = |flag| pre.flags & flag != 0;
        let id = self.ast.add_func(FuncNode {
            class_initializer: false,
            is_async: has(FN_ASYNC),
            is_generator: has(FN_GENERATOR),
            name: pre.name,
            kind,
            strict: has(FN_STRICT),
            uses_arguments: has(FN_USES_ARGUMENTS) && kind != FuncKind::Arrow,
            forwards_arguments: false,
            param_has_direct_eval: false,
            body_has_direct_eval: false,
            captures_receiver: false,
            implicit_super: false,
            line: pre.parse.line,
            source: Some(FnSource::Span { source: self.source_index, start: pre.start, end: pre.end }),
            code: FuncCode::Skipped(pre),
        });
        Ok(Some(id))
    }
}

/// Parse the stub's own source in its original lexical context, bounded
/// before any following tokens (including operators after a block arrow).
pub(crate) fn parse_lazy(
    text: &Rc<str>,
    start: u32,
    stub: &FunctionBytecode,
    body: &LazyBody,
    atoms: &mut AtomTable,
    cancel: Option<&AtomicBool>,
) -> PResult<(Ast, FuncNodeId)> {
    let pre = &body.pre;
    let info = pre.parse;
    let has = |bit: u8| info.flags & bit != 0;
    let in_module = has(LP_MODULE);
    let bounded = &text[..pre.end as usize];
    let mut lx = Lexer::new_with_surrogates(bounded, &[], false, !in_module);
    lx.seek(info.resume_at as usize, info.resume_line);
    let mut p = Parser::from_lexer(lx, atoms, text.clone())?;
    p.in_module = in_module;
    p.ast.hidden_source = has(LP_HIDDEN_SOURCE);
    p.no_in = has(LP_NO_IN);
    p.funcs.push(FnCtx {
        strict: has(LP_STRICT), super_prop: has(LP_SUPER_PROP), lexical: pre.ctx,
        ..FnCtx::default()
    });
    p.reparse = Some(Reparse { kids: &pre.kids, cancel });
    let id = if stub.kind == FuncKind::Arrow {
        let e = p.assign()?;
        match p.ast.expr(e) {
            Expr::Function(f) => *f,
            _ => return p.err("Deferred arrow function did not parse as one"),
        }
    } else {
        let form = if pre.ctx & LC_SELF_BINDING != 0 { Form::Expression { pife: false } } else { Form::Declaration };
        p.function_flags(has(LP_OWN_NAME).then_some(stub.name), stub.kind, form, stub.is_async(), stub.is_generator(), info.line, start as usize)?
    };
    if p.reparse.as_ref().is_some_and(|r| !r.kids.is_empty()) {
        return p.err("Deferred parse missed a child function");
    }
    match &p.ast.func(id).source {
        Some(FnSource::Span { start: s, end, .. }) if *s == start && *end == pre.end && p.ast.func(id).kind == stub.kind => {}
        _ => return p.err("Deferred function source span mismatch"),
    }
    Ok((p.ast, id))
}
