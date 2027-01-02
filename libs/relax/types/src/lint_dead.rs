//! `dead_code` (rustc_passes/src/dead.rs): which items of the checked crates are never used.
//!
//! Every body owner's references are collected while the bodies are type-checked (`collect_body`:
//! the resolved paths, method calls, field reads, patterns, types it mentions); the signatures'
//! and fields' references are read from the syntax (`TypeWalker`). `finish` then runs rustc's
//! worklist: seeds are `main`, the effectively public items (`#[allow(dead_code)]` items,
//! `#[no_mangle]` / `#[used]` / lang items, `const _`, a test build's `#[test]` fns, what a
//! `global_asm!`'s operands name), and
//! whatever a live item mentions is live; trait impls and their items are live when the trait
//! (item) and the implementing type are. What stays dead is reported per module as rustc's
//! `check_mod_deathness` does, grouped by parent and lint level.
//!
//! Check-only (reports through the lint sink); `makepad run` never calls this.

use crate::ast::*;
use crate::ast_visit::{self, Visitor};
use crate::body_facts::{read_u8, read_u32, FactCodec, FactDecodec};
use crate::lint::{self, Level, Lint};
use crate::lint_imports::Judge;
use crate::program::{DefId, DefKind, Program, NO_DEF};
use crate::tcx::Tcx;
use crate::typeck::{Body, Res};
use crate::types::TyKind;
use relax_session::sync::Mutex;
use crate::fxhash::{HashMap, HashSet};
// the maps a check passes in or takes, and the file sets `lint::in_files` asks
use std::collections::{HashMap as StdMap, HashSet as StdSet};

pub const DEAD_CODE: Lint = lint::lint("dead_code");
pub const DEAD_CODE_PUB_IN_BINARY: Lint = lint::lint("dead_code_pub_in_binary");

/// A field of a struct, union or enum variant: (ADT, variant index, field index).
type FieldKey = (DefId, u32, u32);

/// A live definition or field read, kept in order for the dead-code worklist and stored facts.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) enum Ref {
    /// `check_def_id`: the definition is live and explored
    Use(DefId),
    /// a field that is read
    Field(FieldKey),
}

/// What one body owner references, and the diagnostics it emits when it is live.
#[derive(Clone, Default)]
pub(crate) struct BodyInfo {
    refs: Vec<Ref>,
    /// (position, message, attributes in scope): `useless assignment ... to itself`
    notes: Vec<(u32, String, Vec<Attr>)>,
    /// A stored verdict's notes (`stored`): token offset within the owner's item, message.
    rel_notes: Vec<(u32, String)>,
}

/// Keeps the private reference representation behind the body-facts storage boundary.
impl BodyInfo {
    /// Whether it holds a note, placed or stored.
    pub(crate) fn has_notes(&self) -> bool { !self.notes.is_empty() || !self.rel_notes.is_empty() }

    /// Drops unused foreign refs and anchors each note to a token in the owner's item.
    pub(crate) fn stored(&self, prog: &Program, krate: u32, at: impl Fn(u32) -> Option<u32>) -> Option<BodyInfo> {
        let refs = self.refs.iter().copied().filter(|r| {
            let d = match *r { Ref::Use(d) | Ref::Field((d, _, _)) => d };
            prog.def(d).krate == krate
        }).collect();
        let rel_notes = self.notes.iter().map(|(pos, msg, attrs)| {
            if !attrs.is_empty() { return None; }
            Some((at(*pos)?, msg.clone()))
        }).collect::<Option<Vec<_>>>()?;
        Some(BodyInfo { refs, notes: Vec::new(), rel_notes })
    }

    /// Its stored notes at the owner's item's place now: `at` the position of one (None: none).
    pub(crate) fn place(&mut self, at: &dyn Fn(u32) -> Option<u32>) -> Option<()> {
        for (rel, msg) in std::mem::take(&mut self.rel_notes) { self.notes.push((at(rel)?, msg, Vec::new())); }
        Some(())
    }

    /// Writes ordered, position-free refs using the table's stable definition indices.
    pub(crate) fn encode(&self, c: &mut dyn FactCodec, out: &mut Vec<u8>) -> Option<()> {
        out.extend_from_slice(&u32::try_from(self.refs.len()).ok()?.to_le_bytes());
        for r in &self.refs {
            match *r {
                Ref::Use(d) => {
                    out.push(0);
                    out.extend_from_slice(&c.def(d)?.to_le_bytes());
                }
                Ref::Field((d, variant, field)) => {
                    out.push(1);
                    out.extend_from_slice(&c.def(d)?.to_le_bytes());
                    out.extend_from_slice(&variant.to_le_bytes());
                    out.extend_from_slice(&field.to_le_bytes());
                }
            }
        }
        out.extend_from_slice(&u32::try_from(self.rel_notes.len()).ok()?.to_le_bytes());
        for (rel, msg) in &self.rel_notes {
            out.extend_from_slice(&rel.to_le_bytes());
            crate::body_facts::write_str(out, msg)?;
        }
        Some(())
    }

    /// Rebuilds refs without exposing their representation, rejecting truncated or unknown tags.
    pub(crate) fn decode(bytes: &mut &[u8], d: &mut dyn FactDecodec) -> Option<BodyInfo> {
        let mut refs = Vec::new();
        for _ in 0..read_u32(bytes)? {
            refs.push(match read_u8(bytes)? {
                0 => Ref::Use(d.def(read_u32(bytes)?)?),
                1 => Ref::Field((d.def(read_u32(bytes)?)?, read_u32(bytes)?, read_u32(bytes)?)),
                _ => return None,
            });
        }
        let mut rel_notes = Vec::new();
        for _ in 0..read_u32(bytes)? { rel_notes.push((read_u32(bytes)?, crate::body_facts::read_str(bytes)?)); }
        Some(BodyInfo { refs, notes: Vec::new(), rel_notes })
    }

    /// Compares stored references and notes (stored ones hold no placed note).
    pub(crate) fn same_stored(&self, other: &BodyInfo) -> bool {
        self.refs == other.refs && self.rel_notes == other.rel_notes && self.notes.is_empty() && other.notes.is_empty()
    }
}

/// Stored references as a set: one entry per holder (an empty one kept), its refs sorted and each
/// once. The dead-code pass's live set does not rest on their order or repetition.
/// Its stored notes are sorted, each kept (the dead-code pass emits each it holds).
pub(crate) fn canonical_refs(refs: &[(DefId, BodyInfo)]) -> Vec<(DefId, BodyInfo)> {
    let mut by: std::collections::BTreeMap<DefId, (Vec<Ref>, Vec<(u32, String)>)> = std::collections::BTreeMap::new();
    for (holder, info) in refs {
        let e = by.entry(*holder).or_default();
        e.0.extend_from_slice(&info.refs);
        e.1.extend(info.rel_notes.iter().cloned());
    }
    by.into_iter().map(|(holder, (mut refs, mut rel_notes))| {
        refs.sort_unstable();
        refs.dedup();
        rel_notes.sort_unstable();
        (holder, BodyInfo { refs, notes: Vec::new(), rel_notes })
    }).collect()
}

/// The first stored note only one of two canonical ref lists (`canonical_refs`) holds, described.
pub(crate) fn first_note_difference(stored: &[(DefId, BodyInfo)], fresh: &[(DefId, BodyInfo)]) -> Option<String> {
    let notes = |refs: &[(DefId, BodyInfo)]| -> Vec<(DefId, u32, String)> {
        refs.iter().flat_map(|(h, i)| i.rel_notes.iter().map(move |(r, m)| (*h, *r, m.clone()))).collect()
    };
    let (a, b) = (notes(stored), notes(fresh));
    if a == b { return None; }
    let at = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let says = |n: Option<&(DefId, u32, String)>| n.map_or("nothing".to_string(), |n| format!("`{}` {} bytes into the item", n.2, n.1));
    Some(format!("dead-code note {at}: the stored verdict's {}, the body's check's {}", says(a.get(at)), says(b.get(at))))
}

/// Canonical refs (`canonical_refs`) as (holder, reference) pairs, sorted: the holders with no
/// reference as (holder, None).
pub(crate) fn ref_pairs(refs: &[(DefId, BodyInfo)]) -> Vec<(DefId, Option<Ref>)> {
    refs.iter().flat_map(|(holder, info)| {
        let none = info.refs.is_empty().then_some((*holder, None));
        none.into_iter().chain(info.refs.iter().map(|r| (*holder, Some(*r))))
    }).collect()
}

/// A reference as a difference report names it.
pub(crate) fn describe_ref(prog: &Program, r: Option<Ref>) -> String {
    match r {
        None => "no reference".to_string(),
        Some(Ref::Use(d)) => format!("`{}`", prog.def_path(d)),
        Some(Ref::Field((d, variant, field))) => format!("field {field} of variant {variant} of `{}`", prog.def_path(d)),
    }
}

/// Each body owner's references, from a check's `reset` to its `finish` (None otherwise: a body
/// linted outside a check -- a live save's -- adds nothing).
static BODY_REFS: Mutex<Option<HashMap<DefId, BodyInfo>>> = Mutex::new(None);

/// The dead-code references of a resident crate's stored bodies that stand alone (`stands`):
/// what publishing each one's facts adds to its own entry, kept across checks so a check that
/// replays them all unchanged publishes none of them one by one (check.rs `BodyAgg`).
#[derive(Default)]
pub struct StoredRefs {
    by_owner: HashMap<DefId, BodyInfo>,
}

impl StoredRefs {
    /// Keeps owner `owner`'s stored facts `f` (None: it has none) when they stand alone: placed
    /// where they are (no report, expectation or note to place) and every reference held by the
    /// owner itself; else forgets it.
    pub fn set(&mut self, owner: DefId, f: Option<&crate::body_facts::BodyFacts>) {
        let alone = f.filter(|f| f.stored_reports.is_empty() && f.stored_fulfilled.is_empty() && f.reported.is_empty() && f.fulfilled.is_empty()
            && f.refs.iter().all(|(h, i)| *h == owner && !i.has_notes()));
        match alone {
            Some(f) => { self.by_owner.insert(owner, BodyInfo { refs: f.refs.iter().flat_map(|(_, i)| i.refs.iter().copied()).collect(), ..Default::default() }); }
            None => { self.by_owner.remove(&owner); }
        }
    }

    /// Whether owner `owner`'s stored facts stand alone (`set`).
    pub fn stands(&self, owner: DefId) -> bool { self.by_owner.contains_key(&owner) }
}

/// A crate's stored references standing in for its owners a check did not publish: every owner
/// of `refs` but those of `published`.
#[derive(Clone, Copy)]
pub struct StoredView<'a> {
    pub refs: &'a StoredRefs,
    pub published: &'a StdSet<DefId>,
}

/// The references the dead-code pass reads: the ones published this check, else a crate's stored
/// ones for an owner it did not publish (`StoredView`); `joined` both, of an owner with both.
#[derive(Clone, Copy)]
struct Refs<'a> {
    prog: &'a Program,
    fresh: &'a HashMap<DefId, BodyInfo>,
    stored: &'a StdMap<u32, StoredView<'a>>,
    joined: &'a HashMap<DefId, BodyInfo>,
}

impl<'a> Refs<'a> {
    fn get(&self, id: DefId) -> Option<&'a BodyInfo> {
        if self.stored.is_empty() { return self.fresh.get(&id); }
        if let Some(i) = self.joined.get(&id).or_else(|| self.fresh.get(&id)) { return Some(i); }
        self.stored_of(id)
    }

    fn stored_of(&self, id: DefId) -> Option<&'a BodyInfo> {
        let v = self.stored.get(&self.prog.def(id).krate)?;
        if v.published.contains(&id) { None } else { v.refs.by_owner.get(&id) }
    }
}

/// The holders of the references in facts `f` (body_facts.rs `publish`): each owner's own, unless
/// a body recorded references for another.
pub fn holders(f: &crate::body_facts::BodyFacts) -> impl Iterator<Item = DefId> + '_ { f.refs.iter().map(|(h, _)| *h) }

/// Facts whose references to `uses` are held by `holder`, not by the owner they are published
/// with: what no body's check records (`collect_body` holds them under its owner), for tests of
/// the guards that publish a holder's stored facts beside them (check.rs `materialize`).
#[doc(hidden)]
pub fn facts_held_by(holder: DefId, uses: &[DefId]) -> crate::body_facts::BodyFacts {
    let info = BodyInfo { refs: uses.iter().map(|&d| Ref::Use(d)).collect(), ..Default::default() };
    crate::body_facts::BodyFacts { refs: vec![(holder, info)], ..Default::default() }
}

/// The holders with references published so far this check, with how many references and notes
/// each has.
pub fn published_holders() -> StdMap<DefId, usize> {
    BODY_REFS.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
        .map_or_else(StdMap::new, |g| g.iter().map(|(&h, i)| (h, i.refs.len() + i.notes.len())).collect())
}

pub fn reset() {
    crate::lint_imports::reset();
    *BODY_REFS.lock().unwrap_or_else(|e| e.into_inner()) = Some(HashMap::default());
}

// ================================================================ type and signature walker

/// References made by types, bounds and generics: rustc's `visit_path` on every path.
struct TypeWalker<'a> {
    prog: &'a Program,
    file: u32,
    ast: &'a Ast,
    module: u32,
    params: HashSet<String>,
    /// the enclosing impl (Self is its self type) or trait (Self is a parameter of it)
    self_def: Option<DefId>,
    out: Vec<Ref>,
}

impl<'a> TypeWalker<'a> {
    pub(crate) fn new(prog: &'a Program, d: DefId) -> TypeWalker<'a> {
        let def = prog.def(d);
        let mut w = TypeWalker { prog, file: def.file, ast: &prog.files[def.file as usize].ast, module: def.scope, params: HashSet::default(), self_def: None, out: Vec::new() };
        // generic parameters of the definition and the impl / trait around it
        let mut cur = d;
        let mut guard = 0;
        while cur != NO_DEF && guard < 64 {
            guard += 1;
            let c = prog.def(cur);
            if matches!(c.kind, DefKind::Mod) { break; }
            if !matches!(c.kind, DefKind::Closure | DefKind::AnonConst | DefKind::Variant) {
                let a = &prog.files[c.file as usize].ast;
                if let Some(g) = a.kind_generics(&a.item(c.item).kind) {
                    for p in a.list(g.params) {
                        if !matches!(p.kind, GenericParamKind::Lifetime(_)) { w.params.insert(prog.files[c.file as usize].text(p.name).to_string()); }
                    }
                }
                if matches!(c.kind, DefKind::Impl | DefKind::Trait) && w.self_def.is_none() { w.self_def = Some(cur); }
            }
            cur = c.parent;
        }
        w
    }

    fn use_def(&mut self, d: DefId) {
        // naming a variant uses its enum too
        let def = self.prog.def(d);
        if def.kind == DefKind::Variant { self.out.push(Ref::Use(def.parent)); }
        self.out.push(Ref::Use(d));
    }

    fn ty(&mut self, t: TyId) {
        let ast = self.ast;
        match *ast.ty(t) {
            Ty::Path(p) => self.path(&p, true),
            Ty::Ref(_, _, x) | Ty::Ptr(_, x) | Ty::Slice(x) | Ty::Paren(x) => self.ty(x),
            Ty::Array(x, len) => {
                self.ty(x);
                self.const_expr(len);
            }
            Ty::Tuple(l) => for &x in ast.list(l) { self.ty(x) },
            Ty::Fn(f) => {
                let f = *ast.fn_ptr(f);
                for &x in ast.list(f.params) { self.ty(x); }
                if let Some(r) = f.ret.get() { self.ty(r); }
            }
            Ty::ImplTrait(b) | Ty::DynTrait(b, _) => self.bounds(b),
            Ty::ImplicitSelf => {
                if let Some(s) = self.self_def { self.use_def(s); }
            }
            Ty::Never | Ty::Infer | Ty::Mac(_) | Ty::CVarArgs => {}
        }
    }

    fn bounds(&mut self, b: List<Bound>) {
        let ast = self.ast;
        for bound in ast.list(b) {
            if let Bound::Trait { path, .. } = *bound { self.path(&path, true); }
        }
    }

    fn generic_args(&mut self, id: GenericArgsId) {
        let ast = self.ast;
        match ast.gargs_kind(id) {
            Some(GenericArgsKind::Angle(l)) => {
                for a in ast.list(l) {
                    match a.kind() {
                        GenericArgKind::Type(t) => {
                            // an ambiguous argument (`L`) is a constant when no type has the name
                            let before = self.out.len();
                            self.ty(t);
                            if self.out.len() == before {
                                if let Ty::Path(p) = *ast.ty(t) { self.path(&p, false); }
                            }
                        }
                        GenericArgKind::Const(e) => self.const_expr(e),
                        GenericArgKind::Binding(row) => {
                            let crate::ast::GenericBindingRow { args: ga, ty: t, .. } = *ast.row(row);
                            self.generic_args(ga);
                            self.ty(t);
                        }
                        GenericArgKind::Constraint(row) => self.bounds(ast.row(row).bounds),
                        GenericArgKind::Lifetime(_) => {}
                    }
                }
            }
            Some(GenericArgsKind::Paren(row)) => {
                let crate::ast::ParenArgsRow { inputs, ret: out } = *ast.row(row);
                for &t in ast.list(inputs) { self.ty(t); }
                if let Some(t) = &out.get() { self.ty(*t); }
            }
            None => {}
        }
    }

    pub fn generics(&mut self, g: &Generics) {
        let ast = self.ast;
        for p in ast.list(g.params) {
            match p.kind {
                GenericParamKind::Type(b, def) => {
                    self.bounds(b);
                    if let Some(t) = def.get() { self.ty(t); }
                }
                GenericParamKind::Const(t, def) => {
                    self.ty(t);
                    if let Some(e) = def.get() { self.const_expr(e); }
                }
                GenericParamKind::Lifetime(_) => {}
            }
        }
        for w in ast.list(g.where_) {
            if let WherePred::Bound { ty, bounds, .. } = *w {
                self.ty(ty);
                self.bounds(bounds);
            }
        }
    }

    /// The generic arguments written on a path's segments (types inside are references too).
    pub fn path_args(&mut self, p: &Path) {
        let ast = self.ast;
        for s in ast.segs(p.segs) { self.generic_args(ast.seg_args(*s)); }
        if let Some(q) = ast.qself(p) {
            self.ty(q.ty);
            if let Some(tp) = q.trait_path.get() { self.path(&tp, true); }
        }
    }

    /// Type aliases named by a path (or its prefixes) that typeck resolved through: rustc's path
    /// resolution keeps the alias, so naming it uses it.
    pub fn alias_uses(&mut self, p: &Path) {
        let segs = crate::program::path_segs(self.prog, self.file, p);
        let n = segs.len();
        if n == 0 { return; }
        for k in 1..=n {
            let prefix = &segs[..k];
            if prefix[0].0 == SegKind::Ident && !p.global() && self.params.contains(self.prog.syms.str(prefix[0].1)) { return; }
            let d = if k == 1 && prefix[0].0 == SegKind::Ident && !p.global() {
                self.prog.lookup_in_scope(self.module, prefix[0].1, true)
            } else if k >= 2 {
                match self.prog.resolve_mod_path(self.module, p.global(), &prefix[..k - 1], false, false) {
                    Some(parent) if self.prog.def(parent).kind == DefKind::Mod => self.prog.lookup_in_container(parent, prefix[k - 1].1, true),
                    _ => None,
                }
            } else { None };
            if let Some(d) = d { if self.prog.def(d).kind == DefKind::TypeAlias { self.out.push(Ref::Use(d)); } }
        }
    }

    /// A path in the type namespace (a type, a trait in a bound or an impl header).
    fn path(&mut self, p: &Path, ty_ns: bool) {
        let ast = self.ast;
        self.path_args(p);
        let segs = crate::program::path_segs(self.prog, self.file, p);
        if segs.is_empty() { return; }
        // `<T as Trait>::Assoc`: the trait (above) and the associated item it names
        if let Some(q) = ast.qself(p) {
            if let Some(tp) = q.trait_path.get() {
                if let Some(t) = self.resolve_path_def(&tp, true) {
                    self.use_def(t);
                    if let Some(last) = segs.last() {
                        if let Some(c) = self.prog.lookup_in_container(t, last.1, true).or_else(|| self.prog.lookup_in_container(t, last.1, false)) { self.use_def(c); }
                    }
                }
            }
            return;
        }
        let first = segs[0];
        match first.0 {
            SegKind::SelfType => {
                if let Some(s) = self.self_def { self.use_def(s); }
                return;
            }
            SegKind::Ident => {
                let name = self.prog.syms.str(first.1);
                if !p.global() && self.params.contains(name) { return; }
            }
            _ => {}
        }
        if segs.len() == 1 && first.0 == SegKind::Ident && !p.global() {
            if let Some(d) = self.prog.lookup_in_scope(self.module, first.1, ty_ns) { self.use_def(d); }
            return;
        }
        let (prefix, last) = segs.split_at(segs.len() - 1);
        let Some(parent) = self.prog.resolve_mod_path(self.module, p.global(), prefix, false, false) else { return };
        match self.prog.def(parent).kind {
            DefKind::Mod => {
                if let Some(d) = self.prog.lookup_in_container(parent, last[0].1, ty_ns) { self.use_def(d); }
            }
            DefKind::Struct | DefKind::Union | DefKind::Enum | DefKind::Trait | DefKind::TypeAlias => self.use_def(parent),
            _ => {}
        }
    }

    pub(crate) fn resolve_path_def(&self, p: &Path, ty_ns: bool) -> Option<DefId> {
        let segs = crate::program::path_segs(self.prog, self.file, p);
        let first = *segs.first()?;
        if segs.len() == 1 && first.0 == SegKind::Ident && !p.global() {
            return self.prog.lookup_in_scope(self.module, first.1, ty_ns);
        }
        let (prefix, last) = segs.split_at(segs.len() - 1);
        let parent = self.prog.resolve_mod_path(self.module, p.global(), prefix, false, false)?;
        self.prog.lookup_in_container(parent, last[0].1, ty_ns)
    }

    /// An array length, a const argument, a discriminant: an expression naming constants.
    pub fn const_expr(&mut self, e: ExprId) {
        struct W<'w, 'a> { t: &'w mut TypeWalker<'a> }
        impl<'w, 'a> Visitor<'a> for W<'w, 'a> {
            fn ast(&self) -> &'a Ast { self.t.ast }
            fn expr(&mut self, e: ExprId) {
                let ast = self.t.ast;
                if let ExprKind::Path(p) = ast.expr(e).kind() {
                    self.t.path_args(&p);
                    let segs = crate::program::path_segs(self.t.prog, self.t.file, &p);
                    if let Some(&first) = segs.first() {
                        let is_param = first.0 == SegKind::Ident && segs.len() == 1 && self.t.params.contains(self.t.prog.syms.str(first.1));
                        if !is_param {
                            if let Some(d) = self.t.resolve_path_def(&p, false) { self.t.use_def(d); }
                            else if segs.len() > 1 {
                                let (prefix, _) = segs.split_at(segs.len() - 1);
                                if let Some(par) = self.t.prog.resolve_mod_path(self.t.module, p.global(), prefix, false, false) { if self.t.prog.def(par).kind != DefKind::Mod { self.t.use_def(par); } }
                            }
                        }
                    }
                }
                ast_visit::walk_expr(self, e);
            }
        }
        W { t: self }.expr(e);
    }
}

/// The references an item's declaration makes (its signature, fields, header); the body of a fn,
/// const or static is collected while it is type-checked.
fn item_refs(prog: &Program, d: DefId) -> Vec<Ref> {
    item_refs_in(prog, d, false)
}

/// `pub_only`: only what the item exposes (the `pub` fields of a struct).
/// The trait definition a bound path of an item resolves to.
pub(crate) fn resolve_trait_path(prog: &Program, d: DefId, p: &Path) -> Option<DefId> {
    let w = TypeWalker::new(prog, d);
    w.resolve_path_def(p, true)
}

fn item_refs_in(prog: &Program, d: DefId, pub_only: bool) -> Vec<Ref> {
    let def = prog.def(d);
    let ast = &prog.files[def.file as usize].ast;
    if matches!(def.kind, DefKind::Mod | DefKind::Variant | DefKind::Closure | DefKind::AnonConst | DefKind::Field | DefKind::MacroRules | DefKind::Prim(_) | DefKind::OpaqueTy) { return Vec::new(); }
    let item = *ast.item(def.item);
    let mut w = TypeWalker::new(prog, d);
    if let Some(g) = ast.kind_generics(&item.kind) { w.generics(g); }
    match item.kind {
        ItemKind::Fn(sig, _, _) => {
            let sig = *ast.fn_sig(sig);
            for p in ast.list(sig.params) { w.ty(p.ty); }
            // `self` / `&self`: its type is `Self`
            match sig.self_param.get() {
                Some(SelfParam::Typed(_, t)) => w.ty(t),
                Some(_) => { if let Some(s) = w.self_def { w.use_def(s); } }
                None => {}
            }
            if let Some(r) = sig.ret.get() { w.ty(r); }
        }
        ItemKind::Struct(r) => {
            let s = *ast.row(r);
            if let VariantData::Struct(l) | VariantData::Tuple(l) = s.data { fields(&mut w, ast, l, pub_only); }
        }
        ItemKind::Union(r) => fields(&mut w, ast, ast.row(r).fields, pub_only),
        ItemKind::Enum(r) => {
            for v in ast.list(ast.row(r).variants) {
                if let VariantData::Struct(l) | VariantData::Tuple(l) = v.data { fields(&mut w, ast, l, false); }
                if let Some(e) = v.disc.get() { w.const_expr(e); }
            }
        }
        ItemKind::TypeAlias(r) => {
            let a = *ast.row(r);
            w.bounds(a.bounds);
            if let Some(t) = a.ty.get() { w.ty(t); }
        }
        ItemKind::Trait(r) => {
            let t = *ast.row(r);
            w.bounds(t.supers);
        }
        ItemKind::Impl(r) => {
            let i = *ast.row(r);
            if let Some(tp) = i.trait_.get() {
                w.path(&tp, true);
                // the associated types of a trait impl are part of what the impl exposes
                // (`Index::Output`, `IntoIterator::IntoIter`)
                for &it in ast.list(i.items) {
                    if let ItemKind::TypeAlias(r) = ast.item(it).kind {
                        if let Some(t) = ast.row(r).ty.get() { w.ty(t); }
                    }
                }
            }
            w.ty(i.self_ty);
        }
        ItemKind::Const(t, e) => {
            if let Some(t) = t.get() { w.ty(t); }
            let _ = e;
        }
        ItemKind::Static(_, t, _) => w.ty(t),
        _ => {}
    }
    w.out
}

fn fields(w: &mut TypeWalker, ast: &Ast, l: List<FieldDef>, pub_only: bool) {
    for f in ast.list(l) {
        if pub_only && !f.vis.is_pub() { continue; }
        w.ty(f.ty);
        if let Some(e) = f.default.get() { w.const_expr(e); }
    }
}

// ================================================================ body references

/// A body that failed its type check: the traits of the methods it did resolve are used (rustc's
/// method probe records a used trait import as each call resolves, an error later in the body
/// or not), and with a method error (E0599: no item `name` found) so is every trait in scope that
/// has an item of that name (report_method_error marks the call's in-scope traits used, which the
/// resolver gathered by the name: the error is very possibly why the trait was not used). Its
/// other references are not collected: with an error, no dead code is reported.
pub fn note_failed_body(prog: &Program, tcx: &Tcx, body: &Body) {
    if !lint::enabled() { return; }
    let d = prog.def(body.def);
    for m in body.methods.values() { crate::lint_imports::note_method(prog, tcx, d.krate, m.def); }
    for r in body.res.values() {
        if let Res::Def(x) = r { crate::lint_imports::note_method(prog, tcx, d.krate, *x); }
    }
    for e in body.errors.iter() {
        let Some((_, rest)) = e.split_once(": E0599: ") else { continue };
        let Some(name) = rest.split_once("named `").and_then(|(_, n)| n.split_once('`')).map(|(n, _)| n) else { continue };
        crate::lint_imports::note_scope_traits(prog, d.krate, d.scope, name);
    }
}

pub fn collect_body(prog: &Program, tcx: &Tcx, body: &Body) {
    if !lint::enabled() { return; }
    let d = prog.def(body.def);
    let ast = &prog.files[body.file as usize].ast;
    let mut b = BodyRefs { prog, tcx, body, ast, tw: TypeWalker::new(prog, body.def), in_pat: false, ignore: Vec::new(), out: Vec::new(), stack: Vec::new(), notes: Vec::new() };
    b.tw.module = d.scope;
    // rustc dead.rs visit_nested_body: an anonymous constant is walked with its own typeck results,
    // and what it uses, the item around it uses (`d.item` is that item's, not the constant's)
    let holder = if d.kind == DefKind::AnonConst {
        let Some(e) = crate::const_eval::const_body(prog, body.def) else { return };
        b.expr(e);
        crate::borrowck::body::root_owner(prog, body.def)
    } else {
        match ast.item(d.item).kind {
            ItemKind::Fn(s, _, _) => {
                let Ok(Some(block)) = prog.fn_body(body.file, d.item) else { return };
                for p in ast.list(ast.fn_sig(s).params) {
                    b.enter_attrs(p.attrs);
                    b.pat(p.pat);
                    b.leave_attrs(p.attrs);
                }
                b.block(block);
            }
            ItemKind::Const(..) | ItemKind::Static(..) => {
                let Ok(Some(e)) = prog.const_body(body.file, d.item) else { return };
                b.expr(e);
            }
            _ => return,
        }
        body.def
    };
    let mut out = std::mem::take(&mut b.out);
    out.append(&mut b.tw.out);
    let mut info = BodyInfo { refs: out, notes: std::mem::take(&mut b.notes), rel_notes: Vec::new() };
    if !crate::body_facts::record(|f| f.refs.push((holder, std::mem::take(&mut info)))) { merge_refs(holder, info); }
}

/// Appends a body's references and notes to its holder before the dead-code pass reads them.
pub(crate) fn merge_refs(holder: DefId, mut other: BodyInfo) {
    let mut g = BODY_REFS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(g) = g.as_mut() else { return };
    let info = g.entry(holder).or_default();
    info.refs.append(&mut other.refs);
    info.notes.append(&mut other.notes);
}

struct BodyRefs<'a> {
    prog: &'a Program,
    tcx: &'a Tcx,
    body: &'a Body,
    ast: &'a Ast,
    tw: TypeWalker<'a>,
    in_pat: bool,
    /// variants a pattern needs to match: constructing them in the arm is no use of them
    ignore: Vec<DefId>,
    out: Vec<Ref>,
    stack: Vec<Attr>,
    notes: Vec<(u32, String, Vec<Attr>)>,
}

impl<'a> BodyRefs<'a> {
    /// `check_for_self_assign`: `x = x`, `a.f = a.f`.
    fn self_assign(&mut self, e: ExprId, l: ExprId, r: ExprId) {
        fn same(b: &BodyRefs, l: ExprId, r: ExprId) -> bool {
            let ast = b.ast;
            match (ast.expr(l).kind(), ast.expr(r).kind()) {
                (ExprKind::Path(_), ExprKind::Path(_)) => matches!((b.body.res.get(&l.0), b.body.res.get(&r.0)), (Some(Res::Local(x)), Some(Res::Local(y))) if x == y),
                (ExprKind::Field(ll, nl), ExprKind::Field(rr, nr)) => {
                    let f = &b.prog.files[b.body.file as usize];
                    f.text(nl) == f.text(nr) && same(b, ll, rr)
                }
                (ExprKind::TupleField(ll, i), ExprKind::TupleField(rr, j)) => i == j && same(b, ll, rr),
                _ => false,
            }
        }
        let ex = self.ast.expr(e);
        if !same(self, l, r) || self.prog.files[self.body.file as usize].expansion_kind(ex.lo) != crate::parser::ExpnKind::Root { return; }
        let field = matches!(self.ast.expr(l).kind(), ExprKind::Field(..) | ExprKind::TupleField(..));
        let li = self.body.expr_ix(l);
        let ty = if li < self.body.expr_ty.len() { crate::typeck::ty_to_string(false, self.prog, self.tcx, self.body.expr_ty[li]) } else { "?".to_string() };
        self.notes.push((ex.lo, format!("useless assignment of {} of type `{}` to itself", if field { "field" } else { "variable" }, ty), self.stack.clone()));
    }

    fn use_def(&mut self, d: DefId) { self.out.push(Ref::Use(d)); }

    /// `handle_res` for a resolved definition.
    fn handle_res(&mut self, d: DefId) {
        let def = self.prog.def(d);
        match def.kind {
            DefKind::Variant => {
                if self.in_pat { return; }
                self.use_def(def.parent);
                if !self.ignore.contains(&d) { self.use_def(d); }
            }
            _ => self.use_def(d),
        }
    }

    /// The definition behind a trait impl's item: its trait item.
    fn trait_item_of(&self, d: DefId) -> Option<DefId> {
        let def = self.prog.def(d);
        if def.parent == NO_DEF || self.prog.def(def.parent).kind != DefKind::Impl { return None; }
        let t = self.tcx.impl_trait(self.prog, def.parent)?;
        self.prog.lookup_in_container(t, def.name, matches!(def.kind, DefKind::AssocTy)).or_else(|| self.prog.lookup_in_container(t, def.name, false))
    }

    /// The struct whose field a field expression reads, from its base's type and the builtin
    /// dereferences before it: Ok(None) when the base is a tuple (its field is no definition's),
    /// Err when an overloaded dereference stands between or the type is not known.
    fn adt_of_ty(&self, t: crate::types::TyId, derefs: u32) -> Result<Option<DefId>, ()> {
        let mut t = t;
        for _ in 0..derefs {
            match *self.tcx.tys.kind(t) {
                TyKind::Ref(_, x, _) => t = x,
                TyKind::Adt(d, args, _) if lint::is_diagnostic_item(self.prog, d, "Box") => t = *self.tcx.tys.list(args).first().ok_or(())?,
                _ => return Err(()),
            }
        }
        while let TyKind::Ref(_, x, _) = *self.tcx.tys.kind(t) { t = x; }
        match *self.tcx.tys.kind(t) {
            TyKind::Adt(d, ..) => Ok(Some(d)),
            TyKind::Tuple(..) => Ok(None),
            _ => Err(()),
        }
    }

    fn field_ref(&mut self, e: ExprId, base: ExprId) {
        let Some(&(derefs, idx)) = self.body.field_idx.get(&e.0) else { return };
        let bi = self.body.expr_ix(base);
        if bi < self.body.expr_ty.len() {
            match self.adt_of_ty(self.body.expr_ty[bi], derefs) {
                Ok(Some(adt)) => {
                    self.out.push(Ref::Field((adt, 0, idx)));
                    return;
                }
                // a tuple's field (`format_args!`'s `args.0`): not a field of the structs this
                // body names that has the same index
                Ok(None) => return,
                Err(()) => {}
            }
        }
        // through an overloaded dereference (`Pin<&mut S>`, a guard): the struct the body names
        // a field of with this index and name
        let name = match self.ast.expr(e).kind() {
            ExprKind::Field(_, n) => Some(self.prog.files[self.body.file as usize].text(n).to_string()),
            // a tuple field: the body's uses of that index (typeck records them as check_field does)
            _ => None,
        };
        for &(adt, fi) in self.body.field_uses.iter() {
            if fi != idx { continue; }
            let Some(a) = self.tcx.adts.get(&adt) else { continue };
            let Some(f) = a.variants.first().and_then(|v| v.fields.get(fi as usize)) else { continue };
            if name.as_deref().map_or(true, |n| self.prog.syms.str(f.name) == n) { self.out.push(Ref::Field((adt, 0, idx))); }
        }
    }

    /// An assignment target: fields written to are not reads (`handle_assign`).
    fn variant_of(&self, d: DefId) -> (DefId, u32) {
        let def = self.prog.def(d);
        if def.kind == DefKind::Variant { (def.parent, def.sub) } else { (d, 0) }
    }

    fn pat_fields(&mut self, p: PatId) {
        let ast = self.ast;
        let Some(Res::Def(d)) = self.body.pat_res.get(&p.0).copied() else { return };
        let (adt, vi) = self.variant_of(d);
        self.use_def(adt);
        match *ast.pat(p) {
            Pat::Struct(r) => {
                let Some(a) = self.tcx.adts.get(&adt) else { return };
                let Some(var) = a.variants.get(vi as usize) else { return };
                for f in ast.list(ast.row(r).fields()) {
                    if matches!(ast.pat(f.pat), Pat::Wild) { continue; }
                    let name = self.prog.files[self.body.file as usize].text(f.name);
                    if let Some(i) = var.fields.iter().position(|ft| self.prog.syms.str(ft.name) == name) { self.out.push(Ref::Field((adt, vi, i as u32))); }
                }
            }
            Pat::TupleStruct(r) => {
                let Some(a) = self.tcx.adts.get(&adt) else { return };
                let Some(var) = a.variants.get(vi as usize) else { return };
                let list = ast.list(ast.row(r).fields);
                let dotdot = list.iter().position(|x| matches!(ast.pat(*x), Pat::Rest)).unwrap_or(list.len());
                let n = list.iter().filter(|x| !matches!(ast.pat(**x), Pat::Rest)).count();
                let missing = var.fields.len().saturating_sub(n);
                for (k, x) in list.iter().enumerate() {
                    if matches!(ast.pat(*x), Pat::Rest | Pat::Wild) { continue; }
                    let idx = if k < dotdot { k } else { k - 1 + missing };
                    self.out.push(Ref::Field((adt, vi, idx as u32)));
                }
            }
            _ => {}
        }
    }

    /// The fields a destructuring assignee's tuple-struct and struct parts take (pat_fields for
    /// the pattern rustc lowers the assignee to): the ones it names, not `_` or `..`.
    fn assignee_fields(&mut self, a: ExprId) {
        let ast = self.ast;
        let skip = |x: ExprId| matches!(ast.expr(x).kind(), ExprKind::Underscore | ExprKind::Range(OptExprId::NONE, OptExprId::NONE, false));
        match ast.expr(a).kind() {
            ExprKind::Paren(x) => self.assignee_fields(x),
            ExprKind::Tuple(xs) | ExprKind::Array(xs) => {
                for &x in ast.list(xs) { self.assignee_fields(x); }
            }
            ExprKind::Call(_, args) => {
                let Some(Res::Def(d)) = self.body.res.get(&a.0).copied() else { return };
                let (adt, vi) = self.variant_of(d);
                let Some(nf) = self.tcx.adts.get(&adt).and_then(|ad| ad.variants.get(vi as usize)).map(|v| v.fields.len()) else { return };
                let list = ast.list(args);
                let rest = list.iter().position(|x| matches!(ast.expr(*x).kind(), ExprKind::Range(OptExprId::NONE, OptExprId::NONE, false)));
                for (k, &x) in list.iter().enumerate() {
                    if skip(x) { continue; }
                    let idx = match rest { Some(r) if k > r => nf.wrapping_sub(list.len() - k), _ => k };
                    self.out.push(Ref::Field((adt, vi, idx as u32)));
                    self.assignee_fields(x);
                }
            }
            ExprKind::Struct(row) => {
                let st = *ast.row(row);
                let Some(Res::Def(d)) = self.body.res.get(&a.0).copied() else { return };
                let (adt, vi) = self.variant_of(d);
                for f in ast.list(st.fields()) {
                    if skip(f.expr) { continue; }
                    let name = self.prog.files[self.body.file as usize].text(f.name);
                    let fields = self.tcx.adts.get(&adt).and_then(|ad| ad.variants.get(vi as usize)).map(|v| &v.fields);
                    let i = fields.and_then(|fs| fs.iter().position(|ft| self.prog.syms.str(ft.name) == name))
                        .or_else(|| crate::ast::tuple_index(name).map(|n| n as usize));
                    if let Some(i) = i { self.out.push(Ref::Field((adt, vi, i as u32))); }
                    self.assignee_fields(f.expr);
                }
            }
            _ => {}
        }
    }

    /// The variants a pattern needs (`Pat::necessary_variants`: not through or-patterns).
    fn necessary_variants(&self, p: PatId, out: &mut Vec<DefId>) {
        let ast = self.ast;
        match *ast.pat(p) {
            Pat::Or(_) => {}
            Pat::Struct(r) => {
                if let Some(Res::Def(d)) = self.body.pat_res.get(&p.0) { if self.prog.def(*d).kind == DefKind::Variant { out.push(*d); } }
                for f in ast.list(ast.row(r).fields()) { self.necessary_variants(f.pat, out); }
            }
            Pat::TupleStruct(r) => {
                if let Some(Res::Def(d)) = self.body.pat_res.get(&p.0) { if self.prog.def(*d).kind == DefKind::Variant { out.push(*d); } }
                for &x in ast.list(ast.row(r).fields) { self.necessary_variants(x, out); }
            }
            Pat::Path(_) | Pat::Ident { .. } => {
                if let Some(Res::Def(d)) = self.body.pat_res.get(&p.0) { if self.prog.def(*d).kind == DefKind::Variant { out.push(*d); } }
                if let Pat::Ident { sub, .. } = *ast.pat(p) {
                    if let Some(s) = sub.get() { self.necessary_variants(s, out); }
                }
            }
            Pat::Tuple(ps) | Pat::Slice(ps) => for &x in ast.list(ps) { self.necessary_variants(x, out) },
            Pat::Ref(_, x) | Pat::Paren(x) | Pat::Box(x) => self.necessary_variants(x, out),
            _ => {}
        }
    }

    fn path_expr(&mut self, e: ExprId, p: &Path) {
        self.tw.path_args(p);
        self.tw.alias_uses(p);
        match self.body.res.get(&e.0) {
            Some(Res::Def(d)) => {
                let d = *d;
                crate::lint_imports::note_method(self.prog, self.tcx, self.prog.def(self.body.def).krate, d);
                self.handle_res(d);
                // a trait impl's item stands for the trait's
                if let Some(t) = self.trait_item_of(d) { self.use_def(t); }
            }
            _ => {}
        }
        // the type a type-relative path starts from (`Foo::new`, `Self::CONST`)
        let segs = crate::program::path_segs(self.prog, self.body.file, p);
        if segs.len() >= 2 || self.ast.qself(p).is_some() {
            let pre = Path { segs: p.segs.prefix(segs.len() - 1), lo: p.lo };
            if self.ast.qself(p).is_none() {
                let first = segs[0];
                if first.0 == SegKind::SelfType {
                    if let Some(s) = self.tw.self_def { self.use_def(s); }
                } else if !(first.0 == SegKind::Ident && !p.global() && self.tw.params.contains(self.prog.syms.str(first.1))) {
                    let before = self.tw.out.len();
                    self.tw.path(&pre, true);
                    let _ = before;
                }
            }
        }
    }
}

impl<'a> Visitor<'a> for BodyRefs<'a> {
    fn ast(&self) -> &'a Ast { self.ast }

    fn enter_attrs(&mut self, attrs: List<Attr>) { crate::ast_visit::push_attrs(&mut self.stack, self.ast, attrs); }
    fn leave_attrs(&mut self, attrs: List<Attr>) { crate::ast_visit::pop_attrs(&mut self.stack, self.ast, attrs); }

    fn block(&mut self, b: BlockId) {
        let saved = self.tw.module;
        if let Some(&m) = self.prog.block_mods.get(&(self.body.file, b.0)) { self.tw.module = m; }
        ast_visit::walk_block(self, b);
        self.tw.module = saved;
    }

    fn stmt(&mut self, s: &Stmt, b: BlockId) {
        if let Stmt::Let(r) = *s {
            if let Some(t) = self.ast.row(r).ty.get() { self.tw.ty(t); }
        }
        let _ = b;
        ast_visit::walk_stmt(self, s);
    }

    fn arm(&mut self, a: &Arm) {
        let len = self.ignore.len();
        let mut vs = Vec::new();
        self.necessary_variants(a.pat, &mut vs);
        self.ignore.extend(vs);
        ast_visit::walk_arm(self, a);
        self.ignore.truncate(len);
    }

    fn pat(&mut self, p: PatId) {
        let ast = self.ast;
        let was = std::mem::replace(&mut self.in_pat, true);
        let constructor = |this: &mut Self, path: &Path| {
            this.tw.path_args(path);
            this.tw.alias_uses(path);
            if let Some(Res::Def(d)) = this.body.pat_res.get(&p.0).copied() { this.handle_res(d); }
            this.pat_fields(p);
        };
        match *ast.pat(p) {
            Pat::Struct(r) => constructor(self, &ast.row(r).path),
            Pat::TupleStruct(r) => constructor(self, &ast.row(r).path),
            Pat::Path(path) => {
                self.tw.path_args(&path);
                self.tw.alias_uses(&path);
                if let Some(Res::Def(d)) = self.body.pat_res.get(&p.0).copied() {
                    let pi = self.body.pat_ix(p);
                    if pi < self.body.pat_ty.len() {
                        if let TyKind::Adt(a, ..) = *self.tcx.tys.kind(self.body.pat_ty[pi]) { self.use_def(a); }
                    }
                    self.handle_res(d);
                }
            }
            Pat::Ident { .. } => {
                if let Some(Res::Def(d)) = self.body.pat_res.get(&p.0).copied() {
                    let pi = self.body.pat_ix(p);
                    if pi < self.body.pat_ty.len() {
                        if let TyKind::Adt(a, ..) = *self.tcx.tys.kind(self.body.pat_ty[pi]) { self.use_def(a); }
                    }
                    self.handle_res(d);
                }
            }
            _ => {}
        }
        ast_visit::walk_pat(self, p);
        self.in_pat = was;
    }

    fn expr(&mut self, e: ExprId) {
        let ast = self.ast;
        let ex = *ast.expr(e);
        match ex.kind() {
            ExprKind::Path(p) => self.path_expr(e, &p),
            ExprKind::MethodCall(_, row) => {
                let r = *ast.row(row);
                self.tw.generic_args(ast.seg_args(r.seg));
                if let Some(m) = self.body.methods.get(&e.0) {
                    let d = m.def;
                    crate::lint_imports::note_method(self.prog, self.tcx, self.prog.def(self.body.def).krate, d);
                    self.use_def(d);
                    if let Some(t) = self.trait_item_of(d) { self.use_def(t); }
                }
            }
            ExprKind::Field(base, _) | ExprKind::TupleField(base, _) => self.field_ref(e, base),
            ExprKind::Struct(row) => {
                let s = *ast.row(row);
                self.tw.path_args(&s.path);
                self.tw.alias_uses(&s.path);
                if let Some(Res::Def(d)) = self.body.res.get(&e.0).copied() {
                    self.handle_res(d);
                    let (adt, vi) = self.variant_of(d);
                    // a union literal reads its fields
                    if let Some(a) = self.tcx.adts.get(&adt) {
                        if a.is_union && a.variants.first().is_some_and(|v| v.fields.len() > 1) {
                            if let Some(var) = a.variants.get(vi as usize) {
                                for f in ast.list(s.fields()) {
                                    let name = self.prog.files[self.body.file as usize].text(f.name);
                                    if let Some(i) = var.fields.iter().position(|ft| self.prog.syms.str(ft.name) == name) { self.out.push(Ref::Field((adt, vi, i as u32))); }
                                }
                            }
                        }
                    }
                }
            }
            ExprKind::Cast(_, t) => self.tw.ty(t),
            ExprKind::Closure(row) => {
                let c = *ast.row(row);
                for p in ast.list(c.params) { if let Some(t) = p.ty.get() { self.tw.ty(t); } }
                if let Some(t) = c.ret.get() { self.tw.ty(t); }
            }
            ExprKind::Repeat(_, n) => self.tw.const_expr(n),
            ExprKind::Assign(l, r) => {
                self.self_assign(e, l, r);
                // rustc dead.rs handle_assign visits the target and then `walk_expr` visits it again
                // with its field accesses: a field written to is live
                self.expr(l);
                self.expr(r);
                // `S(a, b) = v` / `S { x, .. } = v` is rustc's `let S(lhs0, lhs1) = v; a = lhs0; ..`:
                // the pattern reads the fields it takes
                if crate::lit::is_assignee_pattern(ast, l) { self.assignee_fields(l); }
                return;
            }
            _ => {}
        }
        ast_visit::walk_expr(self, e);
    }
}

// ================================================================ effective visibility

/// The items reachable from outside the crate: `pub` along the module path, re-exported by a
/// `pub use`, and what such items expose (variants, `pub` fields, trait items, the `pub` items
/// of impls of reachable types).
pub struct Reach {
    own: Vec<bool>,
    pub defs: HashSet<DefId>,
    /// `defs` before the types of reachable interfaces were added: what a path can name
    pub named: HashSet<DefId>,
    pub fields: HashSet<FieldKey>,
}

pub fn module_items(prog: &Program, m: u32) -> (u32, Vec<ItemId>) {
    let md = &prog.mods[m as usize];
    if md.parent_mod.is_none() { return (md.file, prog.files[md.file as usize].ast.root_items.iter().copied().collect()); }
    let d = prog.def(md.def);
    let ast = &prog.files[d.file as usize].ast;
    match ast.item(d.item).kind {
        ItemKind::Mod(crate::ast::Opt::Some(l)) => (d.file, ast.list(l).to_vec()),
        _ => (md.file, prog.files[md.file as usize].ast.root_items.iter().copied().collect()),
    }
}

fn use_leaves(ast: &Ast, t: &UseTree, prefix: &mut Vec<PathSeg>, out: &mut Vec<(Vec<PathSeg>, Option<Ident>, bool)>) {
    match *t {
        UseTree::Name(seg, rename) => {
            let mut p = prefix.clone();
            p.push(seg);
            out.push((p, rename.get(), false));
        }
        UseTree::Path(seg, child) => {
            prefix.push(seg);
            let c = *ast.use_tree(child);
            use_leaves(ast, &c, prefix, out);
            prefix.pop();
        }
        UseTree::Glob => out.push((prefix.clone(), None, true)),
        UseTree::Group(l) => for c in ast.list(l) { use_leaves(ast, c, prefix, out) },
    }
}

impl Reach {
    fn compute(prog: &Program, tcx: &Tcx, c: &CrateItems) -> Reach {
        let own = &c.own[..];
        let mut r = Reach { own: own.to_vec(), defs: HashSet::default(), named: HashSet::default(), fields: HashSet::default() };
        let mut done: HashSet<u32> = HashSet::default();
        r.module(prog, prog.crates[c.krate as usize].root_mod, &mut done);
        // the crate's impls; one that is reached stays reached (`impls` keeps the others)
        let mut impls: Vec<DefId> = c.defs.iter().copied().filter(|&d| prog.def(d).kind == DefKind::Impl).collect();
        r.impls(prog, tcx, &mut impls);
        r.named = r.defs.clone();
        // the types a reachable item mentions in its interface are reachable too; each item's
        // interface is read once: what it names that is not reached yet is reached by this round
        let mut done2: HashSet<u32> = HashSet::default();
        let mut scanned: HashSet<DefId> = HashSet::default();
        loop {
            let mut found: Vec<DefId> = Vec::new();
            let fresh: Vec<DefId> = r.defs.iter().copied().filter(|d| !scanned.contains(d)).collect();
            scanned.extend(fresh.iter().copied());
            let reached = &r.defs;
            found.extend(crate::lint::par_split(&fresh, c.split, |&d, found| {
                let k = prog.def(d).kind;
                if !matches!(k, DefKind::Fn | DefKind::AssocFn | DefKind::Struct | DefKind::Union | DefKind::Enum | DefKind::Trait | DefKind::TypeAlias | DefKind::Const | DefKind::Static | DefKind::AssocConst | DefKind::AssocTy | DefKind::Impl | DefKind::ForeignFn | DefKind::ForeignStatic) { return; }
                for u in item_refs_in(prog, d, true) {
                    if let Ref::Use(t) = u {
                        let tk = prog.def(t).kind;
                        if own.get(prog.def(t).krate as usize).copied().unwrap_or(false) && matches!(tk, DefKind::Struct | DefKind::Union | DefKind::Enum | DefKind::Trait | DefKind::TypeAlias) && !reached.contains(&t) { found.push(t); }
                    }
                }
            }));
            if found.is_empty() { break; }
            for t in found { let td = prog.def(t); r.mark_item(prog, td.file, td.item, t, &mut done2); }
            // the impls of the types just reached expose their items too
            r.impls(prog, tcx, &mut impls);
        }
        r
    }

    /// The `pub` items of impls of reachable types, and every item of a trait impl whose trait
    /// and type are reachable. `impls`: the checked crates' impls not reached yet; the reached
    /// ones leave it (their items are in `defs` for good).
    fn impls(&mut self, prog: &Program, tcx: &Tcx, impls: &mut Vec<DefId>) {
        let own = &self.own;
        let defs = &mut self.defs;
        let local = |k: DefId| own.get(prog.def(k).krate as usize).copied().unwrap_or(false);
        impls.retain(|&d| {
            let def = *prog.def(d);
            let ast = &prog.files[def.file as usize].ast;
            let ItemKind::Impl(row) = ast.item(def.item).kind else { return false };
            let imp = *ast.row(row);
            let self_reach = match tcx.impl_self(prog, d).map(|t| *tcx.tys.kind(t)) {
                Some(TyKind::Adt(a, ..)) => !local(a) || defs.contains(&a),
                Some(_) => true,
                // (no self type: never reached)
                None => return false,
            };
            if !self_reach { return true; }
            let trait_reach = match imp.trait_.get() {
                None => None,
                Some(_) => Some(tcx.impl_trait(prog, d).map_or(true, |t| !local(t) || defs.contains(&t))),
            };
            if trait_reach == Some(false) { return true; }
            if trait_reach.is_some() { defs.insert(d); }
            for &it in ast.list(imp.items) {
                if let Some(&cd) = prog.item_defs.get(&(def.file, it.0)) {
                    if trait_reach.is_some() || ast.item(it).vis().is_pub() { defs.insert(cd); }
                }
            }
            false
        });
    }

    fn mark_item(&mut self, prog: &Program, file: u32, it: ItemId, d: DefId, done: &mut HashSet<u32>) {
        let ast = &prog.files[file as usize].ast;
        self.defs.insert(d);
        match ast.item(it).kind {
            ItemKind::Mod(_) => {
                let m = prog.def(d).sub;
                self.module(prog, m, done);
            }
            ItemKind::Enum(_) => {
                for &v in &prog.variants[prog.def(d).sub as usize] { self.defs.insert(v); }
            }
            ItemKind::Struct(r) => {
                if let VariantData::Struct(l) | VariantData::Tuple(l) = ast.row(r).data {
                    for (i, f) in ast.list(l).iter().enumerate() { if f.vis.is_pub() { self.fields.insert((d, 0, i as u32)); } }
                }
            }
            ItemKind::Union(r) => {
                for (i, f) in ast.list(ast.row(r).fields).iter().enumerate() { if f.vis.is_pub() { self.fields.insert((d, 0, i as u32)); } }
            }
            ItemKind::Trait(r) => {
                for &c in ast.list(ast.row(r).items) {
                    if let Some(&cd) = prog.item_defs.get(&(file, c.0)) { self.defs.insert(cd); }
                }
            }
            _ => {}
        }
        // enum variants' fields are as visible as the enum
        if let ItemKind::Enum(r) = ast.item(it).kind {
            for (vi, v) in ast.list(ast.row(r).variants).iter().enumerate() {
                if let VariantData::Struct(l) | VariantData::Tuple(l) = v.data {
                    for i in 0..ast.list(l).len() { self.fields.insert((d, vi as u32, i as u32)); }
                }
            }
        }
    }

    /// Reachable by name: a re-exported definition and what lies inside it.
    fn mark_def(&mut self, prog: &Program, d: DefId, done: &mut HashSet<u32>) {
        let def = prog.def(d);
        // another crate's items are not ours to judge
        if !self.own.get(def.krate as usize).copied().unwrap_or(false) { return; }
        let ast = &prog.files[def.file as usize].ast;
        if def.kind == DefKind::Variant {
            self.defs.insert(d);
            self.defs.insert(def.parent);
            return;
        }
        if matches!(def.kind, DefKind::Prim(_)) { return; }
        self.mark_item(prog, def.file, def.item, d, done);
        let _ = ast;
    }

    fn module(&mut self, prog: &Program, m: u32, done: &mut HashSet<u32>) {
        if !done.insert(m) { return; }
        self.defs.insert(prog.mods[m as usize].def);
        let (file, items) = module_items(prog, m);
        let ast = &prog.files[file as usize].ast;
        for it in items {
            let item = *ast.item(it);
            if !item.vis().is_pub() { continue; }
            match item.kind {
                ItemKind::Use(r) => {
                    let u = *ast.row(r);
                    let mut leaves = Vec::new();
                    use_leaves(ast, &u.tree, &mut Vec::new(), &mut leaves);
                    for (segs, rename, glob) in leaves {
                        let syms: Vec<(SegKind, crate::program::Sym)> = segs.iter().map(|s| (ast.seg_kind(*s), prog.syms.intern_late(prog.files[file as usize].seg_text(*s)))).collect();
                        if glob {
                            if let Some(t) = prog.resolve_mod_path(m, u.global, &syms, false, true) {
                                if prog.def(t).kind == DefKind::Mod { self.module(prog, prog.def(t).sub, done); }
                                else if prog.def(t).kind == DefKind::Enum { self.mark_def(prog, t, done); }
                            }
                            continue;
                        }
                        let name = match rename {
                            Some(id) => prog.syms.intern_late(prog.files[file as usize].text(id)),
                            None => match syms.last() { Some(s) => s.1, None => continue },
                        };
                        for ns in [true, false] {
                            if let Some(t) = prog.lookup_in_scope(m, name, ns) { self.mark_def(prog, t, done); }
                        }
                    }
                }
                ItemKind::Impl(_) | ItemKind::ExternCrate(_) | ItemKind::MacroRules(_) | ItemKind::Mac(_) | ItemKind::ForeignMod(_) => {}
                _ => {
                    if let Some(&d) = prog.item_defs.get(&(file, it.0)) { self.mark_item(prog, file, it, d, done); }
                }
            }
        }
        // foreign items
        for it in module_items(prog, m).1 {
            if let ItemKind::ForeignMod(r) = ast.item(it).kind {
                for &c in ast.list(ast.row(r).items) {
                    if ast.item(c).vis().is_pub() { if let Some(&cd) = prog.item_defs.get(&(file, c.0)) { self.defs.insert(cd); } }
                }
            }
        }
    }
}

// ================================================================ the analysis

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Work {
    id: DefId,
    propagated: bool,
    own: bool,
}

fn should_explore(k: DefKind) -> bool {
    !matches!(k, DefKind::Field | DefKind::Closure | DefKind::Prim(_))
}

struct Dead<'a> {
    prog: &'a Program,
    tcx: &'a Tcx,
    own: &'a [bool],
    refs: Refs<'a>,
    live: HashSet<DefId>,
    /// the definitions made live since `mark_with_unsolved` last looked (the unsolved items they wake)
    live_log: Vec<DefId>,
    live_fields: HashSet<FieldKey>,
    worklist: Vec<Work>,
    scanned: HashSet<(DefId, bool)>,
    propagated: bool,
    /// ADTs with an ignored derived impl (Clone, Debug): the note
    ignored_derived: HashMap<DefId, Vec<String>>,
    children: &'a HashMap<DefId, Vec<DefId>>,
    /// what exploring a definition reads of the interface, kept by a `DeadBase` (empty: none kept)
    base_edges: &'a HashMap<DefId, Edges>,
    /// the ones this run read (a `DeadBase` built from it keeps them)
    fresh_edges: HashMap<DefId, Edges>,
    /// the lint levels it asked of definitions and fields: kept (`levels`, a base's) or found
    /// this check (`new_levels`)
    levels: &'a Levels,
    new_levels: std::cell::RefCell<Levels>,
    /// `allow_or_lang` of the crate's items, kept by a `DeadBase` (empty: none kept)
    allow_memo: &'a HashMap<DefId, Option<bool>>,
}

/// What `explore` reads of the interface for one definition (no body: those are `refs`), in the
/// order it applies them.
#[derive(Clone)]
pub struct Edges {
    /// an item of a derived impl of Clone / Debug, not explored: the local ADT whose note names
    /// the trait
    ignored: Option<Option<(DefId, &'static str)>>,
    /// fields live by the ADT's representation (`repr(C)`, `repr(transparent)`, `repr(simd)`)
    fields: Vec<FieldKey>,
    /// definitions it keeps live (a trait's associated types; an associated item's trait, an
    /// inherent one's type)
    defs: Vec<DefId>,
    /// what its signature mentions (`item_refs`)
    refs: Vec<Ref>,
}

impl<'a> Dead<'a> {
    fn local(&self, d: DefId) -> bool { self.own.get(self.prog.def(d).krate as usize).copied().unwrap_or(false) }

    /// `has_allow_dead_code_or_lang_attr`: Some(true) allowed, Some(false) kept alive, None.
    fn allow_or_lang(&self, d: DefId) -> Option<bool> {
        if lint::level(self.prog, d, &DEAD_CODE) == Level::Allow { return Some(true); }
        let def = self.prog.def(d);
        let ast = &self.prog.files[def.file as usize].ast;
        if matches!(def.kind, DefKind::Prim(_) | DefKind::Variant | DefKind::Closure | DefKind::AnonConst | DefKind::OpaqueTy | DefKind::Field | DefKind::Mod) && def.kind != DefKind::Mod { return None; }
        if def.kind == DefKind::Mod && def.parent == NO_DEF { return None; }
        let attrs = ast.list(ast.item(def.item).attrs);
        let used_like = matches!(def.kind, DefKind::Fn | DefKind::Static | DefKind::AssocFn | DefKind::ForeignFn | DefKind::ForeignStatic)
            && attrs.iter().any(|a| {
                let n = lint::attr_path(self.prog, def.file, a);
                n == b"no_mangle" || n == b"export_name" || n == b"used"
            });
        // rustc_builtin_macros global_allocator.rs: the expansion's allocator shims read the static
        let allocator = def.kind == DefKind::Static && lint::has_attr(self.prog, def.file, attrs, "global_allocator");
        // rustc_builtin_macros test_harness.rs: a test build's generated `main` names every `#[test]`
        // fn (outside a test build the front end has removed them)
        let test = def.kind == DefKind::Fn && lint::has_attr(self.prog, def.file, attrs, "test");
        if used_like || allocator || test || lint::has_attr(self.prog, def.file, attrs, "lang") { Some(false) } else { None }
    }

    /// `allow_or_lang`, kept or asked.
    fn allow(&self, d: DefId) -> Option<bool> {
        if let Some(&a) = self.allow_memo.get(&d) { return a; }
        let file = self.prog.def(d).file;
        if let Some(&(f, a)) = self.levels.defs.get(&d) { if f == file { return a; } }
        if let Some(&(f, a)) = self.new_levels.borrow().defs.get(&d) { if f == file { return a; } }
        let a = self.allow_or_lang(d);
        self.new_levels.borrow_mut().defs.insert(d, (file, a));
        a
    }

    fn own_allow(&self, d: DefId) -> bool {
        self.propagated && self.allow(d) == Some(true)
    }

    /// Whether field `k`'s `dead_code` level is `allow` (its attributes and its ADT's scope).
    fn field_allowed(&self, k: FieldKey) -> bool {
        let file = self.prog.def(k.0).file;
        if let Some(&(f, a)) = self.levels.fields.get(&k) { if f == file { return a; } }
        if let Some(&(f, a)) = self.new_levels.borrow().fields.get(&k) { if f == file { return a; } }
        let (attrs, _) = field_ast(self.prog, k.0, k.1 as usize, k.2 as usize);
        let a = lint::level_with(self.prog, k.0, &attrs, &DEAD_CODE) == Level::Allow;
        self.new_levels.borrow_mut().fields.insert(k, (file, a));
        a
    }

    fn check_def(&mut self, d: DefId) {
        if !self.local(d) { return; }
        let own = self.own_allow(d);
        if should_explore(self.prog.def(d).kind) { self.worklist.push(Work { id: d, propagated: self.propagated, own }); }
        if !own && self.live.insert(d) { self.live_log.push(d); }
    }

    fn apply(&mut self, refs: &[Ref]) {
        for r in refs {
            match *r {
                Ref::Use(d) => self.check_def(d),
                Ref::Field(k) => {
                    // read in the scope of an allowed / expected item: a field that is allowed too
                    // is not made live by it
                    if self.propagated && self.field_allowed(k) { continue; }
                    self.live_fields.insert(k);
                }
            }
        }
    }

    fn explore(&mut self, w: Work) {
        let id = w.id;
        self.propagated = w.propagated;
        if !w.own && self.live.insert(id) { self.live_log.push(id); }
        if !self.scanned.insert((id, w.propagated)) { return; }
        let (base, refs) = (self.base_edges, self.refs);
        let mut fresh = None;
        let e: &Edges = match base.get(&id) { Some(e) => e, None => fresh.insert(self.edges(id)) };
        match e.ignored {
            // a derived impl of Clone / Debug does not read fields
            Some(note) => if let Some((a, name)) = note {
                let v = self.ignored_derived.entry(a).or_default();
                if !v.iter().any(|x| x == name) { v.push(name.to_string()); }
            },
            None => {
                for &k in &e.fields { self.live_fields.insert(k); }
                for &d in &e.defs { self.check_def(d); }
                let body = refs.get(id);
                if let Some(b) = body {
                    let file = self.prog.def(id).file;
                    for (pos, msg, attrs) in &b.notes { lint::emit_in(self.prog, id, attrs, &DEAD_CODE, file, *pos, msg); }
                }
                self.apply(&e.refs);
                if let Some(b) = body { self.apply(&b.refs); }
            }
        }
        if let Some(e) = fresh { self.fresh_edges.insert(id, e); }
    }

    /// What exploring `id` reads of the interface.
    fn edges(&self, id: DefId) -> Edges {
        let def = *self.prog.def(id);
        let mut e = Edges { ignored: self.ignored_impl_item(id), fields: Vec::new(), defs: Vec::new(), refs: Vec::new() };
        if e.ignored.is_some() { return e; }
        let ast = &self.prog.files[def.file as usize].ast;
        match def.kind {
            DefKind::Struct | DefKind::Union => {
                // repr(C) and transparent fields, and the fields visible from outside, are live
                let attrs = ast.list(ast.item(def.item).attrs);
                let repr_live = attrs.iter().any(|a| lint::attr_path(self.prog, def.file, a) == b"repr" && lint::attr_args(self.prog, def.file, a).iter().any(|w| w == "C" || w == "transparent"));
                let simd = attrs.iter().any(|a| lint::attr_path(self.prog, def.file, a) == b"repr" && lint::attr_args(self.prog, def.file, a).iter().any(|w| w == "simd"));
                if let Some(adt) = self.tcx.adts.get(&id) {
                    for i in 0..adt.variants[0].fields.len() {
                        let positional = adt.variants[0].shape == 1;
                        if repr_live || (positional && simd) { e.fields.push((id, 0, i as u32)); }
                    }
                }
            }
            DefKind::Trait => {
                if let Some(kids) = self.children.get(&id) {
                    e.defs.extend(kids.iter().copied().filter(|&c| self.prog.def(c).kind == DefKind::AssocTy));
                }
            }
            DefKind::AssocFn | DefKind::AssocConst | DefKind::AssocTy => {
                if def.parent != NO_DEF {
                    let p = self.prog.def(def.parent);
                    if p.kind == DefKind::Trait { e.defs.push(def.parent); }
                    if p.kind == DefKind::Impl {
                        let pa = &self.prog.files[p.file as usize].ast;
                        if let ItemKind::Impl(r) = pa.item(p.item).kind {
                            if pa.row(r).trait_.is_none() {
                                // an inherent item keeps its type alive
                                if let Some(TyKind::Adt(a, ..)) = self.tcx.impl_self(self.prog, def.parent).map(|t| *self.tcx.tys.kind(t)) { e.defs.push(a); }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        e.refs = item_refs(self.prog, id);
        e
    }

    /// An item of a derived impl of Clone / Debug (its field reads are ignored): Some, with the
    /// local ADT and the trait the note names.
    fn ignored_impl_item(&self, d: DefId) -> Option<Option<(DefId, &'static str)>> {
        let def = self.prog.def(d);
        if !matches!(def.kind, DefKind::AssocFn | DefKind::AssocConst | DefKind::AssocTy) || def.parent == NO_DEF { return None; }
        let imp = self.prog.def(def.parent);
        if imp.kind != DefKind::Impl { return None; }
        if !lint::is_automatically_derived(self.prog, def.parent) { return None; }
        let t = self.tcx.impl_trait(self.prog, def.parent)?;
        let name = match self.prog.name(t) { "Clone" => "Clone", "Debug" => "Debug", _ => return None };
        if self.local(t) { return None; }
        match self.tcx.impl_self(self.prog, def.parent).map(|t| *self.tcx.tys.kind(t)) {
            Some(TyKind::Adt(a, ..)) if self.local(a) => Some(Some((a, name))),
            _ => Some(None),
        }
    }

    fn mark_live_symbols(&mut self) {
        while let Some(w) = self.worklist.pop() { self.explore(w); }
    }

    fn trait_item_of(&self, d: DefId) -> Option<DefId> {
        let def = self.prog.def(d);
        let t = self.tcx.impl_trait(self.prog, def.parent)?;
        let tn = self.prog.def(t);
        self.children.get(&t)?.iter().copied().find(|&c| {
            let cd = self.prog.def(c);
            cd.name == def.name && std::mem::discriminant(&cd.kind) == std::mem::discriminant(&def.kind) && tn.krate == cd.krate
        })
    }

    /// What `impl_live` waits for: the local trait (an impl) or trait item (an impl's item), and
    /// the local type of the impl.
    fn impl_keys(&self, d: DefId) -> [Option<DefId>; 2] {
        let def = self.prog.def(d);
        let (impl_block, trait_def) = if def.kind == DefKind::Impl {
            (d, self.tcx.impl_trait(self.prog, d))
        } else {
            (def.parent, self.trait_item_of(d))
        };
        let adt = match self.tcx.impl_self(self.prog, impl_block).map(|t| *self.tcx.tys.kind(t)) {
            Some(TyKind::Adt(a, ..)) => Some(a),
            _ => None,
        };
        [trait_def.filter(|&t| self.local(t)), adt.filter(|&a| self.local(a))]
    }

    /// `check_impl_or_impl_item_live`
    fn impl_live(&self, d: DefId) -> bool {
        self.impl_keys(d).iter().flatten().all(|k| self.live.contains(k))
    }

    /// rustc dead.rs `solve_rest_impl_items`: an unsolved impl (item) is explored once what it
    /// waits for is live. Each is looked at once, then again only when one of its keys became
    /// live (rescanning every unsolved item after each round was quadratic over a workspace).
    fn mark_with_unsolved(&mut self, unsolved: &mut Vec<DefId>) {
        self.mark_live_symbols();
        let mut solved = vec![false; unsolved.len()];
        let mut waits: HashMap<DefId, Vec<u32>> = HashMap::default();
        let mut check: Vec<DefId> = Vec::new();
        for (i, &d) in unsolved.iter().enumerate() {
            let keys = self.impl_keys(d);
            if keys.iter().flatten().all(|k| self.live.contains(k)) {
                solved[i] = true;
                check.push(d);
            } else {
                for k in keys.into_iter().flatten() { waits.entry(k).or_default().push(i as u32); }
            }
        }
        self.live_log.clear();
        while !check.is_empty() {
            for d in check.drain(..) { self.worklist.push(Work { id: d, propagated: false, own: false }); }
            self.mark_live_symbols();
            for k in std::mem::take(&mut self.live_log) {
                let Some(ws) = waits.remove(&k) else { continue };
                for i in ws {
                    let i = i as usize;
                    if !solved[i] && self.impl_live(unsolved[i]) {
                        solved[i] = true;
                        check.push(unsolved[i]);
                    }
                }
            }
        }
        let mut i = 0;
        unsolved.retain(|_| { let keep = !solved[i]; i += 1; keep });
    }
}

/// RELAX_CHECK_TIMES: a pass's parts of 50 ms or more, summed over the crates
pub(crate) struct PartTimes {
    pass: &'static str,
    on: bool,
    t: std::time::Instant,
    parts: Vec<(&'static str, std::time::Duration)>,
}
impl PartTimes {
    pub(crate) fn new(pass: &'static str) -> Self {
        PartTimes { pass, on: std::env::var_os("RELAX_CHECK_TIMES").is_some(), t: std::time::Instant::now(), parts: Vec::new() }
    }
    pub(crate) fn mark(&mut self, part: &'static str) {
        if !self.on { return; }
        let dt = self.t.elapsed();
        match self.parts.iter_mut().find(|p| p.0 == part) {
            Some(p) => p.1 += dt,
            None => self.parts.push((part, dt)),
        }
        self.t = std::time::Instant::now();
    }
    /// `other`'s parts summed into these (a worker's).
    pub(crate) fn add(&mut self, other: PartTimes) {
        for (part, dt) in other.parts {
            match self.parts.iter_mut().find(|p| p.0 == part) {
                Some(p) => p.1 += dt,
                None => self.parts.push((part, dt)),
            }
        }
    }
    pub(crate) fn report(&self, crates: usize) {
        // (RELAX_CHECK_TIMES=ms: every part, in milliseconds)
        let all = std::env::var_os("RELAX_CHECK_TIMES").as_deref() == Some("ms".as_ref());
        for &(part, dt) in &self.parts {
            if all { eprintln!("relax check: step {} {} {:.3} ms ({} crates)", self.pass, part, dt.as_secs_f64() * 1e3, crates); }
            else if dt.as_millis() >= 50 { eprintln!("relax check: {} {} {:.2} s ({} crates)", self.pass, part, dt.as_secs_f64(), crates); }
        }
    }
}

/// One checked crate, as its passes see it: rustc runs dead-code, reachability and the unused
/// imports on each crate it compiles, so a crate's verdict depends on its own code and its
/// dependencies, never on which other crates the check has.
pub struct CrateItems<'p> {
    pub krate: u32,
    /// only `krate` is set: what the passes call local
    pub own: Vec<bool>,
    /// its definitions, modules and imports, in program order
    pub defs: Vec<DefId>,
    pub mods: Vec<u32>,
    pub imports: Vec<&'p crate::program::Import>,
    /// its imports that never bind and are reported (E0432, E0603): rustc counts them used
    pub unresolved: Vec<&'p crate::program::Import>,
    /// the pool tasks a pass over this crate may run side by side: more than one when the
    /// crates alone do not fill the pool
    pub split: usize,
}

/// The checked crates are done: run the analysis and report, one crate at a time. `late`: the
/// required analyses passed, so rustc's misc_checking_3 runs (dead code and the late lints);
/// without it only the unused imports are reported (rustc's resolver and check_unused_traits
/// report them before the analyses can fail). `erroneous`: the imports (by index) the check
/// reported an error of that never bind in rustc, besides the ones still open. `replayed`: the
/// crates with bodies replayed from stored verdicts, whose import reports wait while one is a
/// candidate (lint_imports::Judge): those crates come back, for `finish_imports`.
/// The ADT late lints reuse this call's layout and Copy memos across crates, matching rustc's
/// `layout_of` and `is_copy_raw` queries instead of rebuilding their answers per item.
/// `late`: whether the late lints run, asked (once) when what is reachable is computed.
pub fn finish(prog: &Program, tcx: &Tcx, own: &[bool], root: u32, late: impl FnOnce() -> bool, erroneous: &[usize], replayed: &[bool]) -> Vec<Deferred> {
    finish_with(prog, tcx, own, root, late, erroneous, replayed, None, &StdMap::new())
}

/// What `finish` computed of one checked crate from its interface alone, kept by a resident
/// check: after an edit of bodies alone a crate marks from it (reading only the bodies'
/// references), and the interface's late lints run again only on the files that changed.
/// The `dead_code` levels the marking asked (`Dead::allow`, `Dead::field_allowed`), each with the
/// file version of the definition it was asked of: an edit's new version asks again.
#[derive(Default)]
struct Levels {
    defs: HashMap<DefId, (u32, Option<bool>)>,
    fields: HashMap<FieldKey, (u32, bool)>,
}

impl Levels {
    fn extend(&mut self, more: Levels) {
        self.defs.extend(more.defs);
        self.fields.extend(more.fields);
    }
}

pub struct DeadBase {
    /// the crate's definitions (`CrateItems::defs`) and their children, its modules and its
    /// imports (by index)
    defs: Vec<DefId>,
    mods: Vec<u32>,
    imports: Vec<usize>,
    children: HashMap<DefId, Vec<DefId>>,
    reach: Reach,
    seeds: Seeds,
    allow: HashMap<DefId, Option<bool>>,
    edges: HashMap<DefId, Edges>,
    levels: Levels,
    /// (what `holds` compares) the crate's items by file (its first version): the version seen
    /// and the items, sorted; and the program's module and import counts
    items: HashMap<u32, (u32, Vec<DefId>)>,
    counts: (usize, usize),
    /// the interface's late lints (missing_copy_implementations, variant_size_differences,
    /// async_fn_in_trait, unnameable_types) by the file they report in: the reports and the
    /// expectations they met
    late: HashMap<u32, LateFile>,
    /// the import lint's reading of each file (lint_imports.rs `written_cached`)
    written: HashMap<u32, crate::lint_imports::FileWritten>,
}

type LateFile = (Vec<lint::Reported>, Vec<lint::AttrKey>);

/// The dead code worklist's seeds of a crate, and its items (`late_lints`).
#[derive(Clone)]
struct Seeds {
    executable: bool,
    worklist: Vec<Work>,
    deferred: Vec<Work>,
    unsolved: Vec<DefId>,
    all: Vec<DefId>,
}

/// What a crate's late lints made for its `DeadBase`.
enum Run {
    /// a new one (no base was given)
    Built { seeds: Seeds, allow: HashMap<DefId, Option<bool>>, edges: HashMap<DefId, Edges>, levels: Levels, late: HashMap<u32, LateFile> },
    /// the given one's late lint reports now, and what this run explored that it did not keep
    Kept { edges: HashMap<DefId, Edges>, levels: Levels, late: HashMap<u32, LateFile> },
}

fn item_kind(k: DefKind) -> bool {
    matches!(k, DefKind::Mod | DefKind::Fn | DefKind::Struct | DefKind::Union | DefKind::Enum | DefKind::Const | DefKind::Static | DefKind::Trait | DefKind::Impl
        | DefKind::TypeAlias | DefKind::AssocFn | DefKind::AssocConst | DefKind::AssocTy | DefKind::ForeignFn | DefKind::ForeignStatic | DefKind::ForeignTy)
}

impl DeadBase {
    /// The crate's items in file `f`, sorted.
    fn items_in(prog: &Program, krate: u32, f: u32) -> Vec<DefId> {
        let mut v: Vec<DefId> = prog.defs_in_file(f).iter().map(|&d| DefId(d)).filter(|&d| {
            let def = prog.def(d);
            def.krate == krate && def.file == f && item_kind(def.kind) && prog.is_live_def(d)
        }).collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    fn build(prog: &Program, c: &CrateItems<'_>, children: HashMap<DefId, Vec<DefId>>, reach: Reach, run: Run, written: HashMap<u32, crate::lint_imports::FileWritten>) -> Option<DeadBase> {
        let Run::Built { seeds, allow, edges, levels, late } = run else { return None };
        let files: HashSet<u32> = c.defs.iter().filter(|&&d| prog.is_live_def(d)).map(|&d| prog.def(d).file).collect();
        let items = files.into_iter().map(|f| (prog.first_version(f), (f, Self::items_in(prog, c.krate, f)))).collect();
        let imports = prog.imports_iter().enumerate().filter(|(_, im)| prog.mods[im.module as usize].krate == c.krate).map(|(i, _)| i).collect();
        Some(DeadBase { defs: c.defs.clone(), mods: c.mods.clone(), imports, children, reach, seeds, allow, edges, levels, items, counts: (prog.mods.len(), prog.imports.len()), late, written })
    }

    /// Whether the crate still has the items this base was built on: each file an edit made a
    /// new version of holds the same items, and no module or import was added. The versions seen
    /// are brought up to date.
    fn holds(&mut self, prog: &Program, krate: u32) -> bool {
        if self.counts != (prog.mods.len(), prog.imports.len()) { return false; }
        let current = prog.current_versions();
        for (boot, (seen, items)) in self.items.iter_mut() {
            let now = current.get(boot).copied().unwrap_or(*boot);
            if now == *seen { continue; }
            if Self::items_in(prog, krate, now) != *items { return false; }
            *seen = now;
        }
        true
    }
}

/// `finish`, keeping each checked crate's `DeadBase` in `bases` (None: none is kept). A crate
/// whose base is given (the caller knows its interface has not changed since; only bodies were
/// edited) runs from it while it `holds`; every other checked crate whose late lints run gets a
/// new one. `stored`: by crate, the stored references of the owners whose facts were not
/// published (`StoredView`): an owner's references published before its body's would have been
/// (an item check's) go first.
pub fn finish_with(prog: &Program, tcx: &Tcx, own: &[bool], root: u32, late: impl FnOnce() -> bool, erroneous: &[usize], replayed: &[bool], bases: Option<&mut StdMap<u32, DeadBase>>, stored: &StdMap<u32, StoredView<'_>>) -> Vec<Deferred> {
    let keep = bases.is_some();
    let mut none = StdMap::new();
    let bases = bases.unwrap_or(&mut none);
    if !lint::enabled() { late(); bases.clear(); return Vec::new(); }
    let mut pt = PartTimes::new("lint_dead::finish");
    let refs = BODY_REFS.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
    let mut traits = crate::lint_imports::take_method_traits();
    // (a check of no crate: nothing to scan)
    if !own.iter().any(|&o| o) { late(); return Vec::new(); }
    let joined: HashMap<DefId, BodyInfo> = if stored.is_empty() { HashMap::default() } else {
        let view = Refs { prog, fresh: &refs, stored, joined: &HashMap::default() };
        refs.iter().filter_map(|(&id, f)| {
            let s = view.stored_of(id)?;
            let mut j = f.clone();
            j.refs.extend_from_slice(&s.refs);
            Some((id, j))
        }).collect()
    };
    pt.mark("take");
    bases.retain(|&k, b| own.get(k as usize).copied().unwrap_or(false) && b.holds(prog, k));
    pt.mark("holds");
    let kept: Vec<bool> = (0..prog.crates.len() as u32).map(|k| bases.contains_key(&k)).collect();
    let mut children: Vec<HashMap<DefId, Vec<DefId>>> = Vec::new();
    // (every checked crate kept: their items are the bases', no scan of the program's tables)
    let all_kept = (0..own.len()).all(|k| !own[k] || kept[k]);
    let mut crates = if all_kept { kept_items(prog, own, erroneous, bases, &mut children) } else { crate_items(prog, own, erroneous, Some(&mut children), &kept) };
    let split = (crate::preload::jobs() / crates.len().max(1)).max(1);
    for c in &mut crates {
        c.split = split;
        if let Some(b) = bases.get(&c.krate).filter(|_| !all_kept) { c.defs = b.defs.clone(); }
    }
    pt.mark("children");
    // the crates on the pool, the biggest first
    let traits: Vec<HashSet<DefId>> = crates.iter().map(|c| traits.remove(&c.krate).unwrap_or_default()).collect();
    let mut order: Vec<usize> = (0..crates.len()).collect();
    order.sort_unstable_by_key(|&i| (std::cmp::Reverse(crates[i].defs.len()), i));
    // Like rustc's layout_of, cached cycle stand-ins suppress repeat E0391 reports from
    // later items/lints; fresh per-item tables could report the same cycle again.
    let lay = crate::layout::Layouts::new();
    let copy_memo = crate::conc::MemoMap::default();
    let mut reaches = crate::lint::par_each(&order, |&i| (!kept[crates[i].krate as usize]).then(|| Reach::compute(prog, tcx, &crates[i])));
    pt.mark("Reach::compute");
    let late = late();
    let ordered: Vec<(usize, Option<&Reach>)> = order.iter().copied().zip(reaches.iter().map(Option::as_ref)).collect();
    // (each crate's import lint reading, kept: its task alone takes it)
    let written: Vec<Mutex<HashMap<u32, crate::lint_imports::FileWritten>>> = crates.iter()
        .map(|c| Mutex::new(bases.get_mut(&c.krate).map(|b| std::mem::take(&mut b.written)).unwrap_or_default())).collect();
    let (shared, children_ref, written_ref) = (&*bases, &children, &written);
    let parts = crate::lint::par_each(&ordered, |&(i, reach)| {
        let mut pt = PartTimes::new("lint_dead::finish");
        let c = &crates[i];
        let base = shared.get(&c.krate);
        let reach = reach.or(base.map(|b| &b.reach)).expect("a crate's reach: computed or kept");
        let children = base.map_or(&children_ref[i], |b| &b.children);
        let judge = if replayed.get(c.krate as usize).copied().unwrap_or(false) { Judge::Defer } else { Judge::Report };
        let mut wc = written_ref[i].lock().unwrap_or_else(|e| e.into_inner());
        let (candidates, run) = finish_crate(&CrateCx { prog, tcx, c, root, refs: Refs { prog, fresh: &refs, stored, joined: &joined }, children, lay: &lay, copy_memo: &copy_memo }, reach, &traits[i], late, judge, base, keep.then_some(&mut *wc), &mut pt);
        (pt, (judge == Judge::Defer && !candidates.is_empty()).then_some((i, candidates)), run)
    });
    let mut deferred = Vec::new();
    let mut written: Vec<Option<HashMap<u32, crate::lint_imports::FileWritten>>> = written.into_iter().map(|w| Some(w.into_inner().unwrap_or_else(|e| e.into_inner()))).collect();
    for ((p, d, run), (at, &i)) in parts.into_iter().zip(order.iter().enumerate()) {
        pt.add(p);
        if let Some((i, candidates)) = d { deferred.push(Deferred { krate: crates[i].krate, traits: traits[i].clone(), candidates }); }
        let k = crates[i].krate;
        let w = written[i].take().unwrap_or_default();
        match run {
            // (a kept base stands: without late lints, nothing else changed)
            Some(Run::Kept { edges, levels, late }) => if let Some(b) = bases.get_mut(&k) { b.edges.extend(edges); b.levels.extend(levels); b.late = late; b.written = w; },
            None => if let Some(b) = bases.get_mut(&k) { b.written = w; },
            Some(run) => if keep {
                let reach = reaches[at].take().expect("a new base's reach");
                if let Some(b) = DeadBase::build(prog, &crates[i], std::mem::take(&mut children[i]), reach, run, w) { bases.insert(k, b); }
            },
        }
    }
    pt.mark("crates (wall)");
    drop(refs);
    pt.mark("drop");
    let n = crates.len();
    drop((copy_memo, lay, crates, children));
    pt.mark("memos");
    pt.report(n);
    deferred.sort_unstable_by_key(|d| d.krate);
    deferred
}

/// A crate whose import reports `finish` held back: the method traits its bodies used, and the
/// candidates ("path:line:col: message") its replayed bodies' stored uses left.
pub struct Deferred {
    pub krate: u32,
    traits: HashSet<DefId>,
    pub candidates: Vec<String>,
}

/// The import reports of the crates `finish` deferred, their replayed bodies checked since:
/// `facts` (the bodies' facts) published, the candidates the check of those bodies cleared.
pub fn finish_imports(prog: &Program, tcx: &Tcx, deferred: Vec<Deferred>, erroneous: &[usize], facts: Vec<(DefId, crate::body_facts::BodyFacts)>) -> Vec<String> {
    // (`finish` took the method traits: the facts' are collected anew)
    crate::lint_imports::reset();
    crate::body_facts::publish(prog, facts);
    if deferred.is_empty() || !lint::enabled() { return Vec::new(); }
    let mut more = crate::lint_imports::take_method_traits();
    let mut own = vec![false; prog.crates.len()];
    for d in &deferred { own[d.krate as usize] = true; }
    let mut cleared = Vec::new();
    // (both in crate order)
    for (c, d) in crate_items(prog, &own, erroneous, None, &[]).iter().zip(deferred) {
        let mut traits = d.traits;
        traits.extend(more.remove(&c.krate).unwrap_or_default());
        let reach = Reach::compute(prog, tcx, c);
        let now = crate::lint_imports::written(prog, c).map_or_else(Vec::new, |w| crate::lint_imports::check(prog, tcx, c, &reach, &traits, Judge::Recheck, w));
        cleared.extend(d.candidates.into_iter().filter(|x| !now.contains(x)));
    }
    cleared
}

/// The items of each crate `own` names, in crate order, with its imports and the ones still open
/// (`erroneous` besides); `children`: each crate's definitions' (by its place in the list), filled
/// when given. The `kept` crates' definitions are not gathered (a `DeadBase` has them).
fn crate_items<'p>(prog: &'p Program, own: &[bool], erroneous: &[usize], mut children: Option<&mut Vec<HashMap<DefId, Vec<DefId>>>>, kept: &[bool]) -> Vec<CrateItems<'p>> {
    let n = prog.crates.len();
    let is_own = |k: u32| own.get(k as usize).copied().unwrap_or(false);
    let mut crates: Vec<CrateItems> = (0..n as u32).filter(|&k| is_own(k)).map(|k| {
        let mut own = vec![false; n];
        own[k as usize] = true;
        CrateItems { krate: k, own, defs: Vec::new(), mods: Vec::new(), imports: Vec::new(), unresolved: Vec::new(), split: 1 }
    }).collect();
    let mut slot = vec![usize::MAX; n];
    for (i, c) in crates.iter().enumerate() { slot[c.krate as usize] = i; }
    if let Some(ch) = children.as_deref_mut() { ch.clear(); ch.resize_with(crates.len(), HashMap::default); }
    let gather = |k: u32| is_own(k) && !kept.get(k as usize).copied().unwrap_or(false);
    if (0..n as u32).any(gather) {
        for i in 0..prog.defs.len() {
            let def = &prog.defs[i];
            // (a definition's parent is in its crate: only the checked crates' are asked)
            if !gather(def.krate) || !prog.is_live_def(DefId(i as u32)) { continue; }
            let at = slot[def.krate as usize];
            if let Some(ch) = children.as_deref_mut() {
                if def.parent != NO_DEF { ch[at].entry(def.parent).or_default().push(DefId(i as u32)); }
            }
            crates[at].defs.push(DefId(i as u32));
        }
    }
    for (m, md) in prog.mods.iter().enumerate() {
        if is_own(md.krate) && prog.is_live_mod(m as u32) { crates[slot[md.krate as usize]].mods.push(m as u32); }
    }
    let open: HashSet<usize> = prog.open_reportable_imports(0).into_iter().chain(erroneous.iter().copied()).collect();
    for (i, im) in prog.imports_iter().enumerate() {
        let k = prog.mods[im.module as usize].krate;
        if !is_own(k) { continue; }
        let c = &mut crates[slot[k as usize]];
        c.imports.push(im);
        if open.contains(&i) { c.unresolved.push(im); }
    }
    crates
}

/// `crate_items` of the crates `own` names, every one with a `DeadBase` in `bases`: their
/// definitions, modules and imports are the bases' (`holds`: none was added), the open ones
/// asked among each crate's own; `children` one (empty) map per crate.
fn kept_items<'p>(prog: &'p Program, own: &[bool], erroneous: &[usize], bases: &StdMap<u32, DeadBase>, children: &mut Vec<HashMap<DefId, Vec<DefId>>>) -> Vec<CrateItems<'p>> {
    let n = prog.crates.len();
    let mut crates = Vec::new();
    for k in (0..n as u32).filter(|&k| own.get(k as usize).copied().unwrap_or(false)) {
        let Some(b) = bases.get(&k) else { continue };
        let mut mine = vec![false; n];
        mine[k as usize] = true;
        let open: HashSet<usize> = prog.open_reportable_among(&b.imports).into_iter().chain(erroneous.iter().copied()).collect();
        let imports = b.imports.iter().map(|&i| &prog.imports[i]).collect();
        let unresolved = b.imports.iter().filter(|i| open.contains(i)).map(|&i| &prog.imports[i]).collect();
        crates.push(CrateItems { krate: k, own: mine, defs: b.defs.clone(), mods: b.mods.clone(), imports, unresolved, split: 1 });
    }
    children.clear();
    children.resize_with(crates.len(), HashMap::default);
    crates
}

/// One checked crate's lint context; `finish` owns its layout and Copy memos so crate workers
/// reuse answers as rustc's `layout_of` and `is_copy_raw` queries do.
struct CrateCx<'a> {
    prog: &'a Program,
    tcx: &'a Tcx,
    c: &'a CrateItems<'a>,
    root: u32,
    refs: Refs<'a>,
    children: &'a HashMap<DefId, Vec<DefId>>,
    /// `finish`'s `layout_of` memo, shared by the three ADT layout lints to reuse layouts.
    lay: &'a crate::layout::Layouts,
    /// `is_copy_raw` answers by crate, param env and erased type; non-body analysis mode is fixed.
    copy_memo: &'a crate::conc::MemoMap<(u32, crate::tcx::ParamEnvId, crate::types::TyId), bool>,
}

/// One checked crate's dead code and reachability lints (`late`), and its unused imports as
/// `judge` says: the candidates judged, and what the late lints made for its `DeadBase` (`base`:
/// the one they run from).
fn finish_crate<'w>(cx: &CrateCx<'w>, reach: &Reach, traits: &HashSet<DefId>, late: bool, judge: Judge, base: Option<&DeadBase>, kept: Option<&'w mut HashMap<u32, crate::lint_imports::FileWritten>>, pt: &mut PartTimes) -> (Vec<String>, Option<Run>) {
    let CrateCx { prog, tcx, c, .. } = *cx;
    // what the import lint reads of the text alone (the scopes and the names written in them) on
    // the pool beside the late lints (`kept`: its files' parts kept there); its judgement, which
    // reads the recorded import uses, after
    let keep = kept.is_some();
    let (written, run) = crate::pool::scope(|sc| {
        let written = sc.spawn(move || match kept {
            Some(w) => crate::lint_imports::written_cached(prog, c, w),
            None => crate::lint_imports::written(prog, c),
        });
        let run = if late { Some(late_lints(cx, reach, base, keep, pt)) } else { None };
        (written.join().unwrap_or_else(|p| std::panic::resume_unwind(p)), run)
    });
    let candidates = written.map_or_else(Vec::new, |w| crate::lint_imports::check(prog, tcx, c, reach, traits, judge, w));
    pt.mark("lint_imports::check");
    (candidates, run)
}

/// The dead code worklist's seeds of a crate, and the `allow_or_lang` of its items.
fn seeds(s: &Dead<'_>, cx: &CrateCx<'_>, reach: &Reach) -> (Seeds, HashMap<DefId, Option<bool>>) {
    let CrateCx { prog, c, root, .. } = *cx;
    let mut worklist: Vec<Work> = Vec::new();
    let mut deferred: Vec<Work> = Vec::new();
    let mut unsolved: Vec<DefId> = Vec::new();
    let mut allows: HashMap<DefId, Option<bool>> = HashMap::default();
    // rustc_passes dead.rs create_and_seed_worklist: a binary's `main` is live. Cargo checks each
    // target as a crate of its own, so every binary of the check seeds its entry: a package's
    // `src/bin/*.rs` and `[[bin]]` targets beside the one the check is rooted at. A binary built
    // with `--test` too: libtest's harness marks its own `main` #[allow(dead_code)]
    // (rustc_builtin_macros test_harness.rs EntryPointCleaner), and dead.rs seeds what it allows.
    let main = prog.syms.intern_late("main");
    let ci = &prog.crates[c.krate as usize];
    let executable = if c.krate == root { is_executable(prog, root) } else { ci.is_bin && is_executable(prog, c.krate) };
    if executable {
        if let Some(m) = prog.lookup_in_container(prog.mods[ci.root_mod as usize].def, main, false) {
            if prog.def(m).kind == DefKind::Fn { worklist.push(Work { id: m, propagated: false, own: false }); }
        }
    }
    // dead.rs: a `global_asm!` is live (DefKind::GlobalAsm seeds the worklist), and so is what
    // its operands name: a `sym` operand's fn or static, a `const` operand's constants
    for &(file, iid, module) in &prog.global_asms {
        if prog.mods[module as usize].krate != c.krate || !prog.is_current_version(file) || !prog.is_live_mod(module) { continue; }
        let ast = &prog.files[file as usize].ast;
        let ItemKind::Mac(m) = &ast.item(iid).kind else { continue };
        let m = ast.row(*m);
        if m.args == NO_MAC_ARGS { continue; }
        let Some(spec) = ast.mac_arg(m.args).asm.get() else { continue };
        let mut w = TypeWalker { prog, file, ast, module, params: HashSet::default(), self_def: None, out: Vec::new() };
        for op in ast.list(spec.ops) {
            if let Some(x) = op.input.get() { w.const_expr(x); }
        }
        for r in w.out {
            if let Ref::Use(d) = r { worklist.push(Work { id: d, propagated: false, own: false }); }
        }
    }
    for &d in reach.defs.iter() {
        if s.local(d) { deferred.push(Work { id: d, propagated: false, own: false }); }
    }
    let all: Vec<DefId> = c.defs.iter().copied().filter(|&d| item_kind(prog.def(d).kind)).collect();
    let mut allow_of = |d: DefId| *allows.entry(d).or_insert_with(|| s.allow_or_lang(d));
    for &d in &all {
        let def = prog.def(d);
        if def.kind == DefKind::Mod && def.parent == NO_DEF { continue; }
        let allow = allow_of(d);
        if let Some(a) = allow {
            let w = Work { id: d, propagated: a, own: a };
            if a { deferred.push(w) } else { worklist.push(w) }
        }
        match def.kind {
            DefKind::Enum => {
                if let Some(a) = allow {
                    for &v in &prog.variants[def.sub as usize] {
                        let w = Work { id: v, propagated: a, own: a };
                        if a { deferred.push(w) } else { worklist.push(w) }
                    }
                }
            }
            DefKind::AssocFn | DefKind::AssocConst | DefKind::AssocTy => {
                if allow.is_none() && def.parent != NO_DEF && prog.def(def.parent).kind == DefKind::Impl && s.tcx.impl_trait(s.prog, def.parent).is_some() {
                    if let Some(t) = s.trait_item_of(d).filter(|&t| s.local(t)) {
                        if let Some(a) = allow_of(t) {
                            let w = Work { id: d, propagated: a, own: a };
                            if a { deferred.push(w) } else { worklist.push(w) }
                        }
                    }
                    unsolved.push(d);
                }
            }
            DefKind::Impl => {
                if allow.is_none() && s.tcx.impl_trait(s.prog, d).is_some() {
                    if let Some(t) = s.tcx.impl_trait(s.prog, d) {
                        if s.local(t) {
                            if let Some(a) = allow_of(t) {
                                let w = Work { id: d, propagated: a, own: a };
                                if a { deferred.push(w) } else { worklist.push(w) }
                            }
                        }
                    }
                    unsolved.push(d);
                }
            }
            DefKind::Const => {
                if prog.name(d) == "_" { worklist.push(Work { id: d, propagated: false, own: false }); }
            }
            _ => {}
        }
    }
    (Seeds { executable, worklist, deferred, unsolved, all }, allows)
}

/// misc_checking_3 of one checked crate: dead code, then the late lints of its items; from
/// `base` when given. The ADT lints share `finish`'s memos through `cx`, reusing rustc's
/// `layout_of`/`is_copy_raw` answers.
fn late_lints(cx: &CrateCx<'_>, reach: &Reach, base: Option<&DeadBase>, keep: bool, pt: &mut PartTimes) -> Run {
    let CrateCx { prog, tcx, c, refs, children, .. } = *cx;
    let own = &c.own[..];
    let (no_edges, no_allow, no_levels) = (HashMap::default(), HashMap::default(), Levels::default());
    let mut s = Dead { prog, tcx, own, refs, live: HashSet::default(), live_log: Vec::new(), live_fields: HashSet::default(), worklist: Vec::new(), scanned: HashSet::default(), propagated: false, ignored_derived: HashMap::default(), children,
        base_edges: base.map_or(&no_edges, |b| &b.edges), fresh_edges: HashMap::default(), levels: base.map_or(&no_levels, |b| &b.levels), new_levels: Default::default(), allow_memo: base.map_or(&no_allow, |b| &b.allow) };
    let (seeds, allow) = match base {
        Some(b) => (b.seeds.clone(), HashMap::default()),
        None => seeds(&s, cx, reach),
    };
    pt.mark("seeds");
    let mut unsolved = seeds.unsolved.clone();
    s.worklist.extend_from_slice(&seeds.worklist);
    s.mark_with_unsolved(&mut unsolved);
    pt.mark("mark 1");
    let pre_live = if seeds.executable { s.live.clone() } else { HashSet::default() };
    s.worklist.extend_from_slice(&seeds.deferred);
    s.mark_with_unsolved(&mut unsolved);
    pt.mark("mark 2");
    // report
    let rep = Reporter { s: &s, reach };
    if seeds.executable { rep.run(&DEAD_CODE_PUB_IN_BINARY, &pre_live, true, &seeds.all); }
    rep.run(&DEAD_CODE, &s.live, false, &seeds.all);
    pt.mark("report");
    let late = if keep { late_interface_lints(cx, reach, base) } else {
        let CrateCx { lay, copy_memo, .. } = *cx;
        crate::lint_late::missing_copy_implementations(prog, tcx, &c.defs, reach, lay, copy_memo);
        crate::lint_late::variant_size_differences(prog, tcx, &c.defs, lay);
        crate::lint_late::async_fn_in_trait(prog, &c.defs, reach);
        unnameable_types(prog, own, reach, None);
        HashMap::default()
    };
    pt.mark("interface late lints");
    let edges = std::mem::take(&mut s.fresh_edges);
    let levels = s.new_levels.take();
    match base {
        Some(_) => Run::Kept { edges, levels, late },
        None => Run::Built { seeds, allow, edges, levels, late },
    }
}

/// The interface's late lints of a crate (missing_copy_implementations, variant_size_differences,
/// async_fn_in_trait, unnameable_types), reported, and kept by the file each report is in. From
/// `base`: only the files it keeps none of (the versions a body edit made) or whose kept met
/// expectations are keyed in a replaced file version run, unless one of their reports is in
/// another file.
fn late_interface_lints(cx: &CrateCx<'_>, reach: &Reach, base: Option<&DeadBase>) -> HashMap<u32, LateFile> {
    let CrateCx { prog, tcx, c, lay, copy_memo, .. } = *cx;
    let run = |defs: &[DefId], files: Option<&StdSet<u32>>| lint::capture_scoped(|| {
        crate::lint_late::missing_copy_implementations(prog, tcx, defs, reach, lay, copy_memo);
        crate::lint_late::variant_size_differences(prog, tcx, defs, lay);
        crate::lint_late::async_fn_in_trait(prog, defs, reach);
        unnameable_types(prog, &c.own, reach, files);
    });
    let current: StdSet<u32> = c.defs.iter().filter(|&&d| prog.is_live_def(d)).map(|&d| prog.def(d).file).collect();
    let keep = |by: &mut HashMap<u32, LateFile>, files: &StdSet<u32>, reported: Vec<lint::Reported>, fulfilled: Vec<(lint::AttrKey, u32)>| {
        for &f in files { by.entry(f).or_default(); }
        for r in reported { by.entry(r.at.0).or_default().0.push(r); }
        for (k, f) in fulfilled { by.entry(f).or_default().1.push(k); }
    };
    let mut by: HashMap<u32, LateFile> = HashMap::default();
    let mut done = false;
    if let Some(b) = base {
        // (a kept file whose met expectation is keyed in a file version an edit replaced, an
        // out-of-line module's `#[expect]` in its parent: it runs again, its key made anew)
        let files: StdSet<u32> = current.iter().copied().filter(|f| {
            b.late.get(f).is_none_or(|(_, ks)| ks.iter().any(|k| !prog.is_current_version(k.0)))
        }).collect();
        let defs: Vec<DefId> = c.defs.iter().copied().filter(|&d| prog.is_live_def(d) && files.contains(&prog.def(d).file)).collect();
        let ((), reported, fulfilled) = run(&defs, Some(&files));
        if reported.iter().all(|r| files.contains(&r.at.0)) && fulfilled.iter().all(|(_, f)| files.contains(f)) {
            for (&f, l) in &b.late { if current.contains(&f) { by.insert(f, l.clone()); } }
            keep(&mut by, &files, reported, fulfilled);
            done = true;
        }
    }
    if !done {
        let ((), reported, fulfilled) = run(&c.defs, None);
        keep(&mut by, &current, reported, fulfilled);
    }
    let mut files: Vec<u32> = by.keys().copied().collect();
    files.sort_unstable();
    for f in files { let (r, k) = &by[&f]; lint::replay_reported_and_fulfilled(r, k); }
    by
}

fn is_executable(prog: &Program, root: u32) -> bool {
    let rm = prog.crates[root as usize].root_mod;
    let main = prog.syms.intern_late("main");
    let has_main = prog.lookup_in_container(prog.mods[rm as usize].def, main, false).is_some_and(|m| prog.def(m).kind == DefKind::Fn);
    let ast = &prog.files[prog.mods[rm as usize].file as usize].ast;
    let lib = ast.root_attrs.iter().any(|a| {
        lint::attr_path(prog, prog.mods[rm as usize].file, a) == b"crate_type" && lint::attr_text(prog, prog.mods[rm as usize].file, a).contains("\"lib\"")
    });
    has_main && !lib
}

// ================================================================ reporting

struct Reporter<'a, 'b> {
    s: &'b Dead<'a>,
    reach: &'b Reach,
}

struct DeadItem {
    pos: u32,
    name: String,
    level: Level,
    /// the definition whose attributes (plus `inner`) decide the lint level
    scope: DefId,
    inner: Vec<Attr>,
    descr: &'static str,
}

impl<'a, 'b> Reporter<'a, 'b> {
    fn def_descr(&self, d: DefId) -> &'static str {
        let prog = self.s.prog;
        let def = prog.def(d);
        match def.kind {
            DefKind::Fn | DefKind::ForeignFn => "function",
            DefKind::AssocFn => {
                let ast = &prog.files[def.file as usize].ast;
                match ast.item(def.item).kind {
                    ItemKind::Fn(sig, _, _) if ast.fn_sig(sig).self_param.is_some() => "method",
                    _ => "associated function",
                }
            }
            DefKind::Struct => "struct",
            DefKind::Union => "union",
            DefKind::Enum => "enum",
            DefKind::Variant => "variant",
            DefKind::Const => "constant",
            DefKind::AssocConst => "associated constant",
            DefKind::Static | DefKind::ForeignStatic => "static",
            DefKind::TypeAlias => "type alias",
            DefKind::AssocTy => "associated type",
            DefKind::ForeignTy => "foreign type",
            DefKind::Trait => "trait",
            _ => "item",
        }
    }

    fn emit(&self, lint: &Lint, items: &[&DeadItem], participle: &str, parent: Option<DefId>, tuple_fields: bool) {
        let Some(first) = items.first() else { return };
        let prog = self.s.prog;
        let names: Vec<String> = items.iter().map(|i| format!("`{}`", i.name)).collect();
        let mut descr = first.descr;
        if items.iter().any(|i| i.descr != descr) { descr = "associated item"; }
        let n = items.len();
        let list = match n {
            1 => names[0].clone(),
            2 => format!("{} and {}", names[0], names[1]),
            _ => format!("{}, and {}", names[..n - 1].join(", "), names[n - 1]),
        };
        let multiple = n > 6;
        let msg = if multiple {
            format!("multiple {}s are never {}", descr, participle)
        } else if n == 1 {
            format!("{} {} is never {}", descr, list, participle)
        } else {
            format!("{}s {} are never {}", descr, list, participle)
        };
        let _ = (parent, tuple_fields);
        let def = prog.def(first.scope);
        if lint::external(prog, def.file, first.pos) || lint::generated(prog, first.scope) { return; }
        lint::emit_in(prog, first.scope, &first.inner, lint, def.file, first.pos, &msg);
    }

    fn warn_multiple(&self, lint: &Lint, items: Vec<DeadItem>, participle: &str, parent: DefId, tuple_fields: bool) {
        let mut items: Vec<DeadItem> = items.into_iter().filter(|i| !i.name.starts_with('_')).collect();
        if items.is_empty() { return; }
        items.sort_by_key(|i| i.level);
        let mut k = 0;
        while k < items.len() {
            let mut e = k + 1;
            while e < items.len() && items[e].level == items[k].level { e += 1; }
            let group: Vec<&DeadItem> = items[k..e].iter().collect();
            self.emit(lint, &group, participle, Some(parent), tuple_fields);
            k = e;
        }
    }

    fn item(&self, lint: &Lint, d: DefId, name: String, inner: Vec<Attr>, scope: DefId, pos: u32) -> DeadItem {
        let level = lint::level_with(self.s.prog, scope, &inner, lint);
        DeadItem { pos, name, level, scope, inner, descr: self.def_descr(d) }
    }

    fn is_live_code(&self, live: &HashSet<DefId>, d: DefId) -> bool {
        let name = self.s.prog.name(d);
        if name.is_empty() { return true; }
        live.contains(&d) || name.starts_with('_')
    }

    fn is_zst(&self, t: crate::types::TyId, depth: u32) -> bool {
        if depth > 8 { return false; }
        let tcx = self.s.tcx;
        match *tcx.tys.kind(t) {
            TyKind::Tuple(l) => tcx.tys.list(l).iter().all(|&x| self.is_zst(x, depth + 1)),
            TyKind::Array(x, _) => self.is_zst(x, depth + 1),
            TyKind::Adt(d, args, _) => {
                if lint::is_diagnostic_item(self.s.prog, d, "PhantomData") { return true; }
                let Some(a) = tcx.adts.get(&d) else { return false };
                if a.is_enum || a.is_union || a.variants.len() != 1 { return false; }
                let args: Vec<_> = tcx.tys.list(args).to_vec();
                a.variants[0].fields.iter().all(|f| self.is_zst(tcx.tys.subst(f.ty, &args), depth + 1))
            }
            TyKind::FnDef(..) => true,
            // the layout of a generic type cannot be computed: rustc takes it for zero-sized
            TyKind::Param(_) | TyKind::Alias(..) | TyKind::Error | TyKind::Infer(_) => true,
            _ => false,
        }
    }

    fn should_warn_field(&self, adt: DefId, vi: u32, i: u32, live_fields: &HashSet<FieldKey>) -> bool {
        if live_fields.contains(&(adt, vi, i)) { return false; }
        let Some(a) = self.s.tcx.adts.get(&adt) else { return false };
        let f = &a.variants[vi as usize].fields[i as usize];
        // PhantomData fields; positional zero-sized fields
        if let TyKind::Adt(d, ..) = *self.s.tcx.tys.kind(f.ty) { if lint::is_diagnostic_item(self.s.prog, d, "PhantomData") { return false; } }
        let positional = a.variants[vi as usize].shape == 1;
        if positional && self.is_zst(f.ty, 0) { return false; }
        true
    }

    fn run(&self, lint: &Lint, live: &HashSet<DefId>, pub_in_binary: bool, all: &[DefId]) {
        let prog = self.s.prog;
        let tcx = self.s.tcx;
        // live fields are those found in the final solution (the pre-deferred one only for items)
        let live_fields = &self.s.live_fields;
        let candidates = |d: DefId| -> bool {
            if !pub_in_binary { return true; }
            self.reach.defs.contains(&d) && !live.contains(&d)
        };
        for &d in all {
            let def = prog.def(d);
            let ast = &prog.files[def.file as usize].ast;
            // free items only: not assoc items, not modules
            match def.kind {
                DefKind::Mod | DefKind::AssocFn | DefKind::AssocConst | DefKind::AssocTy => continue,
                _ => {}
            }
            // the items of an inherent impl and of a live trait
            if (def.kind == DefKind::Impl && self.s.tcx.impl_trait(self.s.prog, d).is_none()) || (def.kind == DefKind::Trait && live.contains(&d)) {
                let mut dead = Vec::new();
                for &c in self.s.children.get(&d).map(|v| v.as_slice()).unwrap_or(&[]) {
                    let cd = prog.def(c);
                    if !matches!(cd.kind, DefKind::AssocFn | DefKind::AssocConst | DefKind::AssocTy) { continue; }
                    if self.is_live_code(live, c) || !candidates(c) { continue; }
                    let a = &prog.files[cd.file as usize].ast;
                    let it = a.item(cd.item);
                    dead.push(self.item(lint, c, prog.name(c).to_string(), a.list(it.attrs).to_vec(), c, it.name.lo));
                }
                if !dead.is_empty() {
                    // the impl's items are linted at their own level; the attributes are in the def chain
                    self.warn_multiple(lint, dead, "used", d, false);
                }
            }
            if def.kind == DefKind::Impl { continue; }
            if !live.contains(&d) {
                if !candidates(d) { continue; }
                // closures and anonymous constants are live with the item around them
                let mut parent = def.parent;
                while parent != NO_DEF && matches!(prog.def(parent).kind, DefKind::Closure | DefKind::AnonConst) { parent = prog.def(parent).parent; }
                if parent != NO_DEF && prog.def(parent).kind != DefKind::Mod && !live.contains(&parent) { continue; }
                if parent != NO_DEF && prog.def(parent).kind == DefKind::Mod && prog.block_owner.get(&prog.def(parent).sub).is_some() {
                    // an item inside a body: its owner decides
                    if let Some(&owner) = prog.block_owner.get(&prog.def(parent).sub) { if !live.contains(&owner) { continue; } }
                }
                if self.is_live_code(live, d) { continue; }
                let participle = match def.kind {
                    DefKind::Struct => "constructed",
                    DefKind::Fn | DefKind::Static | DefKind::Const | DefKind::TypeAlias | DefKind::Enum | DefKind::Union | DefKind::ForeignTy | DefKind::Trait | DefKind::ForeignFn | DefKind::ForeignStatic => "used",
                    _ => continue,
                };
                let it = ast.item(def.item);
                let item = self.item(lint, d, prog.name(d).to_string(), Vec::new(), d, it.name.lo);
                self.emit(lint, &[&item], participle, None, false);
                continue;
            }
            if pub_in_binary { continue; }
            if let DefKind::Struct | DefKind::Union | DefKind::Enum = def.kind {
                let Some(adt) = tcx.adts.get(&d) else { continue };
                let mut dead_variants = Vec::new();
                for (vi, var) in adt.variants.iter().enumerate() {
                    let vdef = var.def;
                    let (vattrs, vname_pos): (Vec<Attr>, u32) = if def.kind == DefKind::Enum {
                        match ast.item(def.item).kind {
                            ItemKind::Enum(r) => { let v = ast.list(ast.row(r).variants)[vi]; (ast.list(v.attrs).to_vec(), v.name.lo) }
                            _ => (Vec::new(), 0),
                        }
                    } else { (Vec::new(), 0) };
                    if def.kind == DefKind::Enum && !live.contains(&vdef) {
                        dead_variants.push(self.item(lint, vdef, prog.name(vdef).to_string(), vattrs.clone(), d, vname_pos));
                        continue;
                    }
                    let positional = var.shape == 1;
                    let mut dead_fields = Vec::new();
                    for (fi, f) in var.fields.iter().enumerate() {
                        if !self.should_warn_field(d, vi as u32, fi as u32, live_fields) { continue; }
                        // a field of a reachable type that is `pub` is live
                        if self.reach.fields.contains(&(d, vi as u32, fi as u32)) { continue; }
                        let (fattrs, fpos) = field_ast(prog, d, vi, fi);
                        let mut inner = vattrs.clone();
                        inner.extend(fattrs);
                        let fname = if var.shape == 1 { fi.to_string() } else { prog.syms.str(f.name).to_string() };
                        dead_fields.push(DeadItem { pos: fpos, name: fname, level: lint::level_with(prog, d, &inner, lint), scope: d, inner, descr: "field" });
                    }
                    self.warn_multiple(lint, dead_fields, "read", d, positional);
                }
                self.warn_multiple(lint, dead_variants, "constructed", d, false);
            }
        }
    }


}

fn field_ast(prog: &Program, adt: DefId, vi: usize, fi: usize) -> (Vec<Attr>, u32) {
    let def = prog.def(adt);
    let ast = &prog.files[def.file as usize].ast;
    let list = match ast.item(def.item).kind {
        ItemKind::Struct(r) => match ast.row(r).data { VariantData::Struct(l) | VariantData::Tuple(l) => Some(l), _ => None },
        ItemKind::Union(r) => Some(ast.row(r).fields),
        ItemKind::Enum(r) => match ast.list(ast.row(r).variants)[vi].data { VariantData::Struct(l) | VariantData::Tuple(l) => Some(l), _ => None },
        _ => None,
    };
    match list {
        Some(l) => {
            let f = ast.list(l)[fi];
            (ast.list(f.attrs).to_vec(), f.name.get().map_or(f.ty_span.0, |n| n.lo))
        }
        None => (Vec::new(), ast.item(def.item).name.lo),
    }
}

pub const UNNAMEABLE_TYPES: Lint = lint::lint("unnameable_types");

/// rustc_privacy `check_unnameable`: a type reachable through the interface of a public item but
/// not nameable by any public path.
fn unnameable_types(prog: &Program, own: &[bool], reach: &Reach, files: Option<&StdSet<u32>>) {
    for &d in reach.defs.iter() {
        let def = prog.def(d);
        if !lint::in_files(files, def.file) { continue; }
        if reach.named.contains(&d) || !own.get(def.krate as usize).copied().unwrap_or(false) || lint::generated(prog, d) { continue; }
        let kind = match def.kind {
            DefKind::Struct => "struct", DefKind::Enum => "enum", DefKind::Union => "union", DefKind::Trait => "trait", DefKind::TypeAlias => "type alias",
            _ => continue,
        };
        let pf = &prog.files[def.file as usize];
        let item = pf.ast.item(def.item);
        if lint::external(prog, def.file, item.lo) { continue; }
        let name = pf.text(item.name);
        lint::emit(prog, d, &UNNAMEABLE_TYPES, def.file, item.lo, &format!("{} `{}` is reachable but cannot be named", kind, name));
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&BODY_REFS, Mutex::new(None));
}
