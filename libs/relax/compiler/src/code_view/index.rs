use crate::ast::{self, ItemKind, VariantData};
use crate::borrowck::body::{self, CheckedBody};
use crate::def_collector::NodeId;
use crate::jit::Unit;
use crate::mir::{self, build::{self, thir}, visit::{PlaceContext, Visitor}, TerminatorKind as Term};
use crate::parser::ParsedFile;
use crate::program::{DefId, DefKind, Program, NO_DEF};
use crate::tcx::{EvalCx, EvalState, RecursionLimit, Tcx, TypingEnv, TypingMode};
use crate::types::{TyId, TyKind};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind { Read, Write, Call, Type, Impl, Construct, Match }

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Read => "read", Self::Write => "write", Self::Call => "call",
            Self::Type => "type", Self::Impl => "impl", Self::Construct => "construct", Self::Match => "match",
        }
    }
}

/// In outgoing edges 'other' is the target, in incoming edges it is the owner.
/// Sites are relative to the item so edits above it cannot stale a reference.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Edge {
    pub other: DefId,
    pub at: u32,
    pub kind: Kind,
    pub detail: &'static str,
}

#[derive(Default)]
pub(super) struct Facts {
    pub edges: BTreeSet<Edge>,
    pub notes: BTreeSet<(u32, &'static str, String)>,
}

impl Facts {
    fn edge(&mut self, other: DefId, kind: Kind, at: u32, detail: &'static str) {
        self.edges.insert(Edge { other, kind, at, detail });
    }
    fn note(&mut self, at: u32, kind: &'static str, text: impl Into<String>) {
        self.notes.insert((at, kind, text.into()));
    }
}

pub(super) struct Item {
    pub key: u128,
    pub path: String,
    pub sig: String,
    pub badges: Vec<String>,
    pub doc: String,
    pub invariants: Vec<(String, String)>,
    pub test: bool,
    pub children: Vec<DefId>,
    pub facts: Facts,
}

#[derive(Default)]
pub struct CodeViewIndex {
    pub(super) items: HashMap<DefId, Item>,
    pub(super) names: HashMap<String, Vec<DefId>>,
    pub(super) incoming: HashMap<DefId, BTreeSet<Edge>>,
    pub(super) roots: Vec<DefId>,
    pub(super) splash: HashMap<DefId, Vec<String>>,
    pub(super) external: HashMap<DefId, String>,
    fields: HashMap<(DefId, u32, u32), DefId>,
    pub(super) file_modules: HashMap<u32, DefId>,
}

fn text(pf: &ParsedFile, lo: u32, hi: u32) -> &str {
    pf.src.get(lo as usize..hi as usize).and_then(|b| std::str::from_utf8(b).ok()).unwrap_or("")
}

fn attrs(pf: &ParsedFile, list: &[ast::Attr]) -> Vec<String> {
    list.iter().map(|a| (a.toks.lo..a.toks.hi).map(|i| pf.tok_text(i)).collect()).collect()
}

fn preceding(pf: &ParsedFile, at: u32, tag: &str) -> Vec<String> {
    let Some(prefix) = pf.src.get(..at as usize) else { return Vec::new() };
    let mut docs = Vec::new();
    for line in prefix.rsplit(|c| *c == b'\n') {
        let line = String::from_utf8_lossy(line);
        let line = line.trim();
        if line.is_empty() || line.starts_with("#[") { continue; }
        let Some(rest) = line.strip_prefix(tag) else { break };
        docs.push(rest.trim().into());
    }
    docs.reverse();
    docs
}

fn inner_docs(pf: &ParsedFile, start: u32, end: u32) -> Vec<String> {
    text(pf, start, end).lines().map(str::trim)
        .take_while(|s| s.is_empty() || s.starts_with("//") || s.starts_with("#!["))
        .filter_map(|s| s.strip_prefix("//!").map(|s| s.trim().to_owned())).collect()
}

fn field_list(p: &Program, d: DefId, v: u32) -> Option<ast::List<ast::FieldDef>> {
    let def = p.def(d);
    let a = &p.files[def.file as usize].ast;
    let data = match a.item(def.item).kind {
        ItemKind::Struct(r) => a.row(r).data,
        ItemKind::Enum(r) => a.list(a.row(r).variants).get(v as usize)?.data,
        ItemKind::Union(r) => return Some(a.row(r).fields),
        _ => return None,
    };
    match data { VariantData::Tuple(fs) | VariantData::Struct(fs) => Some(fs), _ => None }
}

fn field(p: &Program, d: DefId) -> Option<&ast::FieldDef> {
    let parent = p.def(d).parent;
    let pd = p.def(parent);
    let (a, v) = if pd.kind == DefKind::Variant { (pd.parent, pd.sub) } else { (parent, 0) };
    let list = field_list(p, a, v)?;
    let (file, NodeId::Field(i)) = p.def_node(d)? else { return None };
    p.files[file as usize].ast.list(list).get(i.checked_sub(list.lo)? as usize)
}

/// The current version owns the bytes. A new file version can move even an
/// unchanged item, so no file number or absolute byte range lives in the index.
pub(super) fn span(p: &Program, d: DefId) -> (u32, u32, u32) {
    let def = p.def(d);
    let pf = &p.files[def.file as usize];
    if def.parent == NO_DEF { return (def.file, 0, pf.src_len); }
    let it = pf.ast.item(def.item);
    if def.kind == DefKind::Field {
        if let Some(f) = field(p, d) {
            return (def.file, f.name.get().map_or(f.ty_span.0, |n| n.lo), f.ty_span.1);
        }
    }
    if def.kind == DefKind::Variant {
        if let ItemKind::Enum(r) = it.kind {
            let vs = pf.ast.list(pf.ast.row(r).variants);
            if let Some(v) = vs.get(def.sub as usize) {
                let end = vs.get(def.sub as usize + 1).map_or(it.hi.saturating_sub(1), |next| {
                    pf.ast.list(next.attrs).first().filter(|a| a.toks.lo >= 2)
                        .map_or(next.name.lo, |a| pf.tok(a.toks.lo - 2).lo)
                });
                let mut hi = v.name.hi;
                let mut tokens = Vec::new();
                let _ = crate::lexer::lex(text(pf, v.name.lo, end).as_bytes(), pf.edition, &mut tokens);
                for t in tokens {
                    if !matches!(t.kind, crate::lexer::T::Eof | crate::lexer::T::DocComment | crate::lexer::T::Comma) {
                        hi = v.name.lo + t.hi;
                    }
                }
                return (def.file, v.name.lo, hi);
            }
        }
    }
    (def.file, it.lo, it.hi)
}

pub(super) fn source(p: &Program, d: DefId) -> &str {
    let (file, mut lo, hi) = span(p, d);
    let pf = &p.files[file as usize];
    let def = p.def(d);
    if matches!(def.kind, DefKind::Field | DefKind::Variant) && def.parent != NO_DEF {
        let it = pf.ast.item(def.item);
        let attrs = match def.kind {
            DefKind::Field => field(p, d).map(|f| {
                if !matches!(f.vis.kind(), ast::VisKind::Private) {
                    let mut tokens = Vec::new();
                    let _ = crate::lexer::lex(text(pf, it.lo, lo).as_bytes(), pf.edition, &mut tokens);
                    if let Some(t) = tokens.iter().rev().find(|t| t.kind == crate::lexer::T::KwPub) { lo = it.lo + t.lo; }
                }
                f.attrs
            }),
            DefKind::Variant => match it.kind {
                ItemKind::Enum(r) => pf.ast.list(pf.ast.row(r).variants).get(def.sub as usize).map(|v| v.attrs),
                _ => None,
            },
            _ => None,
        };
        if let Some(attr) = attrs.and_then(|a| pf.ast.list(a).first()).filter(|a| !a.inner && a.toks.lo >= 2) {
            let pound = pf.tok(attr.toks.lo - 2);
            if pound.kind == crate::lexer::T::Pound && pound.lo < lo { lo = pound.lo; }
        }
    } else if def.parent != NO_DEF {
        // Effect and hint attributes are rewritten in the tree, so an item's
        // outer attributes are found in the authored tokens.
        lo = super::edit::outer_start(pf, lo, false);
    }
    text(pf, lo, hi)
}

fn item_path(p: &Program, tcx: &Tcx, d: DefId) -> String {
    let parent = p.def(d).parent;
    if parent != NO_DEF && p.def(parent).kind == DefKind::Impl {
        if let Some(ty) = tcx.impl_self(p, parent) {
            if !matches!(tcx.tys.kind(ty), TyKind::Adt(..)) {
                let ty = crate::typeck::ty_to_string(false, p, tcx, ty);
                let name = p.name(d);
                return match tcx.impl_trait(p, parent) {
                    Some(tr) => format!("<{ty} as {}>::{name}", p.def_path(tr)),
                    None => format!("<{ty}>::{name}"),
                };
            }
        }
    }
    crate::typeck::item_path(p, tcx, d)
}

fn declaration(p: &Program, tcx: &Tcx, d: DefId) -> Item {
    let def = p.def(d);
    let (file, lo, hi) = span(p, d);
    let pf = &p.files[file as usize];
    let a = &pf.ast;
    let mut path = item_path(p, tcx, d);
    let mut attributes = Vec::new();
    let mut docs = preceding(pf, lo, "///");
    let mut test = false;
    let mut facts = Facts::default();
    let sig = if def.parent == NO_DEF {
        attributes = attrs(pf, &a.root_attrs);
        docs = inner_docs(pf, 0, pf.src_len);
        format!("crate {path}")
    } else if def.kind == DefKind::Field {
        let mut visibility = "";
        if let Some(f) = field(p, d) {
            attributes = attrs(pf, a.list(f.attrs));
            visibility = match f.vis.kind() {
                ast::VisKind::Private => "", ast::VisKind::Pub => "pub ", ast::VisKind::Crate => "pub(crate) ",
                ast::VisKind::Super => "pub(super) ", ast::VisKind::SelfMod => "pub(self) ", ast::VisKind::In(_) => "pub(in ...) ",
            };
        }
        format!("{visibility}{}", text(pf, lo, hi))
    } else if def.kind == DefKind::Variant {
        p.name(d).to_owned()
    } else {
        let it = a.item(def.item);
        attributes = attrs(pf, a.list(it.attrs));
        test = crate::cfg::is_test(p.src(file), a.list(it.attrs));
        let full = text(pf, lo, hi);
        let head = match it.kind {
            ItemKind::Fn(s, b, _) => {
                let sig = a.fn_sig(s);
                if sig.unsafe_ { facts.note(0, "unsafe fn", safety(pf, lo)); }
                let end = b.get().map(|b| a.block(b).lo).or_else(||
                    sig.lazy_body.get().filter(|r| r.lo > 0).map(|r| pf.tok(r.lo - 1).lo));
                text(pf, lo, end.unwrap_or(hi))
            }
            ItemKind::Mod(_) => {
                let m = &p.mods[def.sub as usize];
                if m.file != file {
                    let child = &p.files[m.file as usize];
                    docs.extend(inner_docs(child, 0, child.src_len));
                    attributes.extend(attrs(child, &child.ast.root_attrs));
                } else if let Some(i) = full.find('{') {
                    docs.extend(inner_docs(pf, lo + i as u32 + 1, hi));
                }
                full.split(['{', ';']).next().unwrap_or(full)
            }
            ItemKind::Const(..) | ItemKind::Static(..) => full.split('=').next().unwrap_or(full),
            _ => full.split('{').next().unwrap_or(full),
        };
        head.trim_end_matches(';').split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let mut hash = crate::sip::Sip128::new();
    crate::stable::def_ident(p, d, &mut hash);
    let key = hash.finish128();
    if def.kind == DefKind::Impl {
        path = format!("{}::{}#{:08x}", p.def_path(def.parent), sig, key as u32);
    }
    let mut badges = Vec::new();
    for attr in attributes {
        if let Some(effect) = attr.strip_prefix("__relax_effect(").and_then(|s| s.strip_suffix(')')) {
            badges.push(effect.strip_suffix("()").unwrap_or(effect).to_owned());
        } else if let Some(value) = attr.strip_prefix("doc=") {
            if let Ok(crate::json::Json::Str(s)) = crate::json::parse(value.as_bytes()) {
                docs.extend(s.lines().map(String::from));
            }
        } else if attr == "no_std" || attr == "forbid(unsafe_code)" || attr.starts_with("repr(")
            || attr == "test" || attr == "deref" || attr == "live" || attr == "rust" || attr == "uniform"
            || attr == "instance" || attr.starts_with("derive(") && attr.contains("Script") {
            badges.push(attr);
        }
    }
    let invariants = docs.iter().filter_map(|s| {
        let (id, note) = s.strip_prefix("@invariant(")?.split_once("):")?;
        Some((id.trim().into(), note.trim().into()))
    }).collect();
    let doc = docs.into_iter().find(|s| !s.is_empty() && !s.starts_with("@invariant(")).unwrap_or_default();
    Item { path, sig, key, badges, doc, invariants, test, facts, children: Vec::new() }
}

fn safety(pf: &ParsedFile, at: u32) -> String {
    let lines = preceding(pf, at, "//");
    lines.iter().rev().find_map(|s| s.strip_prefix("SAFETY:")).map_or_else(
        || "no SAFETY note".into(), |s| format!("SAFETY:{}", s))
}

fn adt(tcx: &Tcx, mut ty: TyId) -> Option<DefId> {
    loop {
        match *tcx.tys.kind(ty) {
            TyKind::Adt(d, ..) => return Some(d),
            TyKind::Ptr(_, t) | TyKind::Ref(_, t, _) => ty = t,
            _ => return None,
        }
    }
}

fn type_refs(tcx: &Tcx, facts: &mut Facts, t: TyId, seen: &mut HashSet<TyId>) {
    if !seen.insert(t) { return; }
    match *tcx.tys.kind(t) {
        TyKind::Adt(d, args, _) | TyKind::Dyn(d, args, ..) => {
            if d != NO_DEF { facts.edge(d, Kind::Type, 0, ""); }
            for &ty in tcx.tys.list(args) { type_refs(tcx, facts, ty, seen); }
        }
        TyKind::Ptr(_, t) | TyKind::Ref(_, t, _) | TyKind::Array(t, _) | TyKind::Slice(t) => type_refs(tcx, facts, t, seen),
        TyKind::Tuple(ts) => for &t in tcx.tys.list(ts) { type_refs(tcx, facts, t, seen); },
        _ => {}
    }
}

impl CodeViewIndex {
    pub fn new(u: &Unit, crates: &[u32]) -> Self {
        let p = &u.prog;
        let mut view = Self::default();
        let mut defs = Vec::new();
        let mut included = vec![false; p.crates.len()];
        for &k in crates { included[k as usize] = true; }
        for (i, def) in p.defs.iter().enumerate() {
            if !included.get(def.krate as usize).copied().unwrap_or(false) || matches!(def.kind, DefKind::Prim(_) | DefKind::Closure | DefKind::OpaqueTy | DefKind::AnonConst) { continue; }
            let d = DefId(i as u32);
            if !p.is_live_def(d) || def.kind == DefKind::Mod && p.mods[def.sub as usize].lexical_parent.is_some() { continue; }
            let pf = &p.files[def.file as usize];
            if def.parent != NO_DEF && !pf.ast.has_item(def.item) { continue; }
            let item = declaration(p, &u.tcx, d);
            if def.kind == DefKind::AssocFn && p.def(def.parent).kind == DefKind::Impl {
                if let Some(self_def) = u.tcx.impl_self(p, def.parent).and_then(|ty| adt(&u.tcx, ty)) {
                    let alias = format!("{}::{}", p.name(self_def), p.name(d));
                    if !item.path.ends_with(&alias) { view.names.entry(alias).or_default().push(d); }
                }
            }
            if def.parent == NO_DEF { view.roots.push(d); }
            if def.kind == DefKind::Mod {
                let file = p.mods[def.sub as usize].file;
                if let std::collections::hash_map::Entry::Vacant(slot) = view.file_modules.entry(file) {
                    slot.insert(d);
                    let name = p.file_paths[file as usize].replace('\\', "/");
                    view.names.entry(name.clone()).or_default().push(d);
                    for (i, _) in name.match_indices('/') { view.names.entry(name[i+1..].into()).or_default().push(d); }
                }
            }
            if matches!(def.kind, DefKind::Struct | DefKind::Enum | DefKind::Union) {
                if let Some(a) = u.tcx.adts.get(&d) {
                    for (v, variant) in a.variants.iter().enumerate() {
                        let Some(list) = field_list(p, d, v as u32) else { continue };
                        for i in 0..variant.fields.len() as u32 {
                            if let Some(f) = p.node_def_in_owner(None, def.file, NodeId::Field(list.lo + i)) {
                                view.fields.insert((d, v as u32, i), f);
                            }
                        }
                    }
                }
            }
            view.names.entry(format!("{:032x}", item.key)).or_default().push(d);
            view.names.entry(item.path.clone()).or_default().push(d);
            for (i, _) in item.path.match_indices("::") { view.names.entry(item.path[i+2..].into()).or_default().push(d); }
            view.items.insert(d, item);
            defs.push(d);
        }
        for &d in &defs {
            let parent = p.def(d).parent;
            if let Some(it) = view.items.get_mut(&parent) { it.children.push(d); }
            view.index_item(u, d);
        }
        for file in view.file_modules.keys().copied().collect::<Vec<_>>() { view.index_splash(p, file); }
        view
    }

    fn index_item(&mut self, u: &Unit, d: DefId) {
        let p = &u.prog;
        let tcx = &u.tcx;
        let def = p.def(d);
        let mut facts = std::mem::take(&mut self.items.get_mut(&d).unwrap().facts);
        let mut types = HashSet::new();
        if def.kind == DefKind::Impl {
            let a = &p.files[def.file as usize].ast;
            let negative = a.as_impl(&a.item(def.item).kind).is_some_and(|it| it.negative);
            if let Some(t) = tcx.impl_self(p, d).and_then(|t| adt(tcx, t)) { facts.edge(t, Kind::Impl, 0, "self"); }
            if let Some(tr) = tcx.impl_trait(p, d) { facts.edge(tr, Kind::Impl, 0, if negative { "negative" } else { "trait" }); }
        }
        if matches!(def.kind, DefKind::AssocFn | DefKind::AssocTy | DefKind::AssocConst) && p.def(def.parent).kind == DefKind::Impl {
            if let Some(tr) = tcx.impl_trait(p, def.parent) {
                for &m in &p.traits[p.def(tr).sub as usize] {
                    if p.def(m).name == def.name && p.def(m).kind == def.kind { facts.edge(m, Kind::Impl, 0, "dispatch"); }
                }
            }
        }
        if matches!(def.kind, DefKind::Fn | DefKind::AssocFn | DefKind::ForeignFn) {
            if let Some(sig) = tcx.fn_sig(p, d) {
                for &ty in sig.params(&tcx.tys).iter().chain([&sig.ret]) { type_refs(tcx, &mut facts, ty, &mut types); }
            }
        }
        if matches!(def.kind, DefKind::Fn | DefKind::AssocFn | DefKind::Impl | DefKind::Trait | DefKind::Struct | DefKind::Enum) {
            use crate::next_solver::{ClauseKind, PredicateKind};
            for clause in tcx.clauses_of(p, d) {
                if let PredicateKind::Clause(ClauseKind::Trait(tr)) = clause.kind {
                    let bound = tr.trait_ref.def_id;
                    if bound != d && p.name(bound) != "Sized" { facts.edge(bound, Kind::Type, 0, "bound"); }
                }
            }
        }
        if let Some(a) = tcx.adts.get(&d) {
            for v in a.variants.iter() {
                for f in v.fields.iter() { type_refs(tcx, &mut facts, f.ty, &mut types); }
            }
        }
        if let Some(owner) = CheckedBody::item(p, d) {
            let mut scan = Scan { p, tcx, fields: &self.fields, facts: &mut facts, start: span(p, d).1 };
            scan.body(owner, &mut types);
        }
        for &edge in &facts.edges {
            if edge.other == NO_DEF { continue; }
            if !self.items.contains_key(&edge.other) {
                self.external.entry(edge.other).or_insert_with(|| item_path(p, tcx, edge.other));
            }
            self.incoming.entry(edge.other).or_default().insert(Edge { other: d, ..edge });
        }
        self.items.get_mut(&d).unwrap().facts = facts;
    }

    // Reload compares tokens. A comment or a newline within a function
    // also moves its sites and can change an attached SAFETY note.
    pub(crate) fn changed_sites(&self, p: &Program, file: u32, new: &ParsedFile,
        pairs: &[(u32, u32)], dirty: &mut HashSet<DefId>) {
        let old = &p.files[file as usize];
        for &(i, j) in pairs {
            let a = &old.ast.items[i as usize];
            let ItemKind::Fn(sig, ..) = a.kind else { continue };
            let Some(&d) = p.item_defs.get(&(file, i)) else { continue };
            if dirty.contains(&d) || !self.items.contains_key(&d) { continue; }
            let b = &new.ast.items[j as usize];
            if text(old, a.lo, a.hi) != text(new, b.lo, b.hi)
                || old.ast.fn_sig(sig).unsafe_ && safety(old, a.lo) != safety(new, b.lo) {
                dirty.insert(d);
            }
        }
    }

    pub(crate) fn edit(&mut self, u: &Unit, dirty: &HashSet<DefId>, files: &[u32]) {
        let p = &u.prog;
        for pair in files.chunks_exact(2) {
            let Some(module) = self.file_modules.remove(&pair[0]) else { continue };
            let file = pair[1];
            self.file_modules.insert(file, module);
            let pf = &p.files[file as usize];
            // Outer doc comments can change independently of the item tokens.
            // File modules carry their inner docs on the parent declaration.
            for d in p.defs_in_file(file).iter().copied().map(DefId)
                .chain([module]) {
                let Some(item) = self.items.get_mut(&d) else { continue };
                if dirty.contains(&d) { continue; }
                if p.def(d).kind == DefKind::Mod || !item.doc.is_empty() || !item.invariants.is_empty()
                    || !preceding(pf, span(p, d).1, "///").is_empty() {
                    let new = declaration(p, &u.tcx, d);
                    item.doc = new.doc;
                    item.invariants = new.invariants;
                }
                self.splash.remove(&d);
            }
            self.index_splash(p, file);
        }
        for &d in dirty {
            let Some(item) = self.items.get_mut(&d) else { continue };
            let mut new = declaration(&u.prog, &u.tcx, d);
            new.children = std::mem::take(&mut item.children);
            for &e in &item.facts.edges {
                if let Some(rev) = self.incoming.get_mut(&e.other) { rev.remove(&Edge { other: d, ..e }); }
            }
            *item = new;
            self.index_item(u, d);
        }
    }
}

struct Scan<'a> {
    p: &'a Program,
    tcx: &'a Tcx,
    fields: &'a HashMap<(DefId, u32, u32), DefId>,
    facts: &'a mut Facts,
    start: u32,
}

impl Scan<'_> {
    fn offset(&self, span: mir::Span) -> u32 {
        self.p.files[span.file as usize].call_site(span.lo).saturating_sub(self.start)
    }

    fn body(&mut self, owner: CheckedBody, types: &mut HashSet<TyId>) {
        let p = self.p;
        let tcx = self.tcx;
        let typed = tcx.typeck(p, owner.owner);
        let pf = &p.files[typed.file as usize];
        for l in typed.locals.iter() { type_refs(tcx, self.facts, l.ty, types); }
        for (i, &ty) in typed.expr_ty.iter().enumerate() {
            if ty == tcx.tys.error { continue; }
            let id = typed.expr_at(i);
            let e = pf.ast.expr(id);
            let at = pf.call_site(e.lo).saturating_sub(self.start);
            match e.kind() {
                ast::ExprKind::Unsafe(_) => self.facts.note(at, "unsafe block", safety(pf, e.lo)),
                ast::ExprKind::Loop(..) | ast::ExprKind::While(_) => self.facts.note(at, "loop", "potentially unbounded"),
                _ => {}
            }
        }
        let it = pf.ast.item(p.def(owner.owner).item);
        if let Some(src) = pf.src.get(it.lo as usize..it.hi as usize) {
            if src.windows(b"script_apply_eval".len()).any(|s| s == b"script_apply_eval") {
                let mut tokens = Vec::new();
                let _ = crate::lexer::lex(src, pf.edition, &mut tokens);
                for pair in tokens.windows(2) {
                    if &src[pair[0].lo as usize..pair[0].hi as usize] == b"script_apply_eval" && pair[1].kind == crate::lexer::T::Not {
                        self.facts.note(pair[0].lo, "script", "script_apply_eval!");
                    }
                }
            }
        }
        let env = TypingEnv { limit: RecursionLimit::for_item(p, typed.def),
            param_env: typed.param_env.unwrap_or_default(), mode: TypingMode::borrowck(tcx, p, typed.def) };
        let state = EvalState::new();
        let eval = EvalCx::new(p, tcx, env, &state);
        let root = build::BuildRoot::new(build::BuildCx { prog: p, tcx, env, eval: &eval }, &typed);
        if !typed.errors.is_empty() || root.is_err() {
            self.facts.note(0, "incomplete", "type checking or scope errors");
            self.fallback(&typed);
            return;
        }
        let root = root.unwrap();
        let mut owners = vec![owner];
        owners.extend(body::const_children(p, tcx, &typed));
        owners.extend(build::driver::closure_children(p, tcx, &typed));
        for child in owners {
            let Ok(t) = root.thir_body(child) else {
                self.facts.note(0, "incomplete", "typed lowering unavailable");
                if child == owner { self.fallback(&typed); }
                continue;
            };
            let mut callees = HashSet::new();
            for e in &t.thir.exprs {
                let thir::ExprKind::Call { fun, .. } = e.kind else { continue };
                let mut id = fun;
                while let thir::ExprKind::Scope { value, .. } = t.thir[id].kind { id = value; }
                callees.insert(std::ptr::from_ref(&t.thir[id]));
            }
            for e in &t.thir.exprs {
                let at = self.offset(e.span);
                // A function used as a value may be called through a pointer
                // or a callback: keep the reference.
                if matches!(e.kind, thir::ExprKind::ZstLiteral { .. }) && !callees.contains(&std::ptr::from_ref(e)) {
                    if let TyKind::FnDef(d, ..) = *self.tcx.tys.kind(e.ty) { self.facts.edge(d, Kind::Read, at, "fn value"); }
                }
                match &e.kind {
                    thir::ExprKind::Call { ty, .. } => self.call(*ty, at),
                    thir::ExprKind::Adt(a) => {
                        let a = &t.thir[*a];
                        self.variant(a.adt_def, a.variant_index.0, Kind::Construct, at);
                        for f in t.thir.list(a.fields) {
                            if let Some(&d) = self.fields.get(&(a.adt_def, a.variant_index.0, f.name.0)) {
                                self.facts.edge(d, Kind::Construct, self.offset(t.thir[f.expr].span), "");
                            }
                        }
                    }
                    thir::ExprKind::Let { pat, .. } => self.pattern(&t.thir, *pat, false),
                    thir::ExprKind::NamedConst { def, .. } => self.facts.edge(*def, Kind::Read, at, ""),
                    _ => {}
                }
            }
            for arm in &t.thir.arms { self.pattern(&t.thir, arm.pattern, true); }
            for s in &t.thir.stmts {
                if let thir::StmtKind::Let(row) = s.kind { self.pattern(&t.thir, t.thir[row].pattern, false); }
            }
            for param in &t.thir.params {
                if let Some(pat) = param.pat { self.pattern(&t.thir, pat, false); }
            }
            match build::build_mir(&root, child) {
                Ok(m) => {
                    let mut places = Places { body: &m, scan: self };
                    places.visit_body(&m);
                    if self.facts.notes.iter().any(|n| n.1 == "lock") { self.guards(&m); }
                }
                Err(err) => self.facts.note(0, "incomplete", format!("MIR unavailable: {:?}", err.reason)),
            }
        }
    }

    fn fallback(&mut self, typed: &crate::typeck::Body) {
        let pf = &self.p.files[typed.file as usize];
        for i in 0..typed.expr_ty.len() {
            let id = typed.expr_at(i);
            let e = pf.ast.expr(id);
            let at = pf.call_site(e.lo).saturating_sub(self.start);
            match e.kind() {
                ast::ExprKind::Call(f, _) if typed.has_expr(f) => self.call(typed.ty(f), at),
                ast::ExprKind::MethodCall(..) => if let Some(m) = typed.methods.get(&id.0) {
                    self.function(m.def, self.tcx.tys.list(m.args), at);
                },
                _ => {}
            }
        }
    }

    fn variant(&mut self, d: DefId, v: u32, kind: Kind, at: u32) {
        self.facts.edge(d, kind, at, "");
        if let Some(adt) = self.tcx.adts.get(&d).filter(|a| a.is_enum()) {
            if let Some(v) = adt.variants.get(v as usize) { self.facts.edge(v.def, kind, at, ""); }
        }
    }

    fn pattern(&mut self, thir: &thir::Thir, pat: thir::PatId, arm: bool) {
        thir.walk_pat_always(pat, |id, p| {
            let at = self.offset(p.span);
            match &p.kind {
                thir::PatKind::Variant { adt_def, variant_index, .. } => self.variant(*adt_def, variant_index.0, Kind::Match, at),
                thir::PatKind::Leaf { .. } => if let Some(d) = adt(self.tcx, p.ty) { self.facts.edge(d, Kind::Match, at, ""); },
                thir::PatKind::Wild if arm && id == pat => if let Some(d) = adt(self.tcx, p.ty) {
                    self.facts.edge(d, Kind::Match, at, "_");
                },
                _ => {}
            }
        });
    }

    fn call(&mut self, ty: TyId, at: u32) {
        match *self.tcx.tys.kind(ty) {
            TyKind::FnDef(d, args, _) => self.function(d, self.tcx.tys.list(args), at),
            TyKind::FnPtr(..) => self.facts.edge(NO_DEF, Kind::Call, at, "fn-ptr"),
            TyKind::Closure(..) => self.facts.edge(NO_DEF, Kind::Call, at, "closure"),
            _ => {}
        }
    }

    fn function(&mut self, d: DefId, args: &[TyId], at: u32) {
        let p = self.p;
        let tcx = self.tcx;
        let parent = p.def(d).parent;
        let mut target = d;
        let mut dispatch = "static";
        if parent != NO_DEF && p.def(parent).kind == DefKind::Trait {
            dispatch = "trait-method";
            if args.first().is_some_and(|t| matches!(tcx.tys.kind(*t), TyKind::Closure(..))) {
                dispatch = "closure";
            } else if args.iter().all(|t| tcx.tys.is_concrete(*t)) {
                if let Ok(instance) = tcx.resolve_instance_raw(p, TypingEnv::fully_monomorphized(p), d, args) {
                    target = instance.def.def_id();
                }
            }
        } else if parent != NO_DEF && p.def(parent).kind == DefKind::Impl && tcx.impl_trait(p, parent).is_some() {
            dispatch = "trait-method";
        }
        self.facts.edge(target, Kind::Call, at, dispatch);
        let name = p.name(target);
        let owner = method_owner(p, tcx, target);
        if lock_method(owner, name) {
            self.facts.note(at, "lock", crate::typeck::item_path(p, tcx, target));
        } else if matches!(name, "alloc" | "alloc_zeroed" | "realloc" | "__rust_alloc")
            || matches!(owner, "Vec" | "String" | "Box" | "Arc" | "Rc" | "HashMap" | "HashSet") &&
            matches!(name, "new" | "push" | "push_str" | "insert" | "extend" | "reserve" | "with_capacity" | "resize" | "from" | "clone") {
            self.facts.note(at, "alloc", crate::typeck::item_path(p, tcx, target));
        } else if matches!(name, "spawn" | "spawn_named" | "spawn_scoped") {
            self.facts.note(at, "spawn", crate::typeck::item_path(p, tcx, target));
        } else if matches!(name, "recv" | "recv_timeout" | "sleep" | "park" | "wait" | "block_on" | "read_to_end")
            || name == "join" && matches!(owner, "JoinHandle" | "ScopedJoinHandle" | "JoinInner" | "Thread") {
            self.facts.note(at, "blocking", crate::typeck::item_path(p, tcx, target));
        }
        let path = p.def_path(target);
        let kind = if path.starts_with("std::fs::") || matches!(owner, "File" | "OpenOptions") { "fs_io" }
            else if path.starts_with("std::net::") || matches!(owner, "TcpStream" | "TcpListener" | "UdpSocket") { "net_io" }
            else if path.starts_with("std::process::") || matches!(name, "_print" | "_eprint") { "proc_io" }
            else if path.starts_with("std::env::") || name == "now" && matches!(owner, "Instant" | "SystemTime") { "clock_env" }
            else if path.contains("::panicking::") || name.starts_with("begin_panic")
                || matches!(owner, "Option" | "Result") && matches!(name, "unwrap" | "expect" | "unwrap_err" | "expect_err") { "panic" }
            else { return };
        self.facts.note(at, kind, path);
    }

    /// Follow a guard's normal CFG paths, transferring ownership through
    /// moves and Result extraction. A drop, consumption or StorageDead ends
    /// that path. At a join the analysis reports possible lock orderings.
    fn guards(&mut self, m: &mir::Body) {
        let mut calls = HashMap::new();
        for (i, b) in m.basic_blocks.iter().enumerate() {
            let Some(t) = &b.terminator else { continue };
            let Some(mir::CallTerm { func: mir::Operand::Constant(c), .. }) = t.kind.as_call(&m.arena) else { continue };
            let TyKind::FnDef(d, ..) = self.tcx.tys.kind(m.arena[*c].const_.ty(&self.tcx.tys)) else { continue };
            let path = crate::typeck::item_path(self.p, self.tcx, *d);
            let lock = lock_method(method_owner(self.p, self.tcx, *d), self.p.name(*d));
            let span = t.source_info.span;
            let name = if lock {
                let s = text(&self.p.files[span.file as usize], span.lo, span.hi);
                if s.is_empty() { path } else { s.to_owned() }
            } else { path };
            calls.insert(i, (lock, name));
        }
        for (&i, (lock, name)) in &calls {
            if !lock { continue; }
            let Some(t) = &m.basic_blocks[i].terminator else { continue };
            let Some(mir::CallTerm { destination, target: Some(start), .. }) = t.kind.as_call(&m.arena) else { continue };
            let mut queue = VecDeque::from([(*start, destination.local)]);
            let mut seen = HashSet::new();
            'path: while let Some((bb, mut guard)) = queue.pop_front() {
                if !seen.insert((bb, guard)) { continue; }
                let block = &m.basic_blocks[bb.0 as usize];
                if block.is_cleanup { continue; }
                for st in &block.statements {
                    match &st.kind {
                        mir::StatementKind::StorageDead(l) if *l == guard => continue 'path,
                        mir::StatementKind::Assign(dst, rv) => match &m.arena[*rv] {
                            mir::Rvalue::Use(mir::Operand::Move(src)) if src.local == guard => guard = dst.local,
                            _ if dst.is_local() && dst.local == guard => continue 'path,
                            _ => {}
                        },
                        _ => {}
                    }
                }
                let Some(t) = &block.terminator else { continue };
                match &t.kind {
                    Term::Drop(id) if m.arena[*id].place.local == guard => continue,
                    Term::Call(id) => {
                        let mir::CallTerm { destination, target, args, .. } = &m.arena[*id];
                        let moved = m.arena[*args].iter().any(|a| matches!(a, mir::Operand::Move(src) if src.local == guard));
                        if let Some((nested, path)) = calls.get(&(bb.0 as usize)) {
                            if moved && matches!(path.rsplit("::").next(), Some("unwrap" | "expect" | "unwrap_or_else")) {
                                guard = destination.local;
                            } else {
                                if !path.ends_with("::drop") {
                                    self.facts.note(self.offset(t.source_info.span), if *nested { "lock-order" } else { "held" }, format!("{name} -> {path}"));
                                }
                                if moved { continue; }
                            }
                        } else if moved { continue; }
                        if let Some(next) = target { queue.push_back((*next, guard)); }
                        continue;
                    }
                    Term::FalseEdge { real_target, .. } => { queue.push_back((*real_target, guard)); continue; }
                    _ => {}
                }
                for next in mir::transform::simplify::successors(&m.arena, &t.kind) { queue.push_back((next, guard)); }
            }
        }
    }
}

fn method_owner<'a>(p: &'a Program, tcx: &Tcx, d: DefId) -> &'a str {
    let parent = p.def(d).parent;
    if parent == NO_DEF { return ""; }
    if p.def(parent).kind == DefKind::Impl {
        if let Some(ty) = tcx.impl_self(p, parent).and_then(|t| adt(tcx, t)) { return p.name(ty); }
    }
    p.name(parent)
}

fn lock_method(owner: &str, name: &str) -> bool {
    name == "lock" || matches!(name, "read" | "write") && (owner.contains("Lock") || owner.contains("Mutex"))
}

struct Places<'a, 'b> {
    body: &'a mir::Body,
    scan: &'a mut Scan<'b>,
}

impl Visitor for Places<'_, '_> {
    fn visit_place(&mut self, projs: &mir::ProjTable, place: &mir::Place, context: PlaceContext, loc: mir::Location) {
        use mir::visit::{MutatingUseContext as W, NonMutatingUseContext as R};
        let (kind, detail) = match context {
            PlaceContext::MutatingUse(W::Borrow | W::RawBorrow) => (Kind::Write, "&mut"),
            PlaceContext::MutatingUse(W::Store | W::Call | W::SetDiscriminant | W::AsmOutput | W::Yield) => (Kind::Write, "store"),
            PlaceContext::NonMutatingUse(R::SharedBorrow | R::RawBorrow) => (Kind::Read, "&"),
            PlaceContext::NonMutatingUse(R::Copy | R::Move | R::Inspect | R::PlaceMention) => (Kind::Read, ""),
            _ => return,
        };
        let elems = projs.elems(place.proj);
        if elems.is_empty() { return; }
        let block = &self.body.basic_blocks[loc.block.0 as usize];
        let span = block.statements.get(loc.statement_index).map(|s| s.source_info.span)
            .or_else(|| block.terminator.as_ref().map(|t| t.source_info.span)).unwrap_or(self.body.span);
        let at = self.scan.offset(span);
        let locals = &self.body.local_decls;
        let deref = elems.iter().rposition(|e| matches!(e, mir::PlaceElem::Deref));
        if let mir::LocalInfo::StaticRef { def_id, .. } = locals.local_info(place.local) {
            if deref == Some(0) { self.scan.facts.edge(*def_id, kind, at, detail); }
            else { self.scan.facts.edge(*def_id, Kind::Read, at, ""); }
        }
        let Some(t) = locals.get_ty(place.local.0 as usize) else { return };
        if let Some(idx) = crate::borrowck::path_utils::is_upvar_field_projection(self.scan.tcx, self.body, place) {
            if let Some(capture) = self.body.upvars.get(idx.0 as usize) {
                self.project(capture.root_ty, &capture.projection, at, kind, detail);
            }
        }
        self.project(t, elems, at, kind, detail);
    }
}

impl Places<'_, '_> {
    fn project(&mut self, t: TyId, elems: &[mir::PlaceElem], at: u32, kind: Kind, detail: &'static str) {
        let deref = elems.iter().rposition(|e| matches!(e, mir::PlaceElem::Deref));
        let mut base = mir::PlaceTy::from_ty(t);
        for (i, e) in elems.iter().enumerate() {
            if let (mir::PlaceElem::Field(idx, _), TyKind::Adt(d, ..)) = (e, self.scan.tcx.tys.kind(base.ty)) {
                let key = (*d, base.variant_index.map_or(0, |v| v.0), idx.0);
                if let Some(&f) = self.scan.fields.get(&key) {
                    if deref.is_some_and(|j| i < j) { self.scan.facts.edge(f, Kind::Read, at, ""); }
                    else { self.scan.facts.edge(f, kind, at, detail); }
                }
            }
            let Some(next) = base.projection_ty(self.scan.tcx, e) else { break };
            base = next;
        }
    }
}

impl CodeViewIndex {
    // Rust's raw macro bodies preserve the Splash tokens, even after the
    // generated Rust items have been collected in separate expansion files.
    fn index_splash(&mut self, p: &Program, file: u32) {
        use crate::lexer::T;
        let pf = &p.files[file as usize];
        let mut start = None;
        let mut level = 0;
        for i in 0..pf.toks.len() {
            let tok = pf.toks.at(i);
            if tok.lo >= pf.src_len { break; }
            if level == 0 {
                if tok.kind == T::OpenBrace && i >= 2 && pf.tok_text(i as u32 - 2) == "script_mod" && pf.toks.at(i-1).kind == T::Not {
                    start = Some(tok.hi);
                    level = 1;
                }
                continue;
            }
            if tok.kind == T::OpenBrace { level += 1; }
            if tok.kind != T::CloseBrace { continue; }
            level -= 1;
            if level != 0 { continue; }
            let Some(lo) = start.take() else { continue };
            let raw = text(pf, lo, tok.lo);
            let mut tokens = Vec::new();
            let _ = crate::lexer::lex(raw.as_bytes(), pf.edition, &mut tokens);
            let word = |i: usize| &raw[tokens[i].lo as usize..tokens[i].hi as usize];
            let mut targets = BTreeSet::new();
            let mut details = BTreeSet::new();
            for (i, tok) in tokens.iter().enumerate() {
                if tok.kind != T::Ident { continue; }
                let name = word(i);
                if name == "theme" && i + 2 < tokens.len() && tokens[i+1].kind == T::Dot && tokens[i+2].kind == T::Ident {
                    details.insert(format!("theme.{}", word(i+2)));
                }
                if i >= 2 && matches!(name, "uniform" | "instance") && tokens[i-1].kind == T::Colon
                    && tokens.get(i+1).is_some_and(|t| t.kind == T::OpenParen) {
                    details.insert(format!("{name} {}", word(i-2)));
                }
                for &d in self.names.get(name).into_iter().flatten() {
                    if p.def(d).file == file && p.def(d).kind == DefKind::Struct { targets.insert(d); }
                }
            }
            for d in targets {
                let lines = self.splash.entry(d).or_default();
                lines.push(format!("script_mod! line {}", pf.line_col(lo).0));
                lines.extend(details.iter().cloned());
            }
        }
    }
}
