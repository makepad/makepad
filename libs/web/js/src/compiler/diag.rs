//! Call-site names: the source form of a call's callee, kept beside the
//! bytecode so a "not a function" error can say what was called.

use super::*;
use crate::bytecode::CALLEE_IN_POOL;

/// The longest callee text kept; a longer one keeps its tail.
const MAX_CALLEE_CHARS: usize = 64;

/// Member chains deeper than this render their head as `(...)`.
const MAX_CALLEE_DEPTH: usize = 6;

impl Compiler<'_> {
    /// Names `callee` for the call instruction emitted next. A callee with
    /// no useful source form (a literal, a nested expression) gets no entry.
    pub(super) fn note_callee(&mut self, callee: ExprId) {
        if matches!(self.ast.expr(callee), Expr::Ident(_) | Expr::Member(..) | Expr::Index(..) | Expr::SuperMember(_) | Expr::OptionalChain { .. }) {
            let mut text = String::new();
            self.callee_text(callee, 0, &mut text);
            let span = self.ast.callee_spans.get(&(callee.0 as u64)).copied();
            self.push_callee_name(text, span);
        }
    }

    /// As `note_callee`, for a call inside an optional chain: `base`
    /// followed by the chain parts before the call.
    pub(super) fn note_chain_callee(&mut self, base: ExprId, parts: &[(bool, ChainPart)]) {
        let mut text = String::new();
        self.callee_text(base, 0, &mut text);
        self.chain_text(parts, &mut text);
        let span = self.ast.callee_spans.get(&Ast::chain_callee_key(base, parts.len())).copied();
        self.push_callee_name(text, span);
    }

    /// Records the callee name `text` of the next instruction: as its span
    /// of the source when the source spells it the same (no copy of the
    /// text), else in the function's name pool. No allocation per call site.
    fn push_callee_name(&mut self, text: String, span: Option<(u32, u32)>) {
        let count = text.chars().count();
        let text = if count > MAX_CALLEE_CHARS {
            let tail: String = text.chars().skip(count - MAX_CALLEE_CHARS).collect();
            format!("...{tail}")
        } else {
            text
        };
        let pc = self.f().ops.len() as u32;
        if let Some((start, end)) = span.filter(|_| self.f().has_source_span) {
            if let Some(i) = self.callee_source_of(start, end, &text) {
                if self.source_text_id(i).is_some() {
                    let f = self.f();
                    f.callee_source = Some(i as u8);
                    f.callees.push((pc, start, end));
                    return;
                }
            }
        }
        let f = self.f();
        // Many calls in a function share a callee: reuse its text.
        let shared = f.callees.iter().rev().take(8).copied().find(|&(_, start, end)| {
            end & CALLEE_IN_POOL != 0 && f.callee_pool.get(start as usize..(end & !CALLEE_IN_POOL) as usize) == Some(&*text)
        });
        let (start, end) = match shared {
            Some((_, start, end)) => (start, end),
            None => {
                let start = f.callee_pool.len() as u32;
                f.callee_pool.push_str(&text);
                (start, f.callee_pool.len() as u32 | CALLEE_IN_POOL)
            }
        };
        f.callees.push((pc, start, end));
    }

    /// The `Ast::sources` entry whose bytes `start..end` read `text`: the
    /// one this function's other source spans use, else the first that
    /// does (a `Function` constructor parses two).
    fn callee_source_of(&mut self, start: u32, end: u32, text: &str) -> Option<usize> {
        if end & CALLEE_IN_POOL != 0 || text.is_empty() {
            return None;
        }
        let reads = |src: &str| src.get(start as usize..end as usize) == Some(text);
        match self.f().callee_source {
            Some(i) => reads(self.ast.sources.get(i as usize)?).then_some(i as usize),
            None => self.ast.sources.iter().take(u8::MAX as usize).position(|src| reads(src)),
        }
    }

    fn chain_text(&self, parts: &[(bool, ChainPart)], out: &mut String) {
        for (optional, part) in parts {
            match part {
                ChainPart::Member(k) => {
                    out.push_str(if *optional { "?." } else { "." });
                    out.push_str(&self.atoms.to_rc(*k));
                }
                ChainPart::Index(k) => {
                    if *optional {
                        out.push_str("?.");
                    }
                    self.index_text(*k, out);
                }
                ChainPart::Call(_) => out.push_str(if *optional { "?.(...)" } else { "(...)" }),
            }
        }
    }

    fn index_text(&self, key: ExprId, out: &mut String) {
        match self.ast.expr(key) {
            Expr::PrivateKey(k) => {
                // `o.#x` parses as an index by its private key.
                out.push('.');
                out.push_str(&self.atoms.to_rc(*k));
            }
            Expr::Str(s) => {
                out.push_str("[\"");
                out.extend(s.chars().take(24));
                out.push_str("\"]");
            }
            Expr::Num(n) => {
                out.push('[');
                out.push_str(&crate::value::number_to_string(*n));
                out.push(']');
            }
            Expr::Ident(k) => {
                out.push('[');
                out.push_str(&self.atoms.to_rc(*k));
                out.push(']');
            }
            _ => out.push_str("[...]"),
        }
    }

    fn callee_text(&self, e: ExprId, depth: usize, out: &mut String) {
        if depth >= MAX_CALLEE_DEPTH {
            out.push_str("(...)");
            return;
        }
        match self.ast.expr(e) {
            Expr::Ident(name) => out.push_str(&self.atoms.to_rc(*name)),
            Expr::This => out.push_str("this"),
            Expr::Str(s) => {
                out.push('"');
                out.extend(s.chars().take(24));
                out.push('"');
            }
            Expr::Member(obj, k) => {
                self.callee_text(*obj, depth + 1, out);
                out.push('.');
                out.push_str(&self.atoms.to_rc(*k));
            }
            Expr::Index(obj, k) => {
                self.callee_text(*obj, depth + 1, out);
                self.index_text(*k, out);
            }
            Expr::SuperMember(k) => {
                out.push_str("super.");
                out.push_str(&self.atoms.to_rc(*k));
            }
            Expr::SuperIndex(k) => {
                out.push_str("super");
                self.index_text(*k, out);
            }
            Expr::Call(callee, _) => {
                self.callee_text(*callee, depth + 1, out);
                out.push_str("(...)");
            }
            Expr::OptionalChain { base, parts } => {
                self.callee_text(*base, depth + 1, out);
                self.chain_text(parts, out);
            }
            _ => out.push_str("(...)"),
        }
    }
}
