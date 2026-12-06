//! Lazy, process-local indexes of the method probe's candidate sources (W2.5c): the items of
//! the inherent impls of a self-type key by name, the methods of the traits in scope of a module
//! by name, each trait's methods by name and its `#[rustc_skip_during_method_dispatch]` bits.
//!
//! Every table is filled on first use and holds only what the impl and trait tables and the
//! module's trait scope already say: nothing here lowers a signature (`Tcx::sigs` stays lazy and
//! `verify_collected` sees the same cells) or decodes a trait no module in use has in scope.
//! A declaration publish (`Tcx::publish_declaration_inputs_with_solver`) drops every table, a
//! file-bodies publish the module scopes; an impl recorded mid-collection drops them too.
use crate::conc::MemoMap;
use crate::fxhash::HashMap;
use crate::program::{DefId, DefKind, Program, Sym};
use crate::tcx::{Tcx, TyKey};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};

/// One item of an inherent impl (12 bytes; its signature is not lowered here).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct InherentItem {
    pub item: DefId,
    pub imp: DefId,
    /// a `DefKind::AssocFn` (the method probe's candidates); other associated items stay for
    /// path probes (`Type::CONST`)
    pub is_fn: bool,
}

/// The items of the inherent impls of one self-type key, by name, in `tcx.inherent[key]` order
/// and each impl's item order (an impl listed twice is listed twice: callers see what the scan
/// over the impl list saw).
pub(crate) struct InherentKeyIndex {
    by_name: HashMap<Sym, Box<[InherentItem]>>,
}

impl InherentKeyIndex {
    pub(crate) fn get(&self, name: Sym) -> &[InherentItem] {
        self.by_name.get(&name).map_or(&[], |v| &v[..])
    }
}

/// The methods (`AssocFn` items) of the traits in scope of one module, by name: sorted by
/// `DefId`, without duplicates.
pub(crate) struct ModuleTraitMethodIndex {
    by_name: HashMap<Sym, Box<[DefId]>>,
}

/// The methods of one trait, sorted by name (stable: a repeated name keeps the trait's order).
pub(crate) struct TraitMethodEntry {
    fns: Box<[(Sym, DefId)]>,
}

impl TraitMethodEntry {
    fn build(prog: &Program, td: DefId) -> TraitMethodEntry {
        let mut fns: Vec<(Sym, DefId)> = Vec::new();
        for &item in &prog.traits[prog.def(td).sub as usize] {
            let d = prog.def(item);
            if d.kind == DefKind::AssocFn { fns.push((d.name, item)); }
        }
        fns.sort_by_key(|&(name, _)| name);
        TraitMethodEntry { fns: fns.into_boxed_slice() }
    }

    fn named(&self, name: Sym) -> &[(Sym, DefId)] {
        let lo = self.fns.partition_point(|&(n, _)| n < name);
        let hi = lo + self.fns[lo..].partition_point(|&(n, _)| n == name);
        &self.fns[lo..hi]
    }
}

/// `#[rustc_skip_during_method_dispatch(...)]` of a trait: `SKIP_KNOWN` once read.
pub(crate) const SKIP_KNOWN: u8 = 1 << 0;
pub(crate) const SKIP_ARRAY: u8 = 1 << 1;
pub(crate) const SKIP_BOXED_SLICE: u8 = 1 << 2;

/// What the fast autoderef path did (counted only when `verify` is on: no shared counter is
/// written on the hot path of a parallel check).
pub(crate) const FAST_STEPS: usize = 0;
pub(crate) const FAST_FALLBACK: usize = 1;
pub(crate) const FAST_OVERFLOW: usize = 2;

pub(crate) struct MethodIndex {
    inherent_by_key: MemoMap<TyKey, Arc<InherentKeyIndex>>,
    module_trait_methods: MemoMap<u32, Arc<ModuleTraitMethodIndex>>,
    /// by trait sub (`prog.traits` index), sized when first read
    trait_methods: OnceLock<Box<[OnceLock<Box<TraitMethodEntry>>]>>,
    /// by trait sub, sized when first read
    skip_dispatch: OnceLock<Box<[AtomicU8]>>,
    /// any table above holds an entry (invalidation is free otherwise)
    populated: AtomicBool,
    /// `module_trait_methods` holds an entry
    modules_populated: AtomicBool,
    /// `RELAX_SOLVER_VERIFY=1`: the fast autoderef steps are checked against the canonical ones
    pub(crate) verify: bool,
    /// the probe takes the fast autoderef path where it applies (tests compare it off)
    pub(crate) fast_autoderef: bool,
    pub(crate) fast_stats: [AtomicU32; 3],
}

impl MethodIndex {
    pub(crate) fn new() -> MethodIndex {
        MethodIndex {
            inherent_by_key: MemoMap::with_bits(10),
            module_trait_methods: MemoMap::with_bits(8),
            trait_methods: OnceLock::new(),
            skip_dispatch: OnceLock::new(),
            populated: AtomicBool::new(false),
            modules_populated: AtomicBool::new(false),
            verify: std::env::var_os("RELAX_SOLVER_VERIFY").as_deref() == Some(std::ffi::OsStr::new("1")),
            fast_autoderef: true,
            fast_stats: Default::default(),
        }
    }

    #[inline]
    fn mark_populated(&self) {
        if !self.populated.load(Ordering::Relaxed) { self.populated.store(true, Ordering::Relaxed); }
    }

    /// (any index built, a module index built)
    #[cfg(test)]
    pub(crate) fn populated(&self) -> (bool, bool) {
        (self.populated.load(Ordering::Relaxed), self.modules_populated.load(Ordering::Relaxed))
    }

    /// The impl or trait tables changed: every index goes (O(1) when none was built).
    pub(crate) fn invalidate(&mut self) {
        if !std::mem::replace(self.populated.get_mut(), false) { return; }
        self.inherent_by_key.clear();
        if std::mem::replace(self.modules_populated.get_mut(), false) { self.module_trait_methods.clear(); }
        self.trait_methods.take();
        self.skip_dispatch.take();
    }

    /// A module's trait scope may have changed (a body's `use Trait;`): the module indexes go.
    pub(crate) fn clear_module_traits(&mut self) {
        if std::mem::replace(self.modules_populated.get_mut(), false) { self.module_trait_methods.clear(); }
    }

    /// `f` over the items called `name` of the inherent impls of `key` (empty: none).
    pub(crate) fn with_inherent<R>(&self, tcx: &Tcx, prog: &Program, key: TyKey, name: Sym, f: impl FnOnce(&[InherentItem]) -> R) -> R {
        // (a hit reads the entry in place: no shared count is bumped on the hot path)
        let mut f = Some(f);
        if let Some(r) = self.inherent_by_key.with(&key, |index| (f.take().unwrap())(index.get(name))) { return r; }
        let index = {
            let mut by_name: HashMap<Sym, Vec<InherentItem>> = HashMap::default();
            if let Some(impls) = tcx.inherent.get(&key) {
                for &imp in impls {
                    for &item in &prog.impls[prog.def(imp).sub as usize].items {
                        let d = prog.def(item);
                        by_name.entry(d.name).or_default().push(InherentItem { item, imp, is_fn: d.kind == DefKind::AssocFn });
                    }
                }
            }
            let index = Arc::new(InherentKeyIndex { by_name: by_name.into_iter().map(|(k, v)| (k, v.into_boxed_slice())).collect() });
            self.mark_populated();
            self.inherent_by_key.insert_first(key, index)
        };
        (f.take().unwrap())(index.get(name))
    }

    /// `f` over the methods called `name` of the traits in scope of `module` (sorted by `DefId`).
    pub(crate) fn with_module_trait_fns<R>(&self, prog: &Program, module: u32, name: Sym, f: impl FnOnce(&[DefId]) -> R) -> R {
        let mut f = Some(f);
        if let Some(r) = self.module_trait_methods.with(&module, |index| (f.take().unwrap())(index.by_name.get(&name).map_or(&[], |v| &v[..]))) { return r; }
        let index = {
            let mut by_name: HashMap<Sym, Vec<DefId>> = HashMap::default();
            for &td in prog.traits_in_scope(module).iter() {
                if prog.def(td).kind != DefKind::Trait { continue; }
                self.with_trait_fns(prog, td, |e| for &(n, item) in &e.fns { by_name.entry(n).or_default().push(item); });
            }
            let by_name = by_name.into_iter().map(|(k, mut v)| { v.sort_unstable(); v.dedup(); (k, v.into_boxed_slice()) }).collect();
            self.mark_populated();
            if !self.modules_populated.load(Ordering::Relaxed) { self.modules_populated.store(true, Ordering::Relaxed); }
            self.module_trait_methods.insert_first(module, Arc::new(ModuleTraitMethodIndex { by_name }))
        };
        (f.take().unwrap())(index.by_name.get(&name).map_or(&[], |v| &v[..]))
    }

    /// `f` over the method entry of trait `td`.
    fn with_trait_fns<R>(&self, prog: &Program, td: DefId, f: impl FnOnce(&TraitMethodEntry) -> R) -> R {
        let sub = prog.def(td).sub as usize;
        let table = self.trait_methods.get_or_init(|| {
            self.mark_populated();
            (0..prog.traits.len()).map(|_| OnceLock::new()).collect()
        });
        match table.get(sub) {
            Some(cell) => f(cell.get_or_init(|| Box::new(TraitMethodEntry::build(prog, td)))),
            // a trait recorded after the table was sized (mid-collection): read directly
            None => f(&TraitMethodEntry::build(prog, td)),
        }
    }

    /// The methods called `name` of trait `td` (one, but for a duplicate definition), each
    /// passed to `f` in the trait's order.
    pub(crate) fn trait_fns_named(&self, prog: &Program, td: DefId, name: Sym, mut f: impl FnMut(DefId)) {
        if prog.def(td).kind != DefKind::Trait { return; }
        self.with_trait_fns(prog, td, |e| for &(_, item) in e.named(name) { f(item); });
    }

    /// `#[rustc_skip_during_method_dispatch]` of trait `td`: SKIP_ARRAY / SKIP_BOXED_SLICE.
    pub(crate) fn skip_dispatch_bits(&self, prog: &Program, td: DefId) -> u8 {
        let def = prog.def(td);
        if def.kind != DefKind::Trait { return skip_dispatch_of(prog, td); }
        let table = self.skip_dispatch.get_or_init(|| {
            self.mark_populated();
            (0..prog.traits.len()).map(|_| AtomicU8::new(0)).collect()
        });
        let Some(cell) = table.get(def.sub as usize) else { return skip_dispatch_of(prog, td) };
        let bits = cell.load(Ordering::Relaxed);
        if bits & SKIP_KNOWN != 0 { return bits; }
        let bits = skip_dispatch_of(prog, td);
        cell.store(bits, Ordering::Relaxed);
        bits
    }
}

/// The attribute scan of probe.rs:2018-2035: any `array` / `boxed_slice` token in a
/// `#[rustc_skip_during_method_dispatch(...)]` of the trait.
fn skip_dispatch_of(prog: &Program, td: DefId) -> u8 {
    let def = prog.def(td);
    let file = &prog.files[def.file as usize];
    let mut bits = SKIP_KNOWN;
    for attr in file.ast.list(file.ast.item(def.item).attrs) {
        if crate::cfg::tok_str(prog.src(def.file), attr.toks.lo as usize) != b"rustc_skip_during_method_dispatch" { continue; }
        for i in attr.toks.lo + 1..attr.toks.hi {
            match crate::cfg::tok_str(prog.src(def.file), i as usize) {
                b"array" => bits |= SKIP_ARRAY,
                b"boxed_slice" => bits |= SKIP_BOXED_SLICE,
                _ => {}
            }
        }
    }
    bits
}
