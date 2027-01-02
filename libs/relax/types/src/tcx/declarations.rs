//! Per-definition declaration queries. Cells are process-local, including after image restore.
//!
//! Each query has a flat table of its own, made on first use: a read is one index and at most
//! one pointer to the value. The DefId-indexed tables hold the per-definition queries, the
//! impl-indexed ones (`Def::sub` of an impl) the impl header queries, the trait-indexed one
//! (`Def::sub` of a trait) the supertrait queries; the item bounds of the few opaque and
//! associated types asked for are a sparse map by DefId. The rare cells a
//! deferred module load left incomplete keep their misses in one side store (`MissStore`), so a
//! hit costs one relaxed flag test and a reset visits only those cells.
use super::{DefId, DefKind, Program, Sym, Tcx};
use relax_front::assoc::ImplTraitInTraitData;
use crate::next_solver::{Predicate, TraitRef};
use crate::types::variance::GenericIndices;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use relax_session::sync::Mutex;

/// The query of a cell in `MissStore`.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum QuerySlot {
    OwnClauses = 0,
    Generics = 1,
    ImplTraitRef = 2,
    ImplSuperOutlives = 3,
    SuperPredicates = 4,
    ImpliedPredicates = 5,
    ExplicitItemBounds = 6,
    ItemBounds = 7,
    /// keyed by the associated item's name as well
    FilteredSupers = 8,
}

impl QuerySlot {
    fn by_impl(self) -> bool { matches!(self, Self::ImplTraitRef | Self::ImplSuperOutlives) }
}

/// A cell of `MissStore`: its definition, query and (FilteredSupers) name; NO_NAME otherwise.
type MissKey = (DefId, QuerySlot, Sym);
const NO_NAME: Sym = Sym::MAX;

/// The misses of the cells whose computation asked for a module a deferred load had not read
/// yet. Each hit replays them, so every dependent cell retries after the load.
struct MissStore {
    /// false in almost every run: a hit then takes no lock. On a line of its own: every hit
    /// reads it, beside locks that are written
    any: crate::CachePadded<AtomicBool>,
    /// per cell: its definition's crate, and the misses
    by_cell: Mutex<crate::fxhash::HashMap<MissKey, (u32, Box<[(u32, String)]>)>>,
}

impl Default for MissStore {
    fn default() -> Self { MissStore { any: crate::CachePadded::new(AtomicBool::new(false)), by_cell: Default::default() } }
}

impl MissStore {
    /// Called once per cell value, by the thread that stores it (leaf work inside its Once).
    fn publish(&self, key: MissKey, krate: u32, misses: Vec<(u32, String)>) {
        if misses.is_empty() {
            if self.any.load(Ordering::Acquire) { self.by_cell.lock().unwrap_or_else(|e| e.into_inner()).remove(&key); }
            return;
        }
        self.by_cell.lock().unwrap_or_else(|e| e.into_inner()).insert(key, (krate, misses.into()));
        self.any.store(true, Ordering::Release);
    }

    #[inline(always)]
    fn replay(&self, key: MissKey) {
        if self.any.load(Ordering::Acquire) { self.replay_cell(key); }
    }

    #[cold]
    #[inline(never)]
    fn replay_cell(&self, key: MissKey) {
        if let Some((_, misses)) = self.by_cell.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
            crate::program::note_misses(misses);
        }
    }

    fn retain(&mut self, mut keep: impl FnMut(&MissKey, u32) -> bool) {
        let map = self.by_cell.get_mut().unwrap_or_else(|e| e.into_inner());
        map.retain(|k, (krate, _)| keep(k, *krate));
        *self.any.get_mut() = !map.is_empty();
    }

    fn drain(&mut self) -> Vec<MissKey> {
        *self.any.get_mut() = false;
        self.by_cell.get_mut().unwrap_or_else(|e| e.into_inner()).drain().map(|(k, _)| k).collect()
    }
}

/// A definition's own clauses (its errors are in `DeclarationQueries::own_clause_errors`).
struct OwnClauses {
    clauses: Box<[Predicate]>,
    krate: u32,
    /// the lowering reported errors (in `own_clause_errors`): without, asking for them takes no
    /// lock (the bool sits in the cell's padding)
    has_errors: bool,
}

struct Generics {
    indices: GenericIndices,
    krate: u32,
}

/// A trait's supertrait queries (by the trait's `Def::sub`). A non-trait has no supertraits
/// (`implied_clauses_with_filter` lowers a trait's header only): it is answered empty, without
/// a row (an impl asked for the supertraits defining an associated item, invalid `T: Struct`).
struct TraitQueries {
    krate: u32,
    /// the trait (a prefix cut drops the rows of the cut traits)
    def: DefId,
    super_predicates: OnceLock<Box<[Predicate]>>,
    implied_predicates: OnceLock<Box<[Predicate]>>,
    filtered_supers: Mutex<crate::fxhash::HashMap<Sym, Arc<OnceLock<Box<[Predicate]>>>>>,
}

/// The item-bound queries of an opaque or associated type.
struct ItemBoundQueries {
    krate: u32,
    explicit_item_bounds: OnceLock<Box<[Predicate]>>,
    item_bounds: OnceLock<Box<[Predicate]>>,
    /// an opaque type's bound-lowering errors (E0425 ..), set by its explicit_item_bounds
    opaque_bound_errors: OnceLock<Box<[String]>>,
}

/// The item-bound rows by DefId, made for the definitions asked for. A row, once in `rows`,
/// stays there until a `&mut` reset: inserts only fill an absent key (one at a time), so a
/// reference into a row lives as long as the `&self` it was asked through.
#[derive(Default)]
struct ItemBoundRows {
    rows: crate::conc::ShardMap<DefId, Arc<ItemBoundQueries>>,
    /// held by an insert: the map's own insert replaces, a row asked for twice at once must not
    insert: Mutex<()>,
}

impl ItemBoundRows {
    fn row(&self, prog: &Program, def: DefId) -> &ItemBoundQueries {
        let row = match self.rows.get(&def) {
            Some(row) => row,
            None => {
                let _insert = self.insert.lock().unwrap_or_else(|e| e.into_inner());
                self.rows.get(&def).unwrap_or_else(|| {
                    let row = Arc::new(ItemBoundQueries { krate: prog.def(def).krate, explicit_item_bounds: OnceLock::new(), item_bounds: OnceLock::new(), opaque_bound_errors: OnceLock::new() });
                    self.rows.insert(def, row.clone());
                    row
                })
            }
        };
        // SAFETY: `rows` keeps a clone of this Arc for as long as `&self` lives: an insert never
        // replaces a row (above), and a row leaves the map only through `&mut self`
        unsafe { &*Arc::as_ptr(&row) }
    }

    /// Change the row of `def` (when it has one).
    fn reset(&mut self, def: DefId, f: impl FnOnce(&mut ItemBoundQueries)) {
        let Some(mut row) = self.rows.remove(&def) else { return; };
        // (no `&self` borrow is alive: the map's Arc is the only one, the row goes back changed)
        if let Some(r) = Arc::get_mut(&mut row) { f(r); self.rows.insert(def, row); }
    }

    fn retain(&mut self, mut keep: impl FnMut(DefId, &ItemBoundQueries) -> bool) {
        self.rows.retain(|d, r| keep(*d, r));
    }

    fn remove(&mut self, def: DefId) { self.rows.remove(&def); }

    fn is_empty(&self) -> bool { self.rows.len() == 0 }

    fn clear(&mut self) { self.rows.clear(); }
}

/// The declaration queries of a body-local definition (a closure or a constant of a lazily
/// parsed fn body: `DefId::is_body_local`), which has no slot in the DefId-indexed tables.
struct BodyDeclQueries {
    krate: u32,
    own_clauses: OnceLock<OwnClauses>,
    generics: OnceLock<Box<Generics>>,
}

/// The body-local definitions' rows, made for the definitions asked for (ItemBoundRows' rules:
/// a row stays until a `&mut` reset).
#[derive(Default)]
struct BodyDeclRows {
    rows: crate::conc::ShardMap<DefId, Arc<BodyDeclQueries>>,
    insert: Mutex<()>,
}

impl BodyDeclRows {
    fn row(&self, prog: &Program, def: DefId) -> &BodyDeclQueries {
        let row = match self.rows.get(&def) {
            Some(row) => row,
            None => {
                let _insert = self.insert.lock().unwrap_or_else(|e| e.into_inner());
                self.rows.get(&def).unwrap_or_else(|| {
                    let row = Arc::new(BodyDeclQueries { krate: prog.def(def.skeleton()).krate, own_clauses: OnceLock::new(), generics: OnceLock::new() });
                    self.rows.insert(def, row.clone());
                    row
                })
            }
        };
        // SAFETY: as ItemBoundRows::row: `rows` keeps a clone of this Arc while `&self` lives
        unsafe { &*Arc::as_ptr(&row) }
    }

    /// The row of `def` when it has one (no insert).
    fn peek(&self, def: DefId) -> Option<Arc<BodyDeclQueries>> { self.rows.get(&def) }

    fn reset(&mut self, def: DefId, f: impl FnOnce(&mut BodyDeclQueries)) {
        let Some(mut row) = self.rows.remove(&def) else { return; };
        if let Some(r) = Arc::get_mut(&mut row) { f(r); self.rows.insert(def, row); }
    }

    fn retain(&mut self, mut keep: impl FnMut(DefId, &BodyDeclQueries) -> bool) {
        self.rows.retain(|d, r| keep(*d, r));
    }

    fn is_empty(&self) -> bool { self.rows.len() == 0 }

    fn clear(&mut self) { self.rows.clear(); }

    /// Drop the rows of the body-local definitions of `owners` (their bodies were edited: the
    /// same ids name the new body's definitions).
    pub(crate) fn remove_owners(&mut self, owners: &crate::fxhash::HashSet<DefId>) {
        self.rows.retain(|d, _| !owners.contains(&d.skeleton()));
    }
}

/// A table of cells, made on first use with `len` cells.
type Table<T> = OnceLock<Vec<OnceLock<T>>>;

fn cell_of<T>(table: &Table<T>, len: impl FnOnce() -> usize, index: usize) -> &OnceLock<T> {
    &table.get_or_init(|| (0..len()).map(|_| OnceLock::new()).collect())[index]
}

fn take_cell<T>(table: &mut Table<T>, index: usize) -> Option<&mut OnceLock<T>> {
    table.get_mut().and_then(|cells| cells.get_mut(index))
}

fn resize<T>(table: &mut Table<T>, len: usize) {
    if let Some(cells) = table.get_mut() { cells.resize_with(len, OnceLock::new); }
}

fn grow<T>(table: &mut Table<T>, len: usize) {
    if let Some(cells) = table.get_mut() { if cells.len() < len { cells.resize_with(len, OnceLock::new); } }
}

fn clear_where<T>(table: &mut Table<T>, visible: Option<&[bool]>, krate: impl Fn(&T) -> u32) {
    let Some(visible) = visible else { table.take(); return; };
    if let Some(cells) = table.get_mut() {
        for cell in cells {
            if cell.get().is_some_and(|v| visible.get(krate(v) as usize).copied().unwrap_or(true)) { cell.take(); }
        }
    }
}

/// The empty answer of a cell asked for on the thread computing it (see `enter_cyclic`).
fn empty_slice<'a, T>() -> &'a [T] { &[] }

/// A declaration that asks for itself on the thread computing it (a supertrait bound naming
/// `Self::Name`, a bound whose projection needs the bounds being lowered) would wait on its own
/// cell forever. That is rustc's query cycle (E0391, reported by the item's own check); the
/// nested ask sees the empty declaration. Err: such a nested ask.
fn enter_cyclic<T>(cell: &OnceLock<T>) -> Result<Option<impl Drop>, ()> {
    crate::memo_local! { static IN_FLIGHT: std::cell::RefCell<Vec<usize>>; }
    struct Pop(usize);
    impl Drop for Pop {
        fn drop(&mut self) {
            let k = self.0;
            let _ = IN_FLIGHT.try_with(|v| { let mut v = v.borrow_mut(); if let Some(i) = v.iter().rposition(|x| *x == k) { v.remove(i); } });
        }
    }
    if cell.get().is_some() { return Ok(None); }
    let key = cell as *const OnceLock<T> as usize;
    if IN_FLIGHT.try_with(|v| v.borrow().contains(&key)).unwrap_or(false) { return Err(()); }
    let _ = IN_FLIGHT.try_with(|v| v.borrow_mut().push(key));
    Ok(Some(Pop(key)))
}

#[derive(Default)]
pub(crate) struct DeclarationQueries {
    /// by DefId
    own_clauses: Table<OwnClauses>,
    /// the few definitions whose clause lowering reported errors: their crate and errors
    own_clause_errors: Mutex<crate::fxhash::HashMap<DefId, (u32, Box<[String]>)>>,
    /// by DefId
    generics: Table<Box<Generics>>,
    /// by impl index (the crate is the impl's)
    impl_trait_ref: Table<(TraitRef, u32)>,
    /// by impl index
    impl_super_outlives: Table<(Box<[Predicate]>, u32)>,
    /// by trait index (`Def::sub` of a trait; `prog.traits` only grows); a row is made only
    /// for the traits asked for
    trait_queries: Table<Box<TraitQueries>>,
    /// by DefId, sparse
    item_bounds: ItemBoundRows,
    /// the body-local definitions' own clauses and generics, sparse
    body_decls: BodyDeclRows,
    misses: MissStore,
}

impl DeclarationQueries {
    /// The cell's value, computed outside its Once (relax_base::query::init_once); the misses of
    /// that computation are recorded for the cell and replayed into the enclosing query.
    #[inline(always)]
    fn init<'a, T>(&self, cell: &'a OnceLock<T>, key: MissKey, krate: u32, compute: impl FnOnce() -> T, publish: impl FnOnce()) -> &'a T {
        let Some(value) = cell.get() else { return self.init_slow(cell, key, krate, compute, publish); };
        // Replaying nested misses makes every dependent cell retry after a module load.
        // (a cell's misses are published before its value: who reads the value sees `any`)
        self.misses.replay(key);
        value
    }

    #[cold]
    #[inline(never)]
    fn init_slow<'a, T>(&self, cell: &'a OnceLock<T>, key: MissKey, krate: u32, compute: impl FnOnce() -> T, publish: impl FnOnce()) -> &'a T {
        let misses = std::cell::Cell::new(Vec::new());
        let value = crate::query::init_once(cell, || {
            let enclosing = crate::program::missing_save();
            let value = compute();
            misses.set(crate::program::take_missing());
            crate::program::missing_restore(enclosing);
            value
        }, |_| {
            publish();
            self.misses.publish(key, krate, misses.take());
        });
        self.misses.replay(key);
        value
    }

    /// `init` of a slice cell, with the cycle guard (`enter_cyclic`).
    fn init_slice<'a>(&self, cell: &'a OnceLock<Box<[Predicate]>>, key: MissKey, krate: u32, compute: impl FnOnce() -> Vec<Predicate>) -> &'a [Predicate] {
        let Ok(_pop) = enter_cyclic(cell) else { return empty_slice(); };
        self.init(cell, key, krate, || compute().into(), || {})
    }

    /// The supertrait row of a trait; None for any other definition.
    fn trait_row(&self, prog: &Program, def: DefId) -> Option<&TraitQueries> {
        let d = prog.def(def);
        if d.kind != DefKind::Trait { return None; }
        let row = cell_of(&self.trait_queries, || prog.traits.len(), d.sub as usize).get_or_init(|| Box::new(TraitQueries {
            krate: d.krate, def, super_predicates: OnceLock::new(), implied_predicates: OnceLock::new(), filtered_supers: Default::default(),
        }));
        debug_assert_eq!(row.def, def, "a trait's row is its own");
        Some(row)
    }

    fn trait_row_mut(&mut self, prog: &Program, def: DefId) -> Option<&mut TraitQueries> {
        if def.0 as usize >= prog.defs.len() || prog.def(def).kind != DefKind::Trait { return None; }
        take_cell(&mut self.trait_queries, prog.def(def).sub as usize).and_then(|c| c.get_mut()).map(|row| &mut **row)
    }

    /// Drop the impl-indexed cells: the program's impls were renumbered
    /// (`Program::recollect_check_crate` compacts `prog.impls`), a cell would answer for
    /// another impl.
    pub(super) fn clear_impls(&mut self) {
        self.impl_trait_ref.take();
        self.impl_super_outlives.take();
        self.misses.retain(|k, _| !k.1.by_impl());
    }

    /// Drop the cells of the crates in `visible` (None: every crate).
    pub(super) fn invalidate_visible(&mut self, visible: Option<&[bool]>) {
        let seen = |krate: u32| visible.map_or(true, |v| v.get(krate as usize).copied().unwrap_or(true));
        clear_where(&mut self.own_clauses, visible, |c| c.krate);
        self.own_clause_errors.get_mut().unwrap_or_else(|e| e.into_inner()).retain(|_, (krate, _)| !seen(*krate));
        clear_where(&mut self.generics, visible, |g| g.krate);
        clear_where(&mut self.impl_trait_ref, visible, |c| c.1);
        clear_where(&mut self.impl_super_outlives, visible, |c| c.1);
        clear_where(&mut self.trait_queries, visible, |t| t.krate);
        if visible.is_none() { self.item_bounds.clear(); } else { self.item_bounds.retain(|_, r| !seen(r.krate)); }
        if visible.is_none() { self.body_decls.clear(); } else { self.body_decls.retain(|_, r| !seen(r.krate)); }
        self.misses.retain(|_, krate| !seen(krate));
    }

    pub(super) fn prepare(&mut self, prog: &Program, loaded: bool, own_crate: bool, visible: Option<&[bool]>) {
        if !loaded && !own_crate { self.invalidate_visible(visible); }
        self.resize(prog.defs.len(), prog.impls.len(), prog.traits.len());
        self.reset_with_misses(prog);
    }

    /// Drop the cells a deferred module load left incomplete: the cells with misses.
    fn reset_with_misses(&mut self, prog: &Program) {
        for (def, slot, name) in self.misses.drain() {
            let d = def.0 as usize;
            if def.is_body_local() {
                match slot {
                    QuerySlot::OwnClauses => {
                        self.body_decls.reset(def, |r| { r.own_clauses.take(); });
                        self.own_clause_errors.get_mut().unwrap_or_else(|e| e.into_inner()).remove(&def);
                    }
                    QuerySlot::Generics => self.body_decls.reset(def, |r| { r.generics.take(); }),
                    _ => {}
                }
                continue;
            }
            if slot.by_impl() {
                if d >= prog.defs.len() || prog.def(def).kind != DefKind::Impl { continue; }
                let sub = prog.def(def).sub as usize;
                if slot == QuerySlot::ImplTraitRef {
                    if let Some(c) = take_cell(&mut self.impl_trait_ref, sub) { c.take(); }
                } else if let Some(c) = take_cell(&mut self.impl_super_outlives, sub) { c.take(); }
                continue;
            }
            match slot {
                QuerySlot::OwnClauses => {
                    if let Some(c) = take_cell(&mut self.own_clauses, d) { c.take(); }
                    self.own_clause_errors.get_mut().unwrap_or_else(|e| e.into_inner()).remove(&def);
                }
                QuerySlot::Generics => { if let Some(c) = take_cell(&mut self.generics, d) { c.take(); } }
                QuerySlot::ExplicitItemBounds => {
                    // the errors the incomplete lowering set go with it (a set error stays set:
                    // the retry would keep the stale one), an RPITIT's on its opaque type too
                    self.item_bounds.reset(def, |r| { r.explicit_item_bounds.take(); r.opaque_bound_errors.take(); });
                    if d < prog.defs.len() {
                        if let Some(ImplTraitInTraitData::Trait { opaque_def_id, .. }) = prog.impl_trait_in_trait_data.get(&def) {
                            self.item_bounds.reset(*opaque_def_id, |r| { r.opaque_bound_errors.take(); });
                        }
                    }
                }
                QuerySlot::ItemBounds => self.item_bounds.reset(def, |r| { r.item_bounds.take(); }),
                _ => {
                    let Some(row) = self.trait_row_mut(prog, def) else { continue; };
                    match slot {
                        QuerySlot::SuperPredicates => { row.super_predicates.take(); }
                        QuerySlot::ImpliedPredicates => { row.implied_predicates.take(); }
                        QuerySlot::FilteredSupers => { row.filtered_supers.get_mut().unwrap_or_else(|e| e.into_inner()).remove(&name); }
                        _ => {}
                    }
                }
            }
        }
    }

    /// Drop every cell of the definitions `gone` (an impl's header cells too).
    pub(super) fn invalidate(&mut self, prog: &Program, gone: &[DefId]) {
        if gone.is_empty() { return; }
        let bounds = !self.item_bounds.is_empty();
        for &def in gone {
            let d = def.0 as usize;
            if let Some(c) = take_cell(&mut self.own_clauses, d) { c.take(); }
            let errors = self.own_clause_errors.get_mut().unwrap_or_else(|e| e.into_inner());
            if !errors.is_empty() { errors.remove(&def); }
            if let Some(c) = take_cell(&mut self.generics, d) { c.take(); }
            if bounds { self.item_bounds.remove(def); }
            if d < prog.defs.len() && prog.def(def).kind == DefKind::Impl {
                let sub = prog.def(def).sub as usize;
                if let Some(c) = take_cell(&mut self.impl_trait_ref, sub) { c.take(); }
                if let Some(c) = take_cell(&mut self.impl_super_outlives, sub) { c.take(); }
            }
            if d < prog.defs.len() && prog.def(def).kind == DefKind::Trait {
                if let Some(c) = take_cell(&mut self.trait_queries, prog.def(def).sub as usize) { c.take(); }
            }
        }
        // a body-local definition's rows go with it, and with its owner (its body is collected
        // again with the owner: the same ids, new declarations)
        if !self.body_decls.is_empty() {
            let gone: crate::fxhash::HashSet<DefId> = gone.iter().copied().collect();
            self.body_decls.retain(|d, _| !gone.contains(&d) && !gone.contains(&d.skeleton()));
        }
        if *self.misses.any.get_mut() {
            let gone: crate::fxhash::HashSet<DefId> = gone.iter().copied().collect();
            self.misses.retain(|k, _| !gone.contains(&k.0) && !gone.contains(&k.0.skeleton()));
        }
    }

    /// Drop the cells of the body-local definitions of `owners` (a body-only edit: the next
    /// query computes them again), with their errors and misses.
    pub(super) fn clear_body_owners(&mut self, owners: &[DefId]) {
        let owners: crate::fxhash::HashSet<DefId> = owners.iter().map(|d| d.skeleton()).collect();
        if owners.is_empty() { return; }
        if !self.body_decls.is_empty() { self.body_decls.remove_owners(&owners); }
        let errors = self.own_clause_errors.get_mut().unwrap_or_else(|e| e.into_inner());
        if !errors.is_empty() { errors.retain(|d, _| !(d.is_body_local() && owners.contains(&d.skeleton()))); }
        if *self.misses.any.get_mut() {
            self.misses.retain(|k, _| !(k.0.is_body_local() && owners.contains(&k.0.skeleton())));
        }
    }

    /// (tests) A row for body-local `def`, as a declaration query of it makes one.
    #[cfg(test)]
    pub(super) fn touch_body_decl(&self, prog: &Program, def: DefId) { self.body_decls.row(prog, def); }

    /// (tests) The owners with body-local rows, ascending.
    #[cfg(test)]
    pub(super) fn body_decl_owners(&self) -> Vec<DefId> {
        let mut owners: Vec<DefId> = self.body_decls.rows.snapshot().into_keys().map(DefId::skeleton).collect();
        owners.sort_unstable_by_key(|d| d.0);
        owners.dedup();
        owners
    }

    fn resize(&mut self, defs: usize, impls: usize, traits: usize) {
        resize(&mut self.own_clauses, defs);
        resize(&mut self.generics, defs);
        resize(&mut self.impl_trait_ref, impls);
        resize(&mut self.impl_super_outlives, impls);
        resize(&mut self.trait_queries, traits);
    }

    /// Cells for the defs added since the table was made: a body edit's new closures, anonymous
    /// constants and opaque types (def_collector, at the commit) and items added inside a body.
    pub(super) fn grow(&mut self, defs: usize, impls: usize, traits: usize) {
        grow(&mut self.own_clauses, defs);
        grow(&mut self.generics, defs);
        grow(&mut self.impl_trait_ref, impls);
        grow(&mut self.impl_super_outlives, impls);
        grow(&mut self.trait_queries, traits);
    }

    /// Keep the cells of the definitions before `first`. The impl-indexed cells all go: the
    /// suffix collection that follows publishes the declarations anyway.
    pub(super) fn retain_prefix(&mut self, first: usize) {
        if let Some(cells) = self.own_clauses.get_mut() { cells.truncate(first); }
        if let Some(cells) = self.generics.get_mut() { cells.truncate(first); }
        if let Some(cells) = self.trait_queries.get_mut() {
            for cell in cells { if cell.get().is_some_and(|t| t.def.0 as usize >= first) { cell.take(); } }
        }
        // (a body-local definition goes with its owner)
        self.item_bounds.retain(|d, _| (d.skeleton().0 as usize) < first);
        self.body_decls.retain(|d, _| (d.skeleton().0 as usize) < first);
        self.own_clause_errors.get_mut().unwrap_or_else(|e| e.into_inner()).retain(|d, _| (d.skeleton().0 as usize) < first);
        self.impl_trait_ref.take();
        self.impl_super_outlives.take();
        self.misses.retain(|k, _| (k.0.skeleton().0 as usize) < first && !k.1.by_impl());
    }
}

impl Tcx {
    /// Even a cell hit must publish its declaration dependency to an enclosing query.
    fn read_declaration(&self, prog: &Program, def: DefId) {
        self.queries.read_def_declarations(prog, def).expect("declaration input");
    }

    /// The definition's own clauses (`own_clauses_uncached`: the clauses and their errors).
    pub(crate) fn declared_own_clauses(&self, prog: &Program, def: DefId, compute: impl FnOnce() -> (Vec<Predicate>, Vec<String>)) -> &[Predicate] {
        if let Some(facts) = self.codedb.as_ref().and_then(|db| db.facts(def)) { return &facts.header.predicates; }
        self.read_declaration(prog, def);
        let q = &self.declarations;
        let cell = if def.is_body_local() { &q.body_decls.row(prog, def).own_clauses } else { cell_of(&q.own_clauses, || prog.defs.len(), def.0 as usize) };
        let Ok(_pop) = enter_cyclic(cell) else { return empty_slice(); };
        let krate = prog.def(def.skeleton()).krate;
        let errors = std::cell::Cell::new(Vec::new());
        &q.init(cell, (def, QuerySlot::OwnClauses, NO_NAME), krate, || {
            let (clauses, e) = compute();
            let has_errors = !e.is_empty();
            errors.set(e);
            OwnClauses { clauses: clauses.into(), krate, has_errors }
        }, || {
            let errors = errors.take();
            if !errors.is_empty() {
                q.own_clause_errors.lock().unwrap_or_else(|e| e.into_inner()).insert(def, (krate, errors.into()));
            }
        }).clauses
    }

    /// The errors of `declared_own_clauses` (asked for first). A cell without errors answers
    /// without the lock the parallel signature checks would all take.
    pub(crate) fn declared_own_clause_errors(&self, def: DefId) -> Vec<String> {
        let q = &self.declarations;
        if def.is_body_local() {
            if q.body_decls.peek(def).is_some_and(|r| r.own_clauses.get().is_some_and(|c| !c.has_errors)) { return Vec::new(); }
        } else {
            let row = q.own_clauses.get().and_then(|cells| cells.get(def.0 as usize)).and_then(|c| c.get());
            if row.is_some_and(|r| !r.has_errors) { return Vec::new(); }
        }
        q.own_clause_errors.lock().unwrap_or_else(|e| e.into_inner())
            .get(&def).map_or_else(Vec::new, |(_, e)| e.to_vec())
    }

    pub(crate) fn declared_generics(&self, prog: &Program, def: DefId, compute: impl FnOnce() -> GenericIndices) -> &GenericIndices {
        if let Some(facts) = self.codedb.as_ref().and_then(|db| db.facts(def)) { return &facts.header.generics; }
        self.read_declaration(prog, def);
        let q = &self.declarations;
        let krate = prog.def(def.skeleton()).krate;
        let cell = if def.is_body_local() { &q.body_decls.row(prog, def).generics } else { cell_of(&q.generics, || prog.defs.len(), def.0 as usize) };
        &q.init(cell, (def, QuerySlot::Generics, NO_NAME), krate,
            || Box::new(Generics { indices: compute(), krate }), || {}).indices
    }

    pub(crate) fn declared_impl_trait_ref(&self, prog: &Program, imp: DefId, compute: impl FnOnce() -> TraitRef) -> &TraitRef {
        if let Some(facts) = self.codedb.as_ref().and_then(|db| db.facts(imp)) { return crate::query::init_once(&facts.identity, compute, |_| {}); }
        self.read_declaration(prog, imp);
        let q = &self.declarations;
        let def = prog.def(imp);
        debug_assert_eq!(def.kind, DefKind::Impl);
        &q.init(cell_of(&q.impl_trait_ref, || prog.impls.len(), def.sub as usize), (imp, QuerySlot::ImplTraitRef, NO_NAME), def.krate,
            || (compute(), def.krate), || {}).0
    }

    pub(crate) fn declared_impl_super_outlives(&self, prog: &Program, imp: DefId, compute: impl FnOnce() -> Vec<Predicate>) -> &[Predicate] {
        if let Some(facts) = self.codedb.as_ref().and_then(|db| db.facts(imp)) { return crate::query::init_once(&facts.outlives, compute, |_| {}); }
        self.read_declaration(prog, imp);
        let q = &self.declarations;
        let def = prog.def(imp);
        debug_assert_eq!(def.kind, DefKind::Impl);
        &q.init(cell_of(&q.impl_super_outlives, || prog.impls.len(), def.sub as usize), (imp, QuerySlot::ImplSuperOutlives, NO_NAME), def.krate,
            || (compute().into(), def.krate), || {}).0
    }

    pub(crate) fn declared_super_predicates(&self, prog: &Program, def: DefId, compute: impl FnOnce() -> Vec<Predicate>) -> &[Predicate] {
        self.read_declaration(prog, def);
        let Some(row) = self.declarations.trait_row(prog, def) else { return empty_slice(); };
        self.declarations.init_slice(&row.super_predicates, (def, QuerySlot::SuperPredicates, NO_NAME), row.krate, compute)
    }

    pub(crate) fn declared_implied_predicates(&self, prog: &Program, def: DefId, compute: impl FnOnce() -> Vec<Predicate>) -> &[Predicate] {
        self.read_declaration(prog, def);
        let Some(row) = self.declarations.trait_row(prog, def) else { return empty_slice(); };
        self.declarations.init_slice(&row.implied_predicates, (def, QuerySlot::ImpliedPredicates, NO_NAME), row.krate, compute)
    }

    pub(crate) fn declared_filtered_supers(&self, prog: &Program, def: DefId, name: Sym, compute: impl FnOnce() -> Vec<Predicate>) -> Vec<Predicate> {
        self.read_declaration(prog, def);
        let Some(row) = self.declarations.trait_row(prog, def) else { return Vec::new(); };
        let cell = row.filtered_supers.lock().unwrap_or_else(|e| e.into_inner()).entry(name).or_default().clone();
        self.declarations.init_slice(&cell, (def, QuerySlot::FilteredSupers, name), row.krate, compute).to_vec()
    }

    pub(crate) fn declared_explicit_item_bounds(&self, prog: &Program, def: DefId, compute: impl FnOnce() -> Vec<Predicate>) -> &[Predicate] {
        self.read_declaration(prog, def);
        let row = self.declarations.item_bounds.row(prog, def);
        self.declarations.init_slice(&row.explicit_item_bounds, (def, QuerySlot::ExplicitItemBounds, NO_NAME), row.krate, compute)
    }

    pub(crate) fn declared_item_bounds(&self, prog: &Program, def: DefId, compute: impl FnOnce() -> Vec<Predicate>) -> &[Predicate] {
        self.read_declaration(prog, def);
        let row = self.declarations.item_bounds.row(prog, def);
        self.declarations.init_slice(&row.item_bounds, (def, QuerySlot::ItemBounds, NO_NAME), row.krate, compute)
    }

    /// Set once, by the opaque type's explicit_item_bounds.
    pub(crate) fn set_opaque_bound_errors(&self, prog: &Program, opaque: DefId, errors: Vec<String>) {
        self.read_declaration(prog, opaque);
        let _ = self.declarations.item_bounds.row(prog, opaque).opaque_bound_errors.set(errors.into());
    }

    pub(crate) fn declared_opaque_bound_errors(&self, prog: &Program, opaque: DefId) -> &[String] {
        self.read_declaration(prog, opaque);
        self.declarations.item_bounds.row(prog, opaque).opaque_bound_errors.get().map_or(&[], |v| v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Crate `a` (crate 0) and crate `b` (crate 1, over `a`), collected.
    fn two_crates(a: &str, b: &str) -> (Program, Tcx) {
        let session = Arc::new(crate::Session::default());
        let root = std::env::temp_dir().join(format!("relax-declq-{}", crate::unique_test_suffix()));
        std::fs::create_dir_all(&root).unwrap();
        let (pa, pb) = (root.join("a.rs"), root.join("b.rs"));
        std::fs::write(&pa, a).unwrap();
        std::fs::write(&pb, b).unwrap();
        let mut prog = Program::new(&session);
        let ka = prog.load_crate("a", pa.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        let name_a = prog.syms.intern("a");
        prog.load_crate("b", pb.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![(name_a, ka)]).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        prog.resolve_imports();
        assert!(prog.errors.is_empty(), "{:?}", prog.errors);
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        (prog, tcx)
    }

    fn named(prog: &Program, krate: u32, name: &str) -> DefId {
        DefId(prog.defs.iter().position(|d| d.krate == krate && prog.syms.str(d.name) == name)
            .unwrap_or_else(|| panic!("missing {name} in crate {krate}")) as u32)
    }

    fn impl_of(prog: &Program, krate: u32) -> DefId {
        DefId(prog.defs.iter().position(|d| d.krate == krate && d.kind == DefKind::Impl).expect("an impl") as u32)
    }

    fn set<T>(table: &Table<T>, index: usize) -> bool {
        table.get().and_then(|cells| cells.get(index)).is_some_and(|c| c.get().is_some())
    }

    /// A cell asked for while it is being computed answers empty (no hang, no leak); grown tables
    /// cover appended definitions and impls; dropping the declarations of crate 0 drops only its
    /// cells, crate 1's stay.
    #[test]
    fn flat_declaration_queries_cycle_and_grow_and_visible_invalidation() {
        let (prog, tcx) = two_crates("#![no_std]
            #[lang = \"sized\"] pub trait Sized {}
            pub trait A {}
            pub trait Sub: A {}
            pub struct SA;
            impl A for SA {}
            pub fn fa<T: A>(x: T) -> T { x }
            pub trait R { fn r(&self) -> impl Sized; }",
            "#![no_std]
            pub trait B: a::A {}
            pub struct SB;
            impl a::A for SB {}
            pub fn fb<T: B>(x: T) -> T { x }");
        let (sub, b) = (named(&prog, 0, "Sub"), named(&prog, 1, "B"));
        let (fa, fb) = (named(&prog, 0, "fa"), named(&prog, 1, "fb"));
        let (ia, ib) = (impl_of(&prog, 0), impl_of(&prog, 1));

        // the cycle guard: the nested ask of the cell being computed sees the empty declaration
        let a_trait = named(&prog, 0, "A");
        let outer = tcx.declared_super_predicates(&prog, a_trait, || {
            assert!(tcx.declared_super_predicates(&prog, a_trait, || unreachable!("a nested computation")).is_empty(), "the nested ask is empty");
            Vec::new()
        });
        assert!(outer.is_empty(), "A has no supertraits");

        for d in [sub, b] { assert_eq!(tcx.explicit_super_predicates_of(&prog, d).len(), 1, "one supertrait"); }
        for d in [fa, fb] {
            assert!(!tcx.own_clauses_of(&prog, d).is_empty(), "a bounded fn has clauses");
            assert_eq!(tcx.generic_indices_of(&prog, d).types_consts, [0], "one type param");
        }
        let trait_a = named(&prog, 0, "A");
        for i in [ia, ib] { assert_eq!(tcx.identity_impl_trait_ref(&prog, i).def_id, trait_a, "an impl of A"); }

        // `has_errors` sits in the clauses cell's padding
        assert_eq!(std::mem::size_of::<OnceLock<OwnClauses>>(), 32, "the own-clauses cell stays 32 B");
        assert!(tcx.own_clauses_errors(&prog, fa).is_empty() && !tcx.declarations.own_clauses.get().unwrap()[fa.0 as usize].get().unwrap().has_errors, "a clean cell answers without errors");
        // a non-trait has no supertrait row: an impl answers empty
        assert!(tcx.explicit_super_predicates_of(&prog, ia).is_empty() && tcx.explicit_supertraits_containing_assoc_item(&prog, ia, prog.syms.intern_late("X")).is_empty(), "an impl has no supertraits");

        let mut tcx = tcx;
        // a deferred load's miss on an RPITIT's explicit item bounds drops the bound errors set
        // with them, the opaque type's too: the retry sets them afresh
        let (assoc, opaque) = prog.impl_trait_in_trait_data.iter().find_map(|(d, data)| match data {
            ImplTraitInTraitData::Trait { opaque_def_id, .. } => Some((*d, *opaque_def_id)),
            _ => None,
        }).expect("an RPITIT");
        for d in [assoc, opaque] { tcx.set_opaque_bound_errors(&prog, d, vec!["stale".into()]); }
        assert_eq!(tcx.declared_opaque_bound_errors(&prog, opaque), ["stale"]);
        tcx.declarations.misses.publish((assoc, QuerySlot::ExplicitItemBounds, NO_NAME), 0, vec![(0, "a::later".into())]);
        tcx.declarations.reset_with_misses(&prog);
        assert!(tcx.declared_opaque_bound_errors(&prog, assoc).is_empty() && tcx.declared_opaque_bound_errors(&prog, opaque).is_empty(), "the stale bound errors go");
        tcx.set_opaque_bound_errors(&prog, opaque, vec!["fresh".into()]);
        assert_eq!(tcx.declared_opaque_bound_errors(&prog, opaque), ["fresh"], "the retry's errors are set");
        assert!(!tcx.declarations.item_bounds.is_empty(), "item-bound rows are made by DefId on demand");

        let q = &mut tcx.declarations;
        let (sa, sb) = (prog.def(ia).sub as usize, prog.def(ib).sub as usize);
        let row = |q: &DeclarationQueries, d: DefId| q.trait_queries.get().and_then(|c| c[prog.def(d).sub as usize].get()).is_some_and(|r| r.def == d && r.super_predicates.get().is_some());
        assert!(set(&q.own_clauses, fa.0 as usize) && set(&q.generics, fb.0 as usize) && set(&q.impl_trait_ref, sa) && row(q, sub) && row(q, b), "the cells are set");
        q.invalidate_visible(Some(&[true, false]));
        assert!(!set(&q.own_clauses, fa.0 as usize) && !set(&q.generics, fa.0 as usize), "crate 0's def cells go");
        assert!(!set(&q.impl_trait_ref, sa) && !row(q, sub), "crate 0's impl and trait cells go");
        assert!(set(&q.own_clauses, fb.0 as usize) && set(&q.generics, fb.0 as usize), "crate 1's def cells stay");
        assert!(set(&q.impl_trait_ref, sb) && row(q, b), "crate 1's impl and trait cells stay");

        // the tables grow to the definitions and impls a commit appends
        let (defs, impls, traits) = (prog.defs.len(), prog.impls.len(), prog.traits.len());
        q.grow(defs + 16, impls + 4, traits + 2);
        assert!(q.own_clauses.get().unwrap().len() == defs + 16 && q.generics.get().unwrap().len() == defs + 16, "def tables grown");
        assert!(q.trait_queries.get().unwrap().len() == traits + 2 && q.impl_trait_ref.get().unwrap().len() == impls + 4, "trait and impl tables grown");
        let _ = cell_of(&q.own_clauses, || unreachable!(), defs + 15).set(OwnClauses { clauses: Box::default(), krate: 1, has_errors: false });
        assert!(set(&q.own_clauses, fb.0 as usize) && set(&q.own_clauses, defs + 15), "an appended cell is usable");
        q.retain_prefix(defs);
        assert!(q.own_clauses.get().unwrap().len() == defs && q.impl_trait_ref.get().is_none(), "the suffix and the impl cells go");
        q.invalidate_visible(None);
        assert!(q.own_clauses.get().is_none() && q.trait_queries.get().is_none() && q.item_bounds.is_empty(), "every cell goes");
    }
}
