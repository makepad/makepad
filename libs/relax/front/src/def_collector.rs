// ported from N:rustc_resolve/src/def_collector.rs @8d1a764
use crate::ast::*;
use crate::program::{Def, DefId, DefKind, OwnerBodyDefs, Program, BODY_DEF_MAX_ORD, BODY_DEF_MAX_OWNER};

/// Relax's arenas have separate node spaces; generated async nodes have their
/// own space too. These are AST identities, never definition identities.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum NodeId {
    AnonConst(ExprId),
    InlineConst(ExprId),
    OpaqueTy(TyId),
    AsyncReturn(ItemId),
    AsyncBody(ItemId),
    Closure(ExprId),
    Field(u32),
}

static NO_NAMES: std::sync::LazyLock<crate::fxhash::HashSet<crate::program::Sym>> = std::sync::LazyLock::new(Default::default);

#[derive(Clone, Debug)]
pub struct FilePreDefs {
    pub items: Vec<PreItemDefs>,
}

#[derive(Clone, Debug)]
pub enum PreItemDefs { NeedsWalk, Ready(PreItemPlan) }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParentSlot { Owner, Variant(u32), Child(u32) }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreFieldName { None, Span(u32, u32), TupleIndex(u32) }

impl PreFieldName {
    fn intern(self, prog: &mut Program, file: u32) -> Option<crate::program::Sym> {
        match self {
            Self::None => None,
            Self::Span(lo, hi) => Some(prog.ident(file, Ident { lo, hi })),
            Self::TupleIndex(i) => Some(prog.syms.intern(&i.to_string())),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreChildDef {
    pub parent: ParentSlot,
    pub node: NodeId,
    pub kind: DefKind,
    pub name: PreFieldName,
    pub is_pub: bool,
    pub is_opaque: bool,
    pub is_repeat_count: bool,
    pub block_id: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreItemPlan {
    pub children: Vec<PreChildDef>,
    pub reparent_items: Vec<(ParentSlot, ItemId)>,
    pub call_names: Vec<(u32, u32)>,
    pub has_const_ribs: bool,
    // Preserve fn_body's publication of identifiers from expansions in the lazy part.
    body_at: Option<usize>,
}

pub fn scan_file_defs(pf: &crate::parser::ParsedFile, cfg: &crate::cfg::CfgSet) -> FilePreDefs {
    // Includes calls already expanded away by the parser, including empty expansions.
    let mut calls: Vec<_> = pf.exp_map.iter().chain(pf.parts().flat_map(|p| p.exp_map.iter()))
        .map(|(_, _, call)| pf.call_site(call)).collect();
    calls.sort_unstable();
    let items = pf.ast.items.iter().enumerate().map(|(i, it)| {
        let call = calls.partition_point(|&lo| lo < it.lo);
        if matches!(it.kind, ItemKind::Mac(_) | ItemKind::MacroRules(_)) || it.lo >= pf.src_len
            || calls.get(call).is_some_and(|&lo| lo < it.hi)
            || pf.ast.list(it.attrs).iter().any(|a| {
                if a.toks.lo == a.toks.hi { return false; }
                let head = pf.tok_text(a.toks.lo);
                matches!(head, "derive" | "cfg_attr" | "test" | "bench") || !crate::builtin_attrs::is_builtin_attr(head)
                    || (a.toks.lo + 1 < a.toks.hi && pf.tok_text(a.toks.lo + 1) == "::")
            })
        { return PreItemDefs::NeedsWalk; }
        let item = ItemId(i as u32);
        if let ItemKind::Fn(sig, b, _) = it.kind {
            let sig = pf.ast.fn_sig(sig);
            if sig.asyncness && b.is_none() && sig.lazy_body.is_none() {
                return PreItemDefs::NeedsWalk;
            }
        }
        let sink = PreDefScanner { pf, cfg, plan: Default::default(), needs_walk: false };
        let mut walk = AstDefWalk::new(sink, &pf.ast, 0, ParentSlot::Owner, u32::MAX);
        // a lazily parsed body's definitions are body-local (ensure_body_defs): the plan, like
        // the live walk, covers the signature alone and opens no body
        walk.skip_lazy_body = true;
        if walk.visit_item_syntax(ParentSlot::Owner, item, false).is_err() || walk.prog.needs_walk {
            return PreItemDefs::NeedsWalk;
        }
        let mut plan = walk.prog.plan;
        plan.has_const_ribs = walk.const_ribs;
        plan.call_names.sort_unstable();
        plan.call_names.dedup();
        PreItemDefs::Ready(plan)
    }).collect();
    FilePreDefs { items }
}

pub fn collect_definitions(prog: &mut Program, owner: DefId) -> Result<(), String> {
    if !prog.collected_definitions.insert(owner) { return Ok(()); }
    // (a body opened before this collection was walked against the previous one)
    prog.body_defs.clear(owner);
    let def = *prog.def(owner);
    let file = def.file;
    let pf = prog.files[file as usize].clone();
    let pre = prog.file_pre_defs.get(&file).cloned();
    let skip_lazy = owner.0 <= BODY_DEF_MAX_OWNER;
    let mut visitor = DefCollector::new(prog, &pf.ast, file, owner, def.scope);
    visitor.skip_lazy_body = skip_lazy;
    // (a plan skips every lazily parsed body: an owner past the body-local range walks its own)
    let plan_fits = skip_lazy || !is_lazy_fn(&pf.ast, def.item);
    if let Some(PreItemDefs::Ready(plan)) = pre.as_ref().filter(|_| plan_fits).and_then(|fd| fd.items.get(def.item.0 as usize)) {
        // Usually load_file already interned every call name. If a body introduces a new
        // symbol, let the live walk intern it in order among generated child names.
        let names: Option<Vec<_>> = plan.call_names.iter().map(|&(lo, hi)| {
            visitor.prog.syms.get(pf.text(Ident { lo, hi }))
        }).collect();
        if let Some(names) = names {
            // A skipped block module can leave the live walk in an enclosing block's
            // scope. Its nearest syntactic block alone cannot identify that scope.
            if plan.children.iter().all(|c| c.block_id.is_none_or(|b| visitor.prog.block_mods.contains_key(&(file, b)))) {
                visitor.replay(owner, plan, names)?;
                return Ok(());
            }
        }
    }
    visitor.visit_item(owner)?;
    if let Some(names) = visitor.finish_names() { visitor.prog.legacy_call_names.insert(owner, names); }
    Ok(())
}

/// Whether item `item` is a fn whose body the load skipped (parsed on demand: ParsedFile::part).
fn is_lazy_fn(ast: &Ast, item: ItemId) -> bool {
    matches!(ast.item(item).kind, ItemKind::Fn(sig, body, _) if body.is_none() && ast.fn_sig(sig).lazy_body.is_some())
}

/// The expression arenas of an owner's collected syntax: its item's, and its body's unless that
/// body is lazily parsed (whose definitions and legacy calls are body-local: ensure_body_defs).
fn owner_expr_ranges(prog: &Program, owner: DefId, file: u32, item: ItemId) -> Vec<(u32, u32)> {
    if prog.fn_is_lazy(owner) {
        let r = prog.files[file as usize].ast.item(item).ranges;
        return vec![(r[0], r[1])];
    }
    prog.item_expr_ranges(file, item)
}

/// The definitions of lazily parsed fn `owner`'s body (closures, anonymous and inline
/// constants, an async fn's body), made on the first need and published for the program's
/// life: the closures and constants a collection of the whole item would make, in the same
/// order, with the same parents, names and disambiguators, under body-local ids
/// (`DefId::body_local(owner, ordinal)`, the ordinal the walk's pre-order). The body's legacy
/// const generic calls are lowered here too. Nothing here depends on what opened the body or
/// when: the same ids in every run, on every thread.
pub fn ensure_body_defs(prog: &Program, owner: DefId) -> Result<&OwnerBodyDefs, String> {
    if let Some(b) = prog.body_defs.get(owner) { return Ok(b); }
    if !prog.fn_is_lazy(owner) { return Err(format!("`{}` has no lazily parsed body", prog.def_path(owner))); }
    if !prog.collected_definitions.contains(&owner) { return Err(format!("`{}` is not collected", prog.def_path(owner))); }
    let built = build_body_defs(prog, owner)?;
    Ok(prog.body_defs.publish(owner, Box::new(built)))
}

fn build_body_defs(prog: &Program, owner: DefId) -> Result<OwnerBodyDefs, String> {
    let def = *prog.def(owner);
    let file = def.file;
    let pf = prog.files[file as usize].clone();
    let sink = BodySink { prog, owner, file, krate: def.krate, item: def.item, defs: Vec::new(), nodes: Vec::new(),
        repeat_counts: Vec::new(), counters: Default::default(), errors: Vec::new(), overflow: false };
    // the collection's walk of the whole item: the signature's nodes are the skeleton's
    let mut walk = AstDefWalk::new(sink, &pf.ast, file, owner, def.scope);
    walk.visit_item(owner)?;
    let const_ribs = walk.const_ribs;
    let call_names = walk.call_names.take().unwrap_or_default();
    let mut sink = walk.prog;
    // lower_legacy_const_owners for the body: an owner none of whose calls names a legacy callee
    // lowers nothing, unless it has constant ribs to report in (check_generic_path: walked with
    // or without any legacy callee in the program, as the eager pass walks it)
    let attrs = prog.legacy_const_attrs.clone();
    let names = prog.legacy_callee_names();
    let mut legacy = None;
    if const_ribs || (!attrs.is_empty() && call_names.iter().any(|s| names.contains(s))) {
        let mut lw = AstDefWalk::new(sink, &pf.ast, file, owner, def.scope);
        lw.legacy = true;
        lw.legacy_attrs = Some(&attrs);
        lw.legacy_names = &names;
        lw.call_names = None;
        lw.owner_lo = pf.ast.item(def.item).lo;
        if let Err(error) = lw.visit_item(owner) { lw.prog.report(error); }
        let (calls, children, restricted) = (std::mem::take(&mut lw.legacy_calls), std::mem::take(&mut lw.legacy_children), std::mem::take(&mut lw.restricted));
        sink = lw.prog;
        if !calls.is_empty() || !restricted.is_empty() {
            let ranges = if calls.is_empty() { Vec::new() } else { prog.item_expr_ranges(file, def.item) };
            legacy = Some(std::sync::Arc::new(LegacyOwner { file, ranges, calls, children, restricted }));
        }
    }
    if sink.overflow {
        return Err(format!("`{}`: more than {} closures and constants in one lazily parsed body", prog.def_path(owner), BODY_DEF_MAX_ORD + 1));
    }
    Ok(OwnerBodyDefs { file, defs: sink.defs.into(), nodes: sink.nodes.into(), repeat_counts: sink.repeat_counts.into(), legacy, errors: sink.errors.into() })
}

/// rustc_ast_lowering/src/expr.rs:594-679: the split is published before typeck.
#[derive(Clone, Debug)]
pub struct LegacyConstArgs {
    pub callee: DefId,
    pub positions: Vec<u32>,
    pub const_args: Vec<ExprId>,
    pub value_args: Vec<ExprId>,
    pub invalid: bool,
}

/// Owner results have the same boundary as rustc_ast_lowering/src/lib.rs:704-745
/// lower_to_hir. Round-45 lead design: only their scheduling changes; the visitor
/// below still performs expr.rs:594-679 and late.rs:5224-5283 in full.
#[derive(Clone, Debug)]
pub struct LegacyOwner {
    pub file: u32,
    pub ranges: Vec<(u32, u32)>,
    pub calls: crate::fxhash::HashMap<ExprId, LegacyConstArgs>,
    pub children: Vec<(ExprId, DefId)>,
    /// the paths check_generic_path reported (a generic parameter a constant may not name, a
    /// forward default, a const parameter's type), as offsets from the owner item's start: rustc
    /// resolves each to an error (Res::Err), which reports nothing more (Program::const_param_restricted)
    pub restricted: Vec<u32>,
}

pub fn lower_legacy_const_generics(prog: &mut Program) -> usize {
    lower_legacy_const_generics_in(prog, None)
}

/// Lead decision 52 (R1): a declaration edit re-lowers the owners of the crates that can
/// see it (`visible`, the edited crates and their transitive dependents), as rustc
/// recompiles only those crates and reads every other crate from its metadata
/// (rustc_metadata/src/rmeta/decoder/cstore_impl.rs: upstream answers are decoded, never
/// recomputed). An owner of an invisible crate resolves names only in its own crate and
/// its dependencies, all invisible, and calls only callees of those crates, whose
/// `rustc_legacy_const_generics` attributes did not change: its attribute entry and its
/// owner result (expr.rs:594-679, late.rs:5224-5283) stay exactly what a full pass computes.
/// `None` re-lowers every owner.
pub fn lower_legacy_const_generics_in(prog: &mut Program, visible: Option<&[bool]>) -> usize {
    if std::env::var_os("RELAX_INVALIDATION_TRACE").is_some() { eprintln!("invalidation-trace: legacy whole={} scoped={}", usize::from(visible.is_none()), usize::from(visible.is_some())); }
    let sees = |prog: &Program, d: DefId| visible.map_or(true, |v| v.get(prog.def(d).krate as usize).copied().unwrap_or(true));
    let mut owners: Vec<_> = Vec::new();
    // (the defs of the files of the visible crates, from the per-file index: a scoped pass does
    // not walk the whole program's definition table)
    let visible_defs: Vec<DefId> = if visible.is_some() { prog.defs_in_visible_files(visible) } else { Vec::new() };
    if visible.is_none() {
        owners.reserve(prog.collected_definitions.len());
        for &owner in &prog.collected_definitions { owners.push(owner); }
    } else {
        for &d in &visible_defs {
            if sees(prog, d) && prog.collected_definitions.contains(&d) { owners.push(d); }
        }
    }
    owners.sort_unstable_by_key(|d| d.0);
    let mut attrs = crate::fxhash::HashMap::default();
    if visible.is_some() {
        for (&owner, indices) in prog.legacy_const_attrs.iter() {
            if !sees(prog, owner) { attrs.insert(owner, indices.clone()); }
        }
    }
    for &owner in &owners {
        if let Some(indices) = legacy_const_generic_args(prog, owner) { attrs.insert(owner, indices); }
    }
    prog.legacy_const_attrs = std::sync::Arc::new(attrs);
    match visible {
        Some(_) => {
            for d in &visible_defs { prog.legacy_const_args.remove(d); }
        }
        None => prog.legacy_const_args.clear(),
    }
    lower_legacy_const_owners(prog, &owners)
}

/// A deferred module load (Program::link_deferred_modules) only adds definitions: the
/// loaded files' owners. An existing owner's result (expr.rs:594-679, late.rs:5224-5283)
/// depends on its unchanged syntax, on what its call paths resolve to, and on the callees'
/// `rustc_legacy_const_generics` attributes. A call path the load changes now reaches a new
/// definition (before the load it resolved to nothing, the lookup having missed in the skipped
/// module), and a callee without the attribute lowers as a plain call, exactly as the
/// unresolved path did. So when no added owner carries the attribute, every existing owner's
/// result and attribute entry stay what lower_legacy_const_generics_in computes, and only the
/// added owners are lowered; otherwise the crates seeing the files are lowered again as by
/// lower_legacy_const_generics_in. (A full pass per load re-walked every body of those crates:
/// ~0.6 s per completion load in Calculator, the main thread waiting on the front lock.)
pub fn lower_legacy_const_generics_added(prog: &mut Program, first_def: usize, visible: &[bool]) -> usize {
    lower_legacy_const_generics_relinked(prog, first_def, visible, &[])
}

/// lower_legacy_const_generics_added that also lowers `relinked` (ascending): the owners of a
/// retained collected prefix that lost their on-demand const arguments with the definitions
/// after the suffix start (Program::retain_collected_prefix). They lower first, as the whole
/// pass lowers its owners in definition order, so the definitions come out with the same ids.
pub fn lower_legacy_const_generics_relinked(prog: &mut Program, first_def: usize, visible: &[bool], relinked: &[DefId]) -> usize {
    if std::env::var_os("RELAX_INVALIDATION_TRACE").is_some() { eprintln!("invalidation-trace: legacy added=1"); }
    let mut owners: Vec<DefId> = Vec::new();
    for &owner in &prog.collected_definitions {
        if owner.0 as usize >= first_def { owners.push(owner); }
    }
    owners.sort_unstable_by_key(|d| d.0);
    for &owner in &owners {
        if legacy_const_generic_args(prog, owner).is_some() {
            // the relinked owners call functions of their own (retained) crates: those attributes stand
            let first = lower_legacy_const_owners(prog, relinked);
            return first + lower_legacy_const_generics_in(prog, Some(visible));
        }
    }
    let mut all = relinked.to_vec();
    all.extend(owners);
    lower_legacy_const_owners(prog, &all)
}

/// The caller has classified the entire transaction as body-only. The cached
/// callable attributes and resolution environment therefore still apply.
pub fn lower_legacy_const_owners(prog: &mut Program, owners: &[DefId]) -> usize {
    let attrs = prog.legacy_const_attrs.clone();
    let names = legacy_callee_names(prog, &attrs);
    // the module bindings and attributes the names come from may have changed: an opened lazy
    // body lowers its calls again with the names of now
    prog.forget_legacy_names();
    let mut results = Vec::with_capacity(owners.len());
    // Empty results contain only a file number. Share their immutable payload
    // across consecutive owners of one file, within this lowering pass.
    let mut empty: Option<std::sync::Arc<LegacyOwner>> = None;
    for &owner in owners {
        if !prog.body_defs.is_empty() && prog.fn_is_lazy(owner) { prog.body_defs.clear(owner); }
        let def = prog.def(owner);
        let (file, scope, item) = (def.file, def.scope, def.item);
        // an owner none of whose calls names a legacy callee (legacy_call_names, recorded by its
        // definition collection over the same syntax): every lower_legacy_call returns before
        // resolving, the walk splits nothing and creates nothing -- its result is empty
        if prog.legacy_call_names.get(&owner).is_some_and(|c| !c.iter().any(|s| names.contains(s))) {
            if empty.as_ref().is_some_and(|r| r.file != file) { empty = None; }
            let result = empty.get_or_insert_with(|| std::sync::Arc::new(LegacyOwner {
                file, ranges: Vec::new(), calls: Default::default(), children: Vec::new(), restricted: Vec::new()
            }));
            results.push((owner, result.clone()));
            continue;
        }
        let pf = prog.files[file as usize].clone();
        let mut visitor = DefCollector { prog, expected: None, ast: &pf.ast, file, parent_def: owner, scope,
            legacy: true, legacy_attrs: Some(&attrs), legacy_names: &names, call_names: None, const_ribs: false, bindings: Vec::new(), checking_defs: false, creates_defs: false, creates_defs_at: 0,
            legacy_calls: Default::default(), legacy_children: Vec::new(), restricted: Vec::new(), owner_lo: pf.ast.item(item).lo,
            skip_lazy_body: owner.0 <= BODY_DEF_MAX_OWNER };
        if let Err(error) = visitor.visit_item(owner) { visitor.prog.errors.push(error); }
        let calls = visitor.legacy_calls;
        let children = visitor.legacy_children;
        let restricted = visitor.restricted;
        let ranges = if calls.is_empty() { Vec::new() } else { owner_expr_ranges(prog, owner, file, item) };
        let result = LegacyOwner { file, ranges, calls, children, restricted };
        results.push((owner, std::sync::Arc::new(result)));
    }
    // No preemption point exists in declaration collection. The front writer
    // publishes completed owner results together before releasing its lock.
    prog.legacy_const_args.extend(results);
    owners.len()
}

/// The names a call path's last segment can have when it resolves to a function with
/// `rustc_legacy_const_generics` (lower_legacy_call's target): the functions' own names and
/// every module binding of one (`use ..::f as g;`, also in block modules). Value lookups
/// (lookup_in_scope / lookup_in_module / lookup_in_container) find a function only under
/// one of these, so a call whose last segment names none of them resolves to no legacy
/// callee and lowers as a plain call (expr.rs:594-679): lower_legacy_call skips its
/// resolution, the walk's cost in every body.
pub(crate) fn legacy_callee_names(prog: &Program, attrs: &crate::fxhash::HashMap<DefId, Vec<u32>>) -> crate::fxhash::HashSet<crate::program::Sym> {
    let mut names = crate::fxhash::HashSet::default();
    if attrs.is_empty() { return names; }
    for &d in attrs.keys() { names.insert(prog.def(d).name); }
    for m in &prog.mods {
        for (&name, d) in &m.values { if attrs.contains_key(d) { names.insert(name); } }
    }
    names
}

/// Rebase an unchanged owner's expression coordinates, not its resolution answers.
/// Program::body_ranges records the parser's contiguous owner arenas (declaration
/// and demanded body); concatenating them also handles eager versus lazy parsing.
/// The classifier has already established unchanged syntax for these owners.
pub fn retarget_legacy_owner(prog: &mut Program, owner: DefId) {
    let Some(previous) = prog.legacy_const_args.get(&owner).cloned() else { return; };
    let def = prog.def(owner);
    if previous.file == def.file { return; }
    let mut next = (*previous).clone();
    next.file = def.file;
    if !next.calls.is_empty() {
        next.ranges = owner_expr_ranges(prog, owner, def.file, def.item);
        let mut old_len = 0;
        let mut new_len = 0;
        for &(lo, hi) in &previous.ranges { old_len += hi - lo; }
        for &(lo, hi) in &next.ranges { new_len += hi - lo; }
        assert_eq!(old_len, new_len, "unchanged owner's expression arenas differ");
        let remap = |e: ExprId| {
            let mut ordinal = 0;
            let mut found = false;
            for &(lo, hi) in &previous.ranges {
                if e.0 >= lo && e.0 < hi { ordinal += e.0 - lo; found = true; break; }
                ordinal += hi - lo;
            }
            assert!(found, "legacy expression outside its owner arenas");
            for &(lo, hi) in &next.ranges {
                if ordinal < hi - lo { return ExprId(lo + ordinal); }
                ordinal -= hi - lo;
            }
            unreachable!("legacy expression outside the new owner arenas")
        };
        next.calls.clear();
        for (&call, split) in &previous.calls {
            let mut split = split.clone();
            for e in &mut split.const_args { *e = remap(*e); }
            for e in &mut split.value_args { *e = remap(*e); }
            next.calls.insert(remap(call), split);
        }
        for (e, _) in &mut next.children { *e = remap(*e); }
    }
    restore_legacy_children(prog, &next);
    prog.legacy_const_args.insert(owner, std::sync::Arc::new(next));
}

pub(crate) fn restore_legacy_children(prog: &mut Program, result: &LegacyOwner) {
    for &(e, child) in &result.children {
        let key = (result.file, NodeId::AnonConst(e));
        prog.node_id_to_def_id.insert(key, child);
        prog.def_id_to_node_id.insert(child, key);
        // Restoring a generated child also reserves its parent-owned ordinal
        // (rustc_resolve/src/def_collector.rs:58-84) for later environment edits.
        let def = *prog.def(child);
        let next = prog.def_disambiguators.entry((def.parent, DefKind::AnonConst, None)).or_default();
        *next = (*next).max(def.sub + 1);
    }
}

/// rustc_attr_parsing/src/attributes/rustc_internal.rs:134-214.
fn legacy_const_generic_args(prog: &mut Program, owner: DefId) -> Option<Vec<u32>> {
    let def = prog.def(owner);
    let (file, item, kind) = (def.file, def.item, def.kind);
    let pf = &prog.files[file as usize];
    let mut result = None;
    for attr in pf.ast.list(pf.ast.item(item).attrs) {
        if attr.toks.lo == attr.toks.hi || pf.tok_text(attr.toks.lo) != "rustc_legacy_const_generics" { continue; }
        let mut indices = Vec::new();
        let mut error = None;
        if result.is_some() { error = Some("multiple rustc_legacy_const_generics attributes"); }
        let ItemKind::Fn(sig, _, _) = pf.ast.item(item).kind else {
            let error = prog.record_error(file, pf.ast.item(item).lo, "legacy_const_generics", "rustc_legacy_const_generics is only allowed on functions".into());
            if !prog.errors.contains(&error) { prog.errors.push(error); }
            continue;
        };
        let sig = pf.ast.fn_sig(sig);
        if kind != DefKind::Fn { error = Some("rustc_legacy_const_generics is only allowed on functions"); }
        let mut token = attr.toks.lo + 1;
        if token >= attr.toks.hi || pf.tok_text(token) != "(" { error = Some("expected a list of integer argument indices"); }
        token += 1;
        while token < attr.toks.hi && pf.tok_text(token) != ")" {
            let literal = pf.tok_text(token).replace('_', "");
            let (radix, digits) = if let Some(s) = literal.strip_prefix("0x") { (16, s) }
                else if let Some(s) = literal.strip_prefix("0o") { (8, s) }
                else if let Some(s) = literal.strip_prefix("0b") { (2, s) } else { (10, literal.as_str()) };
            match u128::from_str_radix(digits, radix) {
                Ok(index) => indices.push(index as usize),
                Err(_) => { error = Some("expected an unsuffixed integer literal argument index"); break; }
            }
            token += 1;
            if token < attr.toks.hi && pf.tok_text(token) == "," { token += 1; }
            else if token < attr.toks.hi && pf.tok_text(token) != ")" { error = Some("expected a comma between argument indices"); break; }
        }
        if indices.is_empty() { error = Some("expected at least one argument index"); }
        let params = pf.ast.list(sig.generics.params);
        if params.iter().any(|p| !matches!(p.kind, GenericParamKind::Const(..))) {
            error = Some("rustc_legacy_const_generics functions must only have const generic parameters");
        } else if indices.len() != params.len() { error = Some("argument index count must match the number of const generic parameters"); }
        let count = pf.ast.list(sig.params).len() + params.len();
        if indices.iter().any(|&i| i >= count) { error = Some("legacy const generic argument index exceeds the argument count"); }
        if let Some(message) = error {
            let error = prog.record_error(file, pf.ast.item(item).lo, "legacy_const_generics", message.into());
            if !prog.errors.contains(&error) { prog.errors.push(error); }
        } else { result = Some(indices.into_iter().map(|i| i as u32).collect()); }
    }
    result
}

/// `create_def`, `with_parent`, and the anon/opaque visitors follow nightly
/// :58-84, :423-426, :452-468. Disambiguators belong to the parent and kind.
// rustc_resolve/src/late.rs value ribs: a block's items are considered before
// bindings outside that block, but after bindings introduced inside it.
enum ValueRib {
    Binding(Ident), Module(u32),
    Generic(Ident, bool),
    SelfParam,
    Constant { reason: ConstRestriction, repeat: bool },
    Forward(Vec<Ident>),
}

#[derive(Clone, Copy)]
enum ConstRestriction { NonTrivial, Discriminant, ParamTy }

type DefCollector<'a> = AstDefWalk<'a, &'a mut Program>;
type DefEvent = (DefId, DefId, u32, NodeId, Option<crate::program::Sym>, DefKind);

struct AstDefWalk<'a, S: DefSink> {
    prog: S,
    expected: Option<Vec<DefEvent>>,
    ast: &'a Ast,
    file: u32,
    parent_def: S::Parent,
    scope: u32,
    legacy: bool,
    legacy_attrs: Option<&'a crate::fxhash::HashMap<DefId, Vec<u32>>>,
    /// legacy_callee_names of legacy_attrs (empty outside the legacy pass)
    legacy_names: &'a crate::fxhash::HashSet<crate::program::Sym>,
    /// definition collection: the last-segment names of the owner's call paths that
    /// lower_legacy_call would resolve (Program::legacy_call_names)
    call_names: Option<Vec<crate::program::Sym>>,
    /// definition collection: the owner has a rib the legacy pass's check_generic_path reports
    /// in (ValueRib::Constant or ValueRib::Forward)
    const_ribs: bool,
    bindings: Vec<ValueRib>,
    checking_defs: bool,
    creates_defs: bool,
    /// where the checked argument first creates a definition (rustc's error span)
    creates_defs_at: u32,
    legacy_calls: crate::fxhash::HashMap<ExprId, LegacyConstArgs>,
    legacy_children: Vec<(ExprId, DefId)>,
    /// the legacy pass: LegacyOwner::restricted, and the owner item's start they are offsets from
    restricted: Vec<u32>,
    owner_lo: u32,
    /// leave a lazily parsed fn body unwalked: its definitions are body-local (ensure_body_defs)
    skip_lazy_body: bool,
}

/// Syntax drives both passes. Only the sink knows whether parents are real definitions or
/// offsets into a worker plan. Legacy resolution uses the live sink and the same traversal.
trait DefSink: Sized {
    type Parent: Copy;
    fn child(w: &mut AstDefWalk<'_, Self>, node: NodeId, name: PreFieldName, kind: DefKind) -> Self::Parent;
    fn variant(&self, owner: Self::Parent, i: usize) -> Self::Parent;
    fn body(&mut self, file: u32, item: ItemId) -> Result<Option<BlockId>, String>;
    fn initializer(&self, file: u32, item: ItemId) -> Result<Option<ExprId>, String>;
    fn block(&self, ast: &Ast, file: u32, b: BlockId) -> Option<u32>;
    fn reparent(&mut self, file: u32, i: ItemId, parent: Self::Parent);
    fn repeat(&mut self, def: Self::Parent);
    fn call(w: &mut AstDefWalk<'_, Self>, name: Ident);
    fn skip_macro(&mut self) -> bool { false }
    fn generic_path(_w: &mut AstDefWalk<'_, Self>, _p: Path, _ty: bool) {}
    fn legacy_call(_w: &mut AstDefWalk<'_, Self>, _e: ExprId, _f: ExprId, _args: List<ExprId>) {}
}

impl DefSink for &mut Program {
    type Parent = DefId;
    fn child(w: &mut AstDefWalk<'_, Self>, node: NodeId, name: PreFieldName, kind: DefKind) -> DefId {
        let sym = name.intern(w.prog, w.file);
        let id = w.create_live_def(node, sym, kind);
        if let Some(events) = &mut w.expected { events.push((id, w.parent_def, w.scope, node, sym, kind)); }
        id
    }
    fn variant(&self, owner: DefId, i: usize) -> DefId { self.variants[self.def(owner).sub as usize][i] }
    fn body(&mut self, file: u32, item: ItemId) -> Result<Option<BlockId>, String> { self.fn_body(file, item) }
    fn initializer(&self, file: u32, item: ItemId) -> Result<Option<ExprId>, String> { self.const_body(file, item) }
    fn block(&self, _: &Ast, file: u32, b: BlockId) -> Option<u32> { self.block_mods.get(&(file, b.0)).copied() }
    fn reparent(&mut self, file: u32, i: ItemId, parent: DefId) {
        if let Some(&d) = self.item_defs.get(&(file, i.0)) { self.defs[d.0 as usize].parent = parent; }
    }
    fn repeat(&mut self, d: DefId) { self.repeat_expr_counts.insert(d); }
    fn call(w: &mut AstDefWalk<'_, Self>, name: Ident) {
        let sym = w.prog.ident(w.file, name);
        if let Some(names) = &mut w.call_names { names.push(sym); }
    }
    fn generic_path(w: &mut AstDefWalk<'_, Self>, p: Path, ty: bool) { w.check_generic_path(p, ty); }
    fn legacy_call(w: &mut AstDefWalk<'_, Self>, e: ExprId, f: ExprId, args: List<ExprId>) { w.lower_legacy_call(e, f, args); }
}

/// The sink of a lazily parsed body's walk (ensure_body_defs), under `&Program`: its new
/// definitions go to its own list, by ordinal, as create_live_def would add them to the
/// program's; the signature's are the collection's (found by node, as create_live_def finds
/// an existing one).
struct BodySink<'p> {
    prog: &'p Program,
    owner: DefId,
    file: u32,
    krate: u32,
    item: ItemId,
    defs: Vec<Def>,
    nodes: Vec<NodeId>,
    repeat_counts: Vec<u16>,
    /// (parent, kind) -> the next disambiguator (create_live_def's def_disambiguators: a body
    /// definition's parent is the owner, whose counter the signature's children advanced, or
    /// another body definition)
    counters: crate::fxhash::HashMap<(DefId, DefKind), u32>,
    errors: Vec<String>,
    /// more definitions than an ordinal holds
    overflow: bool,
}

impl BodySink<'_> {
    fn find(&self, node: NodeId) -> Option<DefId> {
        if let Some(i) = self.nodes.iter().position(|&n| n == node) { return Some(DefId::body_local(self.owner, i as u16)); }
        self.prog.node_id_to_def_id.get(&(self.file, node)).copied()
    }
}

impl DefSink for BodySink<'_> {
    type Parent = DefId;
    fn child(w: &mut AstDefWalk<'_, Self>, node: NodeId, name: PreFieldName, kind: DefKind) -> DefId {
        // create_live_def, with the program's tables read and the body's own written
        if w.checking_defs {
            if let (false, NodeId::AnonConst(e) | NodeId::InlineConst(e) | NodeId::Closure(e)) = (w.creates_defs, node) { w.creates_defs_at = w.ast.expr(e).lo; }
            w.creates_defs = true; return w.parent_def;
        }
        if let Some(d) = w.prog.find(node) { return d; }
        let sink = &mut w.prog;
        debug_assert!(matches!(name, PreFieldName::None) && kind != DefKind::OpaqueTy, "a body definition is unnamed and no opaque type: {node:?}");
        let parent = w.parent_def;
        let prog = sink.prog;
        let next = sink.counters.entry((parent, kind)).or_insert_with(|| {
            if parent == sink.owner { prog.def_disambiguators.get(&(parent, kind, None)).copied().unwrap_or(0) } else { 0 }
        });
        let disambiguator = *next;
        *next += 1;
        let label = match kind {
            DefKind::AnonConst => "constant", DefKind::Closure => "closure",
            DefKind::OpaqueTy => "opaque", DefKind::Field => "field", _ => unreachable!(),
        };
        let text = format!("{{{}#{}}}", label, disambiguator);
        let symbol = prog.syms.get(&text).unwrap_or_else(|| prog.syms.intern_late(&text));
        if sink.defs.len() as u32 > BODY_DEF_MAX_ORD { sink.overflow = true; return parent; }
        sink.defs.push(Def { kind, name: symbol, parent, file: sink.file, item: sink.item,
            sub: disambiguator, is_pub: false, krate: sink.krate, scope: w.scope });
        sink.nodes.push(node);
        DefId::body_local(sink.owner, (sink.defs.len() - 1) as u16)
    }
    fn variant(&self, owner: DefId, i: usize) -> DefId { self.prog.variants[self.prog.def(owner).sub as usize][i] }
    fn body(&mut self, file: u32, item: ItemId) -> Result<Option<BlockId>, String> { self.prog.fn_body(file, item) }
    fn initializer(&self, file: u32, item: ItemId) -> Result<Option<ExprId>, String> { self.prog.const_body(file, item) }
    fn block(&self, _: &Ast, file: u32, b: BlockId) -> Option<u32> { self.prog.block_mods.get(&(file, b.0)).copied() }
    // (a lazily parsed body holds no items: the skeleton lexer keeps such a body eager)
    fn reparent(&mut self, _: u32, _: ItemId, _: DefId) {}
    fn repeat(&mut self, d: DefId) {
        if d.is_body_local() && d.body_owner() == self.owner && !self.repeat_counts.contains(&(d.body_ord() as u16)) { self.repeat_counts.push(d.body_ord() as u16); }
    }
    fn call(w: &mut AstDefWalk<'_, Self>, name: Ident) {
        let pf = &w.prog.prog.files[w.file as usize];
        let text = pf.text(name);
        let Some(sym) = w.prog.prog.syms.get(text.strip_prefix("r#").unwrap_or(text)) else { return };
        if let Some(names) = &mut w.call_names { names.push(sym); }
    }
    fn generic_path(w: &mut AstDefWalk<'_, Self>, p: Path, ty: bool) { w.check_generic_path(p, ty); }
    fn legacy_call(w: &mut AstDefWalk<'_, Self>, e: ExprId, f: ExprId, args: List<ExprId>) { w.lower_legacy_call(e, f, args); }
}

impl LiveSink for BodySink<'_> {
    fn program(&self) -> &Program { self.prog }
    fn def_krate(&self, d: DefId) -> u32 { if d.is_body_local() { self.krate } else { self.prog.def(d).krate } }
    fn report(&mut self, error: String) {
        if !self.prog.errors.contains(&error) && !self.errors.contains(&error) { self.errors.push(error); }
    }
}

struct PreDefScanner<'a> {
    pf: &'a crate::parser::ParsedFile,
    cfg: &'a crate::cfg::CfgSet,
    plan: PreItemPlan,
    needs_walk: bool,
}

impl DefSink for PreDefScanner<'_> {
    type Parent = ParentSlot;
    fn child(w: &mut AstDefWalk<'_, Self>, node: NodeId, name: PreFieldName, kind: DefKind) -> ParentSlot {
        let children = &mut w.prog.plan.children;
        let slot = ParentSlot::Child(children.len() as u32);
        children.push(PreChildDef { parent: w.parent_def, node, name, kind, is_pub: false,
            is_opaque: kind == DefKind::OpaqueTy, is_repeat_count: false, block_id: (w.scope != u32::MAX).then_some(w.scope) });
        slot
    }
    fn variant(&self, _: ParentSlot, i: usize) -> ParentSlot { ParentSlot::Variant(i as u32) }
    fn body(&mut self, _: u32, item: ItemId) -> Result<Option<BlockId>, String> {
        let ItemKind::Fn(_, b, _) = self.pf.ast.item(item).kind else { unreachable!() };
        self.plan.body_at = Some(self.plan.children.len());
        if b.is_some() { return Ok(b.get()); }
        self.pf.lazy_body(item, self.cfg).transpose().map(|b| b.map(|x| x.0))
    }
    fn initializer(&self, _: u32, item: ItemId) -> Result<Option<ExprId>, String> {
        match self.pf.ast.item(item).kind {
            ItemKind::Static(_, _, e) | ItemKind::Const(_, e) => Ok(e.get()),
            _ => unreachable!(),
        }
    }
    fn block(&self, ast: &Ast, _: u32, b: BlockId) -> Option<u32> {
        ast.stmts(b).iter().any(|s| matches!(s, Stmt::Item(_))).then_some(b.0)
    }
    fn reparent(&mut self, _: u32, i: ItemId, parent: ParentSlot) {
        self.plan.reparent_items.push((parent, i));
        if matches!(self.pf.ast.item(i).kind, ItemKind::Mac(_) | ItemKind::MacroRules(_)) { self.needs_walk = true; }
    }
    fn repeat(&mut self, d: ParentSlot) {
        let ParentSlot::Child(i) = d else { unreachable!() };
        self.plan.children[i as usize].is_repeat_count = true;
    }
    fn call(w: &mut AstDefWalk<'_, Self>, name: Ident) { w.prog.plan.call_names.push((name.lo, name.hi)); }
    fn skip_macro(&mut self) -> bool { self.needs_walk = true; true }
}

impl AstDefWalk<'_, &mut Program> {
    fn replay(&mut self, owner: DefId, plan: &PreItemPlan, names: Vec<crate::program::Sym>) -> Result<(), String> {
        static VERIFY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let verify = *VERIFY.get_or_init(|| std::env::var("RELAX_VERIFY_PRE_DEFS").is_ok_and(|v| v == "1"));
        let def = *self.prog.def(owner);
        let file = def.file;
        let expected_names = if verify {
            self.expected = Some(Vec::new());
            self.visit_item(owner)?;
            self.finish_names()
        } else { None };
        let expected = self.expected.take();
        let mut allocated = Vec::with_capacity(plan.children.len());
        let resolve = |slot, ids: &[DefId], p: &Program| match slot {
            ParentSlot::Owner => owner,
            ParentSlot::Variant(i) => p.variants[def.sub as usize][i as usize],
            ParentSlot::Child(i) => ids[i as usize],
        };
        // fn_body also records demand and interns the lazy part's names. Preserve its
        // position relative to allocations in both the written signature and the body.
        for (i, c) in plan.children.iter().enumerate() {
            if plan.body_at == Some(i) { self.prog.fn_body(file, def.item)?; }
            self.parent_def = resolve(c.parent, &allocated, self.prog);
            self.scope = c.block_id.and_then(|b| self.prog.block_mods.get(&(file, b)).copied()).unwrap_or(def.scope);
            let name = c.name.intern(self.prog, file);
            let id = self.create_live_def(c.node, name, c.kind);
            if let Some(events) = &expected {
                assert_eq!(events.get(i), Some(&(id, self.parent_def, self.scope, c.node, name, c.kind)), "pre-def allocation in {owner:?}");
                assert_eq!(self.prog.repeat_expr_counts.contains(&id), c.is_repeat_count);
            }
            if c.is_repeat_count { self.prog.repeat_expr_counts.insert(id); }
            allocated.push(id);
        }
        if plan.body_at == Some(allocated.len()) { self.prog.fn_body(file, def.item)?; }
        if matches!(self.ast.item(def.item).kind, ItemKind::Const(..) | ItemKind::Static(..)) {
            self.prog.const_body(file, def.item)?;
        }
        if let Some(events) = expected { assert_eq!(events.len(), allocated.len(), "pre-def count in {owner:?}"); }
        for &(slot, item) in &plan.reparent_items {
            if let Some(&d) = self.prog.item_defs.get(&(file, item.0)) {
                let parent = resolve(slot, &allocated, self.prog);
                if verify { assert_eq!(self.prog.def(d).parent, parent); }
                self.prog.defs[d.0 as usize].parent = parent;
            }
        }
        self.const_ribs = plan.has_const_ribs;
        self.call_names = Some(names);
        let actual = self.finish_names();
        if verify {
            assert_eq!(expected_names, actual, "pre-def call names in {owner:?}");
            self.prog.verified_pre_defs += 1;
        }
        if let Some(names) = actual { self.prog.legacy_call_names.insert(owner, names); }
        Ok(())
    }

    fn create_live_def(&mut self, node: NodeId, name: Option<crate::program::Sym>, kind: DefKind) -> DefId {
        if self.checking_defs {
            if let (false, NodeId::AnonConst(e) | NodeId::InlineConst(e) | NodeId::Closure(e)) = (self.creates_defs, node) { self.creates_defs_at = self.ast.expr(e).lo; }
            self.creates_defs = true; return self.parent_def;
        }
        let key = (self.file, node);
        if let Some(&def) = self.prog.node_id_to_def_id.get(&key) { return def; }
        let next = self.prog.def_disambiguators.entry((self.parent_def, kind, name)).or_default();
        let disambiguator = *next;
        *next += 1;
        let label = match kind {
            DefKind::AnonConst => "constant", DefKind::OpaqueTy => "opaque",
            DefKind::Closure => "closure", DefKind::Field => "field", _ => unreachable!(),
        };
        let symbol = name.unwrap_or_else(|| self.prog.syms.intern(&format!("{{{}#{}}}", label, disambiguator)));
        let parent = self.prog.def(self.parent_def);
        let def = Def { kind, name: symbol, parent: self.parent_def, file: self.file, item: parent.item,
            sub: disambiguator, is_pub: false, krate: parent.krate, scope: self.scope };
        let path = (self.parent_def, kind, name, disambiguator);
        let id = if let Some(&id) = self.prog.child_definitions.get(&path) {
            self.prog.defs[id.0 as usize] = def;
            id
        } else {
            let id = self.prog.add_def(def);
            self.prog.child_definitions.insert(path, id);
            id
        };
        self.prog.node_id_to_def_id.insert(key, id);
        self.prog.def_id_to_node_id.insert(id, key);
        if kind == DefKind::OpaqueTy {
            // rustc_ty_utils/src/opaque_types.rs:310-318 (RpitAndAsyncFnOnly; TAITs are
            // feature-gated): an RPIT/async-fn opaque is defined by its item, and
            // typeck children (closures, nested opaques, non-type-system inline
            // consts) answer with their typeck root's list.
            let mut owner = self.parent_def;
            loop {
                let typeck_child = match self.prog.def(owner).kind {
                    DefKind::OpaqueTy | DefKind::Closure => true,
                    DefKind::AnonConst => matches!(self.prog.def_id_to_node_id.get(&owner), Some((_, NodeId::InlineConst(_)))),
                    _ => false,
                };
                if !typeck_child { break; }
                owner = self.prog.def(owner).parent;
            }
            let definitions = self.prog.opaque_types_defined_by.entry(owner).or_default();
            if !definitions.contains(&id) { definitions.push(id); }
        }
        id
    }

    fn finish_names(&mut self) -> Option<Vec<crate::program::Sym>> {
        if self.const_ribs { return None; }
        let mut names = self.call_names.take().unwrap_or_default();
        names.sort_unstable();
        names.dedup();
        Some(names)
    }
}

/// A sink whose parents are real definitions of a program: the collection's (`&mut Program`)
/// and a lazily parsed body's (BodySink). Legacy const generic lowering and the generic-path
/// checks run over either.
trait LiveSink: DefSink<Parent = DefId> {
    fn program(&self) -> &Program;
    /// The crate of definition `d` (a body's own definitions are not in the program yet).
    fn def_krate(&self, d: DefId) -> u32;
    /// Report a collection error (once).
    fn report(&mut self, error: String);
}

impl LiveSink for &mut Program {
    fn program(&self) -> &Program { self }
    fn def_krate(&self, d: DefId) -> u32 { self.def(d).krate }
    fn report(&mut self, error: String) { if !self.errors.contains(&error) { self.errors.push(error); } }
}

impl<S: LiveSink> AstDefWalk<'_, S> {
    // rustc_resolve/src/late.rs:5224-5283 and ident.rs:1609-1780.
    // Generic and constant ribs share the lexical stack with legacy-call resolution.
    fn push_item_generics(&mut self, item: ItemId) {
        let kind = self.ast.item(item).kind;
        let g = match kind {
            ItemKind::Trait(r) => { self.bindings.push(ValueRib::SelfParam); self.ast.row(r).generics }
            k => match self.ast.kind_generics(&k) { Some(g) => *g, None => return },
        };
        for p in self.ast.list(g.params) {
            match p.kind {
                GenericParamKind::Type(..) => self.bindings.push(ValueRib::Generic(p.name, true)),
                GenericParamKind::Const(..) => self.bindings.push(ValueRib::Generic(p.name, false)),
                _ => {}
            }
        }
    }

    fn check_generic_path(&mut self, p: Path, type_ns: bool) {
        if !self.legacy || self.checking_defs || p.global() || !p.no_qself() { return; }
        if !self.bindings.iter().any(|rib| matches!(rib, ValueRib::Constant { .. } | ValueRib::Forward(_))) { return; }
        let Some(first) = self.ast.segs(p.segs).first() else { return; };
        let type_ns = type_ns || p.segs.len() > 1;
        let prog = self.prog.program();
        let pf = &prog.files[self.file as usize];
        let name = pf.seg_text(*first);
        let mut restriction = None;
        let mut forward = false;
        let mut found = false;
        for rib in self.bindings.iter().rev() {
            match rib {
                ValueRib::Constant { reason, repeat } => {
                    if !(*repeat && type_ns) { restriction = Some(*reason); }
                }
                ValueRib::Forward(names) => {
                    if names.iter().any(|n| pf.text(*n) == name) { forward = true; }
                }
                ValueRib::Generic(binding, ty) if *ty == type_ns && pf.text(*binding) == name && pf.hyg_visible(binding.lo, self.ast.seg_name(*first).lo) => { found = true; break; }
                ValueRib::SelfParam if type_ns && name == "Self" => { found = true; break; }
                ValueRib::Binding(binding) if !type_ns && pf.text(*binding) == name && pf.hyg_visible(binding.lo, self.ast.seg_name(*first).lo) => return,
                ValueRib::Module(scope) => {
                    if let Some(sym) = prog.syms.get(name) {
                        if prog.lookup_in_module(*scope, sym, type_ns, &mut Vec::new()).is_some() { return; }
                    }
                }
                _ => {}
            }
        }
        if !found { return; }
        // rustc_resolve late.rs / diagnostics.rs ResolutionError: ParamInNonTrivialAnonConst and
        // ParamInEnumDiscriminant carry no code; the path then resolves to an error
        let message = if forward {
            Some("E0128: generic parameter defaults cannot reference parameters before they are declared")
        } else { restriction.map(|r| match r {
            ConstRestriction::NonTrivial => "generic parameters may not be used in const operations",
            ConstRestriction::Discriminant => "generic parameters may not be used in enum discriminant values",
            ConstRestriction::ParamTy => "E0770: the type of const parameters must not depend on other generic parameters",
        }) };
        if let Some(message) = message {
            let error = if message.starts_with('E') { prog.record_error(self.file, p.lo, "resolve", message.into()) }
                else { prog.record_uncoded_error(self.file, p.lo, "resolve", message.into()) };
            self.prog.report(error);
            if p.lo >= self.owner_lo && !self.restricted.contains(&(p.lo - self.owner_lo)) { self.restricted.push(p.lo - self.owner_lo); }
        }
    }

    /// The impl or trait item that lists `child` in this collector's file version: `parent`'s own
    /// item when its def is in that version. A live edit moves the defs of the items it pairs to
    /// the new version; an item the edit removed keeps its def in the old one, so its parent's
    /// item is the old version's impl or trait that lists it -- never the new version's item
    /// number read in the old version's tree.
    fn container_item(&self, parent: DefId, child: ItemId) -> ItemId {
        let p = self.prog.program().def(parent);
        if p.file == self.file { return p.item; }
        // (an impl in a fn body is in the file's lazily parsed part, whose ids follow the tree's)
        let trees = std::iter::once(self.ast).chain(self.ast.part.get().map(|p| &**p));
        let found = trees.flat_map(|t| t.items.iter().enumerate().map(move |(i, it)| (ItemId(t.base_of(23) + i as u32), it.kind))).find(|&(_, kind)| match kind {
            ItemKind::Impl(r) => self.ast.list(self.ast.row(r).items).contains(&child),
            ItemKind::Trait(r) => self.ast.list(self.ast.row(r).items).contains(&child),
            _ => false,
        });
        match found {
            Some((id, _)) => id,
            None => panic!("item {} of `{}` is listed by no impl or trait of its file version", child.0, self.prog.program().def_path(parent)),
        }
    }

    fn visit_item(&mut self, owner: DefId) -> Result<(), String> {
        let prog = self.prog.program();
        let def = *prog.def(owner);
        if self.legacy {
            let parent = def.parent;
            if parent != crate::program::NO_DEF && matches!(prog.def(parent).kind, DefKind::Trait | DefKind::Impl) {
                let container = self.container_item(parent, def.item);
                self.push_item_generics(container);
            }
            self.push_item_generics(def.item);
        }
        self.visit_item_syntax(owner, def.item, def.kind == DefKind::ForeignFn)
    }
}

impl<'a, S: DefSink> AstDefWalk<'a, S> {
    fn new(prog: S, ast: &'a Ast, file: u32, parent_def: S::Parent, scope: u32) -> Self {
        Self { prog, ast, file, parent_def, scope, expected: None, legacy: false, legacy_attrs: None,
            legacy_names: &NO_NAMES, call_names: Some(Vec::new()), const_ribs: false, bindings: Vec::new(),
            checking_defs: false, creates_defs: false, creates_defs_at: 0, legacy_calls: Default::default(),
            legacy_children: Vec::new(), restricted: Vec::new(), owner_lo: 0, skip_lazy_body: false }
    }

    fn with_parent(&mut self, parent: S::Parent) -> S::Parent {
        std::mem::replace(&mut self.parent_def, parent)
    }

    fn visit_item_syntax(&mut self, owner: S::Parent, item: ItemId, foreign: bool) -> Result<(), String> {
        match self.ast.item(item).kind {
            ItemKind::Fn(sig, _, _) => {
                let walks_body = !(self.skip_lazy_body && is_lazy_fn(self.ast, item));
                let sig = *self.ast.fn_sig(sig);
                self.visit_generics(sig.generics);
                if let Some(SelfParam::Typed(_, ty)) = sig.self_param.get() { self.visit_ty(ty, false); }
                for p in self.ast.list(sig.params) { self.visit_pat(p.pat); self.visit_ty(p.ty, false); self.bind_pat(p.pat); }
                if sig.asyncness && !foreign {
                    // Nightly :270: the written output is inside the return opaque;
                    // the body is inside the desugared coroutine closure.
                    let ret = S::child(self, NodeId::AsyncReturn(item), PreFieldName::None, DefKind::OpaqueTy);
                    let saved = self.with_parent(ret);
                    if let Some(t) = sig.ret.get() { self.visit_ty(t, true); }
                    self.parent_def = saved;
                    if let Some(b) = if walks_body { self.prog.body(self.file, item)? } else { None } {
                        let closure = S::child(self, NodeId::AsyncBody(item), PreFieldName::None, DefKind::Closure);
                        let saved = self.with_parent(closure);
                        self.visit_block(b);
                        self.parent_def = saved;
                    }
                } else {
                    if let Some(t) = sig.ret.get() { self.visit_ty(t, true); }
                    if walks_body { if let Some(b) = self.prog.body(self.file, item)? { self.visit_block(b); } }
                }
            }
            ItemKind::Struct(r) => { let StructItem { generics: g, data } = *self.ast.row(r); self.visit_generics(g); self.visit_variant_data(data); }
            ItemKind::Union(r) => { let UnionItem { generics: g, fields } = *self.ast.row(r); self.visit_generics(g); self.visit_fields(fields); }
            ItemKind::Enum(r) => {
                let EnumItem { generics: g, variants } = *self.ast.row(r);
                self.visit_generics(g);
                for (i, v) in self.ast.list(variants).iter().enumerate() {
                    let vd = self.prog.variant(owner, i);
                    let saved = self.with_parent(vd);
                    self.visit_variant_data(v.data);
                    if let Some(e) = v.disc.get() { self.visit_const(e, Some(ConstRestriction::Discriminant), false); }
                    self.parent_def = saved;
                }
            }
            ItemKind::TypeAlias(r) => {
                let TypeAliasItem { generics, bounds, ty } = *self.ast.row(r);
                self.visit_generics(generics); self.visit_bounds(bounds, true);
                if let Some(t) = ty.get() { self.visit_ty(t, true); }
            }
            ItemKind::Const(ty, _) => {
                if let Some(t) = ty.get() { self.visit_ty(t, false); }
                if let Some(e) = self.prog.initializer(self.file, item)? { self.visit_expr(e); }
            }
            ItemKind::Static(_, ty, _) => {
                self.visit_ty(ty, false);
                if let Some(e) = self.prog.initializer(self.file, item)? { self.visit_expr(e); }
            }
            ItemKind::Trait(r) => {
                let TraitItem { generics, supers, .. } = *self.ast.row(r);
                self.visit_generics(generics); self.visit_bounds(supers, false);
            }
            ItemKind::TraitAlias(r) => {
                let TraitAliasItem { generics, bounds: supers } = *self.ast.row(r);
                self.visit_generics(generics); self.visit_bounds(supers, false);
            }
            ItemKind::Impl(r) => {
                let ImplItem { generics, trait_, self_ty, .. } = *self.ast.row(r);
                self.visit_generics(generics);
                if let Some(p) = trait_.get() { self.visit_path(p, false); }
                self.visit_ty(self_ty, false);
            }
            _ => {}
        }
        Ok(())
    }

    fn visit_variant_data(&mut self, data: VariantData) {
        match data { VariantData::Tuple(f) | VariantData::Struct(f) => self.visit_fields(f), VariantData::Unit => {} }
    }
    fn visit_fields(&mut self, fields: List<FieldDef>) {
        for (i, f) in self.ast.list(fields).iter().enumerate() {
            let name = match f.name.get() {
                Some(id) => PreFieldName::Span(id.lo, id.hi),
                None => PreFieldName::TupleIndex(i as u32),
            };
            let def = S::child(self, NodeId::Field(fields.lo + i as u32), name, DefKind::Field);
            let saved = self.with_parent(def);
            self.visit_ty(f.ty, false);
            if let Some(e) = f.default.get() { self.visit_anon_const(e); }
            self.parent_def = saved;
        }
    }
    fn visit_generics(&mut self, g: Generics) {
        self.visit_generic_params(g.params);
        for p in self.ast.list(g.where_) {
            if let WherePred::Bound { hrtb, ty, bounds } = *p {
                self.visit_generic_params(hrtb); self.visit_ty(ty, false); self.visit_bounds(bounds, false);
            }
        }
    }
    fn visit_generic_params(&mut self, params: List<GenericParam>) {
        for (index, p) in self.ast.list(params).iter().enumerate() {
            match p.kind {
                GenericParamKind::Type(bounds, ty) => {
                    self.visit_bounds(bounds, false);
                    if let Some(t) = ty.get() {
                        let saved = self.bindings.len();
                        self.const_ribs = true;
                        if self.legacy { self.bindings.push(ValueRib::Forward(self.ast.list(params)[index..].iter().map(|p| p.name).collect())); }
                        self.visit_ty(t, false);
                        self.bindings.truncate(saved);
                    }
                }
                GenericParamKind::Const(ty, val) => {
                    self.const_ribs = true;
                    let saved = self.bindings.len();
                    if self.legacy { self.bindings.push(ValueRib::Constant { reason: ConstRestriction::ParamTy, repeat: false }); }
                    self.visit_ty(ty, false);
                    self.bindings.truncate(saved);
                    if let Some(e) = val.get() {
                        if self.legacy { self.bindings.push(ValueRib::Forward(self.ast.list(params)[index..].iter().map(|p| p.name).collect())); }
                        self.visit_anon_const(e);
                        self.bindings.truncate(saved);
                    }
                }
                GenericParamKind::Lifetime(_) => {}
            }
        }
    }
    fn visit_bounds(&mut self, bounds: List<Bound>, opaque: bool) {
        for b in self.ast.list(bounds) {
            match *b {
                Bound::Trait { hrtb, path, .. } => { self.visit_generic_params(hrtb); self.visit_path(path, opaque); }
                Bound::Use(args) => self.visit_args(args, opaque), Bound::Lifetime(_) => {}
            }
        }
    }
    fn visit_path(&mut self, p: Path, opaque: bool) {
        if let Some(q) = self.ast.qself(&p).copied() {
            self.visit_ty(q.ty, opaque);
            if let Some(path) = q.trait_path.get() { self.visit_path(path, opaque); }
        }
        for s in self.ast.segs(p.segs) { self.visit_args(self.ast.seg_args(*s), opaque); }
    }
    fn visit_args(&mut self, args: GenericArgsId, opaque: bool) {
        match self.ast.gargs_kind(args) {
            Some(GenericArgsKind::Angle(args)) => for arg in self.ast.list(args) {
                match arg.kind() {
                    GenericArgKind::Type(t) => {
                        // A bare generic argument is syntactically a type until
                        // resolution chooses the const-parameter namespace.
                        if let Ty::Path(p) = *self.ast.ty(t) {
                            if p.segs.len() == 1 { S::generic_path(self, p, false); }
                        }
                        self.visit_ty(t, opaque);
                    }
                    GenericArgKind::Const(e) => self.visit_anon_const(e),
                    GenericArgKind::Binding(row) => {
                        let row = self.ast.row(row);
                        self.visit_args(row.args, opaque);
                        self.visit_ty(row.ty, opaque);
                    }
                    GenericArgKind::Constraint(row) => {
                        let row = self.ast.row(row);
                        self.visit_args(row.args, opaque);
                        self.visit_bounds(row.bounds, opaque);
                    }
                    GenericArgKind::Lifetime(_) => {}
                }
            },
            Some(GenericArgsKind::Paren(row)) => {
                let ParenArgsRow { inputs: ps, ret: r } = self.ast.row(row);
                for t in self.ast.list(*ps) { self.visit_ty(*t, opaque); }
                if let Some(t) = &r.get() { self.visit_ty(*t, opaque); }
            }
            None => {}
        }
    }
    fn visit_ty(&mut self, ty: TyId, opaque: bool) {
        match *self.ast.ty(ty) {
            Ty::Array(t, n) => { self.visit_ty(t, opaque); self.visit_anon_const(n); }
            Ty::ImplTrait(bs) => {
                if opaque {
                    let def = S::child(self, NodeId::OpaqueTy(ty), PreFieldName::None, DefKind::OpaqueTy);
                    let saved = self.with_parent(def); self.visit_bounds(bs, true); self.parent_def = saved;
                } else { self.visit_bounds(bs, false); }
            }
            Ty::Path(p) => { S::generic_path(self, p, true); self.visit_path(p, opaque); },
            Ty::Ref(_, _, t) | Ty::Ptr(_, t) | Ty::Slice(t) | Ty::Paren(t) => self.visit_ty(t, opaque),
            Ty::Tuple(ts) => for t in self.ast.list(ts) { self.visit_ty(*t, opaque); },
            Ty::Fn(f) => {
                let f = *self.ast.fn_ptr(f); self.visit_generic_params(f.hrtb);
                for t in self.ast.list(f.params) { self.visit_ty(*t, opaque); }
                if let Some(t) = f.ret.get() { self.visit_ty(t, opaque); }
            }
            Ty::DynTrait(bs, _) => self.visit_bounds(bs, opaque),
            Ty::Mac(m) => { let m = *self.ast.row(m); self.visit_mac(m) }
            Ty::Never | Ty::Infer | Ty::ImplicitSelf | Ty::CVarArgs => {}
        }
    }
    fn is_potential_trivial_const_arg(&self, e: ExprId) -> bool {
        // rustc_ast/src/ast.rs:1420-1442: exactly one brace layer.
        let e = match self.ast.expr(e).kind() {
            ExprKind::Block(b, l) if l.is_none() => match self.ast.stmts(b) { [Stmt::Expr(false, e)] => *e, _ => e },
            _ => e,
        };
        match self.ast.expr(e).kind() {
            ExprKind::Path(p) => p.no_qself() && !p.global() && p.segs.len() == 1 && self.ast.gargs(self.ast.seg_args(self.ast.segs(p.segs)[0])).is_none(),
            _ => false,
        }
    }
    fn visit_anon_const(&mut self, e: ExprId) {
        let reason = if self.is_potential_trivial_const_arg(e) { None } else { Some(ConstRestriction::NonTrivial) };
        self.visit_const(e, reason, false);
    }
    fn visit_const(&mut self, e: ExprId, reason: Option<ConstRestriction>, repeat: bool) {
        let def = S::child(self, NodeId::AnonConst(e), PreFieldName::None, DefKind::AnonConst);
        if repeat && !self.checking_defs { self.prog.repeat(def); }
        let ribs = self.bindings.len();
        if reason.is_some() { self.const_ribs = true; }
        if self.legacy { if let Some(reason) = reason { self.bindings.push(ValueRib::Constant { reason, repeat }); } }
        let saved = self.with_parent(def); self.visit_expr(e); self.parent_def = saved;
        self.bindings.truncate(ribs);
    }
    fn visit_block(&mut self, b: BlockId) {
        let bindings = self.bindings.len();
        // rustc_resolve/src/late.rs:885: anonymous consts resolve in their
        // lexical block, including its local items, independently of ownership.
        let saved_scope = self.scope;
        if let Some(scope) = self.prog.block(self.ast, self.file, b) {
            self.scope = scope;
            if self.legacy && !self.checking_defs { self.bindings.push(ValueRib::Module(scope)); }
        }
        for s in self.ast.list(self.ast.block(b).stmts()) {
            match *s {
                Stmt::Let(r) => {
                    let LetStmt { pat, ty, init, else_, .. } = *self.ast.row(r);
                    self.visit_pat(pat); if let Some(t) = ty.get() { self.visit_ty(t, false); }
                    if let Some(e) = init.get() { self.visit_expr(e); } if let Some(b) = else_.get() { self.visit_block(b); }
                    self.bind_pat(pat);
                }
                Stmt::Expr(_, e) => self.visit_expr(e),
                Stmt::Attrs(r) => self.visit_expr(self.ast.row(r).expr),
                Stmt::Item(i) => {
                    if self.checking_defs {
                        if !self.creates_defs { self.creates_defs_at = self.ast.item(i).lo; }
                        self.creates_defs = true; continue;
                    }
                    if !self.legacy {
                        self.prog.reparent(self.file, i, self.parent_def);
                    }
                }
                Stmt::Empty => {}
            }
        }
        self.scope = saved_scope;
        self.bindings.truncate(bindings);
    }
    fn visit_pat(&mut self, p: PatId) {
        match *self.ast.pat(p) {
            Pat::Ident { sub, .. } if let Some(p) = sub.get() => self.visit_pat(p),
            Pat::Ref(_, p) | Pat::Paren(p) | Pat::Box(p) => self.visit_pat(p),
            Pat::Lit(e) => self.visit_expr(e),
            Pat::Range(a, b, _) => { if let Some(e) = a.get() { self.visit_expr(e); } if let Some(e) = b.get() { self.visit_expr(e); } }
            Pat::Path(p) => self.visit_path(p, false),
            Pat::TupleStruct(r) => {
                let row = self.ast.row(r);
                self.visit_path(row.path, false);
                for p in self.ast.list(row.fields) { self.visit_pat(*p); }
            }
            Pat::Struct(r) => {
                let row = self.ast.row(r);
                self.visit_path(row.path, false);
                for f in self.ast.list(row.fields()) { self.visit_pat(f.pat); }
            }
            Pat::Tuple(ps) | Pat::Slice(ps) | Pat::Or(ps) => for p in self.ast.list(ps) { self.visit_pat(*p); },
            Pat::Mac(m) => { let m = *self.ast.row(m); self.visit_mac(m) }
            Pat::Wild | Pat::Rest | Pat::Ident { .. } => {}
        }
    }
    fn visit_expr(&mut self, e: ExprId) {
        if self.checking_defs && self.creates_defs { return; }
        match self.ast.expr(e).kind() {
            ExprKind::Repeat(v, n) => {
                self.visit_expr(v);
                let reason = if self.is_potential_trivial_const_arg(n) { None } else { Some(ConstRestriction::NonTrivial) };
                self.visit_const(n, reason, true);
            }
            ExprKind::ConstBlock(b) => {
                let def = S::child(self, NodeId::InlineConst(e), PreFieldName::None, DefKind::AnonConst);
                let saved = self.with_parent(def); self.visit_block(b); self.parent_def = saved;
            }
            ExprKind::Closure(row) => {
                let ClosureRow { params, ret, body, .. } = *self.ast.row(row);
                let def = S::child(self, NodeId::Closure(e), PreFieldName::None, DefKind::Closure);
                let saved = self.with_parent(def);
                let bindings = self.bindings.len();
                for p in self.ast.list(params) { self.visit_pat(p.pat); if let Some(t) = p.ty.get() { self.visit_ty(t, false); } self.bind_pat(p.pat); }
                if let Some(t) = ret.get() { self.visit_ty(t, false); } self.visit_expr(body); self.parent_def = saved;
                self.bindings.truncate(bindings);
            }
            ExprKind::Async(_, b) => {
                let def = S::child(self, NodeId::Closure(e), PreFieldName::None, DefKind::Closure);
                let saved = self.with_parent(def);
                self.visit_block(b); self.parent_def = saved;
            }
            ExprKind::Path(p) => { S::generic_path(self, p, false); self.visit_path(p, false); },
            ExprKind::Unary(_, x) | ExprKind::Field(x, _) | ExprKind::TupleField(x, _) |
            ExprKind::AddrOf(_, _, x) | ExprKind::Try(x) | ExprKind::Await(x) | ExprKind::Paren(x) | ExprKind::Box(x) => self.visit_expr(x),
            ExprKind::Binary(_, a, b) | ExprKind::Assign(a, b) | ExprKind::AssignOp(_, a, b) | ExprKind::Index(a, b) => { self.visit_expr(a); self.visit_expr(b); }
            ExprKind::Call(f, args) => {
                if self.legacy && !self.checking_defs { S::legacy_call(self, e, f, args); }
                if !self.checking_defs && self.call_names.is_some() { self.note_call_name(f); }
                self.visit_expr(f); for e in self.ast.list(args) { self.visit_expr(*e); }
            }
            ExprKind::MethodCall(recv, row) => {
                let MethodCallRow { seg, args } = *self.ast.row(row);
                let turbofish = self.ast.seg_args(seg);
                self.visit_expr(recv); self.visit_args(turbofish, false); for e in self.ast.list(args) { self.visit_expr(*e); }
            }
            ExprKind::Cast(e, t) => { self.visit_expr(e); self.visit_ty(t, false); }
            ExprKind::Block(b, _) | ExprKind::Unsafe(b) | ExprKind::TryBlock(b) | ExprKind::Loop(b, _) => self.visit_block(b),
            // rustc_resolve/src/late.rs:4080-4097,4275,5365-5403: initializer
            // before bindings; condition bindings live in the then/body rib only.
            ExprKind::If(e, b, other) => {
                let bindings = self.bindings.len();
                self.visit_expr(e); self.visit_block(b); self.bindings.truncate(bindings);
                if let Some(e) = other.get() { self.visit_expr(e); }
            }
            ExprKind::Let(p, e) if !self.legacy => { self.visit_pat(p); self.visit_expr(e); }
            ExprKind::Let(p, e) => { self.visit_expr(e); self.visit_pat(p); self.bind_pat(p); }
            ExprKind::Match(e, arms) => {
                self.visit_expr(e);
                for a in self.ast.list(arms) {
                    let bindings = self.bindings.len();
                    self.visit_pat(a.pat); self.bind_pat(a.pat);
                    if let Some(e) = a.guard.get() { self.visit_expr(e); } self.visit_expr(a.body);
                    self.bindings.truncate(bindings);
                }
            }
            ExprKind::While(row) => {
                let WhileRow { cond: e, body: b, .. } = *self.ast.row(row);
                let bindings = self.bindings.len(); self.visit_expr(e); self.visit_block(b); self.bindings.truncate(bindings);
            }
            ExprKind::For(row) if !self.legacy => { let ForRow { pat: p, iter: e, body: b, .. } = *self.ast.row(row); self.visit_pat(p); self.visit_expr(e); self.visit_block(b); }
            ExprKind::For(row) => {
                let ForRow { pat: p, iter: e, body: b, .. } = *self.ast.row(row);
                self.visit_expr(e); let bindings = self.bindings.len();
                self.visit_pat(p); self.bind_pat(p); self.visit_block(b); self.bindings.truncate(bindings);
            }
            ExprKind::Break(_, v) | ExprKind::Return(v) | ExprKind::Yield(v) => if let Some(e) = v.get() { self.visit_expr(e); },
            ExprKind::Tuple(es) | ExprKind::Array(es) => for e in self.ast.list(es) { self.visit_expr(*e); },
            ExprKind::Struct(row) => {
                let row = self.ast.row(row);
                let StructRow { path: p, base, .. } = *row;
                let fs = row.fields();
                self.visit_path(p, false); for f in self.ast.list(fs) { self.visit_expr(f.expr); }
                if let Some(e) = base.get() { self.visit_expr(e); }
            }
            ExprKind::Range(a, b, _) => { if let Some(e) = a.get() { self.visit_expr(e); } if let Some(e) = b.get() { self.visit_expr(e); } }
            ExprKind::Mac(m) => { let m = *self.ast.row(m); self.visit_mac(m) }
            ExprKind::Lit(_) | ExprKind::Continue(_) | ExprKind::Underscore => {}
        }
    }
    fn bind_pat(&mut self, p: PatId) {
        if !self.legacy || self.checking_defs { return; }
        match *self.ast.pat(p) {
            Pat::Ident { name, sub, .. } => {
                self.bindings.push(ValueRib::Binding(name));
                if let Some(p) = sub.get() { self.bind_pat(p); }
            }
            Pat::Ref(_, p) | Pat::Paren(p) | Pat::Box(p) => self.bind_pat(p),
            Pat::TupleStruct(r) => for &p in self.ast.list(self.ast.row(r).fields) { self.bind_pat(p); },
            Pat::Tuple(ps) | Pat::Slice(ps) | Pat::Or(ps) => {
                for &p in self.ast.list(ps) { self.bind_pat(p); }
            }
            Pat::Struct(r) => for f in self.ast.list(self.ast.row(r).fields()) { self.bind_pat(f.pat); },
            _ => {}
        }
    }

    /// The name lower_legacy_call looks up for a call of `callee`, if it gets that far.
    fn note_call_name(&mut self, callee: ExprId) {
        let ExprKind::Path(path) = self.ast.expr(callee).kind() else { return; };
        if !path.no_qself() { return; }
        let Some(last) = self.ast.segs(path.segs).last() else { return; };
        if self.ast.gargs(self.ast.seg_args(*last)).is_some() { return; }
        S::call(self, self.ast.seg_name(*last));
    }
}

impl<S: LiveSink> AstDefWalk<'_, S> {
    fn lower_legacy_call(&mut self, call: ExprId, callee: ExprId, args: List<ExprId>) {
        if self.legacy_calls.contains_key(&call) { return; }
        let ExprKind::Path(path) = self.ast.expr(callee).kind() else { return; };
        if !path.no_qself() { return; }
        let segments = self.ast.segs(path.segs);
        let Some(last) = segments.last() else { return; };
        if self.ast.gargs(self.ast.seg_args(*last)).is_some() { return; }
        let prog = self.prog.program();
        {
            let pf = &prog.files[self.file as usize];
            let text = pf.seg_text(*last);
            let text = text.strip_prefix("r#").unwrap_or(text);
            if !prog.syms.get(text).is_some_and(|s| self.legacy_names.contains(&s)) { return; }
        }
        let segs = crate::program::path_segs(prog, self.file, &path);
        // rustc_resolve/src/lib.rs:2627-2655 consumes a fully resolved value path.
        let target = if segs.len() == 1 && !path.global() {
            let pf = &prog.files[self.file as usize];
            let mut item = None;
            for rib in self.bindings.iter().rev() {
                match rib {
                    ValueRib::Binding(binding) => {
                        if pf.text(*binding) == pf.seg_text(*last) && pf.hyg_visible(binding.lo, self.ast.seg_name(*last).lo) { return; }
                    }
                    ValueRib::Generic(binding, false) if pf.text(*binding) == pf.seg_text(*last) => return,
                    ValueRib::Generic(..) | ValueRib::SelfParam | ValueRib::Constant { .. } | ValueRib::Forward(_) => {},
                    ValueRib::Module(scope) => {
                        if let Some(d) = prog.lookup_in_module(*scope, segs[0].1, false, &mut Vec::new()) {
                            item = Some(d); break;
                        }
                    }
                }
            }
            item.or_else(|| prog.lookup_in_scope(self.scope, segs[0].1, false))
        } else {
            let Some(parent) = prog.resolve_mod_path(self.scope, path.global(), &segs[..segs.len()-1], false, false) else { return; };
            prog.lookup_in_container(parent, segs[segs.len()-1].1, false)
        };
        let Some(target) = target else { return; };
        let def = prog.def(target);
        if !matches!(def.kind, DefKind::Fn | DefKind::AssocFn) || def.krate == self.prog.def_krate(self.parent_def) { return; }
        let Some(positions) = self.legacy_attrs.and_then(|attrs| attrs.get(&target)).cloned() else { return; };
        let mut split = LegacyConstArgs { callee: target, positions, const_args: Vec::new(), value_args: Vec::new(), invalid: false };
        for (index, &arg) in self.ast.list(args).iter().enumerate() {
            if split.positions.contains(&(index as u32)) {
                let child = S::child(self, NodeId::AnonConst(arg), PreFieldName::None, DefKind::AnonConst);
                self.legacy_children.push((arg, child));
                // WillCreateDefIdsVisitor (expr.rs:90-109) uses the same AST walk;
                // the checking mode records definition-producing nodes without installing them.
                self.checking_defs = true; self.creates_defs = false; self.creates_defs_at = self.ast.expr(arg).lo;
                self.visit_expr(arg);
                self.checking_defs = false;
                // (once per call, at the node that creates the definition: InvalidLegacyConstGenericArg)
                if self.creates_defs && !split.invalid {
                    let error = self.prog.program().record_uncoded_error(self.file, self.creates_defs_at, "resolve",
                        "invalid argument to a legacy const generic: cannot have const blocks, closures, async blocks or items".into());
                    self.prog.report(error);
                    split.invalid = true;
                }
                self.visit_anon_const(arg);
                split.const_args.push(arg);
            } else { split.value_args.push(arg); }
        }
        self.legacy_calls.insert(call, split);
    }

}

impl<S: DefSink> AstDefWalk<'_, S> {
    fn visit_mac(&mut self, m: MacCall) {
        if self.prog.skip_macro() || m.args == NO_MAC_ARGS { return; }
        let args = *self.ast.mac_arg(m.args);
        for e in self.ast.list(args.exprs) { self.visit_expr(*e); }
        if let Some(p) = args.pat.get() { self.visit_pat(p); } if let Some(e) = args.guard.get() { self.visit_expr(e); }
        if let Some(asm) = args.asm.get() {
            for op in self.ast.list(asm.ops) {
                if let Some(e) = op.input.get() { if op.dir == AsmDir::Const { self.visit_anon_const(e); } else { self.visit_expr(e); } }
                if let Some(e) = op.output.get() { self.visit_expr(e); }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Collect the same prepared AST with and without the worker result. Compare IDs as
    /// numbers (including symbols), so differences in allocation order are observable.
    fn pre_defs_parity(source: &str, label: &str) -> (Program, FilePreDefs) {
        let session = std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(&session, &[]);
        let root = std::env::temp_dir().join(format!("relax-pre-defs-{label}-{}.rs", std::process::id()));
        std::fs::write(&root, "#![no_std]").unwrap();
        let collect = |use_plan: bool| {
            let mut p = Program::new(&session);
            let k = p.load_crate("defs", root.to_str().unwrap(), 2021, cfg.clone(), vec![]).unwrap();
            let m = p.crates[k as usize].root_mod;
            let file = p.files.len() as u32;
            let mut pf = crate::parser::parse_owned(&session, source.as_bytes().to_vec(), 2021).unwrap();
            crate::program::prepare_file(&mut pf, &cfg);
            if pf.lazy.is_some() { let _ = pf.part(&cfg); }
            let plans = std::sync::Arc::new(scan_file_defs(&pf, &cfg));
            if use_plan { p.file_pre_defs.insert(file, plans.clone()); }
            assert_eq!(p.add_generated_file("defs.rs", pf, k, m).unwrap(), file);
            (p, plans)
        };
        let (live, _) = collect(false);
        let (mut replay, plans) = collect(true);
        assert_eq!(live.defs.len(), replay.defs.len());
        for (i, (a, b)) in live.defs.iter().zip(&replay.defs).enumerate() {
            let fields = |d: &Def| (d.kind, d.name, d.parent, d.file, d.item, d.sub, d.is_pub, d.krate, d.scope);
            assert_eq!(fields(a), fields(b), "DefId {i}");
            assert_eq!(live.syms.str(a.name), replay.syms.str(b.name));
        }
        macro_rules! same_map {
            ($field:ident) => {
                assert_eq!(replay.$field.iter().collect::<std::collections::BTreeMap<_, _>>(),
                    live.$field.iter().collect::<std::collections::BTreeMap<_, _>>(), stringify!($field))
            };
        }
        same_map!(def_disambiguators);
        same_map!(node_id_to_def_id);
        same_map!(def_id_to_node_id);
        same_map!(opaque_types_defined_by);
        same_map!(child_definitions);
        assert_eq!(replay.repeat_expr_counts.iter().collect::<std::collections::BTreeSet<_>>(),
            live.repeat_expr_counts.iter().collect::<std::collections::BTreeSet<_>>());
        assert_eq!(replay.legacy_call_names, live.legacy_call_names);
        replay.file_pre_defs.clear();
        std::fs::remove_file(root).unwrap();
        (replay, std::sync::Arc::try_unwrap(plans).unwrap())
    }

    #[test]
    fn chk2_pre_defs_bit_exact_defid_parity() {
        let (prog, plans) = pre_defs_parity(r#"
            trait Tr { fn f(&self); }
            struct S { r#type: [u8; 3] }
            struct Tuple(u8, [u16; 2]);
            enum E { A = 4, B(u8), C { field: u32 } }
            impl Tr for S { fn f(&self) { called(); } }
            fn called() {}
            async fn go<const N: usize>() -> impl Tr {
                let _ = [0; N];
                let _ = || { fn nested() {} nested(); let _ = || 2; };
                S { r#type: [0; 3] }
            }
        "#, "rich");
        assert!(plans.items.iter().all(|i| matches!(i, PreItemDefs::Ready(_))));
        assert!(!prog.repeat_expr_counts.is_empty() && !prog.opaque_types_defined_by.is_empty());
        assert!(plans.items.iter().any(|i| matches!(i, PreItemDefs::Ready(p) if !p.reparent_items.is_empty())));
        assert!(prog.legacy_call_names.values().any(|names| !names.is_empty()));
    }

    #[test]
    fn chk2_pre_defs_macro_fallback_exact() {
        let (p, plans) = pre_defs_parity(r#"
            macro_rules! expr { () => { || 3 }; }
            #[derive(Clone)] struct S(u8);
            fn uses_expr() { let _ = expr!(); }
            fn uses_items() { make_items!(); }
            fn plain() { let _ = || 2; }
        "#, "macros");
        let pf = p.files.last().unwrap();
        for name in ["S", "uses_expr", "uses_items", "plain"] {
            let i = pf.ast.items.iter().position(|it| pf.text(it.name) == name).unwrap();
            assert_eq!(matches!(plans.items[i], PreItemDefs::NeedsWalk), name != "plain", "{name}");
        }
    }

    #[test]
    fn definitions_have_parent_owned_identities() {
        let dir = std::env::temp_dir().join(format!("relax-def-collector-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lib.rs");
        std::fs::write(&path, br#"#![no_std]
            trait Tr { type Item; }
            fn f<const N: usize>() -> impl Tr<Item = impl Tr> {
                let _: [u8; N + 1];
                let _ = [0; 3];
                let _ = const { 1 + 2 };
                let _ = || { let _: [u8; 5]; };
                let _ = async { let _: [u8; 6]; };
                loop {}
            }
            async fn g() -> impl Tr { loop {} }
            struct S { a: [u8; 2], b: [u8; 4] }
            enum E { A = 1, B = 2 }
            fn h() { let _: [u8; const { 2 }]; f::<{ 1 + 2 }>(); }
        "#).unwrap();
        let mut prog = Program::new(&std::sync::Arc::new(crate::Session::default()));
        let cfg = crate::cfg::CfgSet::host(&prog.session, &[]);
        prog.load_crate("defs", path.to_str().unwrap(), 2021, cfg, vec![]).unwrap();
        let mut opaque = Vec::new();
        let mut anon = Vec::new();
        for (i, d) in prog.defs.iter().enumerate() {
            if d.kind == DefKind::OpaqueTy { opaque.push(DefId(i as u32)); }
            if d.kind == DefKind::AnonConst { anon.push(DefId(i as u32)); }
        }
        assert_eq!(opaque.len(), 4); // f + nested, g's future + output
        assert_eq!(anon.len(), 12);
        assert_eq!(opaque.iter().filter(|d| prog.def(prog.def(**d).parent).kind == DefKind::OpaqueTy).count(), 2);
        assert_eq!(anon.iter().filter(|d| prog.def(prog.def(**d).parent).kind == DefKind::Closure).count(), 2);
        assert_eq!(anon.iter().filter(|d| prog.def(prog.def(**d).parent).kind == DefKind::Field).count(), 2);
        assert_eq!(anon.iter().filter(|d| prog.def(prog.def(**d).parent).kind == DefKind::Variant).count(), 2);
        let mut paths = crate::fxhash::HashSet::default();
        for d in opaque.iter().chain(&anon) { assert!(paths.insert(prog.def_path(*d))); }
        let mut nested_inline = false;
        for (&(_, node), &inline) in &prog.node_id_to_def_id {
            if let NodeId::InlineConst(_) = node {
                let outer = prog.def(inline).parent;
                if prog.def(outer).kind == DefKind::AnonConst {
                    assert_ne!(outer, inline);
                    nested_inline = true;
                }
            }
        }
        assert!(nested_inline);
        for (&key, &def) in &prog.node_id_to_def_id { assert_eq!(prog.def_id_to_node_id.get(&def), Some(&key)); }
        let before = prog.defs.len();
        for d in 0..before { if prog.def(DefId(d as u32)).kind == DefKind::Fn { collect_definitions(&mut prog, DefId(d as u32)).unwrap(); } }
        assert_eq!(prog.defs.len(), before);
        let files = prog.current_source_module_files(|_| true).into_iter().collect();
        let new = prog.recollect_check_crate(0, files).unwrap();
        assert!(!new.is_empty());
        for (&key, &d) in &prog.node_id_to_def_id {
            assert_eq!(prog.def_id_to_node_id.get(&d), Some(&key));
            assert!(matches!(prog.def(d).kind, DefKind::AnonConst | DefKind::OpaqueTy | DefKind::Closure | DefKind::Field));
            assert!(d.0 as usize >= before);
        }
        std::fs::remove_file(path).unwrap(); std::fs::remove_dir(dir).unwrap();
    }
}

#[cfg(test)]
mod legacy_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn legacy_const_generics_resolve_before_publishing_definitions() {
        let dir = std::env::temp_dir().join(format!("relax-legacy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dep = dir.join("dep.rs");
        let root = dir.join("lib.rs");
        std::fs::write(&dep, r#"#![no_std]
            #[rustc_legacy_const_generics(1)] pub fn f<const N: i32>(x: i32) -> i32 { x + N }
        "#).unwrap();
        std::fs::write(&root, r#"#![no_std]
            use dep::f as alias;
            fn renamed() { alias(1, 2 + 3); }
            fn qualified() { dep::f(1, -2); }
            fn explicit() { alias::<3>(1); }
            fn local_binding() { let alias = |x, y| x + y; alias(1, 2); }
            fn param(alias: fn(i32, i32)) { alias(1, 2); }
            fn nested() { let _ = || alias(1, 2); }
            fn inner_item() { let alias = |x, y| x + y; { use dep::f as alias; alias(1, 2); } }
            fn let_init() { let alias = alias(1, 2); }
            fn branch() { if let Some(alias) = None { alias(1, 2); } else { alias(1, 2); } }
            fn local_crate() { own(1, 2); }
            #[rustc_legacy_const_generics(1)] fn own<const N: i32>(x: i32) {}
            fn reject_closure() { alias(1, (|| 2)()); }
            fn reject_const() { alias(1, const { 2 }); }
            fn reject_item() { alias(1, { const C: i32 = 2; C }); }
            fn reject_repeat() { alias(1, [2; 1][0]); }
        "#).unwrap();
        let mut prog = Program::new(&Arc::new(crate::Session::default()));
        let cfg = crate::cfg::CfgSet::host(&prog.session, &[]);
        let dependency = prog.load_crate("dep", dep.to_str().unwrap(), 2021, cfg.clone(), vec![]).unwrap();
        let sym = prog.syms.intern("dep");
        let krate = prog.load_crate("test", root.to_str().unwrap(), 2021, cfg, vec![(sym, dependency)]).unwrap();
        prog.resolve_imports();
        let mut names = Vec::new();
        let mut rejected = 0;
        for result in prog.legacy_const_args.values() {
            let file = result.file;
            for split in result.calls.values() {
                assert_eq!(split.positions, vec![1]);
                assert_eq!(split.value_args.len(), 1);
                assert_eq!(split.const_args.len(), 1);
                let d = prog.node_id_to_def_id[&(file, NodeId::AnonConst(split.const_args[0]))];
                assert_eq!(prog.def(d).krate, krate);
                let mut owner = prog.def(d).parent;
                while prog.def(owner).kind == DefKind::Closure { owner = prog.def(owner).parent; }
                names.push(prog.name(owner).to_string());
                if split.invalid { rejected += 1; }
            }
        }
        names.sort();
        assert_eq!(names, ["branch", "inner_item", "let_init", "nested", "qualified", "reject_closure", "reject_const", "reject_item", "reject_repeat", "renamed"]);
        assert_eq!(rejected, 4);
        assert_eq!(prog.errors.len(), 4, "{:?}", prog.errors);
        let count = prog.defs.len();
        lower_legacy_const_generics(&mut prog);
        assert_eq!(prog.defs.len(), count);
        assert_eq!(prog.errors.len(), 4);
        std::fs::remove_file(dep).unwrap();
        std::fs::remove_file(root).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}

#[cfg(test)]
mod legacy_attribute_tests {
    use crate::program::Program;
    #[test]
    fn legacy_attribute_indices_and_arity() {
        let dir = std::env::temp_dir().join(format!("relax-legacy-attributes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lib.rs");
        std::fs::write(&path, r#"#![no_std]
            #[rustc_legacy_const_generics(2)] fn out_of_bounds<const N: i32>(x: i32) {}
            #[rustc_legacy_const_generics(0)] fn arity<const N: i32, const M: i32>() {}
            #[rustc_legacy_const_generics(0)] fn type_param<T>() {}
            #[rustc_legacy_const_generics(0u8)] fn suffix<const N: i32>() {}
            #[rustc_legacy_const_generics()] fn empty() {}
            #[rustc_legacy_const_generics(0x0)] fn valid<const N: i32>() {}
        "#).unwrap();
        let mut prog = crate::program::Program::new(&std::sync::Arc::new(crate::Session::default()));
        let cfg = crate::cfg::CfgSet::host(&prog.session, &[]);
        prog.load_crate("attrs", path.to_str().unwrap(), 2021, cfg, vec![]).unwrap();
        prog.resolve_imports();
        assert_eq!(prog.errors.len(), 5, "{:?}", prog.errors);
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
    #[test]
    fn round34_constant_ribs() {
        let dir = std::env::temp_dir().join(format!("relax-constant-ribs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lib.rs");
        std::fs::write(&path, br#"#![no_std]
            struct A<const N: usize>;
            struct Defaults<const N: usize = 2, const M: usize = N>;
            fn bare<const N: usize>(_: A<{ N }>) {}
            fn inline<const N: usize>() { let _ = const { N + 1 }; }
            fn repeat_type<T>() { let _ = [0; size_of::<T>()]; }
            fn shadow<const N: usize>() { let _ = [0; { const N: usize = 3; N + 1 }]; }
            fn op<const N: usize>() -> [u8; N + 1] { loop {} }
            fn ty<T>() -> [u8; size_of::<T>()] { loop {} }
            fn repeat<const N: usize>() { let _ = [0; N + 1]; }
            struct BadDefault<const N: usize, const M: usize = {N + 1}>;
            struct Forward<const N: usize = M, const M: usize = 2>;
            struct ParamTy<T, const N: T>(T);
            enum E<const N: usize> { A = N as isize }
            const fn id<const N: usize>() -> usize { N }
            fn nested_arg<const N: usize>() -> [u8; id::<N>()] { loop {} }
        "#).unwrap();
        let mut prog = Program::new(&std::sync::Arc::new(crate::Session::default()));
        let cfg = crate::cfg::CfgSet::host(&prog.session, &[]);
        prog.load_crate("ribs", path.to_str().unwrap(), 2021, cfg, vec![]).unwrap();
        prog.resolve_imports();
        assert_eq!(prog.errors.iter().filter(|e| e.contains("generic parameters may not be used in const operations")).count(), 5, "{:?}", prog.errors);
        assert_eq!(prog.errors.iter().filter(|e| e.contains("E0128")).count(), 1, "{:?}", prog.errors);
        assert_eq!(prog.errors.iter().filter(|e| e.contains("E0770")).count(), 1, "{:?}", prog.errors);
        assert_eq!(prog.errors.iter().filter(|e| e.contains("enum discriminant")).count(), 1, "{:?}", prog.errors);
        assert_eq!(prog.repeat_expr_counts.len(), 3);
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

}

crate::collected_enum!(NodeId; 0 => AnonConst(e), 1 => InlineConst(e), 2 => OpaqueTy(t), 3 => AsyncReturn(i), 4 => AsyncBody(i), 5 => Closure(e), 6 => Field(n));
crate::collected_fields!(LegacyConstArgs, callee, positions, const_args, value_args, invalid);

impl crate::crate_image::Codec for LegacyOwner {
    fn put(&self, w: &mut Vec<u8>) {
        let flags = (!self.ranges.is_empty() as u8)
            | ((!self.calls.is_empty() as u8) << 1)
            | ((!self.children.is_empty() as u8) << 2)
            | ((!self.restricted.is_empty() as u8) << 3);
        flags.put(w);
        crate::collected::put_var(w, self.file as u64);
        if !self.ranges.is_empty() { self.ranges.put(w); }
        if !self.calls.is_empty() { self.calls.put(w); }
        if !self.children.is_empty() { self.children.put(w); }
        if !self.restricted.is_empty() { self.restricted.put(w); }
    }
    fn get(r: &mut crate::crate_image::Decode<'_>) -> Option<Self> {
        let flags = u8::get(r)?;
        if flags & !0x0f != 0 { return None; }
        let file = u32::try_from(crate::collected::get_var(r)?).ok()?;
        let ranges = if flags & 1 != 0 { crate::crate_image::Codec::get(r)? } else { Vec::new() };
        let calls = if flags & 2 != 0 { crate::crate_image::Codec::get(r)? } else { Default::default() };
        let children = if flags & 4 != 0 { crate::crate_image::Codec::get(r)? } else { Vec::new() };
        let restricted = if flags & 8 != 0 { crate::crate_image::Codec::get(r)? } else { Vec::new() };
        Some(Self { file, ranges, calls, children, restricted })
    }
}

#[cfg(test)]
mod round45_tests {
    use super::*;
    use std::sync::Arc;

    fn pairs(prog: &Program, old: u32, next: &crate::program::FileVersion) -> Vec<(u32, u32)> {
        assert_eq!(prog.files[old as usize].ast.items.len(), next.pf.ast.items.len());
        (0..next.pf.ast.items.len() as u32).map(|i| (i, i)).collect()
    }
    fn owner(prog: &Program, name: &str) -> DefId {
        *prog.collected_definitions.iter().find(|&&d| prog.name(d) == name).unwrap()
    }
    fn setup(label: &str, source: &str, extra: Option<&str>) -> (Program, std::path::PathBuf, u32) {
        let dir = std::env::temp_dir().join(format!("relax-r45-{label}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dep = dir.join("dep.rs");
        let root = dir.join("lib.rs");
        std::fs::write(&dep, "#![no_std] #[rustc_legacy_const_generics(1)] pub fn f<const N: i32>(x: i32) -> i32 { x + N } pub fn g(x: i32, y: i32) -> i32 { x + y }").unwrap();
        std::fs::write(&root, source).unwrap();
        if let Some(extra) = extra { std::fs::write(dir.join("inner.rs"), extra).unwrap(); }
        let mut prog = Program::new(&Arc::new(crate::Session::default()));
        let cfg = crate::cfg::CfgSet::host(&prog.session, &[]);
        let dep = prog.load_crate("dep", dep.to_str().unwrap(), 2021, cfg.clone(), vec![]).unwrap();
        let sym = prog.syms.intern("dep");
        let krate = prog.load_crate("test", root.to_str().unwrap(), 2021, cfg, vec![(sym, dep)]).unwrap();
        prog.resolve_imports();
        assert!(prog.errors.is_empty(), "{:?}", prog.errors);
        let file = prog.mods[prog.crates[krate as usize].root_mod as usize].file;
        (prog, dir, file)
    }
    fn cleanup(dir: std::path::PathBuf) {
        std::fs::remove_file(dir.join("lib.rs")).unwrap();
        std::fs::remove_file(dir.join("dep.rs")).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn body_owner_count_coordinates_children_and_rollback() {
        let source = "#![no_std] fn a() { dep::f(1, 2); } fn b() { dep::f(3, 4); } trait Tr { fn get() -> impl Tr; } struct S; impl Tr for S { fn get() -> impl Tr { S } }";
        let (mut prog, dir, old) = setup("body", source, None);
        let a = owner(&prog, "a");
        let b = owner(&prog, "b");
        let untouched = owner(&prog, "f");
        let saved = prog.legacy_const_args.clone();
        let rpitit = crate::crate_image::encode(&prog.impl_trait_in_trait_data);
        let associated = crate::crate_image::encode(&prog.associated_types_for_impl_traits);
        let a_child = saved[&a].children[0].1;
        let b_child = saved[&b].children[0].1;
        let src = source.replace("dep::f(1, 2);", "let x = 5; dep::f(x, 6);");
        let v = prog.parse_version(old, dir.join("lib.rs").to_str().unwrap(), src.into_bytes()).unwrap();
        let pairs = pairs(&prog, old, &v);
        let new = prog.commit_body_version(v, &pairs).unwrap();
        assert_eq!(prog.lower_body_declarations(&[a], &[new]), 1);
        assert!(Arc::ptr_eq(&saved[&untouched], &prog.legacy_const_args[&untouched]));
        assert_eq!(prog.legacy_const_args[&a].children[0].1, a_child);
        assert_eq!(prog.legacy_const_args[&b].children[0].1, b_child);
        let b_result = &prog.legacy_const_args[&b];
        assert_eq!(b_result.file, new);
        let (&call, split) = b_result.calls.iter().next().unwrap();
        assert!(prog.legacy_const_call(b, new, call).is_some());
        let e = prog.files[new as usize].ast.expr(split.const_args[0]);
        assert_eq!(prog.files[new as usize].bytes(e.lo, prog.files[new as usize].ast.expr_hi(split.const_args[0])), b"4");
        assert_eq!(prog.node_id_to_def_id[&(new, NodeId::AnonConst(split.const_args[0]))], b_child);
        assert_eq!(crate::crate_image::encode(&prog.impl_trait_in_trait_data), rpitit);
        assert_eq!(crate::crate_image::encode(&prog.associated_types_for_impl_traits), associated);
        prog.revert_version(old, new, &pairs);
        assert_eq!(crate::crate_image::encode(&prog.legacy_const_args), crate::crate_image::encode(&saved));
        assert!(Arc::ptr_eq(&saved[&a], &prog.legacy_const_args[&a]));
        for d in [a, b] {
            for &(e, child) in &saved[&d].children {
                assert_eq!(prog.node_id_to_def_id[&(old, NodeId::AnonConst(e))], child);
                assert_eq!(prog.def_id_to_node_id[&child], (old, NodeId::AnonConst(e)));
            }
        }
        assert_eq!(crate::crate_image::encode(&prog.impl_trait_in_trait_data), rpitit);
        cleanup(dir);
    }

    #[test]
    fn changed_body_keeps_constant_restrictions_and_refusal_state() {
        let source = "#![no_std] fn a<const N: usize>() { let _ = [0; N]; } fn b() { dep::f(3, 4); }";
        let (mut prog, dir, old) = setup("restrictions", source, None);
        let a = owner(&prog, "a");
        let before = crate::crate_image::encode(&prog.legacy_const_args);
        for text in [source.replace("[0; N]", "[0; N + 1]"), source.replace("[0; N]", "[1; N]")] {
            let v = prog.parse_version(old, dir.join("lib.rs").to_str().unwrap(), text.as_bytes().to_vec()).unwrap();
            let pairs = pairs(&prog, old, &v);
            let new = prog.commit_body_version(v, &pairs).unwrap();
            assert_eq!(prog.lower_body_declarations(&[a], &[new]), 1);
            if text.contains("N + 1") {
                assert!(prog.errors.iter().any(|e| e.contains("generic parameters may not be used in const operations")));
            } else { assert!(prog.errors.is_empty(), "{:?}", prog.errors); }
            prog.revert_version(old, new, &pairs);
            assert!(prog.errors.is_empty());
            assert_eq!(crate::crate_image::encode(&prog.legacy_const_args), before);
        }
        cleanup(dir);
    }

    #[test]
    fn restored_children_reserve_ids_for_later_resolution_changes() {
        let source = "#![no_std] use dep::g as alias; mod inner;";
        let inner = "pub fn b() { dep::f(1, 2); crate::alias(3, 4); }";
        let (mut prog, dir, root) = setup("child-counter", source, Some(inner));
        let b = owner(&prog, "b");
        let old = prog.def(b).file;
        let child = prog.legacy_const_args[&b].children[0].1;
        let v = prog.parse_version(old, dir.join("inner.rs").to_str().unwrap(), inner.replace("(1, 2)", "(5, 6)").into_bytes()).unwrap();
        let body_pairs = pairs(&prog, old, &v);
        let new = prog.commit_body_version(v, &body_pairs).unwrap();
        prog.lower_body_declarations(&[b], &[new]);
        prog.revert_version(old, new, &body_pairs);
        let v = prog.parse_version(root, dir.join("lib.rs").to_str().unwrap(), source.replace("dep::g as alias", "dep::f as alias").into_bytes()).unwrap();
        let pairs = pairs(&prog, root, &v);
        let use_item = prog.files[root as usize].ast.root_items[0];
        let pos = prog.files[root as usize].ast.item(use_item).lo;
        let module = prog.imports.iter().find(|i| i.file == root && i.pos == pos).unwrap().module;
        prog.unbind_use(root, pos);
        let imports = prog.imports.len();
        let new = prog.commit_version(v, &pairs).unwrap();
        prog.add_items(new, &[(use_item, Ok(module))]).unwrap();
        prog.resolve_imports_from(imports);
        let children = &prog.legacy_const_args[&b].children;
        assert_eq!(children.len(), 2);
        assert_eq!(children[0].1, child);
        assert_ne!(children[0].1, children[1].1, "a newly legacy call reused the restored child's DefId");
        std::fs::remove_file(dir.join("inner.rs")).unwrap();
        cleanup(dir);
    }

    #[test]
    fn alias_edit_recomputes_all_owners_and_restores_results() {
        let source = "#![no_std] use dep::f as alias; fn a() { alias(1, 2); } mod inner;";
        let (mut prog, dir, old) = setup("alias", source, Some("pub fn b() { crate::alias(3, 4); }"));
        let saved = prog.legacy_const_args.clone();
        let a = owner(&prog, "a");
        let b = owner(&prog, "b");
        assert_eq!(saved[&a].calls.len(), 1);
        assert_eq!(saved[&b].calls.len(), 1);
        let v = prog.parse_version(old, dir.join("lib.rs").to_str().unwrap(), source.replace("dep::f as alias", "dep::g as alias").into_bytes()).unwrap();
        let pairs = pairs(&prog, old, &v);
        let use_item = prog.files[old as usize].ast.root_items[0];
        let pos = prog.files[old as usize].ast.item(use_item).lo;
        let uses = prog.unbind_use(old, pos);
        let imports = prog.imports.len();
        let module = prog.def(a).scope;
        let new = prog.commit_version(v, &pairs).unwrap();
        prog.add_items(new, &[(use_item, Ok(module))]).unwrap();
        prog.resolve_imports_from(imports);
        let count = lower_legacy_const_generics(&mut prog);
        assert_eq!(count, prog.collected_definitions.len());
        for (&d, previous) in &saved { assert!(!Arc::ptr_eq(previous, &prog.legacy_const_args[&d])); }
        assert!(prog.legacy_const_args[&a].calls.is_empty());
        assert!(prog.legacy_const_args[&b].calls.is_empty());
        assert_ne!(prog.def(b).file, new);
        prog.unbind_imports_from(imports);
        prog.rebind_use(uses);
        prog.revert_version(old, new, &pairs);
        assert_eq!(crate::crate_image::encode(&prog.legacy_const_args), crate::crate_image::encode(&saved));
        std::fs::remove_file(dir.join("inner.rs")).unwrap();
        cleanup(dir);
    }
}
