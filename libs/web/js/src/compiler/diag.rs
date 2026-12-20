//! Call-site names: the source form of a call's callee, kept beside the
//! bytecode so a "not a function" error can say what was called.

use super::*;
use crate::bytecode::CALLEE_IN_POOL;

/// The longest callee text kept; a longer one keeps its tail.
const MAX_CALLEE_CHARS: usize = 64;

/// Member chains deeper than this render their head as `(...)`.
const MAX_CALLEE_DEPTH: usize = 6;

impl Compiler<'_> {
    /// Names the callee of the next call instruction when it has a useful
    /// source form. Other calls retain the VM's value-only error.
    pub(super) fn note_callee(&mut self, callee: ExprId, span: Span) {
        if matches!(self.ast.expr(callee), Expr::Ident(_) | Expr::Member(..) | Expr::Index(..) | Expr::SuperMember(_) | Expr::OptionalChain { .. }) {
            self.note_chain_callee(callee, &[], span);
        }
    }

    /// The span ends before the call, including any earlier chain parts.
    pub(super) fn note_chain_callee(&mut self, base: ExprId, parts: &[(bool, ChainPart)], span: Span) {
        let names = CalleeText { ast: self.ast, atoms: self.atoms };
        let f = self.f();
        if f.has_callee_source {
            f.em.pending_callee = Some((span.start, span.end));
            return;
        }

        // The source is unavailable or cannot be read back faithfully.
        // Render into one buffer and reuse recently repeated names.
        let start = f.callee_pool.len();
        names.render(base, parts, &mut f.callee_pool);
        let text = &f.callee_pool[start..];
        let shared = f.em.callees.iter().rev().take(8).copied().find(|&(_, a, b)| {
            f.callee_pool.get(a as usize..(b & !CALLEE_IN_POOL) as usize) == Some(text)
        });
        if let Some((_, a, b)) = shared {
            f.callee_pool.truncate(start);
            f.em.pending_callee = Some((a, b));
        } else {
            f.em.pending_callee = Some((start as u32, f.callee_pool.len() as u32 | CALLEE_IN_POOL));
        }
    }
}

impl FunctionBytecode {
    /// Render a source-backed name only when the call actually failed.
    /// A diagnostic never adds atoms to the running program.
    pub(crate) fn callee_name(&self, pc: usize, heap: &GcHeap) -> Option<String> {
        let src = self.callee_at(pc, heap)?;
        if self.callee_src().is_none() {
            return Some(src.to_string());
        }
        let mut atoms = AtomTable::new();
        let (ast, id) = crate::parser::parse_callee(src, &mut atoms, self).ok()?;
        // A call inside a chain renders its base at depth zero. A grouped
        // chain is itself the callee of an ordinary call.
        let (base, parts) = match ast.expr(id) {
            Expr::OptionalChain { base, parts } if !ast.parenthesized.contains(id) => (*base, parts.as_slice()),
            _ => (id, &[][..]),
        };
        let mut text = String::new();
        CalleeText { ast: &ast, atoms: &atoms }.render(base, parts, &mut text);
        Some(text)
    }
}

struct CalleeText<'a> {
    ast: &'a Ast,
    atoms: &'a AtomTable,
}

impl CalleeText<'_> {
    fn render(&self, base: ExprId, parts: &[(bool, ChainPart)], out: &mut String) {
        let start = out.len();
        self.callee_text(base, 0, out);
        self.chain_text(parts, out);
        if let Some((cut, _)) = out[start..].char_indices().rev().nth(MAX_CALLEE_CHARS - 1) {
            if cut > 0 {
                out.replace_range(start..start + cut, "...");
            }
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
                ChainPart::Call(..) => out.push_str(if *optional { "?.(...)" } else { "(...)" }),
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
            Expr::Call(callee, ..) => {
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
