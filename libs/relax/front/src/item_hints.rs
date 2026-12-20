//! relax-api's hints and effect contracts on items. The parser resolves an attribute as any
//! attribute macro, under whatever alias or renamed import; for one of relax-api's hints it runs
//! nothing and rewrites the attribute, on the item, to `#[__relax_hint(..)]`, the arguments in the
//! one spelling [`RelaxHints`] prints. So the hints are part of the item's syntax tree: stored
//! and restored with its file, and read later ([`of_fn`]) with no name to resolve.
//! Effects similarly use `#[__relax_effect(..)]` and [`effect_contract`], value contracts
//! (`requires`, `ensures`) `#[__relax_contract(..)]` and [`fn_contracts`]. Both are written
//! `relax::..` (relax-attr's macros, or the `relax` tool under `cfg_attr(relax, ..)`); the
//! effects also `makepad::..` and `relax_api::effect::..`.

use crate::ast::Attr;
use crate::contracts::{is_contract_attr, parse_contract, Contract};
use crate::effects::{is_effect_attr, parse_effect_attr, EffectBits, EffectContract};
use crate::hints::{parse_relax_hint_attr, RelaxHints};
use crate::lexer::T;
use crate::parser::lazy_bodies::TokSeq;
use crate::parser::{ParsedFile, PErr, PResult, Parser};
use crate::program::{DefId, DefKind, Program};

/// The attribute name the parser rewrites a hint to. No written code may use it.
pub(crate) const MARKER: &str = "__relax_hint";
pub(crate) const EFFECT_MARKER: &str = "__relax_effect";
pub(crate) const CONTRACT_MARKER: &str = "__relax_contract";

/// A relax-attr macro Relax reads instead of running: an effect directive or a value contract.
pub(crate) fn is_relax_contract(name: &str) -> bool {
    is_effect_attr(name) || is_contract_attr(name)
}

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
    // An effect macro has no optimization hints to print here. Keep its index so mark()
    // can validate the original tokens, including raw string literals and renamed imports.
    // The existing pure hint remains separate from effect::pure (effect_pure).
    if name == "effect_pure" || name != "pure" && is_effect_attr(name) {
        return Some(RelaxHints::NONE);
    }
    let args = if i == hi {
        String::new()
    } else if hi >= i + 2 && matches!(toks.at(i).kind, T::OpenParen | T::OpenBracket | T::OpenBrace) {
        (i + 1..hi - 1).map(text).collect::<Vec<_>>().join(" ")
    } else {
        return None;
    };
    parse_relax_hint_attr(&[name], &args).ok()
}

/// Resolve the original exported name of an effect macro imported under an alias.
fn effect_alias(p: &Parser, lo: usize, end: usize) -> Option<String> {
    let scope = p.macros.as_ref()?;
    let module = p.cur_module();
    let mut path = Vec::new();
    for i in lo..end {
        let t = p.toks.at(i);
        if t.kind == T::PathSep {
            if i == lo { path.push(String::new()); }
        } else {
            path.push(std::str::from_utf8(p.tok_text(t)).ok()?.trim_start_matches("r#").to_string());
        }
    }
    if let [name] = path.as_slice() {
        for uses in crate::builtins::scoped_imports(p, lo)? {
            if let Some(entry) = scope.proc_macro_import(&p.krate, &module, &uses, name, crate::macro_reg::Kind::Attr) {
                return Some(entry?.fname);
            }
        }
    }
    Some(scope.attr_path(&p.krate, &module, &path, &mut Default::default())?.fname)
}

/// Read a resolved macro or a standalone `relax::` / `makepad::` directive, retaining its spelling
/// inside the marker so a front image needs neither macro resolution nor source scans.
fn effect_marker(p: &Parser, a: Attr, resolved: bool) -> PResult<Option<(String, Option<u8>)>> {
    let (lo, hi) = (a.toks.lo as usize, a.toks.hi as usize);
    if lo >= hi { return Ok(None); }
    let word = |i| std::str::from_utf8(p.tok_text(p.toks.at(i))).unwrap_or("");
    let head = lo + usize::from(p.toks.kind_at(lo) == T::PathSep);
    let explicit = if head + 2 < hi && p.toks.kind_at(head + 1) == T::PathSep {
        match word(head) {
            "makepad" => Some(head + 2),
            // (`relax::relax(O3)` is the tier attribute: relax_level reads it)
            "relax" if word(head + 2) == "relax" => return Ok(None),
            "relax" => Some(head + 2),
            "relax_api" if head + 4 < hi && word(head + 2) == "effect" && p.toks.kind_at(head + 3) == T::PathSep => Some(head + 4),
            _ => None,
        }
    } else { None };
    let relax_ns = explicit.is_some() && word(head) == "relax";
    let error = |msg| PErr { pos: p.toks.lo_at(lo), msg };
    let mut i = head;
    let alias;
    let name = if let Some(at) = explicit {
        i = at + 1;
        word(at)
    } else if resolved {
        while i < hi && matches!(p.toks.kind_at(i), T::Ident | T::RawIdent | T::PathSep | T::KwCrate | T::KwSelfValue | T::KwSuper) {
            i += 1;
        }
        alias = effect_alias(p, lo, i);
        match alias.as_deref().unwrap_or_else(|| word(i - 1)) {
            "effect_pure" => "pure",
            name => name,
        }
    } else { return Ok(None) };
    let args: Vec<_> = if i == hi {
        Vec::new()
    } else if i + 2 <= hi && matches!(p.toks.kind_at(i), T::OpenParen | T::OpenBrace | T::OpenBracket) {
        (i + 1..hi - 1).map(word).collect()
    } else {
        return Err(error(format!("invalid arguments to {} `{name}`", if is_contract_attr(name) { "contract" } else { "effect directive" })));
    };
    // (a contract is `relax::`'s or relax-attr's alone: `makepad::` names effects only)
    if is_contract_attr(name) && (relax_ns || explicit.is_none()) {
        parse_contract(name, &args).map_err(|e| error(format!("E9005: invalid `{name}`: {e}")))?;
        return Ok(Some((format!("{CONTRACT_MARKER}({name}({}))", args.join(" ")), None)));
    }
    let effect = parse_effect_attr(name, &args).map_err(|e| error(if relax_ns { format!("{e} (relax:: holds the effect directives, `requires` and `ensures`)") } else { e }))?;
    Ok(Some((format!("{EFFECT_MARKER}({name}({}))", args.join(" ")), effect.lock_rank)))
}

/// Rewrites the attributes of an item that stays as written, once all other macros have run.
pub(crate) fn mark(p: &mut Parser, attrs: &mut [Attr], hints: &[(usize, RelaxHints)]) -> PResult<()> {
    let mut hints = hints.iter().copied().peekable();
    let mut rank = None;
    for (k, a) in attrs.iter_mut().enumerate() {
        let hint = hints.next_if(|&(i, _)| i == k).map(|(_, h)| h);
        let text = if let Some(hint) = hint.filter(|h| !h.is_empty()) {
            format!("{MARKER}({hint})")
        } else {
            let Some((text, acquired)) = effect_marker(p, *a, hint.is_some())? else { continue };
            if let Some(n) = acquired {
                if rank.replace(n).is_some() {
                    return Err(PErr { pos: p.toks.lo_at(a.toks.lo as usize), msg: "duplicate lock_rank on one item".into() });
                }
            }
            text
        };
        let call = p.toks.lo_at(a.toks.lo as usize);
        let mut toks = Vec::new();
        crate::lexer::lex(text.as_bytes(), 2021, &mut toks).map_err(|_| PErr { pos: call, msg: format!("cannot lex `{text}`") })?;
        // (the lexer ends its tokens with Eof, which expand_toks adds itself)
        toks.retain(|t| t.kind != T::Eof);
        let lo = p.expand_toks(&text, &toks, call);
        a.toks.lo = lo as u32;
        a.toks.hi = (lo + toks.len()) as u32;
    }
    Ok(())
}

/// FilePrep interns identifiers from expansions too. A removed directive may
/// leave a symbol in a live program, so only a miss skips verification.
pub fn has_effects(prog: &Program) -> bool {
    prog.syms.get(EFFECT_MARKER).is_some()
}

/// Whether any item may carry a value contract: one symbol probe, so a program without one pays
/// nothing for the contract checks.
pub fn has_contracts(prog: &Program) -> bool {
    prog.syms.get(CONTRACT_MARKER).is_some()
}

fn attributes(prog: &Program, d: DefId) -> Option<(&ParsedFile, &[Attr])> {
    let def = prog.def(d);
    let file = prog.files.get(def.file as usize)?;
    // A crate root or a synthesized module has no declaration. Its placeholder item id can
    // name another item's attributes, or no item at all in an initially empty stream.
    if !file.ast.has_item(def.item) || (def.kind == DefKind::Mod && prog.item_defs.get(&(def.file, def.item.0)) != Some(&d)) {
        return None;
    }
    Some((file, file.ast.list(file.ast.item(def.item).attrs)))
}

fn visit_effects(prog: &Program, d: DefId, mut visit: impl FnMut(&ParsedFile, u32, EffectContract)) {
    if matches!(prog.def(d).kind, DefKind::Closure | DefKind::AnonConst | DefKind::OpaqueTy
        | DefKind::Field | DefKind::Variant | DefKind::Prim(_)) { return; }
    let Some((file, attrs)) = attributes(prog, d) else { return };
    for a in attrs {
        let (lo, hi) = (a.toks.lo, a.toks.hi);
        if hi < lo + 6 || lo < file.authored_n || file.tok_text(lo) != EFFECT_MARKER { continue; }
        let args: Vec<_> = (lo + 4..hi - 2).map(|i| file.tok_text(i)).collect();
        if let Ok(own) = parse_effect_attr(file.tok_text(lo + 2), &args) {
            visit(file, lo, own);
        }
    }
}

/// The value contracts written on fn `d`'s own item, in declaration order, each with the position
/// of its attribute in the file (for its diagnostics). The parser rejected malformed ones.
pub fn fn_contracts(prog: &Program, d: DefId) -> Vec<(u32, Contract)> {
    if !matches!(prog.def(d).kind, DefKind::Fn | DefKind::AssocFn) { return Vec::new(); }
    let Some((file, attrs)) = attributes(prog, d) else { return Vec::new() };
    let mut out = Vec::new();
    for a in attrs {
        let (lo, hi) = (a.toks.lo, a.toks.hi);
        if hi < lo + 6 || lo < file.authored_n || file.tok_text(lo) != CONTRACT_MARKER { continue; }
        let args: Vec<_> = (lo + 4..hi - 2).map(|i| file.tok_text(i)).collect();
        if let Ok(c) = parse_contract(file.tok_text(lo + 2), &args) {
            out.push((file.diagnostic_pos(file.tok(lo).lo), c));
        }
    }
    out
}

/// Only this declaration's directives, excluding any enclosing declarations.
pub fn effect_item(prog: &Program, d: DefId) -> EffectContract {
    let mut contract = EffectContract::default();
    visit_effects(prog, d, |_, _, own| contract.add(own));
    contract
}

/// Audited exceptions and the byte positions of their original attributes in the file.
pub fn allow_sites(prog: &Program, d: DefId) -> Vec<(u32, EffectBits, Box<str>)> {
    let mut sites = Vec::new();
    visit_effects(prog, d, |file, lo, own| {
        for (bits, reason) in own.allow_reasons.into_vec() {
            sites.push((file.diagnostic_pos(file.tok(lo).lo), bits, reason));
        }
    });
    sites
}

/// Contract of a function, including enclosing modules and impl blocks.
pub fn effect_contract(prog: &Program, d: DefId) -> EffectContract {
    let mut contract = effect_item(prog, d);
    let mut at = prog.def(d).parent;
    while (at.0 as usize) < prog.defs.len() {
        let def = prog.def(at);
        if matches!(def.kind, DefKind::Impl | DefKind::Mod) {
            contract.inherit(&effect_item(prog, at));
        }
        if def.parent == at { break; }
        at = def.parent;
    }
    contract
}

/// The optimizer's pure hint is item-local. Checked purity is inherited.
fn hints_on(prog: &Program, d: DefId, outer: bool) -> RelaxHints {
    let Some((file, attrs)) = attributes(prog, d) else { return RelaxHints::NONE };
    let mut hints = RelaxHints::NONE;
    for a in attrs {
        let (lo, hi) = (a.toks.lo, a.toks.hi);
        if hi < lo + 3 { continue; }
        match file.tok_text(lo) {
            EFFECT_MARKER if hi >= lo + 6 && lo >= file.authored_n && file.tok_text(lo + 2) == "pure" => {
                hints = hints.union(RelaxHints::PURE);
            }
            MARKER => {
                let args = (lo + 2..hi - 1).map(|i| file.tok_text(i)).collect::<Vec<_>>().join(" ");
                if let Ok(own) = parse_relax_hint_attr(&["relax_hint"], &args) {
                    hints = hints.union(if outer { inherited(own) } else { own });
                }
            }
            _ => {}
        }
    }
    hints
}

/// The hints written on definition `d`'s own item.
pub fn of_item(prog: &Program, d: DefId) -> RelaxHints {
    hints_on(prog, d, false)
}

/// The hints fn `d` is compiled under: its own, and those it inherits from every impl block and
/// module around it.
pub fn of_fn(prog: &Program, d: DefId) -> RelaxHints {
    let mut hints = of_item(prog, d);
    let mut at = prog.def(d).parent;
    while (at.0 as usize) < prog.defs.len() {
        let def = prog.def(at);
        if matches!(def.kind, DefKind::Impl | DefKind::Mod) {
            hints = hints.union(hints_on(prog, at, true));
        }
        if def.parent == at {
            break;
        }
        at = def.parent;
    }
    hints
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{ItemId, ItemKind};
    use crate::program::{Def, NO_DEF};
    use std::sync::Arc;

    fn parse(source: &str) -> Result<ParsedFile, String> {
        let session = Arc::new(crate::Session::default());
        let mut cfg = crate::cfg::CfgSet::host(&session, &[]);
        cfg.set.push("relax".into());
        let ctx = crate::builtins::FileCtx::new("effects", "effects.rs", "effects", &cfg);
        let scope = crate::macros::MacroScope::new(Arc::default());
        crate::parser::parse_owned_ctx(&session, source.as_bytes().to_vec(), None, 2021, Some(scope), "effects",
            Some(std::rc::Rc::new(ctx)), false).map(|p| p.0).map_err(|e| e.1)
    }

    #[test]
    fn effects_markers_survive_cfg_and_preserve_local_exceptions() {
        let mut file = parse(r#"
            #[cfg_attr(relax, makepad::no_alloc)]
            #[makepad::allow_effect(no_alloc, reason = "only here")]
            mod outer {
                #[relax_api::effect::pure]
                impl Mixer {
                    #[makepad::bounded_loop]
                    #[makepad::allow_effect(panic, reason = "setup, only")]
                    fn process() {}
                }
            }
        "#).unwrap();
        let mut prog = Program::new(&Arc::new(crate::Session::default()));
        assert!(!has_effects(&prog));
        let cfg = crate::cfg::CfgSet::host(&prog.session, &[]);
        for (lo, hi) in crate::program::prepare_file(&mut file, &cfg).idents {
            prog.syms.intern(std::str::from_utf8(file.bytes(lo, hi)).unwrap());
        }
        let id = prog.files.len() as u32;
        let mut parent = NO_DEF;
        for (i, item) in file.ast.items.iter().enumerate().rev() {
            let kind = match item.kind {
                ItemKind::Mod(_) => DefKind::Mod,
                ItemKind::Impl(_) => DefKind::Impl,
                ItemKind::Fn(..) => DefKind::AssocFn,
                _ => unreachable!(),
            };
            parent = prog.add_def(Def { kind, name: 0, parent, file: id, item: ItemId(i as u32),
                sub: 0, is_pub: false, krate: 0, scope: 0 });
            prog.item_defs.insert((id, i as u32), parent);
        }
        prog.files.push(Arc::new(file));
        assert!(has_effects(&prog));
        assert_eq!(effect_item(&prog, parent).forbid, EffectBits::UNBOUNDED_LOOP);
        let contract = effect_contract(&prog, parent);
        assert_eq!(contract.forbid, EffectBits::NO_ALLOC | EffectBits::PURE | EffectBits::UNBOUNDED_LOOP);
        assert_eq!(contract.allow, EffectBits::PANIC);
        assert_eq!(contract.allow_reasons.len(), 1);
        assert_eq!(&*contract.allow_reasons[0].1, "setup, only");
        assert!(of_fn(&prog, parent).contains(RelaxHints::PURE));
        let sites = allow_sites(&prog, parent);
        assert_eq!(sites.len(), 1);
        let (pos, bits, reason) = &sites[0];
        assert_eq!(*bits, EffectBits::PANIC);
        assert_eq!(&**reason, "setup, only");
        assert!(prog.files[id as usize].src[*pos as usize..].starts_with(b"makepad::allow_effect(panic"));
    }

    #[test]
    fn effects_reject_invalid_attributes_during_parse() {
        for (attribute, error) in [
            ("makepad::no_aloc", "unknown effect"),
            ("makepad::lock_rank(256)", "0 to 255"),
            ("relax_api::effect::allow_effect(panic)", "reason"),
            ("makepad::allow_effect(no_alloc, reason = \" \")", "non-empty"),
            ("relax::no_panc", "unknown effect directive `no_panc` (relax::"),
            ("relax::effect(spin)", "unknown effect `spin`"),
            ("relax::requires(a < b || c)", "E9005: invalid `requires`"),
            ("relax::ensures(|r| v[r] < 2)", "E9005: invalid `ensures`"),
            ("makepad::requires(a < b)", "unknown effect directive `requires`"),
        ] {
            let result = parse(&format!("#[{attribute}] fn f() {{}}")).err().unwrap();
            assert!(result.contains(error), "{attribute}: {result}");
        }
    }

    /// `relax::` holds the effect directives and the value contracts, read by Relax with no macro
    /// run: `cfg_attr(relax, ..)` spells them in a crate with no dependency at all.
    #[test]
    fn relax_namespace_marks_effects_and_contracts() {
        let mut file = parse(r#"
            #[cfg_attr(relax, relax::realtime)]
            #[cfg_attr(relax, relax::requires(planar.len() >= frames * channels && i < n))]
            #[relax::ensures(|r| r <= planar.len())]
            #[relax::effect(lock, blocking_wait)]
            #[relax::relax(O3)]
            fn mix() {}
        "#).unwrap();
        let mut prog = Program::new(&Arc::new(crate::Session::default()));
        assert!(!has_contracts(&prog));
        let cfg = crate::cfg::CfgSet::host(&prog.session, &[]);
        for (lo, hi) in crate::program::prepare_file(&mut file, &cfg).idents {
            prog.syms.intern(std::str::from_utf8(file.bytes(lo, hi)).unwrap());
        }
        let id = prog.files.len() as u32;
        let d = prog.add_def(Def { kind: DefKind::Fn, name: 0, parent: NO_DEF, file: id, item: ItemId(0), sub: 0, is_pub: false, krate: 0, scope: 0 });
        prog.item_defs.insert((id, 0), d);
        prog.files.push(Arc::new(file));
        assert!(has_effects(&prog) && has_contracts(&prog));
        let c = effect_item(&prog, d);
        assert_eq!((c.forbid, c.rt_entry, c.produces), (EffectBits::RT_AUDIO, true, EffectBits::LOCK | EffectBits::BLOCKING_WAIT));
        let contracts = fn_contracts(&prog, d);
        assert_eq!(contracts.len(), 2, "{contracts:?}");
        assert_eq!(contracts[0].1.kind, crate::contracts::ContractKind::Requires);
        assert_eq!(contracts[0].1.clauses.len(), 2);
        assert_eq!(contracts[1].1.ret_name(), Some("r"));
        let src = &prog.files[id as usize].src;
        assert!(src[contracts[0].0 as usize..].starts_with(b"relax::requires(planar"), "the diagnostic points at the written attribute");
        assert!(src[contracts[1].0 as usize..].starts_with(b"relax::ensures"));
    }
}
