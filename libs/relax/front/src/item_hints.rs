//! relax-api's hint attributes on items ([`RelaxHints`]). The parser resolves an attribute as any
//! attribute macro, under whatever alias or renamed import; for one of relax-api's hints it runs
//! nothing and rewrites the attribute, on the item, to `#[__relax_hint(..)]`, the arguments in the
//! one spelling [`RelaxHints`] prints. So the hints are part of the item's syntax tree: stored
//! and restored with its file, and read later ([`of_fn`]) with no name to resolve. An item
//! without hints costs nothing.

use crate::ast::Attr;
use crate::hints::{parse_relax_hint_attr, RelaxHints};
use crate::lexer::T;
use crate::parser::lazy_bodies::TokSeq;
use crate::parser::{PErr, PResult, Parser};
use crate::program::{DefId, DefKind, Program};

/// The attribute name the parser rewrites a hint to. No written code may use it.
pub(crate) const MARKER: &str = "__relax_hint";

/// The hints a module or an impl block passes to the fns inside it. The others, and every
/// parameter index, are about the one item they are written on.
fn inherited(hints: RelaxHints) -> RelaxHints {
    [RelaxHints::SIMD_FAST, RelaxHints::DEVIRT, RelaxHints::NO_ALIAS, RelaxHints::ESCAPE_FREE]
        .into_iter()
        .filter(|&flag| hints.contains(flag))
        .fold(RelaxHints::NONE, RelaxHints::union)
}

/// The hints of relax-api-macro's attribute `name`, whose path ends at token `i` of the attribute
/// `..hi`: none, or one delimited group of arguments. None when the attribute is no hint or does
/// not take these arguments: the macro runs then, and says so.
pub(crate) fn read_attr(name: &str, text: &dyn Fn(usize) -> String, toks: &(impl TokSeq + ?Sized), i: usize, hi: usize) -> Option<RelaxHints> {
    let args = if i == hi {
        String::new()
    } else if hi >= i + 2 && matches!(toks.at(i).kind, T::OpenParen | T::OpenBracket | T::OpenBrace) {
        (i + 1..hi - 1).map(text).collect::<Vec<_>>().join(" ")
    } else {
        return None;
    };
    parse_relax_hint_attr(&[name], &args).ok()
}

/// Rewrites the hint attributes `hints` (attribute index, what it asks) of an item that stays as
/// written.
pub(crate) fn mark(p: &mut Parser, attrs: &mut [Attr], hints: &[(usize, RelaxHints)]) -> PResult<()> {
    for &(k, hint) in hints {
        let call = p.toks.at(attrs[k].toks.lo as usize).lo;
        let text = format!("{MARKER}({hint})");
        let mut toks = Vec::new();
        crate::lexer::lex(text.as_bytes(), 2021, &mut toks).map_err(|_| PErr { pos: call, msg: format!("cannot lex `{text}`") })?;
        // (the lexer ends its tokens with Eof, which expand_toks adds itself)
        toks.retain(|t| t.kind != T::Eof);
        let lo = p.expand_toks(&text, &toks, call);
        attrs[k].toks.lo = lo as u32;
        attrs[k].toks.hi = (lo + toks.len()) as u32;
    }
    Ok(())
}

/// The hints written on definition `d`'s own item.
pub fn of_item(prog: &Program, d: DefId) -> RelaxHints {
    let def = prog.def(d);
    let Some(file) = prog.files.get(def.file as usize) else { return RelaxHints::NONE };
    // A crate root or a synthesized module has no declaration. Its placeholder item id can
    // name another item's attributes, or no item at all in an initially empty stream.
    if def.item.0 == u32::MAX || (def.kind == DefKind::Mod && prog.item_defs.get(&(def.file, def.item.0)) != Some(&d)) {
        return RelaxHints::NONE;
    }
    let mut hints = RelaxHints::NONE;
    for a in file.ast.list(file.ast.item(def.item).attrs) {
        let (lo, hi) = (a.toks.lo, a.toks.hi);
        if hi < lo + 3 || file.tok_text(lo) != MARKER {
            continue;
        }
        let args = (lo + 2..hi - 1).map(|i| file.tok_text(i)).collect::<Vec<_>>().join(" ");
        if let Ok(own) = parse_relax_hint_attr(&["relax_hint"], &args) {
            hints = hints.union(own);
        }
    }
    hints
}

/// The hints fn `d` is compiled under: its own, and those it inherits from every impl block and
/// module around it.
pub fn of_fn(prog: &Program, d: DefId) -> RelaxHints {
    let mut hints = of_item(prog, d);
    let mut at = prog.def(d).parent;
    while (at.0 as usize) < prog.defs.len() {
        let def = prog.def(at);
        if matches!(def.kind, DefKind::Impl | DefKind::Mod) {
            hints = hints.union(inherited(of_item(prog, at)));
        }
        if def.parent == at {
            break;
        }
        at = def.parent;
    }
    hints
}
