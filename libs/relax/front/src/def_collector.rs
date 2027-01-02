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

/// The identifier of a planned name: a row of `FilePreDefs::names`.
type NameRow = u32;

/// What a parse worker knows of a file's definitions before the loader collects it, in flat
/// per-file tables (a row range per item). The loader gives the ids, in collection order.
#[derive(Debug, Default)]
pub struct FilePreDefs {
    items: Vec<PreItem>,
    children: Vec<PreChildDef>,
    reparent_items: Vec<(ParentSlot, ItemId)>,
    call_names: Vec<NameRow>,
    /// the file's identifiers (`FilePrep::idents`), then the names outside that list
    names: Vec<(u32, u32)>,
    /// no AST node has two rows in `children`
    unique: bool,
}

/// One item's facts and its ranges of the file's tables.
#[derive(Clone, Copy, Debug)]
struct PreItem {
    name: NameRow,
    flags: u8,
    children: (u32, u32),
    reparent_items: (u32, u32),
    call_names: (u32, u32),
    /// Preserve fn_body's publication of identifiers from expansions in the lazy part: the
    /// child before which the walk opens the body (u32::MAX: it opens none).
    body_at: u32,
}
const _: () = assert!(std::mem::size_of::<PreItem>() <= 36 && !std::mem::needs_drop::<PreItem>());

/// The walk of the item is planned (else the loader walks it).
const PLANNED: u8 = 1;
const CONST_RIBS: u8 = 2;
/// cfg attributes keep the item.
const ACTIVE: u8 = 4;
const TEST: u8 = 8;
/// A body or signature block of the item holds items.
const BLOCK_ITEMS: u8 = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ParentSlot { Owner, Variant(u32), Child(u32) }

/// The name a walk gives a child definition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChildName { None, Ident(Ident), TupleIndex(u32) }

impl ChildName {
    fn intern(self, prog: &mut Program, file: u32) -> Option<crate::program::Sym> {
        match self {
            Self::None => None,
            Self::Ident(id) => Some(prog.ident(file, id)),
            Self::TupleIndex(i) => Some(prog.syms.intern(&i.to_string())),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum PreFieldName { None, Name(NameRow), TupleIndex(u32) }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PreChildDef {
    parent: ParentSlot,
    node: NodeId,
    kind: DefKind,
    name: PreFieldName,
    is_repeat_count: bool,
    block_id: Option<u32>,
    /// how many children of its parent before it have its kind and name
    sub: u32,
}

/// A file's plans while its crate loads, with the symbols of its names (`NO_SYM`: not asked yet).
pub(crate) struct PreFile {
    plans: std::sync::Arc<FilePreDefs>,
    syms: Vec<crate::program::Sym>,
}
pub(crate) const NO_SYM: crate::program::Sym = u32::MAX;

impl PreFile {
    /// `syms`: of the file's identifiers, in their order.
    pub(crate) fn new(plans: std::sync::Arc<FilePreDefs>, mut syms: Vec<crate::program::Sym>) -> Self {
        syms.resize(plans.names.len(), NO_SYM);
        PreFile { plans, syms }
    }

    fn item(&self, item: ItemId) -> Option<&PreItem> { self.plans.items.get(item.0 as usize) }
    /// Whether the item's cfg attributes keep it, and whether it is a `#[test]` fn.
    pub(crate) fn active(&self, item: ItemId) -> Option<(bool, bool)> {
        self.item(item).map(|it| (it.flags & ACTIVE != 0, it.flags & TEST != 0))
    }
    /// No block of the item's signature or body holds an item.
    pub(crate) fn no_block_items(&self, item: ItemId) -> bool { self.item(item).is_some_and(|it| it.flags & BLOCK_ITEMS == 0) }
    /// The item's name, when it is one of the file's identifiers.
    pub(crate) fn name(&self, item: ItemId) -> Option<crate::program::Sym> {
        self.item(item).map(|it| self.syms[it.name as usize]).filter(|&s| s != NO_SYM)
    }
}

impl FilePreDefs {
    fn plan(&self, item: ItemId) -> Option<&PreItem> { self.items.get(item.0 as usize).filter(|it| it.flags & PLANNED != 0) }
    fn children(&self, it: &PreItem) -> &[PreChildDef] { &self.children[it.children.0 as usize..it.children.1 as usize] }
    /// How many definitions the walk of `item` makes, when that is planned.
    #[cfg(test)]
    pub(crate) fn planned_children(&self, item: usize) -> Option<usize> { self.plan(ItemId(item as u32)).map(|it| self.children(it).len()) }
}

/// The file's names by text, for the rows of the scan's plans.
struct PreNames<'a> {
    pf: &'a crate::parser::ParsedFile,
    rows: crate::fxhash::HashMap<&'a [u8], NameRow>,
    names: Vec<(u32, u32)>,
}

impl PreNames<'_> {
    /// (the text Program::ident interns)
    fn row(&mut self, id: Ident) -> NameRow {
        let bytes = self.pf.bytes(id.lo, id.hi);
        let (lo, bytes) = match bytes.strip_prefix(b"r#") { Some(b) => (id.lo + 2, b), None => (id.lo, bytes) };
        *self.rows.entry(bytes).or_insert_with(|| {
            self.names.push((lo, id.hi));
            self.names.len() as u32 - 1
        })
    }
}

/// Plans the collection of a finished parse (`prep`: its preparation), on the worker that made it.
pub(crate) fn scan_file_defs(pf: &crate::parser::ParsedFile, cfg: &crate::cfg::CfgSet, prep: &crate::program::FilePrep) -> FilePreDefs {
    let rows = prep.idents.iter().enumerate().map(|(i, &(lo, hi))| (pf.bytes(lo, hi), i as u32)).collect();
    let mut sink = PreDefScanner { pf, cfg, needs_walk: false, first_child: 0, body_at: u32::MAX, subs: Default::default(), plans: FilePreDefs::default(),
        names: PreNames { pf, rows, names: prep.idents.clone() } };
    let mut items = Vec::with_capacity(pf.ast.items.len());
    let mut blocks = Vec::new();
    // `async` fns of extern blocks, which are errors: the walk takes them for plain ones
    let mut foreign_async: Vec<ItemId> = Vec::new();
    for it in pf.ast.items.iter() {
        let ItemKind::ForeignMod(r) = it.kind else { continue };
        foreign_async.extend(pf.ast.list(pf.ast.row(r).items).iter().filter(|&&i| matches!(pf.ast.item(i).kind, ItemKind::Fn(sig, ..) if pf.ast.fn_sig(sig).asyncness)));
    }
    for (i, it) in pf.ast.items.iter().enumerate() {
        let item = ItemId(i as u32);
        let first = (sink.plans.children.len(), sink.plans.reparent_items.len(), sink.plans.call_names.len());
        let attrs = pf.ast.list(it.attrs);
        let mut flags = if crate::cfg::active(pf.src_view(), attrs, cfg) { ACTIVE } else { 0 };
        if matches!(it.kind, ItemKind::Fn(..)) && crate::cfg::is_test(pf.src_view(), attrs) { flags |= TEST; }
        if !prep.blocks.is_empty() {
            crate::program::item_blocks(&pf.ast, &it.kind, &mut blocks);
            if blocks.drain(..).any(|b| prep.blocks.contains_key(&b.0)) { flags |= BLOCK_ITEMS; }
        }
        let bodyless_async = matches!(it.kind, ItemKind::Fn(sig, b, _) if b.is_none() && { let sig = pf.ast.fn_sig(sig); sig.asyncness && sig.lazy_body.is_none() });
        sink.needs_walk = bodyless_async || foreign_async.contains(&item) || matches!(it.kind, ItemKind::Mac(_) | ItemKind::MacroRules(_));
        (sink.first_child, sink.body_at) = (first.0 as u32, u32::MAX);
        sink.subs.clear();
        if !sink.needs_walk {
            let mut walk = AstDefWalk::new(sink, &pf.ast, 0, ParentSlot::Owner, u32::MAX);
            // a lazily parsed body's definitions are body-local (ensure_body_defs): the plan, like
            // the live walk, covers the signature alone and opens no body
            walk.skip_lazy_body = true;
            let failed = walk.visit_item_syntax(ParentSlot::Owner, item, false).is_err();
            if walk.const_ribs { flags |= CONST_RIBS; }
            sink = walk.prog;
            sink.needs_walk |= failed;
        }
        if sink.needs_walk {
            sink.plans.children.truncate(first.0);
            sink.plans.reparent_items.truncate(first.1);
            sink.plans.call_names.truncate(first.2);
        } else { flags |= PLANNED; }
        let calls = &mut sink.plans.call_names;
        calls[first.2..].sort_unstable();
        let mut kept = first.2;
        for k in first.2..calls.len() {
            if k == first.2 || calls[k] != calls[kept - 1] { calls[kept] = calls[k]; kept += 1; }
        }
        calls.truncate(kept);
        items.push(PreItem { name: sink.names.row(it.name), flags, body_at: sink.body_at,
            children: (first.0 as u32, sink.plans.children.len() as u32),
            reparent_items: (first.1 as u32, sink.plans.reparent_items.len() as u32),
            call_names: (first.2 as u32, sink.plans.call_names.len() as u32) });
    }
    let mut plans = sink.plans;
    let mut nodes = crate::fxhash::HashSet::default();
    nodes.reserve(plans.children.len());
    plans.unique = plans.children.iter().all(|c| nodes.insert(c.node));
    plans.items = items;
    plans.names = sink.names.names;
    plans
}

/// The call names of each collected owner, in one list. A missing result still needs the full
/// walk (an owner from an image, or one with constant ribs).
#[derive(Default, Debug)]
pub(crate) struct LegacyCallNames {
    /// by definition number: 0 missing, 1 no calls, u32::MAX collected with constant ribs, else the row of `rows` its names start at, plus 2
    owners: Vec<u32>,
    /// per owner with calls: how many names, then the names
    rows: Vec<crate::program::Sym>,
    /// how many words of `rows` no owner has
    dead: usize,
}

impl LegacyCallNames {
    /// Called once per collection. Recollection first removes the old result.
    /// None: an owner with constant ribs.
    fn insert(&mut self, owner: DefId, names: Option<impl ExactSizeIterator<Item = crate::program::Sym>>) {
        debug_assert!(self.get(&owner).is_none());
        let i = owner.0 as usize;
        if self.owners.len() <= i { self.owners.resize(i + 1, 0); }
        self.owners[i] = match names {
            None => u32::MAX,
            Some(names) if names.len() == 0 => 1,
            Some(names) => {
                let at = self.rows.len() as u32 + 2;
                self.rows.push(names.len() as u32);
                self.rows.extend(names);
                at
            }
        };
    }

    fn collected(&self, owner: DefId) -> bool { self.owners.get(owner.0 as usize).is_some_and(|&row| row != 0) }

    fn get(&self, owner: &DefId) -> Option<&[crate::program::Sym]> {
        match *self.owners.get(owner.0 as usize)? {
            0 | u32::MAX => None,
            1 => Some(&[]),
            at => { let (n, names) = self.rows[at as usize - 2..].split_first()?; names.get(..*n as usize) }
        }
    }

    pub(crate) fn remove(&mut self, owner: &DefId) {
        self.dead += self.get(owner).map_or(0, Self::words);
        if let Some(row) = self.owners.get_mut(owner.0 as usize) { *row = 0; }
        self.compact();
    }

    pub(crate) fn truncate(&mut self, first: usize) {
        self.dead += (first..self.owners.len()).filter_map(|i| self.get(&DefId(i as u32))).map(Self::words).sum::<usize>();
        self.owners.truncate(first);
        self.compact();
    }

    /// The words of `rows` that `names` takes.
    fn words(names: &[crate::program::Sym]) -> usize { if names.is_empty() { 0 } else { names.len() + 1 } }

    /// Drops the dead words once they outnumber the live ones, and are enough to pay for the pass
    /// over `owners`.
    fn compact(&mut self) {
        let live = self.rows.len() - self.dead;
        if self.dead <= live || self.dead < self.owners.len() / 8 { return; }
        let mut rows = Vec::with_capacity(live);
        for at in self.owners.iter_mut().filter(|at| !matches!(**at, 0 | 1 | u32::MAX)) {
            let from = *at as usize - 2;
            *at = rows.len() as u32 + 2;
            rows.extend_from_slice(&self.rows[from..=from + self.rows[from] as usize]);
        }
        (self.rows, self.dead) = (rows, 0);
    }
}

/// A planned definition's row of the program's tables, and the owners collected from plans, which
/// a batch load adds to the tables together (flush_new_defs): hundreds of thousands of rows, each
/// table filled on a thread of its own.
#[derive(Default)]
pub(crate) struct NewDefs { rows: Vec<NewDef>, owners: Vec<DefId> }

#[derive(Clone, Copy)]
struct NewDef { id: DefId, parent: DefId, kind: DefKind, name: Option<crate::program::Sym>, sub: u32, file: u32, node: NodeId }
const _: () = assert!(std::mem::size_of::<NewDef>() <= 40 && !std::mem::needs_drop::<NewDef>());

impl NewDefs {
    pub(crate) fn is_empty(&self) -> bool { self.rows.is_empty() && self.owners.is_empty() }
}

/// Adds the planned definitions made so far to the tables. What reads or edits those calls this first.
pub(crate) fn flush_new_defs(prog: &mut Program) {
    /// Fewer rows cost less than the threads.
    const WORTH: usize = 4096;
    if prog.new_defs.is_empty() { return; }
    let NewDefs { rows, owners } = std::mem::take(&mut prog.new_defs);
    let Program { node_id_to_def_id, def_id_to_node_id, def_disambiguators, child_definitions, collected_definitions, .. } = prog;
    let mut nodes = || node_id_to_def_id.extend(rows.iter().map(|d| ((d.file, d.node), d.id)));
    let mut ids = || def_id_to_node_id.extend(rows.iter().map(|d| (d.id, (d.file, d.node))));
    // (rows are in order: the last of a name has the highest ordinal)
    let mut counts = || def_disambiguators.extend(rows.iter().map(|d| ((d.parent, d.kind, d.name), d.sub + 1)));
    let mut children = || child_definitions.extend(rows.iter().map(|d| ((d.parent, d.kind, d.name, d.sub), d.id)));
    let mut collected = || for &owner in &owners { collected_definitions.insert(owner); };
    if rows.len() < WORTH || crate::preload::jobs() < 2 {
        (nodes(), ids(), counts(), children(), collected());
        return;
    }
    crate::pool::scope(|scope| {
        let fills = [scope.spawn(nodes), scope.spawn(ids), scope.spawn(counts), scope.spawn(children)];
        collected();
        for fill in fills { fill.join().unwrap_or_else(|e| std::panic::resume_unwind(e)); }
    });
}

pub fn collect_definitions(prog: &mut Program, owner: DefId) -> Result<(), String> {
    if prog.legacy_call_names.collected(owner) || prog.collected_definitions.contains(&owner) { return Ok(()); }
    let def = *prog.def(owner);
    let file = def.file;
    // (a body opened before this collection was walked against the previous one)
    if !prog.body_defs.is_empty() { prog.body_defs.clear(owner, file); }
    // (a plan skips every lazily parsed body: an owner past the body-local range walks its own)
    let plan_fits = owner.0 <= BODY_DEF_MAX_OWNER || !is_lazy_fn(&prog.files[file as usize].ast, def.item);
    if plan_fits {
        if let Some(pre) = prog.file_pre_defs.get_mut(&file) {
            let plans = pre.plans.clone();
            if let Some(plan) = plans.plan(def.item) {
                let mut syms = std::mem::take(&mut pre.syms);
                let done = replay(prog, owner, &def, &plans, plan, &mut syms);
                if let Some(pre) = prog.file_pre_defs.get_mut(&file) { pre.syms = syms; }
                if done? { return Ok(()); }
            }
        }
    }
    flush_new_defs(prog);
    prog.collected_definitions.insert(owner);
    let pf = prog.files[file as usize].clone();
    let mut visitor = DefCollector::new(prog, &pf.ast, file, owner, def.scope);
    visitor.skip_lazy_body = owner.0 <= BODY_DEF_MAX_OWNER;
    visitor.visit_item(owner, def.item)?;
    let names = visitor.finish_names();
    visitor.prog.legacy_call_names.insert(owner, names.map(Vec::into_iter));
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// This thread's replays are checked as RELAX_VERIFY_PRE_DEFS=1 does.
    static VERIFY_IN_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Gives the planned definitions of `owner` their ids, as its walk would. False: the walk must
/// run after all, and nothing was added. `syms`: the symbols of the file's names.
fn replay(prog: &mut Program, owner: DefId, def: &Def, plans: &FilePreDefs, plan: &PreItem, syms: &mut [crate::program::Sym]) -> Result<bool, String> {
    static VERIFY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let verify = *VERIFY.get_or_init(|| std::env::var("RELAX_VERIFY_PRE_DEFS").is_ok_and(|v| v == "1"));
    #[cfg(test)]
    let verify = verify || VERIFY_IN_TEST.get();
    let file = def.file;
    let children = plans.children(plan);
    let calls = &plans.call_names[plan.call_names.0 as usize..plan.call_names.1 as usize];
    // Usually load_file already interned every call name. If a body introduces a new
    // symbol, let the live walk intern it in order among generated child names.
    for &row in calls {
        if syms[row as usize] != NO_SYM { continue; }
        let (lo, hi) = plans.names[row as usize];
        let Some(sym) = prog.syms.get(prog.files[file as usize].text(Ident { lo, hi })) else { return Ok(false) };
        syms[row as usize] = sym;
    }
    // A skipped block module can leave the live walk in an enclosing block's
    // scope. Its nearest syntactic block alone cannot identify that scope.
    if !children.iter().all(|c| c.block_id.is_none_or(|b| prog.block_mods.contains_key(&(file, b)))) { return Ok(false); }
    // (an owner collected again finds its definitions by node)
    let fresh = plans.unique && !verify && children.first().is_none_or(|c| !prog.node_id_to_def_id.contains_key(&(file, c.node)));
    if !fresh { flush_new_defs(prog); }
    let expected = if verify {
        let pf = prog.files[file as usize].clone();
        let mut walk = DefCollector::new(prog, &pf.ast, file, owner, def.scope);
        walk.skip_lazy_body = owner.0 <= BODY_DEF_MAX_OWNER;
        walk.expected = Some(Vec::new());
        walk.visit_item(owner, def.item)?;
        let names = walk.finish_names();
        walk.expected.take().map(|events| (events, names))
    } else { None };
    let first = prog.defs.len() as u32;
    // (ids are consecutive when every row adds one; otherwise they are kept)
    let mut ids: Vec<DefId> = Vec::new();
    let resolve = |slot, ids: &[DefId], p: &Program| match slot {
        ParentSlot::Owner => owner,
        ParentSlot::Variant(i) => p.variants[def.sub as usize][i as usize],
        ParentSlot::Child(i) if fresh => DefId(first + i),
        ParentSlot::Child(i) => ids[i as usize],
    };
    // (verification) the nodes met, and how many of each parent, kind and name: a node the walk
    // meets again (a `where Self:` bound, also one of the supertraits) is still one definition
    let mut met = crate::fxhash::HashSet::default();
    let mut subs: crate::fxhash::HashMap<(DefId, DefKind, Option<crate::program::Sym>), u32> = Default::default();
    // fn_body also records demand and interns the lazy part's names. Preserve its
    // position relative to allocations in both the written signature and the body.
    for (i, c) in children.iter().enumerate() {
        if plan.body_at == i as u32 { prog.fn_body(file, def.item)?; }
        let parent = resolve(c.parent, &ids, prog);
        let scope = c.block_id.and_then(|b| prog.block_mods.get(&(file, b)).copied()).unwrap_or(def.scope);
        let name = match c.name {
            PreFieldName::None => None,
            PreFieldName::TupleIndex(i) => Some(prog.syms.intern(&i.to_string())),
            PreFieldName::Name(row) => {
                let sym = &mut syms[row as usize];
                if *sym == NO_SYM { let (lo, hi) = plans.names[row as usize]; *sym = prog.ident(file, Ident { lo, hi }); }
                Some(*sym)
            }
        };
        let id = if fresh {
            let id = add_child(prog, file, parent, scope, name, c.kind, c.sub);
            prog.new_defs.rows.push(NewDef { id, parent, kind: c.kind, name, sub: c.sub, file, node: c.node });
            if c.kind == DefKind::OpaqueTy {
                note_opaque(prog, id, parent, |_, d| d.0 >= first && matches!(children[(d.0 - first) as usize].node, NodeId::InlineConst(_)));
            }
            id
        } else { create_def(prog, file, parent, scope, c.node, name, c.kind) };
        if let Some((events, _)) = &expected {
            assert_eq!(events.get(i), Some(&(id, parent, scope, c.node, name, c.kind)), "pre-def allocation in {owner:?}");
            assert_eq!(prog.repeat_expr_counts.contains(&id), c.is_repeat_count);
            if met.insert(c.node) {
                let next = subs.entry((parent, c.kind, name)).or_default();
                assert_eq!(prog.def(id).sub, *next, "definition ordinal in {owner:?}");
                // (the plan counts visits)
                if met.len() == i + 1 { assert_eq!(c.sub, *next, "pre-def ordinal in {owner:?}"); }
                *next += 1;
            }
        }
        if c.is_repeat_count { prog.repeat_expr_counts.insert(id); }
        if fresh { debug_assert_eq!(id, DefId(first + i as u32)); } else { ids.push(id); }
    }
    if plan.body_at == children.len() as u32 { prog.fn_body(file, def.item)?; }
    if matches!(def.kind, DefKind::Const | DefKind::AssocConst | DefKind::Static) { prog.const_body(file, def.item)?; }
    if let Some((events, _)) = &expected { assert_eq!(events.len(), children.len(), "pre-def count in {owner:?}"); }
    for &(slot, item) in &plans.reparent_items[plan.reparent_items.0 as usize..plan.reparent_items.1 as usize] {
        if let Some(&d) = prog.item_defs.get(&(file, item.0)) {
            let parent = resolve(slot, &ids, prog);
            if verify { assert_eq!(prog.def(d).parent, parent); }
            prog.defs[d.0 as usize].parent = parent;
        }
    }
    let ribs = plan.flags & CONST_RIBS != 0;
    let names = calls.iter().map(|&row| syms[row as usize]);
    if let Some((_, names_of_walk)) = expected {
        let mut sorted: Vec<_> = names.clone().collect();
        sorted.sort_unstable();
        assert_eq!(names_of_walk, (!ribs).then_some(sorted), "pre-def call names in {owner:?}");
        prog.verified_pre_defs += 1;
    }
    prog.legacy_call_names.insert(owner, (!ribs).then_some(names));
    if fresh { prog.new_defs.owners.push(owner); } else { prog.collected_definitions.insert(owner); }
    Ok(true)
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
/// when: the same ids in every run, on every thread, and also after an edit moved the owner to
/// a new file version (the body is the one its file was loaded with: OwnerBodyDefs::file).
pub fn ensure_body_defs(prog: &Program, owner: DefId) -> Result<&OwnerBodyDefs, String> {
    if let Some(b) = prog.body_defs.get(owner) { return Ok(b); }
    let file = prog.first_version(prog.def(owner).file);
    let Some(item) = prog.lazy_body_item(owner, file) else { return Err(format!("`{}` has no lazily parsed body", prog.def_path(owner))) };
    if !prog.collected_definitions.contains(&owner) { return Err(format!("`{}` is not collected", prog.def_path(owner))); }
    let built = build_body_defs(prog, owner, file, item)?;
    Ok(prog.body_defs.publish(owner, Box::new(built)))
}

/// `item`: the owner's in file version `file`, whose nodes and ids the walk reads.
fn build_body_defs(prog: &Program, owner: DefId, file: u32, item: ItemId) -> Result<OwnerBodyDefs, String> {
    let def = *prog.def(owner);
    let pf = prog.files[file as usize].clone();
    let sink = BodySink { prog, owner, file, krate: def.krate, item, defs: Vec::new(), nodes: Vec::new(),
        repeat_counts: Vec::new(), counters: Default::default(), errors: Vec::new(), overflow: false };
    // the collection's walk of the whole item: the signature's nodes are the skeleton's
    let mut walk = AstDefWalk::new(sink, &pf.ast, file, owner, def.scope);
    walk.visit_item(owner, item)?;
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
        let mut lw = AstDefWalk::legacy(sink, &pf.ast, file, owner, def.scope, item, &attrs, &names);
        lw.skip_lazy_body = false;
        if let Err(error) = lw.visit_item(owner, item) { lw.prog.report(error); }
        let (calls, children, restricted) = (std::mem::take(&mut lw.legacy_calls), std::mem::take(&mut lw.legacy_children), std::mem::take(&mut lw.restricted));
        sink = lw.prog;
        if !calls.is_empty() || !restricted.is_empty() {
            let ranges = if calls.is_empty() { Vec::new() } else { prog.item_expr_ranges(file, item) };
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

#[cfg(test)]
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
    // (few owners have the attribute: found on the workers, read in order here)
    let mut marked = crate::preload::par_lookups(&owners, |_: &mut (), &owner| {
        let def = prog.def(owner);
        let pf = &prog.files[def.file as usize];
        Some(pf.ast.list(pf.ast.item(def.item).attrs).iter().any(|a| is_legacy_attr(pf, a)))
    });
    for &owner in &owners {
        if marked.next(prog) == Some(false) { continue; }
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
    // an owner none of whose calls names a legacy callee (legacy_call_names, recorded by its
    // definition collection over the same syntax): every lower_legacy_call returns before
    // resolving, the walk splits nothing and creates nothing -- its result is empty
    let calls_none = |prog: &Program, owner: DefId| prog.legacy_call_names.get(&owner).is_some_and(|c| !c.iter().any(|s| names.contains(s)));
    // Most walks find every definition they meet and report nothing: those only read the program,
    // and run on the workers. The others, which add definitions or report, run below in order.
    // (an answer of None: `calls_none`)
    let mut looked = crate::preload::par_lookups(owners, |_: &mut (), &owner| {
        if calls_none(prog, owner) { return Some(None); }
        probe_legacy_owner(prog, owner, &attrs, &names).map(|result| Some(std::sync::Arc::new(result)))
    });
    let mut results = Vec::with_capacity(owners.len());
    // Empty results contain only a file number. Share their immutable payload
    // across consecutive owners of one file, within this lowering pass.
    let mut empty: Option<std::sync::Arc<LegacyOwner>> = None;
    for &owner in owners {
        let def = prog.def(owner);
        let (file, scope, item) = (def.file, def.scope, def.item);
        if !prog.body_defs.is_empty() { prog.body_defs.clear(owner, file); }
        let walked = looked.next(prog).unwrap_or_else(|| (!calls_none(prog, owner)).then(|| {
            let pf = prog.files[file as usize].clone();
            let mut visitor = AstDefWalk::legacy(&mut *prog, &pf.ast, file, owner, scope, item, &attrs, &names);
            if let Err(error) = visitor.visit_item(owner, item) { visitor.prog.errors.push(error); }
            std::sync::Arc::new(visitor.into_legacy_owner())
        }));
        let Some(mut result) = walked else {
            if empty.as_ref().is_some_and(|r| r.file != file) { empty = None; }
            let result = empty.get_or_insert_with(|| std::sync::Arc::new(LegacyOwner {
                file, ranges: Vec::new(), calls: Default::default(), children: Vec::new(), restricted: Vec::new()
            }));
            results.push((owner, result.clone()));
            continue;
        };
        if !result.calls.is_empty() {
            let ranges = owner_expr_ranges(prog, owner, file, item);
            std::sync::Arc::get_mut(&mut result).expect("an owner's result is shared once finished").ranges = ranges;
        }
        results.push((owner, result));
    }
    // No preemption point exists in declaration collection. The front writer
    // publishes completed owner results together before releasing its lock.
    prog.legacy_const_args.extend(results);
    owners.len()
}

/// The legacy pass's walk of `owner` over the program as it is, without its `ranges`; None when the
/// walk must write to the program (a new definition, a report, a body's part to open).
fn probe_legacy_owner(prog: &Program, owner: DefId, attrs: &crate::fxhash::HashMap<DefId, Vec<u32>>, names: &crate::fxhash::HashSet<crate::program::Sym>) -> Option<LegacyOwner> {
    let def = prog.def(owner);
    let ast = &prog.files[def.file as usize].ast;
    let mut walk = AstDefWalk::legacy(LegacyProbe { prog, writes: false }, ast, def.file, owner, def.scope, def.item, attrs, names);
    let done = walk.visit_item(owner, def.item).is_ok() && !walk.prog.writes;
    done.then(|| walk.into_legacy_owner())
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

fn is_legacy_attr(pf: &crate::parser::ParsedFile, attr: &Attr) -> bool {
    attr.toks.lo != attr.toks.hi && pf.tok_text(attr.toks.lo) == "rustc_legacy_const_generics"
}

/// rustc_attr_parsing/src/attributes/rustc_internal.rs:134-214.
fn legacy_const_generic_args(prog: &mut Program, owner: DefId) -> Option<Vec<u32>> {
    let def = prog.def(owner);
    let (file, item, kind) = (def.file, def.item, def.kind);
    let pf = &prog.files[file as usize];
    let mut result = None;
    for attr in pf.ast.list(pf.ast.item(item).attrs) {
        if !is_legacy_attr(pf, attr) { continue; }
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
    fn child(w: &mut AstDefWalk<'_, Self>, node: NodeId, name: ChildName, kind: DefKind) -> Self::Parent;
    fn variant(&self, owner: Self::Parent, i: usize) -> Self::Parent;
    fn body(&mut self, file: u32, item: ItemId) -> Result<Option<BlockId>, String>;
    fn initializer(&self, file: u32, item: ItemId) -> Result<Option<ExprId>, String>;
    fn block(&self, ast: &Ast, file: u32, b: BlockId) -> Option<u32>;
    fn reparent(&mut self, file: u32, i: ItemId, parent: Self::Parent);
    fn repeat(&mut self, def: Self::Parent);
    fn call(w: &mut AstDefWalk<'_, Self>, name: Ident);
    fn generic_path(_w: &mut AstDefWalk<'_, Self>, _p: Path, _ty: bool) {}
    fn legacy_call(_w: &mut AstDefWalk<'_, Self>, _e: ExprId, _f: ExprId, _args: List<ExprId>) {}
}

impl DefSink for &mut Program {
    type Parent = DefId;
    fn child(w: &mut AstDefWalk<'_, Self>, node: NodeId, name: ChildName, kind: DefKind) -> DefId {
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
    /// definition's parent is the owner, whose counter the signature's children advance as the
    /// walk finds them, or another body definition). Counted here: the program's own counters are
    /// the current version's, and this body may be a replaced one's.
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
    fn child(w: &mut AstDefWalk<'_, Self>, node: NodeId, name: ChildName, kind: DefKind) -> DefId {
        // create_live_def, with the program's tables read and the body's own written
        if w.only_checks(node) { return w.parent_def; }
        if let Some(d) = w.prog.find(node) {
            if !d.is_body_local() {
                let found = *w.prog.prog.def(d);
                let next = w.prog.counters.entry((found.parent, found.kind)).or_default();
                *next = (*next).max(found.sub + 1);
            }
            return d;
        }
        let sink = &mut w.prog;
        debug_assert!(matches!(name, ChildName::None) && kind != DefKind::OpaqueTy, "a body definition is unnamed and no opaque type: {node:?}");
        let parent = w.parent_def;
        let prog = sink.prog;
        let next = sink.counters.entry((parent, kind)).or_default();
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

/// The sink of a legacy walk that may only read the program (probe_legacy_owner): definitions are
/// found by node, and whatever a live walk would write sets `writes`, which voids the walk.
struct LegacyProbe<'p> {
    prog: &'p Program,
    writes: bool,
}

impl DefSink for LegacyProbe<'_> {
    type Parent = DefId;
    fn child(w: &mut AstDefWalk<'_, Self>, node: NodeId, _: ChildName, _: DefKind) -> DefId {
        if w.only_checks(node) { return w.parent_def; }
        let found = w.prog.prog.node_id_to_def_id.get(&(w.file, node)).copied();
        w.prog.writes |= found.is_none();
        found.unwrap_or(w.parent_def)
    }
    fn variant(&self, owner: DefId, i: usize) -> DefId { self.prog.variants[self.prog.def(owner).sub as usize][i] }
    fn body(&mut self, file: u32, item: ItemId) -> Result<Option<BlockId>, String> {
        // (opening a lazily parsed body, or reading one of its items', interns the part's names)
        let ast = &self.prog.files[file as usize].ast;
        if is_lazy_fn(ast, item) || item.0 as usize >= ast.items.len() { self.writes = true; return Ok(None); }
        self.prog.fn_body(file, item)
    }
    fn initializer(&self, file: u32, item: ItemId) -> Result<Option<ExprId>, String> { self.prog.const_body(file, item) }
    fn block(&self, _: &Ast, file: u32, b: BlockId) -> Option<u32> { self.prog.block_mods.get(&(file, b.0)).copied() }
    fn reparent(&mut self, _: u32, _: ItemId, _: DefId) { self.writes = true; }
    fn repeat(&mut self, d: DefId) { self.writes |= !self.prog.repeat_expr_counts.contains(&d); }
    fn call(w: &mut AstDefWalk<'_, Self>, _: Ident) { w.prog.writes = true; }
    fn generic_path(w: &mut AstDefWalk<'_, Self>, p: Path, ty: bool) { w.check_generic_path(p, ty); }
    fn legacy_call(w: &mut AstDefWalk<'_, Self>, e: ExprId, f: ExprId, args: List<ExprId>) { w.lower_legacy_call(e, f, args); }
}

impl LiveSink for LegacyProbe<'_> {
    fn program(&self) -> &Program { self.prog }
    fn def_krate(&self, d: DefId) -> u32 { self.prog.def(d).krate }
    fn report(&mut self, _: String) { self.writes = true; }
    // (recording the error writes too)
    fn report_at(&mut self, _: u32, _: u32, _: String) { self.writes = true; }
}

struct PreDefScanner<'a> {
    pf: &'a crate::parser::ParsedFile,
    cfg: &'a crate::cfg::CfgSet,
    /// the file's tables so far, the current item's rows last
    plans: FilePreDefs,
    names: PreNames<'a>,
    /// the current item's first row of `plans.children`
    first_child: u32,
    body_at: u32,
    /// the current item's children so far, by parent, kind and name
    subs: crate::fxhash::HashMap<(ParentSlot, DefKind, PreFieldName), u32>,
    needs_walk: bool,
}

impl DefSink for PreDefScanner<'_> {
    type Parent = ParentSlot;
    fn child(w: &mut AstDefWalk<'_, Self>, node: NodeId, name: ChildName, kind: DefKind) -> ParentSlot {
        let name = match name {
            ChildName::None => PreFieldName::None,
            ChildName::Ident(id) => PreFieldName::Name(w.prog.names.row(id)),
            ChildName::TupleIndex(i) => PreFieldName::TupleIndex(i),
        };
        let first = w.prog.first_child;
        let children = &mut w.prog.plans.children;
        let slot = ParentSlot::Child(children.len() as u32 - first);
        let next = w.prog.subs.entry((w.parent_def, kind, name)).or_default();
        let sub = *next;
        *next += 1;
        children.push(PreChildDef { parent: w.parent_def, node, name, kind, sub,
            is_repeat_count: false, block_id: (w.scope != u32::MAX).then_some(w.scope) });
        slot
    }
    fn variant(&self, _: ParentSlot, i: usize) -> ParentSlot { ParentSlot::Variant(i as u32) }
    fn body(&mut self, _: u32, item: ItemId) -> Result<Option<BlockId>, String> {
        let ItemKind::Fn(_, b, _) = self.pf.ast.item(item).kind else { unreachable!() };
        self.body_at = self.plans.children.len() as u32 - self.first_child;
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
    fn reparent(&mut self, _: u32, i: ItemId, parent: ParentSlot) { self.plans.reparent_items.push((parent, i)); }
    fn repeat(&mut self, _: ParentSlot) { self.plans.children.last_mut().expect("the count's own row").is_repeat_count = true; }
    fn call(w: &mut AstDefWalk<'_, Self>, name: Ident) {
        let row = w.prog.names.row(name);
        w.prog.plans.call_names.push(row);
    }
}

/// A new child of `parent_def`, the `sub`th of its kind and name there.
fn child_def(prog: &mut Program, file: u32, parent_def: DefId, scope: u32, name: Option<crate::program::Sym>, kind: DefKind, sub: u32) -> Def {
    let name = name.unwrap_or_else(|| {
        let (slot, label) = match kind {
            DefKind::AnonConst => (0, "constant"), DefKind::OpaqueTy => (1, "opaque"),
            DefKind::Closure => (2, "closure"), _ => unreachable!(),
        };
        if let Some(&sym) = prog.anon_def_names[slot].get(sub as usize) { return sym; }
        let sym = prog.syms.intern(&format!("{{{}#{}}}", label, sub));
        // (the list has every smaller ordinal's, or this one is not kept)
        if prog.anon_def_names[slot].len() == sub as usize { prog.anon_def_names[slot].push(sym); }
        sym
    });
    let parent = prog.def(parent_def);
    Def { kind, name, parent: parent_def, file, item: parent.item, sub, is_pub: false, krate: parent.krate, scope }
}

fn add_child(prog: &mut Program, file: u32, parent: DefId, scope: u32, name: Option<crate::program::Sym>, kind: DefKind, sub: u32) -> DefId {
    let def = child_def(prog, file, parent, scope, name, kind, sub);
    prog.add_def(def)
}

/// rustc_ty_utils/src/opaque_types.rs:310-318 (RpitAndAsyncFnOnly; TAITs are
/// feature-gated): an RPIT/async-fn opaque is defined by its item, and
/// typeck children (closures, nested opaques, non-type-system inline
/// consts) answer with their typeck root's list.
fn note_opaque(prog: &mut Program, id: DefId, parent: DefId, inline_const: impl Fn(&Program, DefId) -> bool) {
    let mut owner = parent;
    loop {
        let typeck_child = match prog.def(owner).kind {
            DefKind::OpaqueTy | DefKind::Closure => true,
            DefKind::AnonConst => inline_const(prog, owner),
            _ => false,
        };
        if !typeck_child { break; }
        owner = prog.def(owner).parent;
    }
    let definitions = prog.opaque_types_defined_by.entry(owner).or_default();
    if !definitions.contains(&id) { definitions.push(id); }
}

/// The definition of AST node `node` under `parent`: the one it has, or a new one.
fn create_def(prog: &mut Program, file: u32, parent_def: DefId, scope: u32, node: NodeId, name: Option<crate::program::Sym>, kind: DefKind) -> DefId {
    let key = (file, node);
    if let Some(&def) = prog.node_id_to_def_id.get(&key) { return def; }
    let next = prog.def_disambiguators.entry((parent_def, kind, name)).or_default();
    let disambiguator = *next;
    *next += 1;
    let def = child_def(prog, file, parent_def, scope, name, kind, disambiguator);
    let path = (parent_def, kind, name, disambiguator);
    let id = if let Some(&id) = prog.child_definitions.get(&path) {
        prog.defs[id.0 as usize] = def;
        id
    } else {
        let id = prog.add_def(def);
        prog.child_definitions.insert(path, id);
        id
    };
    prog.node_id_to_def_id.insert(key, id);
    prog.def_id_to_node_id.insert(id, key);
    if kind == DefKind::OpaqueTy {
        note_opaque(prog, id, parent_def, |p, d| matches!(p.def_id_to_node_id.get(&d), Some((_, NodeId::InlineConst(_)))));
    }
    id
}

impl AstDefWalk<'_, &mut Program> {
    fn create_live_def(&mut self, node: NodeId, name: Option<crate::program::Sym>, kind: DefKind) -> DefId {
        if self.only_checks(node) { return self.parent_def; }
        create_def(self.prog, self.file, self.parent_def, self.scope, node, name, kind)
    }

    fn finish_names(&mut self) -> Option<Vec<crate::program::Sym>> {
        if self.const_ribs { return None; }
        let mut names = self.call_names.take().unwrap_or_default();
        names.sort_unstable();
        names.dedup();
        Some(names)
    }
}

/// A sink whose parents are real definitions of a program: the collection's (`&mut Program`),
/// a lazily parsed body's (BodySink) and a read-only legacy walk's (LegacyProbe). Legacy const
/// generic lowering and the generic-path checks run over each.
trait LiveSink: DefSink<Parent = DefId> {
    fn program(&self) -> &Program;
    /// The crate of definition `d` (a body's own definitions are not in the program yet).
    fn def_krate(&self, d: DefId) -> u32;
    /// Report a collection error (once).
    fn report(&mut self, error: String);
    /// Record a resolution error at `pos` of `file` and report it; one without a code (`E0128: ..`)
    /// is one rustc emits without.
    fn report_at(&mut self, file: u32, pos: u32, message: String) {
        let prog = self.program();
        let error = if message.starts_with('E') { prog.record_error(file, pos, "resolve", message) }
            else { prog.record_uncoded_error(file, pos, "resolve", message) };
        self.report(error);
    }
}

impl LiveSink for &mut Program {
    fn program(&self) -> &Program { self }
    fn def_krate(&self, d: DefId) -> u32 { self.def(d).krate }
    fn report(&mut self, error: String) { if !self.errors.contains(&error) { self.errors.push(error); } }
}

impl<'a, S: LiveSink> AstDefWalk<'a, S> {
    /// The legacy pass's walk of `owner` (item `item` of `file`).
    fn legacy(prog: S, ast: &'a Ast, file: u32, owner: DefId, scope: u32, item: ItemId,
        attrs: &'a crate::fxhash::HashMap<DefId, Vec<u32>>, names: &'a crate::fxhash::HashSet<crate::program::Sym>) -> Self {
        Self { legacy: true, legacy_attrs: Some(attrs), legacy_names: names, call_names: None, owner_lo: ast.item(item).lo,
            skip_lazy_body: owner.0 <= BODY_DEF_MAX_OWNER, ..Self::new(prog, ast, file, owner, scope) }
    }

    /// The finished legacy walk's result, its `ranges` left out.
    fn into_legacy_owner(self) -> LegacyOwner {
        LegacyOwner { file: self.file, ranges: Vec::new(), calls: self.legacy_calls, children: self.legacy_children, restricted: self.restricted }
    }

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
            self.prog.report_at(self.file, p.lo, message.into());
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

    /// `item`: the owner's in this collector's file version.
    fn visit_item(&mut self, owner: DefId, item: ItemId) -> Result<(), String> {
        let prog = self.prog.program();
        let def = *prog.def(owner);
        if self.legacy {
            let parent = def.parent;
            if parent != crate::program::NO_DEF && matches!(prog.def(parent).kind, DefKind::Trait | DefKind::Impl) {
                let container = self.container_item(parent, item);
                self.push_item_generics(container);
            }
            self.push_item_generics(item);
        }
        self.visit_item_syntax(owner, item, def.kind == DefKind::ForeignFn)
    }
}

impl<'a, S: DefSink> AstDefWalk<'a, S> {
    fn new(prog: S, ast: &'a Ast, file: u32, parent_def: S::Parent, scope: u32) -> Self {
        Self { prog, ast, file, parent_def, scope, expected: None, legacy: false, legacy_attrs: None,
            legacy_names: &NO_NAMES, call_names: Some(Vec::new()), const_ribs: false, bindings: Vec::new(),
            checking_defs: false, creates_defs: false, creates_defs_at: 0, legacy_calls: Default::default(),
            legacy_children: Vec::new(), restricted: Vec::new(), owner_lo: 0, skip_lazy_body: false }
    }

    /// Whether the walk only checks for definitions (WillCreateDefIdsVisitor), noting `node`'s.
    fn only_checks(&mut self, node: NodeId) -> bool {
        if !self.checking_defs { return false; }
        if let (false, NodeId::AnonConst(e) | NodeId::InlineConst(e) | NodeId::Closure(e)) = (self.creates_defs, node) { self.creates_defs_at = self.ast.expr(e).lo; }
        self.creates_defs = true;
        true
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
                    let ret = S::child(self, NodeId::AsyncReturn(item), ChildName::None, DefKind::OpaqueTy);
                    let saved = self.with_parent(ret);
                    if let Some(t) = sig.ret.get() { self.visit_ty(t, true); }
                    self.parent_def = saved;
                    if let Some(b) = if walks_body { self.prog.body(self.file, item)? } else { None } {
                        let closure = S::child(self, NodeId::AsyncBody(item), ChildName::None, DefKind::Closure);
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
                Some(id) => ChildName::Ident(id),
                None => ChildName::TupleIndex(i as u32),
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
                    let def = S::child(self, NodeId::OpaqueTy(ty), ChildName::None, DefKind::OpaqueTy);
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
        let def = S::child(self, NodeId::AnonConst(e), ChildName::None, DefKind::AnonConst);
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
                let def = S::child(self, NodeId::InlineConst(e), ChildName::None, DefKind::AnonConst);
                let saved = self.with_parent(def); self.visit_block(b); self.parent_def = saved;
            }
            ExprKind::Closure(row) => {
                let ClosureRow { params, ret, body, .. } = *self.ast.row(row);
                let def = S::child(self, NodeId::Closure(e), ChildName::None, DefKind::Closure);
                let saved = self.with_parent(def);
                let bindings = self.bindings.len();
                for p in self.ast.list(params) { self.visit_pat(p.pat); if let Some(t) = p.ty.get() { self.visit_ty(t, false); } self.bind_pat(p.pat); }
                if let Some(t) = ret.get() { self.visit_ty(t, false); } self.visit_expr(body); self.parent_def = saved;
                self.bindings.truncate(bindings);
            }
            ExprKind::Async(_, b) => {
                let def = S::child(self, NodeId::Closure(e), ChildName::None, DefKind::Closure);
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
                let child = S::child(self, NodeId::AnonConst(arg), ChildName::None, DefKind::AnonConst);
                self.legacy_children.push((arg, child));
                // WillCreateDefIdsVisitor (expr.rs:90-109) uses the same AST walk;
                // the checking mode records definition-producing nodes without installing them.
                self.checking_defs = true; self.creates_defs = false; self.creates_defs_at = self.ast.expr(arg).lo;
                self.visit_expr(arg);
                self.checking_defs = false;
                // (once per call, at the node that creates the definition: InvalidLegacyConstGenericArg)
                if self.creates_defs && !split.invalid {
                    self.prog.report_at(self.file, self.creates_defs_at,
                        "invalid argument to a legacy const generic: cannot have const blocks, closures, async blocks or items".into());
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
        if m.args == NO_MAC_ARGS { return; }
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
            let prep = crate::program::prepare_file(&mut pf, &cfg);
            if pf.lazy.is_some() { let _ = pf.part(&cfg); }
            let plans = std::sync::Arc::new(scan_file_defs(&pf, &cfg, &prep));
            if use_plan { p.file_pre_defs.insert(file, PreFile::new(plans.clone(), Vec::new())); }
            assert_eq!(p.add_generated_file("defs.rs", pf, k, m).unwrap(), file);
            (p, plans)
        };
        let (live, _) = collect(false);
        let (mut replay, plans) = collect(true);
        // (the replay that checks itself against the walk gives the same program)
        VERIFY_IN_TEST.set(true);
        let (verified, _) = collect(true);
        VERIFY_IN_TEST.set(false);
        assert!(verified.verified_pre_defs > 0);
        same_collection(&live, &verified);
        same_collection(&live, &replay);
        replay.file_pre_defs.clear();
        std::fs::remove_file(root).unwrap();
        (replay, std::sync::Arc::try_unwrap(plans).unwrap())
    }

    fn same_collection(live: &Program, replay: &Program) {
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
        let calls = |p: &Program| (0..p.defs.len() as u32).map(|d| p.legacy_call_names.get(&DefId(d)).map(|names| {
            let mut names = names.to_vec();
            names.sort_unstable();
            names
        })).collect::<Vec<_>>();
        assert_eq!(calls(replay), calls(live));
    }

    #[test]
    fn legacy_call_names_distinguish_empty_missing_and_recollected() {
        let mut calls = LegacyCallNames::default();
        calls.insert(DefId(1), Some([].into_iter()));
        calls.insert(DefId(2), Some([3].into_iter()));
        assert_eq!(calls.get(&DefId(0)), None);
        assert_eq!(calls.get(&DefId(1)), Some(&[][..]));
        calls.remove(&DefId(1));
        calls.remove(&DefId(2));
        calls.insert(DefId(1), Some([4, 6].into_iter()));
        calls.insert(DefId(2), Some([].into_iter()));
        calls.insert(DefId(3), Some([5].into_iter()));
        calls.truncate(2);
        assert_eq!(calls.get(&DefId(1)), Some(&[4, 6][..]));
        assert_eq!(calls.get(&DefId(2)), None);
        assert_eq!(calls.get(&DefId(3)), None);
    }

    /// The storage stays within the live names, however often owners are collected again.
    #[test]
    fn legacy_call_names_drop_the_rows_of_replaced_owners() {
        let mut calls = LegacyCallNames::default();
        let names = |owner: u32, round: u32| (0..owner % 4).map(move |k| owner * 100 + round + k);
        for owner in 0..40 { calls.insert(DefId(owner), Some(names(owner, 0))); }
        let live = calls.rows.len();
        for round in 1..200 {
            for owner in (round % 3..40).step_by(3) {
                calls.remove(&DefId(owner));
                calls.insert(DefId(owner), Some(names(owner, round)));
            }
            // a suffix rolled back and collected again
            calls.truncate(30);
            for owner in 30..40 { calls.insert(DefId(owner), Some(names(owner, round))); }
            assert!(calls.rows.len() <= 2 * live + 4, "{} words for {live}", calls.rows.len());
            for owner in 30..40 { assert!(calls.get(&DefId(owner)).unwrap().iter().copied().eq(names(owner, round))); }
            for owner in (round % 3..30).step_by(3) { assert!(calls.get(&DefId(owner)).unwrap().iter().copied().eq(names(owner, round))); }
        }
        calls.truncate(0);
        assert!(calls.rows.is_empty());
    }

    /// A bound of `where Self:` is one of the supertraits too: its constant is one definition.
    #[test]
    fn a_node_the_walk_meets_twice_is_one_definition() {
        let (_, plans) = pre_defs_parity("trait B<T> {} trait A where Self: B<[u8; 3]> {} struct S([u8; 2], [u8; 4]);", "twice");
        assert!(!plans.unique);
        let (_, plans) = pre_defs_parity("trait B<T> {} trait A: B<[u8; 3]> {} struct S([u8; 2], [u8; 4]);", "once");
        assert!(plans.unique);
    }

    /// An `async` fn with a body in an extern block is an error the walk takes for a plain fn.
    #[test]
    fn an_async_fn_of_an_extern_block_is_walked() {
        let (p, plans) = pre_defs_parity(r#"extern "C" { async fn f() { let _ = || 1; } fn g(x: [u8; 2]); } async fn h() {}"#, "extern-async");
        let pf = p.files.last().unwrap();
        for (name, planned) in [("f", false), ("g", true), ("h", true)] {
            let i = pf.ast.items.iter().position(|it| pf.text(it.name) == name).unwrap();
            assert_eq!(plans.planned_children(i).is_some(), planned, "{name}");
        }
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
        assert!(plans.unique && plans.items.iter().all(|i| i.flags & PLANNED != 0));
        assert!(!prog.repeat_expr_counts.is_empty() && !prog.opaque_types_defined_by.is_empty());
        assert!(!plans.reparent_items.is_empty());
        assert!(!prog.legacy_call_names.rows.is_empty());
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
        for (name, children) in [("S", 1), ("uses_expr", 0), ("uses_items", 0), ("plain", 1)] {
            let i = pf.ast.items.iter().position(|it| pf.text(it.name) == name).unwrap();
            assert_eq!(plans.planned_children(i), Some(children), "{name}");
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

    /// Whether this process runs `test` of this module alone; if not, one that does has passed.
    /// (Import uses are recorded process-wide, and every import resolution pauses that for a while.)
    fn runs_alone(test: &str) -> bool {
        const ALONE: &str = "RELAX_LEGACY_TEST_ALONE";
        if std::env::var(ALONE).as_deref() == Ok(test) { return true; }
        let name = format!("def_collector::legacy_tests::{test}");
        let out = std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact", &name, "--nocapture"]).env(ALONE, test).output().unwrap();
        let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success() && stdout.contains("1 passed"), "{stdout}\n{stderr}");
        false
    }

    /// Loads `lib` with crate `dep` (functions with legacy const generics) and resolves it on `jobs`
    /// lookup workers, the last items first when `backward`; import uses are recorded.
    fn resolve_on((jobs, backward): (usize, bool), dep: &str, lib: &str) -> (Program, crate::preload::LookupSchedule) {
        crate::program::set_record_import_uses(true);
        let schedule = crate::preload::LookupSchedule::set(jobs, backward);
        let _ = (crate::preload::LookupSchedule::answered(), crate::program::take_missing());
        let mut prog = Program::new(&Arc::new(crate::Session::default()));
        let (dep_path, lib_path) = ("legacy_workers_dep.rs", "legacy_workers_lib.rs");
        prog.sources = Arc::new(prog.sources.overlay(dep_path, Arc::from(dep.as_bytes())).overlay(lib_path, Arc::from(lib.as_bytes())));
        let cfg = crate::cfg::CfgSet::host(&prog.session, &[]);
        let dependency = prog.load_crate("dep", dep_path, 2021, cfg.clone(), vec![]).unwrap();
        let sym = prog.syms.intern("dep");
        prog.load_crate("test", lib_path, 2021, cfg, vec![(sym, dependency)]).unwrap();
        prog.resolve_imports();
        assert_eq!(crate::preload::LookupSchedule::answered() > 0, jobs > 1, "{jobs} workers");
        (prog, schedule)
    }

    /// What the passes over workers leave: definitions, trait links, impl items, errors in order,
    /// legacy results, import uses and this thread's deferred misses in order (taken).
    fn left_by(prog: &Program) -> impl PartialEq + std::fmt::Debug {
        let defs: Vec<_> = prog.defs.iter().map(|d| (d.kind, d.name, prog.syms.str(d.name).to_string(), d.parent, d.sub, d.scope)).collect();
        let mut links: Vec<_> = prog.trait_item_def_id.iter().map(|(a, b)| (*a, *b)).collect();
        links.sort_unstable();
        let items: Vec<_> = prog.impls.iter().map(|i| i.items.clone()).collect();
        let uses: Vec<_> = (0..prog.crates.len() as u32).map(|k| {
            let mut uses = prog.snapshot_import_uses(k);
            uses.sort_dedup();
            uses
        }).collect();
        (defs, links, items, prog.errors.clone(), crate::crate_image::encode(&prog.legacy_const_args), uses, crate::program::take_missing())
    }

    const SCHEDULES: [(usize, bool); 3] = [(1, false), (3, false), (3, true)];

    /// Ids, names, links, errors and notes are those of one thread, in a first pass and in a second
    /// one, whose walks find the definitions of the first and so finish on the workers.
    #[test]
    fn workers_leave_the_program_of_one_thread() {
        if !runs_alone("workers_leave_the_program_of_one_thread") { return; }
        let dep = "#![no_std] #[rustc_legacy_const_generics(1)] pub fn f<const N: i32>(x: i32) -> i32 { x + N }";
        let mut lib = String::from("#![no_std] use dep::f; use m::*; mod m { pub trait Tr { type A; fn a(&self) -> impl Copy; fn b(&self); } } ");
        for i in 0..300 {
            let call = if i % 7 == 0 { "f(1, 2 + 3);" } else if i % 101 == 0 { "f(1, const { 2 });" } else { "" };
            let extra = if i % 97 == 0 { "fn c(&self) {}" } else { "" };
            let len = if i % 89 == 0 { "N + 1" } else { "1 + 1" };
            lib += &format!("struct S{i}<const N: usize>([u8; {len}]); impl<const N: usize> Tr for S{i}<N> {{ type A = [u8; 2]; fn a(&self) -> impl Copy {{ {call} 1 }} fn b(&self) {{ let _ = [0; 1 + 1]; }} {extra} }}\n");
            if i % 50 == 0 { lib += &format!("impl Gone{} for S{i}<1> {{}}\n", i % 100); }
        }
        let run = |schedule| {
            let (mut prog, _schedule) = resolve_on(schedule, dep, &lib);
            for (code, n) in [("E0407", 4), ("generic parameters may not be used in const operations", 4), ("invalid argument to a legacy const generic", 2)] {
                assert_eq!(prog.errors.iter().filter(|e| e.contains(code)).count(), n, "{code}: {:?}", prog.errors.first());
            }
            let first = left_by(&prog);
            // (as if the crate's root waited for a skipped module: missed names are noted)
            let root = prog.crates[1].root_mod;
            prog.wait_for_skipped(root, 7);
            prog.body_memos.store(true, std::sync::atomic::Ordering::Relaxed);
            crate::assoc::collect_in(&mut prog, None);
            let misses = crate::program::missing_since(0);
            assert_eq!(misses, [(7, "Gone0".to_string()), (7, "Gone50".to_string())]);
            lower_legacy_const_generics(&mut prog);
            if schedule.0 > 1 {
                let _ = crate::preload::LookupSchedule::answered();
                let split = prog.legacy_const_args.iter().filter(|(_, r)| !r.calls.is_empty()).map(|(d, _)| *d).collect::<Vec<_>>();
                assert_eq!(lower_legacy_const_owners(&mut prog, &split), 45);
                assert_eq!(crate::preload::LookupSchedule::answered(), 43, "all but the two that report");
            }
            (first, left_by(&prog))
        };
        let [one, forward, backward] = SCHEDULES.map(run);
        assert!(one == forward);
        assert!(one == backward);
    }

    /// Modules of a glob cycle bind what the cycle's first lookup in source order finds, whichever
    /// worker gets there first.
    #[test]
    fn glob_cycles_resolve_in_source_order_on_workers() {
        if !runs_alone("glob_cycles_resolve_in_source_order_on_workers") { return; }
        let dep = "#![no_std] #[rustc_legacy_const_generics(1)] pub fn fx<const N: i32>(x: i32) -> i32 { x + N }
            #[rustc_legacy_const_generics(0)] pub fn fy<const N: i32>(x: i32) -> i32 { x + N }";
        let cycle = "#![no_std]
            mod x { pub trait T { fn x(); } pub use dep::fx as f; }
            mod y { pub trait T { fn y(); } pub use dep::fy as f; }
            mod a { pub use crate::b::*; pub use crate::x::*; }
            mod b { pub use crate::a::*; pub use crate::y::*; }
            struct S<const N: usize>;\n";
        for (first, second) in [("a", "b"), ("b", "a")] {
            let mut lib = String::from(cycle);
            for (m, base) in [(first, 0), (second, 40)] {
                for i in base..base + 40 {
                    lib += &format!("impl {m}::T for S<{i}> {{ fn x() {{}} fn y() {{}} }} fn g{i}() {{ {m}::f(1, 2); }}\n");
                }
            }
            let run = |schedule| {
                let (prog, _schedule) = resolve_on(schedule, dep, &lib);
                assert!(!prog.trait_item_def_id.is_empty() && prog.legacy_const_args.values().any(|r| !r.calls.is_empty()));
                left_by(&prog)
            };
            let [one, forward, backward] = SCHEDULES.map(run);
            assert_eq!(one, forward, "{first} first");
            assert_eq!(one, backward, "{first} first, workers backward");
        }
    }

    /// A pass inside a capture leaves its import uses there, a quiet one records and caches nothing.
    #[test]
    fn workers_record_import_uses_where_their_caller_does() {
        if !runs_alone("workers_record_import_uses_where_their_caller_does") { return; }
        let dep = "#![no_std] #[rustc_legacy_const_generics(1)] pub fn f<const N: i32>(x: i32) -> i32 { x + N }";
        let mut lib = String::from("#![no_std] use dep::f; use m::*; mod m { pub use crate::n::Tr; } mod n { pub trait Tr {} } struct S<const N: usize>;\n");
        for i in 0..40 { lib += &format!("impl Tr for S<{i}> {{}} fn g{i}() {{ f(1, 2); }}\n"); }
        let run = |schedule| {
            let (mut prog, _schedule) = resolve_on(schedule, dep, &lib);
            let krates = prog.crates.len();
            let mut again = |quiet: bool| {
                prog.glob_cache.clear(); prog.scope_cache.clear();
                prog.reset_import_uses_for_crates(&vec![true; krates], &[]);
                let ((), mut captured) = crate::program::capture_import_uses(|| {
                    let _quiet = quiet.then(crate::program::QuietLookups::begin);
                    crate::assoc::collect_in(&mut prog, None);
                    lower_legacy_const_generics(&mut prog);
                });
                captured.sort_dedup();
                let program: Vec<_> = (0..krates as u32).map(|k| prog.snapshot_import_uses(k)).collect();
                assert!(program.iter().all(|u| *u == Default::default()), "the uses are the capture's: {program:?}");
                (captured, prog.glob_cache.snapshot().len())
            };
            let (captured, cached) = again(false);
            assert!(!captured.import.is_empty() && !captured.glob.is_empty() && cached > 0);
            assert_eq!(again(true), (Default::default(), 0), "quiet");
            (captured, cached)
        };
        let [one, forward, backward] = SCHEDULES.map(run);
        assert_eq!(one, forward);
        assert_eq!(one, backward);
    }

    /// An item a worker drops leaves its import uses to the item's turn, also those of answers the
    /// worker cached before it had to stop: at a new definition, or at a glob cycle.
    #[test]
    fn dropped_items_record_the_import_uses_of_cached_answers() {
        if !runs_alone("dropped_items_record_the_import_uses_of_cached_answers") { return; }
        let dep = "#![no_std] #[rustc_legacy_const_generics(1)] pub fn f<const N: i32>(x: i32) -> i32 { x + N }";
        let cycle = "mod o { pub mod p { pub use crate::a::*; } }
            mod x { pub trait T {} }
            mod a { pub use crate::b::*; pub use crate::x::*; }
            mod b { pub use crate::a::*; }";
        for (glob, rest, item) in [("dep::*", "", "fn g#() { f(1, 2); }"), ("o::*", cycle, "impl p::T for S<#> {}")] {
            let mut lib = format!("#![no_std] use {glob}; {rest} struct S<const N: usize>;\n");
            for i in 0..40 { lib += &item.replace('#', &i.to_string()); }
            let run = |schedule| {
                let (prog, _schedule) = resolve_on(schedule, dep, &lib);
                let root = prog.crates[1].root_mod;
                assert!(prog.snapshot_import_uses(1).glob.iter().any(|g| g.0 == root), "{glob} is used, {schedule:?}");
                left_by(&prog)
            };
            let [one, forward, backward] = SCHEDULES.map(run);
            assert_eq!(one, forward, "{glob}");
            assert_eq!(one, backward, "{glob}, workers backward");
        }
    }

    /// A name missed on the way to an answer (in a visibility's path) is noted by every lookup of it,
    /// so in source order: also when the worker's item had missed it before, or its query had.
    #[test]
    fn misses_behind_an_answer_are_noted_in_source_order() {
        if !runs_alone("misses_behind_an_answer_are_noted_in_source_order") { return; }
        let dep = "#![no_std] #[rustc_legacy_const_generics(1)] pub fn f<const N: i32>(x: i32) -> i32 { x + N }";
        for (mods, first, rest) in [
            ("use m::*; mod m { pub(in crate::Missing) trait Tr {} }", "Tr", "Tr"),
            ("use m::*; use m::p as q; mod m { pub(in crate::Missing) mod p { pub use crate::n::*; } } mod n { pub(in crate::Missing) trait Tr {} }", "q::Tr", "p::Tr"),
            ("use a::*; use b::*; mod a { pub use crate::n::*; } mod b { pub use crate::n::*; } mod n { pub use crate::k::*; } mod k { pub(in crate::Missing) trait Tr {} }", "b::Tr", "Tr"),
        ] {
            let mut lib = format!("#![no_std] {mods} struct S<const N: usize>; impl {first} for S<0> {{}} impl Gone for S<1> {{}}\n");
            for i in 2..240 { lib += &format!("impl {rest} for S<{i}> {{}}\n"); }
            for memos in [false, true] {
                let run = |schedule| {
                    let (mut prog, _schedule) = resolve_on(schedule, dep, &lib);
                    let root = prog.crates[1].root_mod;
                    prog.wait_for_skipped(root, 7);
                    prog.body_memos.store(memos, std::sync::atomic::Ordering::Relaxed);
                    prog.glob_cache.clear(); prog.scope_cache.clear();
                    // (the second pass runs over the caches the first one leaves)
                    [(); 2].map(|_| {
                        crate::assoc::collect_in(&mut prog, None);
                        crate::program::take_missing()
                    })
                };
                let want = ["Missing", "Gone"].map(|n| (7, n.to_string()));
                for schedule in SCHEDULES { assert_eq!(run(schedule), [&want, &want], "{first}, memos {memos}, {schedule:?}"); }
            }
        }
    }

    /// The first lookup of a glob cycle settles its answer also when it missed a name on the way:
    /// later lookups and passes take that answer and note the miss again.
    #[test]
    fn a_miss_leaves_a_glob_cycles_first_answer_standing() {
        if !runs_alone("a_miss_leaves_a_glob_cycles_first_answer_standing") { return; }
        let lib = "#![no_std] mod z {} use z::*;
            mod x { pub trait T { fn t(); } }
            mod y { pub(in crate::Missing) trait T { fn t(); } }
            mod a { pub use crate::b::*; pub use crate::x::*; }
            mod b { pub use crate::a::*; pub use crate::y::*; }
            struct S<const N: usize>;
            impl a::T for S<0> { fn t() {} } impl Gone for S<1> {} impl b::T for S<2> { fn t() {} } impl a::T for S<3> { fn t() {} }
            impl S<4> {} impl S<5> {} impl S<6> {} impl S<7> {}";
        let dep = "#![no_std] #[rustc_legacy_const_generics(1)] pub fn f<const N: i32>(x: i32) -> i32 { x + N }";
        for memos in [false, true] {
            for schedule in SCHEDULES {
                let (mut prog, _schedule) = resolve_on(schedule, dep, lib);
                let root = prog.crates[1].root_mod;
                prog.wait_for_skipped(root, 7);
                prog.body_memos.store(memos, std::sync::atomic::Ordering::Relaxed);
                prog.glob_cache.clear(); prog.scope_cache.clear();
                let missed = |name: &str| (7, name.to_string());
                for pass in 0..2 {
                    crate::assoc::collect_in(&mut prog, None);
                    assert_eq!(crate::program::take_missing(), [missed("Missing"), missed("Gone")], "pass {pass}, memos {memos}, {schedule:?}");
                    let linked: Vec<_> = prog.impls.iter().flat_map(|i| i.items.iter()).map(|i| {
                        prog.trait_item_def_id.get(i).map(|&t| prog.def_path(prog.def(t).parent))
                    }).collect();
                    assert_eq!(linked, [(); 3].map(|_| Some("test::y::T".to_string())), "pass {pass}, memos {memos}, {schedule:?}");
                }
                // each lookup of its own notes the miss, whatever was cached before it
                for m in ["a", "b", "a"] {
                    let sym = |n: &str| prog.syms.get(n).unwrap();
                    let module = prog.def(prog.lookup_in_module(root, sym(m), true, &mut Vec::new()).unwrap()).sub;
                    let found = prog.lookup_in_module(module, sym("T"), true, &mut Vec::new()).unwrap();
                    assert_eq!((prog.def_path(found).as_str(), crate::program::take_missing()), ("test::y::T", vec![missed("Missing")]), "{m}");
                }
            }
        }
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
