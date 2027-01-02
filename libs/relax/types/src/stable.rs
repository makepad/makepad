//! Stable identities: values that are the same in every run of the same sources, whatever the
//! interning or compile order (plans/relax-cache.md, step C0).
//!
//! - built on `sip::Sip128` (SipHash-1-3, 128-bit): content addressing for TypeId, crate
//!   fingerprints and cache keys.
//! - `type_hash`: 128-bit hash of a monomorphic type's canonical structure (def identities +
//!   args), independent of TyId numbering. `core::any::TypeId` is this value.
//! - `crate_fingerprints`: per crate, a hash of everything the front end read for it (each
//!   file's source plus its macro-expansion text, which holds include!/include_str!/env! results
//!   and derive / proc-macro output), its name, edition, cfg set, and its dependencies'
//!   fingerprints. Never timestamps.

use crate::types::AliasTyKind;
use crate::types::{AliasTy};
use crate::program::{DefId, DefKind, Program, Sym, NO_DEF};
use crate::tcx::Tcx;
use crate::types::{TyId, TyKind};
use crate::sip::{hash_bytes, Sip128};

// ------------------------------------------------------------ definitions and types

/// Nominal identity follows the graph node through expansion, impl lookup and
/// folded TypeIds. Never include a source revision here: live values survive edits.
fn crate_ident(prog: &Program, krate: u32, h: &mut Sip128) {
    let c = &prog.crates[krate as usize];
    if let Some(node) = c.node() {
        h.str("relax-crate-node-v1");
        h.u128(node);
        return;
    }
    // Sysroot and standalone loaders without a package graph.
    h.str(relax_front::crates::base_crate_name(prog.syms.str(c.name)));
    let root_file = prog.mods.get(c.root_mod as usize).map(|m| m.file);
    match root_file.and_then(|f| prog.file_paths.get(f as usize)) {
        Some(p) => h.str(&crate::dirs::anchored(p)),
        None => h.str(""),
    }
}

/// A definition's identity: crate, def path, kind and, unless the path alone names it, its
/// parent's identity (an impl's or trait's item, a variant), an impl's header, or else the
/// defining file and its place there (block_place: the fn whose body holds it and its ordinal
/// among its namesakes there, so two same-named items -- local structs in different blocks of
/// one fn -- differ, and a line added above it changes nothing).
///
/// An item its module binds by name is named by its path: its identity must not move when a
/// live edit shifts the text before it (or the edit arrives as another file). `TypeId` is this
/// identity, folded into code as a constant: code built before an edit (a vtable's `type_id`)
/// and after it (a O3 rebuild inlining `TypeId::of::<T>()`) must agree, else
/// `downcast::<T>` fails on a value of type T.
pub fn def_ident(prog: &Program, d: DefId, h: &mut Sip128) {
    if d == NO_DEF {
        h.str("<no def>");
        return;
    }
    let def = prog.def(d);
    crate_ident(prog, def.krate, h);
    h.str(&prog.def_path(d));
    h.str(&format!("{:?}", def.kind));
    if path_names(prog, d) {
        return;
    }
    // an impl, or an item inside an impl / trait / enum, named through its parent
    if let Some(named) = parent_names(prog, d) {
        match named {
            ParentNamed::Impl(head, twin) => { h.str("impl"); h.write(head); h.u32(twin); }
            ParentNamed::Item(p) => { h.str("in"); def_ident(prog, p, h); }
        }
        return;
    }
    match prog.file_paths.get(def.file as usize) {
        Some(p) => h.str(&crate::dirs::anchored(p)),
        None => h.str(""),
    }
    let (owner, ord) = block_place(prog, d);
    if let Some(o) = owner {
        h.str("block of");
        def_ident(prog, o, h);
    }
    // the ordinal counts among the parent's items alone, so a parent other than the owner names
    // it too: an impl in a `const _` block (no fn body holds it) is told from its twin in another
    // `const _` block by that const
    let p = def.parent;
    if p != NO_DEF && Some(p) != owner && prog.def(p).kind != DefKind::Mod {
        h.str("in");
        def_ident(prog, p, h);
    }
    h.u32(ord);
}

/// Where an item neither its path nor its parent names is, as rustc's DefPath disambiguates it:
/// the fn whose body holds it (None: no fn body does -- a module's `const _`, or an impl in its
/// block) and its ordinal among the items of its file with its name, kind and parent in that
/// same place, in item order (one body's items are numbered in its text's order). No offset: a line added above it,
/// in its fn or anywhere before, leaves its identity as it was.
pub fn block_place(prog: &Program, d: DefId) -> (Option<DefId>, u32) {
    let def = prog.def(d);
    let owner = block_owner_of(prog, def.scope);
    let mut ord = 0;
    for i in 0..def.item.0 {
        let Some(&o) = prog.item_defs.get(&(def.file, i)) else { continue };
        let od = prog.def(o);
        if o != d && od.kind == def.kind && od.name == def.name && od.parent == def.parent && ident_has_place(prog, o) && block_owner_of(prog, od.scope) == owner {
            ord += 1;
        }
    }
    (owner, ord)
}

/// Bulk `block_place` for one immutable collection. Only a namesake with a
/// place contributes to the ordinal, even when the query is a named impl.
pub struct BlockPlaces {
    items: crate::fxhash::HashMap<(u32, DefKind, Sym, DefId, Option<DefId>), Vec<u32>>,
    earlier_aliases: crate::fxhash::HashMap<DefId, u32>,
}

impl BlockPlaces {
    pub fn new(prog: &Program) -> Self {
        Self::collect(prog, prog.item_defs.iter().map(|(&(file, item), &d)| (file, item, d)))
    }

    /// The ordinal is local to the file. Walk its item numbers rather than
    /// just its definitions, since more than one item can name a definition.
    pub fn for_file(prog: &Program, file: u32) -> Self {
        let count = prog.files[file as usize].ast.items.len() as u32;
        Self::collect(prog, (0..count).filter_map(|item| {
            prog.item_defs.get(&(file, item)).map(|&d| (file, item, d))
        }))
    }

    fn collect(prog: &Program, rows: impl Iterator<Item = (u32, u32, DefId)>) -> Self {
        let mut places = Self { items: Default::default(), earlier_aliases: Default::default() };
        for (file, item, d) in rows {
            if !ident_has_place(prog, d) { continue; }
            let def = prog.def(d);
            let owner = block_owner_of(prog, def.scope);
            places.items.entry((file, def.kind, def.name, def.parent, owner)).or_default().push(item);
            // A surviving definition can also have a row for an earlier item.
            if file == def.file && item < def.item.0 { *places.earlier_aliases.entry(d).or_default() += 1; }
        }
        for items in places.items.values_mut() { items.sort_unstable(); }
        places
    }

    /// Look up a definition in the same collection that built this index.
    pub fn get(&self, prog: &Program, d: DefId) -> (Option<DefId>, u32) {
        let def = prog.def(d);
        let owner = block_owner_of(prog, def.scope);
        let key = (def.file, def.kind, def.name, def.parent, owner);
        let before = self.items.get(&key).map_or(0, |items| items.partition_point(|&i| i < def.item.0) as u32);
        (owner, before - self.earlier_aliases.get(&d).copied().unwrap_or(0))
    }
}

/// The fn whose body block scope `m` is in, through the blocks around it.
fn block_owner_of(prog: &Program, mut m: u32) -> Option<DefId> {
    for _ in 0..256 {
        if let Some(&o) = prog.block_owner.get(&m) {
            return Some(o);
        }
        m = prog.mods.get(m as usize)?.lexical_parent?;
    }
    None
}

/// Whether `d`'s path names it alone: a module item (not one in a fn body's block scope) that
/// its module binds under its name.
fn path_names(prog: &Program, d: DefId) -> bool {
    let def = prog.def(d);
    let Some(m) = prog.mods.get(def.scope as usize) else { return false };
    if m.lexical_parent.is_some() || m.def != def.parent {
        return false;
    }
    let ns = match def.kind {
        DefKind::Struct | DefKind::Union | DefKind::Enum | DefKind::Trait | DefKind::TypeAlias => &m.types,
        DefKind::Fn | DefKind::Const | DefKind::Static => &m.values,
        _ => return false,
    };
    // (`const _` items share the path `_`: each keeps its offset)
    ns.get(&def.name) == Some(&d) && prog.syms.str(def.name) != "_"
}

enum ParentNamed<'a> {
    /// a module-level impl: its header text (`impl<T> Trait for Type<T>`), whitespace dropped,
    /// and its ordinal among the file's impls with that header (identical twins differ)
    Impl(&'a [u8], u32),
    /// an associated item, a variant or field, a closure, an anonymous constant or an opaque
    /// type: its parent's identity names it with its own path
    Item(DefId),
}

/// Whether `d` is named without its position: a module-level impl by its header, and an item
/// that only exists inside its parent by that parent and its name, as rustc's DefPath has it:
/// an impl's, trait's or enum's items, fields, closures, anonymous constants and opaque types
/// (their names hold their ordinal among the parent's, `{constant#1}`). Wherever the parent is:
/// two impls in one fn body, or in two `const _` blocks of one file, have one def_path for their
/// methods of one name, and only the impls' places tell them apart. Named by their own place,
/// they had one identity: one stored borrow-check verdict for both bodies, and one TypeId for
/// the local types, closures and variants declared in them. Two impls of one trait for
/// `[u8; FOUR]` and `[u8; TWO]` gave their lengths' constants one identity the same way. An item
/// declared in a body (a struct, enum or impl in a fn's block) keeps its place: two enums `E`
/// in two blocks of one fn have one parent and one name.
fn parent_names(prog: &Program, d: DefId) -> Option<ParentNamed<'_>> {
    let def = prog.def(d);
    if def.kind == DefKind::Impl {
        let m = prog.mods.get(def.scope as usize)?;
        if m.lexical_parent.is_some() || m.def != def.parent { return None; }
        let (head, twin) = prog.files.get(def.file as usize)?.impl_head(def.item)?;
        return Some(ParentNamed::Impl(head, twin));
    }
    let child = matches!(def.kind, DefKind::AssocFn | DefKind::AssocConst | DefKind::AssocTy | DefKind::Variant | DefKind::Field | DefKind::Closure | DefKind::AnonConst | DefKind::OpaqueTy);
    (child && def.parent != NO_DEF && prog.def(def.parent).kind != DefKind::Mod).then_some(ParentNamed::Item(def.parent))
}

/// Whether `d`'s identity (def_ident) carries its place (block_place): an item neither its path
/// nor its parent names (block-scoped items, `const _`). The code cache keys definitions the same
/// way, so a key and the TypeId folded into its code never disagree.
pub fn ident_has_place(prog: &Program, d: DefId) -> bool {
    d != NO_DEF && !path_names(prog, d) && parent_names(prog, d).is_none()
}

fn type_into(prog: &Program, tcx: &Tcx, t: TyId, h: &mut Sip128, depth: u32) {
    if depth > 200 {
        // cyclic or absurdly deep: still deterministic
        h.u8(0xff);
        return;
    }
    let list = |v: &[TyId], h: &mut Sip128| {
        h.u32(v.len() as u32);
        for x in v {
            type_into(prog, tcx, *x, h, depth + 1);
        }
    };
    // Free regions were erased at the entry point. Anonymous bound regions are
    // semantic type identity in rustc and must survive hashing. No extra bytes
    // are written for A1's empty binders/erased regions (legacy hashes unchanged).
    use crate::types::{RegionArgsId, RegionId, RegionKind};
    let (rs, r, bound) = match tcx.tys.kind(t) {
        TyKind::Ref(_, _, r) => (RegionArgsId::EMPTY, *r, 0),
        TyKind::Adt(_, _, rs) | TyKind::FnDef(_, _, rs) | TyKind::Alias(_, AliasTy { regions: rs, .. }) => (*rs, RegionId::ERASED, 0),
        TyKind::Dyn(_, _, _, rs, r, bound, _) => (*rs, *r, *bound as u32),
        TyKind::FnPtr(_, _, _, n) => (RegionArgsId::EMPTY, RegionId::ERASED, *n),
        _ => (RegionArgsId::EMPTY, RegionId::ERASED, 0),
    };
    if rs != RegionArgsId::EMPTY || r != RegionId::ERASED || bound != 0 {
        let region = |r, h: &mut Sip128| match tcx.tys.region_kind(r) {
            RegionKind::ReErased => h.u8(0),
            RegionKind::ReBound(db, var) => { h.u8(1); h.u32(db); h.u32(var.0); }
            _ => unreachable!("free region in codegen type hash"),
        };
        h.u8(0xfe);
        h.u32(bound);
        region(r, h);
        let args = tcx.tys.region_args(rs);
        h.u32(args.len() as u32);
        for r in args.iter() { region(*r, h); }
    }
    match tcx.tys.kind(t) {
        TyKind::Shape(id) => {
            use crate::types::shape::ShapeDrop;
            h.u8(27);
            let words = tcx.tys.shape_words(*id);
            h.u32(words.len() as u32);
            for &word in words { h.u32(word); }
            match id.drop {
                ShapeDrop::None => h.u8(0),
                ShapeDrop::Glue(ty) => { h.u8(1); type_into(prog, tcx, ty, h, depth + 1); }
                ShapeDrop::Plan(_, [lo, hi]) => { h.u8(2); h.u32(lo); h.u32(hi); }
            }
        }
        TyKind::Bool => h.u8(1),
        TyKind::Char => h.u8(2),
        TyKind::Str => h.u8(3),
        TyKind::Int(p) => {
            h.u8(4);
            h.str(&format!("{:?}", p));
        }
        TyKind::Float(p) => {
            h.u8(5);
            h.str(&format!("{:?}", p));
        }
        TyKind::Never => h.u8(6),
        TyKind::Tuple(v) => {
            h.u8(7);
            list(tcx.tys.list(*v), h);
        }
        TyKind::Array(e, n) => {
            h.u8(8);
            type_into(prog, tcx, *e, h, depth + 1);
            const_into(prog, tcx, *n, h, depth + 1);
        }
        TyKind::Slice(e) => {
            h.u8(9);
            type_into(prog, tcx, *e, h, depth + 1);
        }
        TyKind::Ref(m, e, _) => {
            h.u8(10);
            h.u8(*m as u8);
            type_into(prog, tcx, *e, h, depth + 1);
        }
        TyKind::Ptr(m, e) => {
            h.u8(11);
            h.u8(*m as u8);
            type_into(prog, tcx, *e, h, depth + 1);
        }
        TyKind::Adt(d, args, _) => {
            h.u8(12);
            def_ident(prog, *d, h);
            list(tcx.tys.list(*args), h);
        }
        TyKind::FnPtr(ps, r, c, _) => {
            h.u8(13);
            list(tcx.tys.list(*ps), h);
            type_into(prog, tcx, *r, h, depth + 1);
            h.u8(c.safety as u8);
            h.u8(c.abi as u8);
            h.u8(c.c_variadic as u8);
        }
        TyKind::FnDef(d, args, _) => {
            h.u8(14);
            def_ident(prog, *d, h);
            list(tcx.tys.list(*args), h);
        }
        TyKind::Param(i) => {
            h.u8(15);
            h.u32(*i);
        }
        TyKind::IntVar(i) => { h.u8(25); h.u32(*i); }
        TyKind::FloatVar(i) => { h.u8(26); h.u32(*i); }
        TyKind::Infer(i) => {
            h.u8(16);
            h.u32(*i);
        }
        TyKind::Closure(file, expr, crate::types::ClosureArgs { parent_args: owner, closure_kind_ty, closure_sig_as_fn_ptr_ty: sig, tupled_upvars_ty: state }) => {
            h.u8(17);
            if let Some(&krate) = prog.file_crate.get(*file as usize) {
                crate_ident(prog, krate, h);
            }
            match prog.file_paths.get(*file as usize) {
                Some(p) => h.str(&crate::dirs::anchored(p)),
                None => h.str(""),
            }
            h.u32(*expr);
            type_into(prog, tcx, *closure_kind_ty, h, depth + 1);
            type_into(prog, tcx, *sig, h, depth + 1);
            type_into(prog, tcx, *state, h, depth + 1);
            type_into(prog, tcx, *owner, h, depth + 1);
        }
        TyKind::Alias(rigid, alias) => {
            h.u8(18); h.u8(*rigid as u8);
            match alias.kind {
                AliasTyKind::Projection { def_id } => { h.u8(0); def_ident(prog, def_id, h); }
                AliasTyKind::Inherent { def_id } => { h.u8(1); def_ident(prog, def_id, h); }
                AliasTyKind::Opaque { def_id } => { h.u8(2); def_ident(prog, def_id, h); }
                AliasTyKind::Free { def_id } => { h.u8(3); def_ident(prog, def_id, h); }
            }
            list(tcx.tys.list(alias.args), h);
        }
        TyKind::Dyn(d, args, binds, _, _, _, autos) => {
            h.u8(19);
            def_ident(prog, *d, h);
            list(tcx.tys.list(*args), h);
            h.u32(tcx.tys.list(*binds).len() as u32);
            for (bd, bt, n) in tcx.tys.list(*binds) {
                if *n != 0 { h.u8(0xfe); h.u32(*n); }
                def_ident(prog, *bd, h);
                type_into(prog, tcx, *bt, h, depth + 1);
            }
            let mut auto_ids = Vec::new();
            for ad in tcx.tys.list(*autos) { let mut id = Sip128::new(); def_ident(prog, *ad, &mut id); auto_ids.push(id.finish128()); }
            auto_ids.sort_unstable();
            h.u32(auto_ids.len() as u32);
            for id in auto_ids { h.u128(id); }
        }
        TyKind::Const(v) => {
            h.u8(20);
            const_into(prog, tcx, *v, h, depth + 1);
        }
        TyKind::Foreign(d) => { h.u8(27); def_ident(prog, *d, h); }
        TyKind::Error => h.u8(22),
        TyKind::Bound(d, b) => {
            h.u8(23);
            h.u32(*d);
            h.u32(b.var.0);
            match b.kind {
                crate::types::BoundTyKind::Anon => h.u8(0),
                crate::types::BoundTyKind::Param(d) => { h.u8(1); def_ident(prog, d, h); }
            }
        }
        TyKind::Placeholder(p) => {
            h.u8(24);
            h.u32(p.universe.0);
            h.u32(p.bound.0);
        }
    }
}

/// 128-bit stable hash of a type (rustc's TypeId is a stable hash too). Equal types (hash-consed:
/// equal TyIds) give equal values; the value does not depend on TyId numbering.
pub fn type_hash(prog: &Program, tcx: &Tcx, t: TyId) -> u128 {
    let mut h = Sip128::new();
    h.str("type");
    type_into(prog, tcx, tcx.tys.erase_regions(t), &mut h, 0);
    h.finish128()
}

// ------------------------------------------------------------ crate fingerprints

/// Per crate (index = crate index): the crate fingerprint. Files are hashed in parallel; the
/// crate hash then folds in name, edition, cfg, its files' hashes in file order, and its
/// dependencies' fingerprints, regardless of load order.
pub fn crate_fingerprints(prog: &Program) -> Vec<u128> {
    crate_fingerprints_from(prog, &[])
}

/// `crate_fingerprints` when the first crates' fingerprints are `known` (a partial collected
/// restore keeps them): only the other crates' files are hashed.
pub fn crate_fingerprints_from(prog: &Program, known: &[u128]) -> Vec<u128> {
    let n = prog.files.len();
    let mut fh = vec![0u128; n];
    let chunk = n.div_ceil(crate::unit_cache::frontend_workers());
    // Program is not Sync: the workers see only (path, source) pairs
    // only the file's own source: the expansion text after src_len grows lazily (bodies expand on
    // demand), so it depends on timing and on the app. Macro inputs from outside the source
    // (include*!, env!) are the late-input ledger below.
    let skip = |i: usize| prog.file_crate.get(i).is_some_and(|&c| (c as usize) < known.len());
    let inputs: Vec<(&str, &[u8])> = (0..n)
        .map(|i| {
            if skip(i) { return ("", &[][..]); }
            let f = &prog.files[i];
            let len = (f.src_len as usize).min(f.src.len());
            (prog.file_paths.get(i).map_or("", |p| p.as_str()), &f.src[..len])
        })
        .collect();
    if chunk > 0 {
        crate::pool::scope(|s| {
            for (out, inp) in fh.chunks_mut(chunk).zip(inputs.chunks(chunk)) {
                s.spawn(move || {
                    for (o, (path, src)) in out.iter_mut().zip(inp) {
                        if !path.is_empty() { *o = crate::crate_image::file_hash(path, src); }
                    }
                });
            }
        });
    }
    let nc = prog.crates.len();
    let mut per: Vec<Sip128> = (0..nc)
        .map(|c| {
            let ci = &prog.crates[c];
            let root = prog.mods.get(ci.root_mod as usize).and_then(|m| prog.file_paths.get(m.file as usize)).map_or("", String::as_str);
            crate::crate_image::fingerprint_head(prog.syms.str(ci.name), root, ci.edition, ci.proc_macro, &ci.cfg.set)
        })
        .collect();
    for (i, f) in fh.iter().enumerate() {
        if prog.front_macro_fragments.contains(&i) { continue; }
        if let Some(&c) = prog.file_crate.get(i) {
            if let Some(h) = per.get_mut(c as usize) {
                h.u128(*f);
            }
        }
    }
    for (h, c) in per.iter_mut().zip(&prog.crates) { h.u128(c.context.fingerprint()); }
    // Macro resolution depends on the crate and its dependency closure only (rustc_resolve
    // scopes since relax 8d070a4f), both already in the fingerprint.
    let mut out = vec![0u128; nc];
    let mut done = vec![false; nc];
    for (c, &k) in known.iter().enumerate().take(nc) { out[c] = k; done[c] = true; }
    fn fp(c: usize, prog: &Program, per: &mut Vec<Sip128>, out: &mut Vec<u128>, done: &mut Vec<bool>, depth: u32) -> u128 {
        if done[c] || depth > 512 {
            return out[c];
        }
        let deps: Vec<u32> = prog.crates[c].deps.iter().map(|d| d.1).filter(|&d| d as usize != c).collect();
        // the dependency crates by name, each once (crate_image::canon_deps: a crate image's
        // identity is known before the load, without the extern crate aliases the sources add)
        let mut named: Vec<(String, u128)> = Vec::with_capacity(deps.len());
        for d in deps {
            let v = fp(d as usize, prog, per, out, done, depth + 1);
            named.push((prog.syms.str(prog.crates[d as usize].name).to_string(), v));
        }
        let named = crate::crate_image::canon_deps(named);
        let mut h = per[c].clone();
        h.u32(named.len() as u32);
        for v in named {
            h.u128(v);
        }
        out[c] = h.finish128();
        done[c] = true;
        out[c]
    }
    for c in 0..nc {
        fp(c, prog, &mut per, &mut out, &mut done, 0);
    }
    out
}

/// Fingerprint one completed crate once all its non-self dependencies have fingerprints. A
/// dependency may have a higher index or still be loading; return None until it is ready. Hash
/// only this crate's files, on a worker, so load-time swapping never rehashes earlier crates.
pub fn loaded_crate_fingerprint(prog: &Program, ci: usize, previous: &[Option<u128>]) -> Option<u128> {
    let c = prog.crates.get(ci)?;
    // Match crate_fingerprints: `extern crate self as name` is not a dependency.
    // Genuine dependency cycles still wait for finish() to hash the completed graph.
    // The dependencies as the preload saw them (the crate image's identity: the restore names
    // its store from these), each bound by its (extern alias, crate name) pair -- not every
    // extern crate the sources added while loading (brotli-decompressor's own
    // `extern crate alloc_no_stdlib as alloc` made its load fingerprint differ from the
    // restore's every run). Without preload records (no front images): the crate's deps.
    let pre = prog.front_dep_names.get(ci).filter(|d| !d.is_empty());
    let deps = match pre {
        Some(names) => names.iter().map(|(alias, name)| {
            let k = c.deps.iter().find(|&&(a, k)| prog.syms.str(a) == alias.as_str()
                && prog.crates.get(k as usize).is_some_and(|d| prog.syms.str(d.name) == name.as_str())).map(|&(_, k)| k)?;
            Some((name.clone(), previous.get(k as usize).copied().flatten()?))
        }).collect::<Option<Vec<_>>>()?,
        None => c.deps.iter().filter(|&&(_, k)| k as usize != ci).map(|&(_, k)| {
            let fp = previous.get(k as usize).copied().flatten()?;
            let dep = prog.crates.get(k as usize)?;
            Some((prog.syms.str(dep.name).to_string(), fp))
        }).collect::<Option<Vec<_>>>()?,
    };
    let deps = crate::crate_image::canon_deps(deps);
    let inputs: Vec<_> = prog.file_crate.iter().enumerate().filter(|(i, k)|
        **k as usize == ci && !prog.front_macro_fragments.contains(i)).map(|(i, _)| {
        let f = &prog.files[i];
        (prog.file_paths[i].as_str(), &f.src[..(f.src_len as usize).min(f.src.len())])
    }).collect();
    let name = prog.syms.str(c.name);
    Some(crate::pool::scope(|s| s.spawn(move || {
        crate::crate_image::fingerprint(name, c.root_path(), c.edition, c.proc_macro, &c.cfg.set,
            inputs.into_iter().map(|(p, b)| crate::crate_image::file_hash(p, b)), &deps, c.context.fingerprint())
    }).join().expect("front fingerprint worker")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nominal_type_id_follows_transitive_nodes_and_survives_span_moves() {
        use crate::crates::{CrateNode, crate_envs};
        let session = std::sync::Arc::new(crate::Session::default());
        let root = "nominal.rs";
        let deps = [(0, "leaf".into())];
        let mid = [(1, "mid".into())];
        let hash = |feature: &str, edition, cfg: &[String], source: &[u8]| {
            let features = [feature.to_string()];
            let node = CrateNode { name: "twin", root, edition, cfg, version: "1", registry: false,
                proc_macro: false, host: false, bin: false, harness: false, env: &[], features: &[], deps: &mid };
            let nodes = [
                CrateNode { name: "leaf", features: &features, deps: &[], ..node },
                CrateNode { name: "mid", deps: &deps, ..node },
                node,
            ];
            let envs = crate_envs(&nodes, &[]).unwrap();
            let mut prog = Program::new(&session);
            prog.sources = std::sync::Arc::new(prog.sources.overlay(root, source.into()));
            let mut set = crate::cfg::CfgSet::host(&session, &[]);
            set.set.extend_from_slice(cfg);
            prog.set_crate_env(crate::preload::crate_key("twin", root, &set), envs[2].clone());
            prog.load_crate("twin", root, edition, set, vec![]).unwrap();
            let d = prog.defs.iter().position(|d| d.kind == crate::program::DefKind::Struct).unwrap();
            let tcx = Tcx::new();
            let t = tcx.tys.intern(TyKind::Adt(DefId(d as u32), tcx.tys.mk_list(&[]), crate::types::RegionArgsId::EMPTY));
            type_hash(&prog, &tcx, t)
        };
        let src = b"pub struct T;";
        let a = hash("a", 2021, &[], src);
        assert_eq!(a, hash("a", 2021, &[], b"// moved\n\npub struct T;"));
        assert_ne!(a, hash("b", 2021, &[], src));
        assert_ne!(a, hash("a", 2024, &[], src));
        assert_ne!(a, hash("a", 2021, &["test".into()], src));
    }

    /// SipHash-2-4-128 reference vectors (key 00..0f, messages 00, 00 01, ...), first entries.
    #[test]
    fn sip128_reference() {
        let k0 = u64::from_le_bytes([0, 1, 2, 3, 4, 5, 6, 7]);
        let k1 = u64::from_le_bytes([8, 9, 10, 11, 12, 13, 14, 15]);
        let want: [[u8; 16]; 2] = [
            [0xa3, 0x81, 0x7f, 0x04, 0xba, 0x25, 0xa8, 0xe6, 0x6d, 0xf6, 0x72, 0x14, 0xc7, 0x55, 0x02, 0x93],
            [0xda, 0x87, 0xc1, 0xd8, 0x6b, 0x99, 0xaf, 0x44, 0x34, 0x76, 0x59, 0x11, 0x9b, 0x22, 0xfc, 0x45],
        ];
        for (n, w) in want.iter().enumerate() {
            let msg: Vec<u8> = (0..n as u8).collect();
            let mut h = Sip128::new_with_rounds(k0, k1, 2, 4);
            h.write(&msg);
            assert_eq!(h.finish128().to_le_bytes(), *w, "vector {}", n);
        }
    }

    /// Streaming in pieces = one write.
    #[test]
    fn sip128_streaming() {
        let data: Vec<u8> = (0..200u32).map(|x| (x * 7 + 3) as u8).collect();
        let one = hash_bytes(&data);
        for cut in [0, 1, 3, 7, 8, 9, 15, 64, 199, 200] {
            let mut h = Sip128::new();
            h.write(&data[..cut]);
            h.write(&data[cut..]);
            assert_eq!(h.finish128(), one, "cut {}", cut);
        }
        // the Hasher's fixed-width writes (a derived Hash's) hash as their bytes would, from
        // every tail position
        use std::hash::Hasher;
        for lead in 0..8usize {
            let mut by_bytes = Sip128::new();
            let mut fixed = Sip128::new();
            by_bytes.write(&data[..lead]);
            fixed.write(&data[..lead]);
            for (k, x) in (0..40u64).map(|k| (k, k.wrapping_mul(0x9e37_79b9_7f4a_7c15))) {
                match k % 6 {
                    0 => { by_bytes.write(&(x as u8).to_le_bytes()); fixed.write_u8(x as u8); }
                    1 => { by_bytes.write(&(x as u16).to_le_bytes()); fixed.write_u16(x as u16); }
                    2 => { by_bytes.write(&(x as u32).to_le_bytes()); fixed.write_u32(x as u32); }
                    3 => { by_bytes.write(&x.to_le_bytes()); fixed.write_u64(x); }
                    4 => { by_bytes.write(&((x as u128) << 64 | k as u128).to_le_bytes()); fixed.write_u128((x as u128) << 64 | k as u128); }
                    _ => { by_bytes.write(&(x as usize).to_le_bytes()); fixed.write_usize(x as usize); }
                }
                assert_eq!(fixed.finish128(), by_bytes.finish128(), "a fixed-width write {k} after {lead} leading bytes");
                by_bytes.write(&x.to_le_bytes());
                fixed.u64(x);
                assert_eq!(fixed.finish128(), by_bytes.finish128(), "Sip128::u64 after write {k}, {lead} leading bytes");
            }
        }
    }
}

/// RELAX_CACHE_FP=1: prints the codegen identity (`codegen_id`, relax-compiler's
/// codegen_id.rs), every crate's fingerprint and the cost (C0 check: identical across runs of the
/// same sources; must stay a few ms).
pub fn report_fingerprints(prog: &Program, codegen_id: u128) {
    if !prog.session.options.verbose { return; }
    let t = std::time::Instant::now();
    let fps = crate_fingerprints(prog);
    let tf = t.elapsed();
    let bytes: usize = prog.files.iter().map(|f| f.src.len()).sum();
    eprintln!(
        "relax cache: codegen id {:032x}; {} crates, {} files, {:.1} MB hashed in {:.2} ms",
        codegen_id,
        fps.len(),
        prog.files.len(),
        bytes as f64 / 1e6,
        tf.as_secs_f64() * 1e3
    );
    let mode = std::env::var("RELAX_CACHE_FP").unwrap_or_default();
    if let Ok(want) = std::env::var("RELAX_CACHE_FP_CRATE") {
        // diagnostics: per-file hashes of one crate (why does a fingerprint differ?)
        for (i, f) in prog.files.iter().enumerate() {
            let c = prog.file_crate.get(i).copied().unwrap_or(u32::MAX) as usize;
            if prog.crates.get(c).map_or(false, |ci| prog.syms.str(ci.name) == want) {
                eprintln!("relax cache: file {} {:032x} src_len {} len {} {}", i, hash_bytes(&f.src), f.src_len, f.src.len(), prog.file_paths.get(i).map_or("", |p| p.as_str()));
            }
        }
    }
    if mode == "all" || mode == "features" {
        for (c, fp) in fps.iter().enumerate() {
            let ci = &prog.crates[c];
            if mode == "features" {
                let mut f: Vec<&str> = ci.cfg.set.iter().map(|x| x.as_str()).collect();
                f.sort_unstable();
                let deps: Vec<String> = ci.deps.iter().map(|(n, d)| format!("{}={}", prog.syms.str(*n), prog.syms.str(prog.crates[*d as usize].name))).collect();
                eprintln!("relax cache: crate {:032x} {} [{}] deps [{}]", fp, prog.syms.str(ci.name), f.join(" "), deps.join(" "));
            } else {
                eprintln!("relax cache: crate {:032x} {}", fp, prog.syms.str(ci.name));
            }
        }
    }
}


// rustc_type_ir/src/const_kind.rs:21: hashes contain structure, never arena ids.
fn const_into(prog: &Program, tcx: &Tcx, ct: crate::consts::Const, h: &mut Sip128, depth: u32) {
    use crate::consts::{ConstKind, GenericArg, AliasConstKind, ValTreeKind};
    if depth > 200 { h.u8(0xff); return; }
    match tcx.tys.const_kind(ct) {
        ConstKind::Param(p) => { h.u8(0); h.u32(p.index); }
        ConstKind::Bound(d, b) => { h.u8(1); h.u32(d); h.u32(b.var.0); }
        ConstKind::Placeholder(p) => { h.u8(2); h.u32(p.universe.0); h.u32(p.bound.var.0); }
        ConstKind::Alias(rigid, alias) => {
            h.u8(3); h.u8(rigid as u8);
            h.u8(match alias.kind { AliasConstKind::Projection { .. } => 0, AliasConstKind::InherentSelf { .. } => 1,
                AliasConstKind::InherentImpl { .. } => 2, AliasConstKind::Free { .. } => 3, AliasConstKind::Anon { .. } => 4 });
            def_ident(prog, alias.kind.def_id(), h);
            h.u32(tcx.tys.list(alias.args).len() as u32);
            for arg in tcx.tys.list(alias.args) {
                match *arg {
                    GenericArg::Type(ty) => { h.u8(0); type_into(prog, tcx, ty, h, depth + 1); }
                    GenericArg::Const(ct) => { h.u8(1); const_into(prog, tcx, ct, h, depth + 1); }
                    GenericArg::Lifetime(region) => {
                        h.u8(2);
                        match tcx.tys.region_kind(region) {
                            crate::types::RegionKind::ReErased => h.u8(0),
                            crate::types::RegionKind::ReBound(d, b) => { h.u8(1); h.u32(d); h.u32(b.0); }
                            _ => panic!("free region in codegen constant hash"),
                        }
                    }
                }
            }
        }
        ConstKind::Value(value) => {
            h.u8(4); type_into(prog, tcx, value.ty, h, depth + 1);
            match value.valtree.kind(&tcx.tys) {
                ValTreeKind::Leaf(scalar) => { h.u8(0); h.u8(scalar.size()); let bits = scalar.to_bits(scalar.size()); h.u64(bits as u64); h.u64((bits >> 64) as u64); }
                ValTreeKind::Branch(fields) => {
                    h.u8(1); h.u32(fields.len() as u32);
                    for &ct in fields { const_into(prog, tcx, ct, h, depth + 1); }
                }
            }
        }
        ConstKind::Error => h.u8(5),
        ConstKind::Infer(_) => panic!("unresolved const in stable hash"),
    }
}
