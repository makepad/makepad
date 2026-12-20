// ported from N:rustc_middle/src/ty/trait_def.rs @8d1a764 (TraitImpls, for_each_relevant_impl)
//! The per-trait impl dispatch index the solver's impl assembly reads: built lazily on the first
//! query of a trait from `trait_impls_of`, `impl_self` and `impl_trait_args` (Tcx adapters), and
//! dropped whole when the impl tables change (Tcx::publish_declaration_inputs_with_solver,
//! collect_added_inner, the impl recording of a collection).
//!
//! Each trait's impls sit in one contiguous array, `blanket | ints | floats | other heads`, every
//! `by_self` range a slice of it, so a goal visits only the impls whose self type may unify with
//! its own (rustc's `non_blanket_impls` / `blanket_impls`), and high-fanout buckets of traits with
//! a second type parameter (`From`, `PartialEq`, `Add`, ...) are split once more by that argument.
//! Every filter here is a pre-filter of `DeepRejectCtxt::relate_rigid_infer`: an impl it skips is
//! one deep rejection would have rejected.
use crate::ast::GenericParamKind;
use crate::consts::GenericArg;
use crate::codedb_types::{CandidateQuery, ImplCandidate, ImplIndex, ReadError};
use crate::fxhash::HashMap;
use crate::next_solver::fast_reject::{simplify_type, SimplifiedType};
use crate::next_solver::{ClausePolarity, TraitRef};
use crate::program::{DefId, DefKind, Program};
use crate::tcx::Tcx;
use crate::types::{TyId, TyKind, Types};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;

/// Compact 64-bit encoding of `Option<SimplifiedType>` for 2nd-arg (`arg1`) fast filtering.
/// `0` = wildcard (trait has no 2nd type param, or impl's arg1 is Param/Alias/Infer/Error/Closure).
pub(crate) const ARG1_NONE: u64 = 0;
/// Goal-only sentinel: matches ONLY wildcard impls.
const ARG1_GOAL_CLOSURE: u64 = 18u64 << 32;

/// (key, is_int, is_float). A goal's `?int` / `?float` is `(ARG1_NONE, true/false, false/true)`.
#[inline]
pub(crate) fn pack_arg1(tys: &Types, ty: TyId, is_goal: bool) -> (u64, bool, bool) {
    match tys.kind(ty) {
        TyKind::IntVar(_) if is_goal => return (ARG1_NONE, true, false),
        TyKind::FloatVar(_) if is_goal => return (ARG1_NONE, false, true),
        TyKind::Error | TyKind::Const(_) => return (ARG1_NONE, false, false),
        _ => {}
    }
    let Some(s) = simplify_type(tys, ty) else {
        return (ARG1_NONE, false, false);
    };
    let (tag, payload, is_int, is_float) = match s {
        SimplifiedType::Bool => (1u64, 0u32, false, false),
        SimplifiedType::Char => (2, 0, false, false),
        SimplifiedType::Int(p) => (3, p as u32, true, false),
        SimplifiedType::Float(p) => (4, p as u32, false, true),
        SimplifiedType::Adt(d) => (5, d.0, false, false),
        SimplifiedType::Foreign(d) => (6, d.0, false, false),
        SimplifiedType::Str => (7, 0, false, false),
        SimplifiedType::Array => (8, 0, false, false),
        SimplifiedType::Slice => (9, 0, false, false),
        SimplifiedType::Ref(m) => (10, m as u32, false, false),
        SimplifiedType::Ptr(m) => (11, m as u32, false, false),
        SimplifiedType::Never => (12, 0, false, false),
        SimplifiedType::Tuple(n) => match u32::try_from(n) {
            Ok(n) => (13, n, false, false),
            Err(_) => return (ARG1_NONE, false, false),
        },
        SimplifiedType::MarkerTraitObject => (14, 0, false, false),
        SimplifiedType::Trait(d) => (15, d.0, false, false),
        SimplifiedType::Function(n) => match u32::try_from(n) {
            Ok(n) => (16, n, false, false),
            Err(_) => return (ARG1_NONE, false, false),
        },
        SimplifiedType::Placeholder => (17, 0, false, false),
        SimplifiedType::Closure(_, _) => {
            // Closures and FnDefs are unnameable in impl headers.
            return (if is_goal { ARG1_GOAL_CLOSURE } else { ARG1_NONE }, false, false);
        }
        SimplifiedType::Error => return (ARG1_NONE, false, false),
    };
    ((tag << 32) | payload as u64, is_int, is_float)
}

/// A goal's self-type head: `None` where only blanket impls may apply (a parameter, alias,
/// inference variable, bound type, or a const argument in a type slot, which `ty_key` sent to
/// the blanket bucket and `simplify_type` refuses).
#[inline]
fn goal_head(tys: &Types, ty: TyId) -> Option<SimplifiedType> {
    if matches!(tys.kind(ty), TyKind::Const(_)) { return None; }
    simplify_type(tys, ty)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GoalArg1Filter {
    Any,
    Exact(u64),
    IntVar,
    FloatVar,
}

/// 16-byte Copy impl dispatch entry: 8 per 128 B cache line, 4 per 64 B line. Carries the
/// polarity and crate of the impl, so assembly reads no AST for them.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub(crate) struct ImplEntry {
    pub def: DefId,
    /// Low 28 bits: `prog.def(def).krate`. High 4 bits: `FLAG_*`.
    krate_and_flags: u32,
    pub arg1: u64,
}

const _: () = assert!(std::mem::size_of::<ImplEntry>() == 16);

impl ImplEntry {
    pub(crate) const KRATE_MASK: u32 = 0x0FFF_FFFF;
    const FLAG_NEGATIVE: u32 = 1 << 28;
    const FLAG_SELF_PARAM: u32 = 1 << 29;
    const FLAG_ARG1_INT: u32 = 1 << 30;
    const FLAG_ARG1_FLOAT: u32 = 1 << 31;

    fn new(def: DefId, krate: u32, negative: bool, self_param: bool, (arg1, int, float): (u64, bool, bool)) -> ImplEntry {
        assert!(krate <= Self::KRATE_MASK, "crate index {krate} exceeds the dispatch entry's 28 bits");
        let mut flags = krate;
        if negative { flags |= Self::FLAG_NEGATIVE; }
        if self_param { flags |= Self::FLAG_SELF_PARAM; }
        if int { flags |= Self::FLAG_ARG1_INT; }
        if float { flags |= Self::FLAG_ARG1_FLOAT; }
        ImplEntry { def, krate_and_flags: flags, arg1 }
    }

    #[inline(always)] pub fn krate(self) -> u32 { self.krate_and_flags & Self::KRATE_MASK }
    #[inline(always)] pub fn is_negative(self) -> bool { self.krate_and_flags & Self::FLAG_NEGATIVE != 0 }
    #[inline(always)] pub fn is_self_param(self) -> bool { self.krate_and_flags & Self::FLAG_SELF_PARAM != 0 }
    #[inline(always)] pub fn is_arg1_int(self) -> bool { self.krate_and_flags & Self::FLAG_ARG1_INT != 0 }
    #[inline(always)] pub fn is_arg1_float(self) -> bool { self.krate_and_flags & Self::FLAG_ARG1_FLOAT != 0 }

    #[inline(always)]
    pub fn matches_arg1(self, filter: GoalArg1Filter) -> bool {
        if self.arg1 == ARG1_NONE { return true; }
        match filter {
            GoalArg1Filter::Any => true,
            GoalArg1Filter::Exact(k) => self.arg1 == k,
            GoalArg1Filter::IntVar => self.is_arg1_int(),
            GoalArg1Filter::FloatVar => self.is_arg1_float(),
        }
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct SliceRange { start: u32, len: u32 }

impl SliceRange {
    #[inline(always)]
    fn slice(self, entries: &[ImplEntry]) -> &[ImplEntry] {
        let s = self.start as usize;
        &entries[s..s + self.len as usize]
    }
}

/// Buckets above this many impls on a trait with a 2nd type parameter get an `arg1` sub-index.
const ARG1_INDEX_THRESHOLD: usize = 8;

/// One grouping level: `[wildcard | ints | floats | other keys]`, each key's entries contiguous and
/// in impl order, every int (float) key a slice of the int (float) range.
struct Grouped<K> {
    entries: Vec<ImplEntry>,
    keys: Vec<(K, SliceRange)>,
    wildcard: SliceRange,
    ints: SliceRange,
    floats: SliceRange,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class { Wildcard, Int, Float, Other }

/// Groups `items` (in impl order) by key, the groups of one class in first-appearance order.
fn group<K: Copy + Eq + std::hash::Hash>(items: Vec<(K, ImplEntry)>, class: impl Fn(K) -> Class) -> Grouped<K> {
    let mut order: Vec<(K, Vec<ImplEntry>)> = Vec::new();
    let mut at: HashMap<K, usize> = HashMap::default();
    for (k, e) in items {
        let i = *at.entry(k).or_insert_with(|| { order.push((k, Vec::new())); order.len() - 1 });
        order[i].1.push(e);
    }
    let mut out = Grouped { entries: Vec::new(), keys: Vec::new(), wildcard: SliceRange::default(), ints: SliceRange::default(), floats: SliceRange::default() };
    for wanted in [Class::Wildcard, Class::Int, Class::Float, Class::Other] {
        let start = out.entries.len() as u32;
        for (k, es) in order.iter().filter(|(k, _)| class(*k) == wanted) {
            let r = SliceRange { start: out.entries.len() as u32, len: es.len() as u32 };
            out.entries.extend_from_slice(es);
            if wanted != Class::Wildcard { out.keys.push((*k, r)); }
        }
        let r = SliceRange { start, len: out.entries.len() as u32 - start };
        match wanted {
            Class::Wildcard => out.wildcard = r,
            Class::Int => out.ints = r,
            Class::Float => out.floats = r,
            Class::Other => {}
        }
    }
    out
}

struct Arg1SubBucket {
    /// `[wildcard | ints | floats | other arg1 keys]`, each run in impl order.
    entries: Box<[ImplEntry]>,
    by_arg1: HashMap<u64, SliceRange>,
    wildcard: SliceRange,
    ints: SliceRange,
    floats: SliceRange,
}

impl Arg1SubBucket {
    fn build(bucket: &[ImplEntry]) -> Arg1SubBucket {
        let items = bucket.iter().map(|&e| (e.arg1, e)).collect();
        let g = group(items, |k| match k {
            ARG1_NONE => Class::Wildcard,
            k if k >> 32 == 3 => Class::Int,
            k if k >> 32 == 4 => Class::Float,
            _ => Class::Other,
        });
        Arg1SubBucket { entries: g.entries.into_boxed_slice(), by_arg1: g.keys.into_iter().collect(), wildcard: g.wildcard, ints: g.ints, floats: g.floats }
    }

    fn visit<E>(&self, filter: GoalArg1Filter, f: &mut impl FnMut(ImplEntry) -> Result<(), E>) -> Result<(), E> {
        let exact = match filter {
            GoalArg1Filter::Any => SliceRange { start: 0, len: self.entries.len() as u32 },
            GoalArg1Filter::Exact(k) => self.by_arg1.get(&k).copied().unwrap_or_default(),
            GoalArg1Filter::IntVar => self.ints,
            GoalArg1Filter::FloatVar => self.floats,
        };
        for &e in exact.slice(&self.entries) { f(e)?; }
        if filter != GoalArg1Filter::Any {
            for &e in self.wildcard.slice(&self.entries) { f(e)?; }
        }
        Ok(())
    }
}

/// Per-trait dispatch index, built lazily on the first query of that trait. One allocation:
/// `[blanket | ints | floats | other heads]`; every `by_self[Int(p)]` is a slice of `int_impls`
/// and every `by_self[Float(p)]` of `float_impls`, so no entry is held twice.
pub(crate) struct TraitDispatchEntry {
    pub has_negative_impls: bool,
    pub has_positive_impls: bool,
    pub has_blanket_impls: bool,
    pub has_positive_blanket_impls: bool,
    /// Full arg index in `TraitRef::args` for the 1st non-Self type parameter (`u16::MAX` if none).
    pub arg1_full_idx: u16,
    entries: Box<[ImplEntry]>,
    by_self: HashMap<SimplifiedType, SliceRange>,
    blanket: SliceRange,
    int_impls: SliceRange,
    float_impls: SliceRange,
    /// `arg1` sub-indexes of the buckets above `ARG1_INDEX_THRESHOLD`
    /// (`None` = the blanket bucket; `Some(s)` = `by_self[s]`).
    arg1_sub: Option<Box<HashMap<Option<SimplifiedType>, Arg1SubBucket>>>,
}

/// The trait's `auto` flag and the position of its first non-Self type parameter: (compact index
/// into `impl_trait_args`, full index into `TraitRef::args`). `Self` is full index 0 and every
/// declared parameter, lifetimes included, takes the next (GenericIndices::from_env).
fn trait_header(prog: &Program, td: DefId) -> (bool, Option<(usize, u16)>) {
    let def = prog.def(td);
    let ast = &prog.files[def.file as usize].ast;
    let Some(t) = ast.as_trait(&ast.item(def.item).kind) else { return (false, None) };
    let mut non_lifetime = 0;
    let mut arg1 = None;
    for (pos, p) in ast.list(t.generics.params).iter().enumerate() {
        match p.kind {
            GenericParamKind::Lifetime(_) => {}
            GenericParamKind::Const(..) => non_lifetime += 1,
            GenericParamKind::Type(..) => {
                arg1 = u16::try_from(pos + 1).ok().filter(|&i| i != u16::MAX).map(|full| (non_lifetime, full));
                break;
            }
        }
    }
    (t.auto, arg1)
}

impl TraitDispatchEntry {
    fn empty() -> TraitDispatchEntry {
        TraitDispatchEntry {
            has_negative_impls: false, has_positive_impls: false, has_blanket_impls: false,
            has_positive_blanket_impls: false, arg1_full_idx: u16::MAX, entries: Box::new([]),
            by_self: HashMap::default(), blanket: SliceRange::default(), int_impls: SliceRange::default(),
            float_impls: SliceRange::default(), arg1_sub: None,
        }
    }

    fn build(tcx: &Tcx, prog: &Program, td: DefId) -> TraitDispatchEntry {
        let impls = tcx.trait_impls_of(prog, td);
        if impls.is_empty() { return TraitDispatchEntry::empty(); }
        let arg1 = trait_header(prog, td).1;
        let tys = &tcx.tys;
        let mut items = Vec::with_capacity(impls.len());
        for &imp in impls {
            // (an impl whose self type is no longer recorded is no impl of the program)
            let Some(self_ty) = tcx.impl_self(prog, imp) else { continue };
            let d = prog.def(imp);
            let ast = &prog.files[d.file as usize].ast;
            let negative = ast.as_impl(&ast.item(d.item).kind).is_some_and(|i| i.negative);
            let packed = match arg1 {
                Some((compact, _)) => tcx.impl_trait_args(prog, imp).get(compact).map_or((ARG1_NONE, false, false), |&t| pack_arg1(tys, t, false)),
                None => (ARG1_NONE, false, false),
            };
            let entry = ImplEntry::new(imp, d.krate, negative, matches!(tys.kind(self_ty), TyKind::Param(_)), packed);
            items.push((simplify_type(tys, self_ty), entry));
        }
        Self::from_items(items, arg1)
    }

    fn from_headers(tcx: &Tcx, prog: &Program, td: DefId, rows: &[ImplCandidate]) -> Result<TraitDispatchEntry, ReadError> {
        if rows.is_empty() { return Ok(Self::empty()); }
        let arg1 = if prog.has_def(td) {
            trait_header(prog, td).1
        } else {
            let (_, indices) = tcx.codedb.as_ref().ok_or(ReadError::Unavailable)?.trait_header(td)?;
            indices.types_consts.iter().skip(1).enumerate()
                .find(|(_, slot)| !indices.consts.contains(slot))
                .and_then(|(compact, &slot)| u16::try_from(slot).ok().filter(|&i| i != u16::MAX).map(|i| (compact, i)))
        };
        let tys = &tcx.tys;
        let mut items = Vec::with_capacity(rows.len());
        for h in rows {
            let packed = arg1.and_then(|(compact, _)| tys.list(h.row.trait_args).get(compact))
                .map_or((ARG1_NONE, false, false), |&t| pack_arg1(tys, t, false));
            let entry = ImplEntry::new(h.def, h.krate, h.polarity == ClausePolarity::Negative, h.is_blanket(tys), packed);
            items.push((simplify_type(tys, h.row.self_ty), entry));
        }
        Ok(Self::from_items(items, arg1))
    }

    fn from_items(items: Vec<(Option<SimplifiedType>, ImplEntry)>, arg1: Option<(usize, u16)>) -> TraitDispatchEntry {
        let g = group(items, |k| match k {
            None => Class::Wildcard,
            Some(SimplifiedType::Int(_)) => Class::Int,
            Some(SimplifiedType::Float(_)) => Class::Float,
            Some(_) => Class::Other,
        });
        let by_self: HashMap<SimplifiedType, SliceRange> = g.keys.iter().map(|&(k, r)| (k.expect("a concrete head"), r)).collect();
        let entries = g.entries.into_boxed_slice();
        let blanket = g.wildcard.slice(&entries);
        let mut arg1_sub: HashMap<Option<SimplifiedType>, Arg1SubBucket> = HashMap::default();
        if arg1.is_some() {
            if blanket.len() > ARG1_INDEX_THRESHOLD { arg1_sub.insert(None, Arg1SubBucket::build(blanket)); }
            for (&s, &r) in &by_self {
                if r.len as usize > ARG1_INDEX_THRESHOLD { arg1_sub.insert(Some(s), Arg1SubBucket::build(r.slice(&entries))); }
            }
        }
        TraitDispatchEntry {
            has_negative_impls: entries.iter().any(|e| e.is_negative()),
            has_positive_impls: entries.iter().any(|e| !e.is_negative()),
            has_blanket_impls: !blanket.is_empty(),
            has_positive_blanket_impls: blanket.iter().any(|e| !e.is_negative()),
            arg1_full_idx: arg1.map_or(u16::MAX, |(_, full)| full),
            by_self,
            blanket: g.wildcard,
            int_impls: g.ints,
            float_impls: g.floats,
            arg1_sub: (!arg1_sub.is_empty()).then(|| Box::new(arg1_sub)),
            entries,
        }
    }

    #[inline]
    fn head(&self, s: SimplifiedType) -> &[ImplEntry] {
        self.by_self.get(&s).map_or(&[][..], |r| r.slice(&self.entries))
    }

    fn arg1_filter(&self, tys: &Types, tr: &TraitRef) -> GoalArg1Filter {
        if self.arg1_full_idx == u16::MAX { return GoalArg1Filter::Any; }
        match tys.list(tr.args).get(self.arg1_full_idx as usize) {
            Some(&GenericArg::Type(t)) => match pack_arg1(tys, t, true) {
                (ARG1_NONE, true, false) => GoalArg1Filter::IntVar,
                (ARG1_NONE, false, true) => GoalArg1Filter::FloatVar,
                (ARG1_NONE, _, _) => GoalArg1Filter::Any,
                (k, _, _) => GoalArg1Filter::Exact(k),
            },
            _ => GoalArg1Filter::Any,
        }
    }

    /// Every impl of `bucket` (`None`: the blanket impls) that passes the polarity, `arg1` and
    /// crate-view filters, in bucket order (an `arg1` sub-index: the matching key, then wildcards).
    fn visit<E>(&self, prog: &Program, bucket: Option<SimplifiedType>, range: SliceRange, filter: GoalArg1Filter,
        wanted_negative: bool, impl_view: Option<u32>, f: &mut impl FnMut(ImplEntry) -> Result<(), E>) -> Result<(), E> {
        let mut pass = |e: ImplEntry| {
            if e.is_negative() != wanted_negative || !e.matches_arg1(filter) { return Ok(()); }
            if let Some(v) = impl_view { if !prog.crate_sees(v, e.krate()) { return Ok(()); } }
            f(e)
        };
        if filter != GoalArg1Filter::Any {
            if let Some(sub) = self.arg1_sub.as_ref().and_then(|m| m.get(&bucket)) {
                return sub.visit(filter, &mut pass);
            }
        }
        for &e in range.slice(&self.entries) { pass(e)?; }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct TraitDispatchTable {
    /// `auto trait` flags by trait sub (`prog.traits` index), sized when first read:
    /// 0 = unknown, 1 = false, 2 = true. Never builds a `TraitDispatchEntry`.
    auto_flags: OnceLock<Box<[AtomicU8]>>,
    /// Lazy dispatch entries by trait sub, sized when first read.
    entries: OnceLock<Box<[OnceLock<Box<TraitDispatchEntry>>]>>,
}

impl TraitDispatchTable {
    /// The impl or trait tables changed: every entry goes (O(1) when none was built).
    pub(crate) fn invalidate(&mut self) {
        self.entries.take();
        self.auto_flags.take();
    }

    /// An impl was recorded mid-collection: entries built from the tables before it go.
    #[inline]
    pub(crate) fn invalidate_if_populated(&mut self) {
        if self.entries.get_mut().is_some() { self.entries.take(); }
    }

    pub(crate) fn is_auto(&self, prog: &Program, td: DefId) -> bool {
        let def = prog.def(td);
        if def.kind != DefKind::Trait { return trait_header(prog, td).0; }
        let flags = self.auto_flags.get_or_init(|| (0..prog.traits.len()).map(|_| AtomicU8::new(0)).collect());
        // (a trait recorded after the table was sized: read directly)
        let Some(slot) = flags.get(def.sub as usize) else { return trait_header(prog, td).0 };
        match slot.load(Ordering::Relaxed) {
            1 => false,
            2 => true,
            _ => {
                let v = trait_header(prog, td).0;
                slot.store(if v { 2 } else { 1 }, Ordering::Relaxed);
                v
            }
        }
    }

    /// The entry of trait `td`, cached when the table holds its slot. A non-trait has no impls;
    /// a trait recorded after the table was sized is built uncached.
    fn with_entry<R>(&self, tcx: &Tcx, prog: &Program, td: DefId, f: impl FnOnce(&TraitDispatchEntry) -> R) -> R {
        self.try_with_entry(tcx, prog, td, None, f).expect("complete trait dispatch metadata")
    }

    fn try_with_entry<R>(&self, tcx: &Tcx, prog: &Program, td: DefId, view: Option<u32>,
        f: impl FnOnce(&TraitDispatchEntry) -> R) -> Result<R, ReadError> {
        if let Some(db) = &tcx.codedb {
            let query = CandidateQuery { index: ImplIndex::Trait(td), view };
            let answer = db.candidates(tcx, prog, query)?;
            // Read trait metadata before publishing. Failed or racing reads leave
            // this entry uninitialized and retryable.
            if answer.dispatch.get().is_none() {
                let entry = TraitDispatchEntry::from_headers(tcx, prog, td, answer.set.headers())?;
                if answer.set.get(db.universe(), query).is_none() { return Err(ReadError::Stale); }
                let _ = answer.dispatch.set(entry);
            }
            if answer.set.get(db.universe(), query).is_none() { return Err(ReadError::Stale); }
            let result = f(answer.dispatch.get().unwrap());
            if answer.set.get(db.universe(), query).is_none() { return Err(ReadError::Stale); }
            return Ok(result);
        }
        let def = prog.def(td);
        if def.kind != DefKind::Trait { return Ok(f(&TraitDispatchEntry::empty())); }
        let slots = self.entries.get_or_init(|| (0..prog.traits.len()).map(|_| OnceLock::new()).collect());
        Ok(match slots.get(def.sub as usize) {
            Some(slot) => f(slot.get_or_init(|| Box::new(TraitDispatchEntry::build(tcx, prog, td)))),
            None => f(&TraitDispatchEntry::build(tcx, prog, td)),
        })
    }

    /// The full `TraitRef::args` index of `td`'s first non-Self type parameter (tests).
    #[cfg(test)]
    pub(crate) fn arg1_full_idx(&self, tcx: &Tcx, prog: &Program, td: DefId) -> u16 {
        self.with_entry(tcx, prog, td, |entry| entry.arg1_full_idx)
    }

    #[cfg(test)]
    pub(crate) fn has_explicit_impl_for_auto(&self, tcx: &Tcx, prog: &Program, td: DefId, self_ty: TyId) -> bool {
        self.try_has_explicit_impl_for_auto(tcx, prog, td, self_ty).unwrap()
    }

    #[cfg(test)]
    pub(crate) fn blanket_param_impls(&self, tcx: &Tcx, prog: &Program, td: DefId) -> Vec<ImplEntry> {
        self.try_blanket_param_impls(tcx, prog, td).unwrap()
    }

    /// Whether any trait's entry is built (tests).
    #[cfg(test)]
    pub(crate) fn populated(&mut self) -> bool { self.entries.get_mut().is_some_and(|slots| slots.iter().any(|s| s.get().is_some())) }

    /// rustc trait_def.rs for_each_relevant_impl: the impls of `tr.def_id` of the wanted polarity
    /// (and visible from `impl_view`) whose self type and first non-Self type argument may unify
    /// with the goal's. Order: the self type's own impls, then the blanket impls.
    pub(crate) fn for_each_relevant_impl<E>(&self, tcx: &Tcx, prog: &Program, tr: &TraitRef, wanted_negative: bool,
        impl_view: Option<u32>, f: impl FnMut(ImplEntry) -> Result<(), E>) -> Result<(), E> {
        self.try_for_each(tcx, prog, tr, wanted_negative, impl_view, f).expect("complete trait dispatch metadata")
    }

    pub(super) fn try_for_each<E>(&self, tcx: &Tcx, prog: &Program, tr: &TraitRef, wanted_negative: bool,
        impl_view: Option<u32>, mut f: impl FnMut(ImplEntry) -> Result<(), E>) -> Result<Result<(), E>, ReadError> {
        self.try_with_entry(tcx, prog, tr.def_id, impl_view, |entry| {
            if wanted_negative && !entry.has_negative_impls { return Ok(()); }
            if !wanted_negative && !entry.has_positive_impls { return Ok(()); }
            let tys = &tcx.tys;
            let filter = entry.arg1_filter(tys, tr);
            let self_ty = tr.self_ty(tys);
            let visit = |bucket, range, f: &mut _| entry.visit(prog, bucket, range, filter, wanted_negative, impl_view, f);
            match tys.kind(self_ty) {
                // deep rejection lets an inference variable unify with an erroneous head too
                TyKind::IntVar(_) | TyKind::FloatVar(_) => {
                    let numeric = if matches!(tys.kind(self_ty), TyKind::IntVar(_)) { entry.int_impls } else { entry.float_impls };
                    visit(None, numeric, &mut f)?;
                    if let Some(&r) = entry.by_self.get(&SimplifiedType::Error) { visit(Some(SimplifiedType::Error), r, &mut f)?; }
                }
                _ => if let Some(s) = goal_head(tys, self_ty) {
                    if let Some(&r) = entry.by_self.get(&s) { visit(Some(s), r, &mut f)?; }
                },
            }
            visit(None, entry.blanket, &mut f)
        })
    }

    /// An explicit impl (either polarity) suppresses an auto trait's structural impl: a blanket
    /// impl or one under the type's own head (trait_goals.rs).
    pub(super) fn try_has_explicit_impl_for_auto(&self, tcx: &Tcx, prog: &Program, td: DefId, self_ty: TyId) -> Result<bool, ReadError> {
        self.try_with_entry(tcx, prog, td, None, |entry| entry.has_blanket_impls
            || goal_head(&tcx.tys, self_ty).is_some_and(|s| entry.by_self.contains_key(&s)))
    }

    /// The one impl under `self_ty`'s head with its polarity, `Ok(None)` for none, `Err(())`
    /// when a blanket impl or several head impls leave it to the solver (adt_summary.rs).
    pub(crate) fn unique_explicit_impl_for_summary(&self, tcx: &Tcx, prog: &Program, td: DefId, self_ty: TyId) -> Result<Option<(DefId, bool)>, ()> {
        self.with_entry(tcx, prog, td, |entry| {
            if entry.has_blanket_impls { return Err(()); }
            let s = goal_head(&tcx.tys, self_ty).ok_or(())?;
            match entry.head(s) {
                [] => Ok(None),
                [only] => Ok(Some((only.def, only.is_negative()))),
                _ => Err(()),
            }
        })
    }

    /// The blanket impls of `td` whose self type is a parameter (`impl<T> Tr for T`), in impl order.
    pub(super) fn try_blanket_param_impls(&self, tcx: &Tcx, prog: &Program, td: DefId) -> Result<Vec<ImplEntry>, ReadError> {
        self.try_with_entry(tcx, prog, td, None, |entry| entry.blanket.slice(&entry.entries).iter().copied().filter(|e| e.is_self_param()).collect())
    }

    /// Whether a positive impl could prove `self_ty: td`: a positive blanket impl or one under
    /// the type's own head.
    pub(crate) fn has_any_positive_impl_for(&self, tcx: &Tcx, prog: &Program, td: DefId, self_ty: TyId) -> bool {
        self.with_entry(tcx, prog, td, |entry| entry.has_positive_blanket_impls
            || goal_head(&tcx.tys, self_ty).is_some_and(|s| entry.head(s).iter().any(|e| !e.is_negative())))
    }
}

impl Tcx {
    /// Solver order, before deep rejection and predicate evaluation. Read failures
    /// are distinct from a successful traversal with no relevant implementations.
    pub fn relevant_impls(&self, prog: &Program, tr: &TraitRef, polarity: ClausePolarity,
        view: Option<u32>) -> Result<Vec<DefId>, ReadError> {
        let mut ids = Vec::new();
        self.trait_dispatch.try_for_each(self, prog, tr, polarity == ClausePolarity::Negative, view,
            |e| { ids.push(e.def); Ok::<_, ReadError>(()) })??;
        Ok(ids)
    }
}
