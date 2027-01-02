//! Resolved name graph checkpoint. No collection, import resolution or body parsing on restore.
use super::*;
use crate::crate_image::{Codec, Decode, FileMeta};
use std::sync::{Arc, OnceLock};

// Same-build data: the definition is Copy and contains only enums and integer IDs.
unsafe impl crate::image::Pod for Def {}

/// The id of a collected Program image's last component, its late names
const LATE_NAMES: u32 = 0x4c41_5445;

crate::collected_fields!(Def, kind, name, parent, file, item, sub, is_pub, krate, scope);

fn put_sym_def_map(map: &SymMap, w: &mut Vec<u8>) {
    let mut entries: Vec<(Sym, DefId)> = map.iter().map(|(&k, &v)| (k, v)).collect();
    entries.sort_unstable_by_key(|&(k, _)| k);
    crate::collected::put_var(w, entries.len() as u64);
    let mut prev_k = 0u32;
    let mut prev_v = 0u32;
    for (k, v) in entries {
        crate::collected::put_var(w, (k - prev_k) as u64);
        crate::collected::put_var(w, crate::collected::zz32(v.0.wrapping_sub(prev_v)));
        prev_k = k;
        prev_v = v.0;
    }
}

fn get_sym_def_map(r: &mut Decode<'_>) -> Option<SymMap> {
    let n = usize::try_from(crate::collected::get_var(r)?).ok()?;
    if n > r.bytes.len() { return None; }
    let mut map = SymMap::default();
    map.reserve(n);
    let mut prev_k = 0u32;
    let mut prev_v = 0u32;
    for _ in 0..n {
        let dk = u32::try_from(crate::collected::get_var(r)?).ok()?;
        let dv = crate::collected::unzz32(crate::collected::get_var(r)?);
        let k = prev_k.checked_add(dk)?;
        let v = prev_v.wrapping_add(dv);
        map.insert(k, DefId(v));
        prev_k = k;
        prev_v = v;
    }
    Some(map)
}

impl Codec for Module {
    fn put(&self, w: &mut Vec<u8>) {
        let flags = (self.lexical_parent.is_some() as u8)
            | ((self.parent_mod.is_some() as u8) << 1)
            | ((!self.types.is_empty() as u8) << 2)
            | ((!self.values.is_empty() as u8) << 3)
            | ((!self.macros().is_empty() as u8) << 4)
            | ((!self.globs().is_empty() as u8) << 5)
            | ((!self.anon_traits().is_empty() as u8) << 6)
            | ((self.extra.as_ref().is_some_and(|e| !e.import_pub.is_empty()) as u8) << 7);
        flags.put(w);
        crate::collected::put_var(w, self.def.0 as u64);
        if let Some(lp) = self.lexical_parent { crate::collected::put_var(w, lp as u64); }
        crate::collected::put_var(w, self.normal as u64);
        if let Some(pm) = self.parent_mod { crate::collected::put_var(w, pm as u64); }
        crate::collected::put_var(w, self.krate as u64);
        crate::collected::put_var(w, self.file as u64);
        if !self.types.is_empty() { put_sym_def_map(&self.types, w); }
        if !self.values.is_empty() { put_sym_def_map(&self.values, w); }
        if let Some(e) = &self.extra {
            if flags & 16 != 0 { put_sym_def_map(&e.macros, w); }
            if flags & 32 != 0 { e.globs.put(w); }
            if flags & 64 != 0 { e.anon_traits.put(w); }
            if flags & 128 != 0 { e.import_pub.put(w); e.import_vis.put(w); }
        }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        let flags = u8::get(r)?;
        let def = DefId(u32::try_from(crate::collected::get_var(r)?).ok()?);
        let lexical_parent = if flags & 1 != 0 { Some(u32::try_from(crate::collected::get_var(r)?).ok()?) } else { None };
        let normal = u32::try_from(crate::collected::get_var(r)?).ok()?;
        let parent_mod = if flags & 2 != 0 { Some(u32::try_from(crate::collected::get_var(r)?).ok()?) } else { None };
        let krate = u32::try_from(crate::collected::get_var(r)?).ok()?;
        let file = u32::try_from(crate::collected::get_var(r)?).ok()?;
        let types = if flags & 4 != 0 { get_sym_def_map(r)? } else { Default::default() };
        let values = if flags & 8 != 0 { get_sym_def_map(r)? } else { Default::default() };
        let extra = if flags & (16 | 32 | 64 | 128) != 0 {
            let mut e = Box::<ModExtra>::default();
            if flags & 16 != 0 { e.macros = get_sym_def_map(r)?; }
            if flags & 32 != 0 { e.globs = Codec::get(r)?; }
            if flags & 64 != 0 { e.anon_traits = Codec::get(r)?; }
            if flags & 128 != 0 { e.import_pub = Codec::get(r)?; e.import_vis = Codec::get(r)?; }
            Some(e)
        } else { None };
        Some(Self { def, lexical_parent, normal, parent_mod, krate, file, types, values, extra })
    }
}

impl Codec for ImplData {
    fn put(&self, w: &mut Vec<u8>) {
        crate::collected::put_var(w, self.def.0 as u64);
        crate::collected::put_var(w, self.file as u64);
        crate::collected::put_var(w, self.item.0 as u64);
        crate::collected::put_var(w, self.module as u64);
        crate::collected::put_var(w, self.items.len() as u64);
        let mut prev = self.def.0;
        for &d in &self.items {
            crate::collected::put_var(w, crate::collected::zz32(d.0.wrapping_sub(prev)));
            prev = d.0;
        }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        let def = DefId(u32::try_from(crate::collected::get_var(r)?).ok()?);
        let file = u32::try_from(crate::collected::get_var(r)?).ok()?;
        let item = ItemId(u32::try_from(crate::collected::get_var(r)?).ok()?);
        let module = u32::try_from(crate::collected::get_var(r)?).ok()?;
        let n = usize::try_from(crate::collected::get_var(r)?).ok()?;
        if n > r.bytes.len() { return None; }
        let mut items = Vec::with_capacity(n);
        let mut prev = def.0;
        for _ in 0..n {
            let cur = prev.wrapping_add(crate::collected::unzz32(crate::collected::get_var(r)?));
            items.push(DefId(cur));
            prev = cur;
        }
        Some(Self { def, file, item, module, items })
    }
}

impl Codec for Import {
    fn put(&self, w: &mut Vec<u8>) {
        let flags = (self.global as u8)
            | ((self.glob as u8) << 1)
            | ((self.is_pub as u8) << 2)
            | ((self.done as u8) << 3)
            | ((self.ext as u8) << 4)
            | ((self.bind.is_some() as u8) << 5);
        flags.put(w);
        self.bound.put(w);
        crate::collected::put_var(w, self.module as u64);
        crate::collected::put_var(w, self.file as u64);
        crate::collected::put_var(w, self.pos as u64);
        if let Some(bind) = self.bind { crate::collected::put_var(w, bind as u64); }
        crate::collected::put_var(w, self.segs.len() as u64);
        for &(kind, sym) in &self.segs {
            let tag = match kind {
                SegKind::Ident => 0u64, SegKind::SelfValue => 1, SegKind::SelfType => 2,
                SegKind::Super => 3, SegKind::Crate => 4,
            };
            crate::collected::put_var(w, ((sym as u64) << 3) | tag);
        }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        let flags = u8::get(r)?;
        if flags & !0x3f != 0 { return None; }
        let bound = u8::get(r)?;
        let module = u32::try_from(crate::collected::get_var(r)?).ok()?;
        let file = u32::try_from(crate::collected::get_var(r)?).ok()?;
        let pos = u32::try_from(crate::collected::get_var(r)?).ok()?;
        let bind = if flags & 32 != 0 { Some(u32::try_from(crate::collected::get_var(r)?).ok()?) } else { None };
        let n = usize::try_from(crate::collected::get_var(r)?).ok()?;
        if n > r.bytes.len() { return None; }
        let mut segs = Vec::with_capacity(n);
        for _ in 0..n {
            let v = crate::collected::get_var(r)?;
            let kind = match v & 7 {
                0 => SegKind::Ident, 1 => SegKind::SelfValue, 2 => SegKind::SelfType,
                3 => SegKind::Super, 4 => SegKind::Crate, _ => return None,
            };
            let sym = u32::try_from(v >> 3).ok()?;
            segs.push((kind, sym));
        }
        Some(Self {
            module, global: flags & 1 != 0, segs, bind, glob: flags & 2 != 0,
            is_pub: flags & 4 != 0, done: flags & 8 != 0, file, pos, ext: flags & 16 != 0, bound,
        })
    }
}

/// Binding tables read in place from the image (ImageMap).
macro_rules! tables { ($op:ident) => { $op!(block_mods, block_owner, item_defs, node_id_to_def_id, legacy_const_args, def_id_to_node_id, impl_trait_in_trait_data, associated_types_for_impl_traits, opaque_to_rpitit, opaque_types_defined_by, trait_item_def_id, def_disambiguators, child_definitions); }; }
/// Record lists read in place from the image (ImageVec).
macro_rules! lists { ($op:ident) => { $op!(mods, impls, imports, variants, traits, file_blocks); }; }

#[derive(Clone, Copy)]
pub(super) struct Start {
    defs: usize, mods: usize, variants: usize, impls: usize, traits: usize,
    imports: usize, files: usize, lines: usize,
}
crate::collected_fields!(Start, defs, mods, variants, impls, traits, imports, files, lines);

/// What a retained prefix loses to its dropped on-demand definitions and gets back when the
/// suffix resolves: the traits and impls (indices) whose RPITIT items are synthesized again,
/// the owners whose legacy const arguments are lowered again, each parent's first dropped
/// AnonConst ordinal, and the retained definitions the declaration tables must collect again.
#[derive(Default)]
pub(crate) struct Relink {
    pub traits: Vec<usize>,
    pub impls: Vec<usize>,
    pub owners: Vec<DefId>,
    ordinals: Vec<(DefId, u32)>,
    fns: Vec<DefId>,
    defs: Vec<DefId>,
}

impl Program {
    pub(super) fn mark_collected_start(&mut self) {
        self.collected_starts.push(Start { defs: self.defs.len(), mods: self.mods.len(),
            variants: self.variants.len(), impls: self.impls.len(), traits: self.traits.len(),
            imports: self.imports.len(), files: self.files.len(), lines: self.lines_loaded });
    }

    /// Verification uses the same symbol numbering, but independently parses/collects every
    /// definition and resolves every binding. Symbols are opaque identities, not queries.
    pub fn seed_collected_symbols(&mut self, saved: &Self) {
        self.syms = Interner::default();
        self.anon_def_names = Default::default();
        for s in saved.syms.names() { self.syms.intern(s); }
        for s in saved.syms.late_names() { self.syms.intern_late(s); }
    }

    /// The on-demand definitions of the retained crates that sit after the suffix start
    /// (Program::retain_collected_prefix drops them with the suffix): which are they, and what
    /// must be linked or lowered again so the suffix's resolve recreates them. None: a
    /// definition of a retained crate after the start that is not one of them.
    fn on_demand_tail(&self, crates: usize, start: usize) -> Option<Relink> {
        let mut relink = Relink::default();
        for (i, d) in self.defs.get(start..)?.iter().enumerate() {
            if (d.krate as usize) >= crates { continue; }
            let id = DefId((start + i) as u32);
            match d.kind {
                // a legacy const generic argument (def_collector::lower_legacy_const_owners), created
                // for an owner of the crate once all crates are loaded
                DefKind::AnonConst => {
                    if !matches!(self.def_id_to_node_id.get(&id), Some((_, crate::def_collector::NodeId::AnonConst(_)))) { return None; }
                    let mut owner = d.parent;
                    while owner != NO_DEF && !self.legacy_const_args.contains_key(&owner) { owner = self.def(owner).parent; }
                    if owner == NO_DEF || (owner.0 as usize) >= start
                        || !self.legacy_const_args.get(&owner)?.children.iter().any(|(_, c)| *c == id) { return None; }
                    relink.owners.push(owner);
                    // the parent's ordinal counter goes back to its first dropped child
                    match relink.ordinals.iter_mut().find(|(p, _)| *p == d.parent) {
                        Some((_, first)) => *first = (*first).min(d.sub),
                        None => relink.ordinals.push((d.parent, d.sub)),
                    }
                }
                // a return-position `impl Trait` in a trait or impl method (assoc.rs), synthesized
                // after resolve for the traits and impls of the crate
                DefKind::AssocTy => {
                    let fn_def = match self.impl_trait_in_trait_data.get(&id)? {
                        crate::assoc::ImplTraitInTraitData::Trait { fn_def_id, .. }
                        | crate::assoc::ImplTraitInTraitData::Impl { fn_def_id } => *fn_def_id,
                    };
                    let parent = self.def(d.parent);
                    if (d.parent.0 as usize) >= start || (fn_def.0 as usize) >= start { return None; }
                    match parent.kind {
                        DefKind::Trait => relink.traits.push(parent.sub as usize),
                        DefKind::Impl => relink.impls.push(parent.sub as usize),
                        _ => return None,
                    }
                    relink.fns.push(fn_def);
                    relink.defs.push(d.parent);
                }
                _ => return None,
            }
        }
        for v in [&mut relink.traits, &mut relink.impls] { v.sort_unstable(); v.dedup(); }
        for v in [&mut relink.owners, &mut relink.fns, &mut relink.defs] { v.sort_unstable_by_key(|d| d.0); v.dedup(); }
        Some(relink)
    }

    /// Reuse a certified dependency prefix after a leaf (or dependent suffix) changes.
    /// Its IDs remain stable; only new crates pass through the ordinary loader/collector.
    /// The definitions of the retained crates that the whole build creates after all crates
    /// (legacy const generic arguments, RPITIT items) go with the suffix and are created
    /// again by its resolve in the same order (Relink), with the ids a fresh build gives them.
    pub fn retain_collected_prefix(&mut self, crates: usize) -> Option<usize> {
        crate::def_collector::flush_new_defs(self);
        let s = *self.collected_starts.get(crates)?;
        let no = |why: &str| { if crate::preload::trace() { eprintln!("relax collected: prefix of {crates} crates not retained: {why}"); } };
        if s.mods > self.mods.len() || self.mods.iter().skip(s.mods).any(|m| (m.krate as usize) < crates) { no("a module of a retained crate after the suffix start"); return None; }
        if self.file_crate.get(s.files..)?.iter().any(|k| (*k as usize) < crates) {
            if crate::preload::trace() {
                let late: Vec<_> = self.file_crate[s.files..].iter().enumerate().filter(|(_, k)| (**k as usize) < crates).take(5).map(|(i, _)| self.file_paths[s.files + i].clone()).collect();
                eprintln!("relax collected: late files of retained crates: {late:?}");
            }
            no("a file of a retained crate after the suffix start"); return None;
        }
        let Some(relink) = self.on_demand_tail(crates, s.defs) else {
            if crate::preload::trace() {
                let bad: Vec<_> = self.defs.get(s.defs..).unwrap_or_default().iter().filter(|d| (d.krate as usize) < crates).take(5).map(|d| format!("{:?} {}", d.kind, self.syms.str(d.name))).collect();
                eprintln!("relax collected: tail definitions of retained crates: {bad:?}");
            }
            no("on-demand tail"); return None;
        };
        let names: crate::fxhash::HashSet<String> = self.crates[..crates].iter().map(|c| self.syms.str(c.name).to_string()).collect();
        // A library and its binary can share a name; their macro-table shadowing requires
        // the ordinary loader if either changes.
        if let Some(c) = self.crates[crates..].iter().find(|c| names.contains(self.syms.str(c.name))) {
            no(&format!("a name shared with a dropped crate: {}", self.syms.str(c.name))); return None;
        }
        // (a table keyed by the definitions or files drops the dropped ones without decoding the
        // retained rows of its image: ImageMap::remove_from; the retained crates' on-demand tail
        // goes by its definitions' own rows)
        let tail: Vec<DefId> = (s.defs..self.defs.len()).map(|i| DefId(i as u32)).filter(|&d| (self.def(d).krate as usize) < crates).collect();
        self.node_id_to_def_id.remove_from((s.files as u128) << 35);
        for &t in &tail {
            if let Some(&node) = self.def_id_to_node_id.get(&t) {
                if self.node_id_to_def_id.get(&node) == Some(&t) { self.node_id_to_def_id.remove(&node); }
            }
        }
        self.legacy_const_args.remove_from(s.defs as u128);
        for owner in &relink.owners { self.legacy_const_args.remove(owner); }
        Arc::make_mut(&mut self.legacy_const_attrs).retain(|d, _| (d.0 as usize) < s.defs);
        self.def_id_to_node_id.remove_from(s.defs as u128);
        let kept = |d: &DefId| (d.0 as usize) < s.defs;
        self.impl_trait_in_trait_data.remove_from(s.defs as u128);
        self.associated_types_for_impl_traits.remove_from(s.defs as u128);
        for f in &relink.fns {
            if self.associated_types_for_impl_traits.get(f).is_some_and(|v| !v.iter().all(kept)) { self.associated_types_for_impl_traits.remove(f); }
        }
        self.opaque_to_rpitit.retain(|d, v| kept(d) && kept(v));
        self.opaque_types_defined_by.retain(|d, v| { v.retain(kept); kept(d) });
        self.trait_item_def_id.retain(|d, v| kept(d) && kept(v));
        // the dropped items leave their trait's and impl's lists; the resolve of the suffix
        // synthesizes them again
        for &ti in &relink.traits { self.traits.get_mut(ti)?.retain(kept); }
        for &ii in &relink.impls { self.impls.get_mut(ii)?.items.retain(kept); }
        self.repeat_expr_counts.remove_from(s.defs as u128);
        self.collected_definitions.remove_from(s.defs as u128);
        self.legacy_call_names.truncate(s.defs);
        self.def_disambiguators.remove_from((s.defs as u128) << 39);
        for &(parent, first) in &relink.ordinals {
            let key = (parent, DefKind::AnonConst, None);
            if first == 0 { self.def_disambiguators.remove(&key); } else { self.def_disambiguators.insert(key, first); }
        }
        // (child keys lead with the parent: ImageKey of (DefId, DefKind, Option<Sym>, u32))
        self.child_definitions.remove_from((s.defs as u128) << 71);
        self.body_defs.truncate(s.defs);
        let mut parents: Vec<DefId> = tail.iter().map(|&t| self.def(t).parent).filter(|&p| p != NO_DEF && (p.0 as usize) < s.defs).collect();
        parents.sort_unstable_by_key(|p| p.0); parents.dedup();
        for p in parents {
            self.child_definitions.remove_in((p.0 as u128) << 71, ((p.0 as u128) + 1) << 71, |_, child| (child.0 as usize) >= s.defs);
        }
        self.crates.truncate(crates);
        self.load_recipe.truncate(crates);
        self.collected_starts.truncate(crates);
        self.defs = match std::mem::take(&mut self.defs) {
            crate::arena::Arena::Mapped(a) => crate::arena::Arena::Mapped(&a[..s.defs]),
            crate::arena::Arena::Owned(mut a) => { a.truncate(s.defs); a.into() },
        };
        self.mods.truncate(s.mods); self.variants.truncate(s.variants);
        self.impls.truncate(s.impls); self.traits.truncate(s.traits); self.imports.truncate(s.imports);
        self.files.truncate(s.files);
        self.recount_lazy_files();
        self.file_pre_defs.retain(|&f, _| (f as usize) < s.files);
        self.rsim_ext_cache.retain(|&m, _| (m as usize) < s.mods);
        self.file_paths.truncate(s.files);
        self.file_crate.truncate(s.files); self.file_blocks.truncate(s.files);
        self.global_asms.retain(|&(f, _, m)| (f as usize) < s.files && (m as usize) < s.mods);
        self.lines_loaded = s.lines;
        self.reload = OnceLock::new();
        // Every mod >= s.mods belongs to a dropped crate (checked above), so no retained
        // file < s.files owns a dropped block mod; `remove_from` drops the suffix without
        // decoding the retained rows of `block_mods`.
        self.block_mods.remove_from((s.files as u128) << 32);
        self.block_owner.remove_from(s.mods as u128);
        self.item_defs.remove_from((s.files as u128) << 32);
        self.imports_of_module.retain(|m, _| (*m as usize) < s.mods);
        self.part_interned.get_mut().ok()?.retain(|(f, _)| (*f as usize) < s.files);
        self.front_ahead.truncate(crates); self.front_restored.truncate(crates);
        self.front_dep_names.truncate(crates); self.front_probes.truncate(crates);
        self.front_macro_fragments.retain(|f| *f < s.files);
        // the lazy selection's state of the dropped crates (a restored image may carry it)
        self.skipped_files.retain(|m, _| (*m as usize) < s.mods);
        self.deferred_imports.retain(|(i, _)| (*i as usize) < s.imports);
        self.deferred_waits.retain(|m, w| { w.retain(|x| (*x as usize) < s.mods); (*m as usize) < s.mods });
        self.deferred_binds.retain(|(m, _), w| { w.retain(|x| (*x as usize) < s.mods); (*m as usize) < s.mods });
        let table = Arc::make_mut(&mut self.macros);
        table.clear_lookup_cache();
        Arc::make_mut(&mut table.defs).retain(|_, defs| { defs.retain(|d| d.krate.is_empty() || names.contains(&d.krate)); !defs.is_empty() });
        table.aliases.retain(|k, _| names.contains(k));
        table.macro_use.retain(|k, _| names.contains(k));
        table.crates.retain(|k, _| names.contains(k.split('\u{1}').next().unwrap_or(k)));
        table.exp_uses.retain(|k, _| names.contains(k)); table.sealed.retain(|k| names.contains(k));
        self.record_front = true;
        // the suffix crates load into an unresolved program, as at a cold load (run.rs resolves
        // after the last one): with imports_done left set, every define() of the suffix cleared
        // scope_cache, each clear retiring a 512 KB table until a quiescent point -- an app-edit
        // relaunch (48 crates collected again under lazy) grew to 16 GB and was OOM-killed
        self.imports_done = false;
        self.collected_relink = Some(relink);
        Some(s.defs)
    }

    /// The suffix's resolve is about to link and lower the dropped definitions again: what is
    /// left is what the declaration tables must collect again (`collected_recollect`).
    pub(crate) fn take_collected_relink(&mut self) -> Relink {
        let relink = self.collected_relink.take().unwrap_or_default();
        self.collected_recollect = relink.fns.iter().chain(&relink.defs).copied().collect();
        self.collected_recollect.sort_unstable_by_key(|d| d.0);
        relink
    }

    pub fn verify_collected(&self, rebuilt: &Self) {
        macro_rules! compare { ($($f:ident),+) => { $(
            assert!(crate::crate_image::encode(&self.$f) == crate::crate_image::encode(&rebuilt.$f),
                "collected Program {} differs", stringify!($f));
        )+ }; }
        assert!(self.syms.names().eq(rebuilt.syms.names()), "collected symbols differ");
        compare!(file_paths, file_crate, defs, mods, variants, impls, traits, imports,
            block_mods, block_owner, item_defs, prim_defs, prelude_crate, imports_of_module, file_blocks, node_id_to_def_id, legacy_const_args, legacy_const_attrs, def_id_to_node_id, impl_trait_in_trait_data, associated_types_for_impl_traits, opaque_to_rpitit, opaque_types_defined_by, trait_item_def_id, repeat_expr_counts, collected_definitions, def_disambiguators, child_definitions);
        assert!(self.global_asms == rebuilt.global_asms, "collected Program global_asms differ");
        assert_eq!(self.crates.len(), rebuilt.crates.len(), "collected crate count");
        for (a, b) in self.crates.iter().zip(&rebuilt.crates) {
            assert_eq!((a.name, a.root_mod, a.edition, &a.deps, &a.cfg.set, a.proc_macro, &a.root_path, a.node()),
                (b.name, b.root_mod, b.edition, &b.deps, &b.cfg.set, b.proc_macro, &b.root_path, b.node()), "collected crate");
        }
        for (i, (a, b)) in self.files.iter().zip(&rebuilt.files).enumerate() {
            assert_eq!(a.source_hash(&self.file_paths[i]), b.source_hash(&rebuilt.file_paths[i]), "collected file identity");
        }
    }

    /// Checkpoints only a completed immutable boot. Runtime body/lookup caches stay lazy.
    /// The lazy selection's state goes with it: the modules whose files are still skipped and
    /// the imports waiting on them, so a restored program loads them later (post-boot loader,
    /// completion race) exactly as the boot that recorded it would have.
    pub fn collected_image(&self) -> Option<Vec<u8>> {
        Some(self.collected_writer()?.finish())
    }

    pub fn collected_writer(&self) -> Option<crate::image::Writer<'_>> {
        self.collected_writer_with(&|| false)
    }

    /// `stop`: asked every 256 files and between the tables; yes drops the image (None) -- an
    /// encode under a front read gives way to a waiting writer.
    pub fn collected_writer_with(&self, stop: &dyn Fn() -> bool) -> Option<crate::image::Writer<'_>> {
        debug_assert!(self.new_defs.is_empty(), "definitions the tables lack");
        if !self.imports_done || !self.errors.is_empty() || !self.pending_macs.is_empty() {
            if crate::preload::trace() { eprintln!("relax collected: Program not recordable: imports {}, errors {}, macros {}", self.imports_done, self.errors.len(), self.pending_macs.len()); if let Some(e) = self.errors.first() { eprintln!("relax collected: first program error: {e}"); } }
            return None;
        }
        // Certify record relationships once, when publishing. The reader verifies the
        // immutable image checksum and its input certificate, not every definition again.
        if self.crates.iter().any(|c| c.root_mod as usize >= self.mods.len())
            || self.defs.iter().any(|d| d.krate as usize >= self.crates.len()
                || d.scope as usize >= self.mods.len() || d.file as usize >= self.files.len()
                || (d.parent != NO_DEF && d.parent.0 as usize >= self.defs.len())) { return None; }
        let mut w = Vec::new();
        8u32.put(&mut w);
        self.crates.len().put(&mut w);
        for c in &self.crates {
            c.name.put(&mut w); c.root_mod.put(&mut w); c.edition.put(&mut w);
            c.deps.put(&mut w); c.cfg.set.put(&mut w); c.proc_macro.put(&mut w);
            c.root_path.put(&mut w); c.context.fingerprint().put(&mut w);
        }
        macro_rules! put { ($($f:ident),+) => { $(self.$f.put(&mut w);)+ }; }
        put!(collected_starts, lines_loaded);
        // Standalone loaders leave the interface prefix at usize::MAX (all files).
        // Persist its concrete length; the image's counts are bounded u32 values.
        self.boot_files.min(self.files.len()).put(&mut w);
        put!(file_paths, file_crate, prim_defs, prelude_crate,
            imports_of_module, front_dep_names, front_probes, front_macro_fragments,
            part_interned, deferred_imports, deferred_waits, deferred_binds, legacy_const_attrs);
        let skipped: Vec<(u32, (String, (String, bool)))> = self.skipped_files.iter()
            .map(|(m, (path, dir, mod_rs))| (*m, (path.clone(), (dir.clone(), *mod_rs)))).collect();
        skipped.put(&mut w);
        // the `global_asm!` items: collection found them, a restore runs no collection
        let asms: Vec<(u32, (crate::ast::ItemId, u32))> = self.global_asms.iter().map(|&(f, i, m)| (f, (i, m))).collect();
        asms.put(&mut w);
        self.files.len().put(&mut w);
        for (i, f) in self.files.iter().enumerate() {
            if i % 256 == 255 && stop() { return None; }
            f.source_hash(&self.file_paths[i]).put(&mut w);
            // the ids of the tables above are this parse's: a restore maps an image of it only
            f.numbering().put(&mut w);
            f.edition.put(&mut w); f.src_len.put(&mut w); f.token_input.put(&mut w);
            // length-prefixed: a restore keeps it encoded until a body parse needs it
            let lazy = crate::crate_image::encode(&f.lazy);
            lazy.len().put(&mut w); w.extend_from_slice(&lazy);
        }
        let mut image = crate::image::Writer::default();
        image.add_bytes(0, w);
        match &self.defs {
            crate::arena::Arena::Mapped(defs) => image.add_mapped(1, defs),
            crate::arena::Arena::Owned(defs) => image.add(1, defs),
        }
        if stop() { return None; }
        self.macros.write_image(&mut image, 2);
        self.syms.write_image(&mut image, 3);
        let mut id = 6;
        let tr = std::env::var_os("RELAX_COLLECTED_TRACE").is_some();
        let mut t = std::time::Instant::now();
        let mut lap = |what: &str| if tr { eprintln!("program-writer: {what} {:.1} ms", t.elapsed().as_secs_f64() * 1e3); t = std::time::Instant::now(); };
        lap("head, files, macros, syms");
        macro_rules! table { ($($f:ident),+) => { $(self.$f.write_image_with(&mut image, &mut id, stop)?; lap(stringify!($f));)+ }; }
        tables!(table);
        macro_rules! list { ($($f:ident),+) => { $(self.$f.write_image_with(&mut image, &mut id, stop)?; lap(stringify!($f));)+ }; }
        lists!(list);
        self.repeat_expr_counts.write_image(&mut image, &mut id);
        self.collected_definitions.write_image(&mut image, &mut id);
        // the late names last: a body parsed meanwhile (a lazy compile beside a capture under a
        // front read) interns its expansions' names and marks its part interned, which the head
        // above records; its names are here then too. The list only grows: a longer one is harmless.
        let mut names = Vec::new();
        let late = self.syms.late_names();
        late.len().put(&mut names);
        for s in late {
            s.len().put(&mut names);
            names.extend_from_slice(s.as_bytes());
        }
        image.add_bytes(LATE_NAMES, names);
        Some(image)
    }

    /// The running program's heap tables become views of `bytes`, the collected Program image
    /// written from them (`collected_writer`), as a warm restore's are: the heap copies are
    /// moved to `retired` (the caller drops them outside its locks) and an entry decodes on first use. A table that changed since it was written (or
    /// whose entry count differs) stays as it is. `note` hears each table's outcome. Needs
    /// exclusive access to the program, like any mutation.
    pub fn adopt_collected(&mut self, bytes: &'static [u8], retired: &mut Vec<Box<dyn Send>>, mut note: impl FnMut(&'static str, crate::collected::Adopt)) -> Option<()> {
        let image = crate::image::Reader::new(bytes)?;
        // the definition array: the image's rows, if they are the same definitions
        let mapped: &'static [Def] = image.slice(1, 1)?;
        let same = |a: &Def, b: &Def| a.kind == b.kind && a.name == b.name && a.parent == b.parent && a.file == b.file
            && a.item == b.item && a.sub == b.sub && a.is_pub == b.is_pub && a.krate == b.krate && a.scope == b.scope;
        note("defs", if self.defs.is_mapped() { crate::collected::Adopt::Mapped }
            else if self.defs.len() != mapped.len() || !self.defs.iter().zip(mapped).all(|(a, b)| same(a, b)) { crate::collected::Adopt::Mismatch }
            else {
                let n = mapped.len();
                if let crate::arena::Arena::Owned(old) = std::mem::replace(&mut self.defs, crate::arena::Arena::Mapped(mapped)) { retired.push(Box::new(old)); }
                crate::collected::Adopt::Adopted(n)
            });
        let (mut k, mut id) = (6, 6);
        macro_rules! table { ($($f:ident),+) => { $({
            let t = crate::collected::ImageMap::read_image(&image, &mut k, &mut id)?;
            note(stringify!($f), self.$f.adopt(t, retired));
        })+ }; }
        tables!(table);
        macro_rules! list { ($($f:ident),+) => { $({
            let t = crate::collected::ImageVec::read_image(&image, &mut k, &mut id)?;
            note(stringify!($f), self.$f.adopt(t, retired));
        })+ }; }
        lists!(list);
        let t = crate::collected::ImageSet::read_image(&image, &mut k, &mut id)?;
        note("repeat_expr_counts", self.repeat_expr_counts.adopt(t, retired));
        let t = crate::collected::ImageSet::read_image(&image, &mut k, &mut id)?;
        note("collected_definitions", self.collected_definitions.adopt(t, retired));
        // (then the late names)
        (k + 1 == image.len()).then_some(())
    }

    /// As `restore_collected_batch`, its files restored one by one in file order: `file(index,
    /// crate, the crate's cfg, metadata)`.
    pub fn restore_collected(
        session: &Arc<crate::Session>, bytes: &'static [u8], pre: &[crate::preload::PreCrate],
        mut file: impl FnMut(usize, u32, &CfgSet, &mut FileMeta) -> Option<ParsedFile>,
    ) -> Option<Self> {
        Self::restore_collected_batch(session, bytes, pre, |crates, metas| {
            metas.into_iter().enumerate().map(|(i, (k, mut meta))| Some(Arc::new(file(i, k, &crates[k as usize].cfg, &mut meta)?))).collect()
        })
    }

    /// The program of a collected image. `files` restores all its files at once: it gets the
    /// crates and, per file in file order, its crate (an index into them) and its metadata, and
    /// gives the parsed files in that order (None: one did not restore, and neither does the
    /// program). The caller may restore them on several threads. An image holds no crate's graph
    /// node environment: the caller gives the restored crates theirs (Program::set_crate_env).
    pub fn restore_collected_batch(
        session: &Arc<crate::Session>, bytes: &'static [u8], pre: &[crate::preload::PreCrate],
        files: impl FnOnce(&[CrateInfo], Vec<(u32, FileMeta)>) -> Option<Vec<Arc<ParsedFile>>>,
    ) -> Option<Self> {
        let started = std::time::Instant::now();
        let phase = |name: &str| if crate::preload::trace() {
            eprintln!("relax collected: Program {} at {:.1} ms", name, started.elapsed().as_secs_f64() * 1e3);
        };
        let image = crate::image::Reader::new(bytes)?;
        let mut r = Decode::new(image.bytes(0, 0)?);
        if u32::get(&mut r)? != 8 { return None; }
        let mut p = Program::new(session);
        p.syms = Interner::from_image(&image, 3, 3)?;
        // the late names are the image's last component (collected_writer_with)
        let mut late = Decode::new(image.bytes(image.len().checked_sub(1)?, LATE_NAMES)?);
        for s in Vec::<String>::get(&mut late)? { p.syms.intern_late(&s); }
        if !late.bytes.is_empty() { return None; }
        phase("symbols");
        let n = usize::get(&mut r)?;
        if n > r.bytes.len() || n != pre.len() { return None; }
        let contexts = crate::source_context::Context::for_crates(pre, p.sources.clone(), session);
        p.load_recipe = pre.to_vec();
        let context_count = contexts.len();
        for (i, context) in contexts.into_iter().enumerate() {
            let pc = pre.get(i).unwrap_or_else(|| panic!("restore_collected: {context_count} contexts but {} recipe crates", pre.len()));
            let name = Codec::get(&mut r)?;
            let root_mod = Codec::get(&mut r)?;
            let edition = Codec::get(&mut r)?;
            let deps = Codec::get(&mut r)?;
            let set = Codec::get(&mut r)?;
            let proc_macro = Codec::get(&mut r)?;
            let root_path: String = Codec::get(&mut r)?;
            let selection_hash = u128::get(&mut r)?;
            context.restore_fingerprint(selection_hash);
            p.crates.push(CrateInfo {
                name, root_mod, edition, recursion_limit: 128, deps, cfg: CfgSet { set, session: session.clone() },
                proc_macro, is_bin: pc.is_bin, harness: pc.harness, validate: false, rustc_laid: false, relaxed: OnceLock::new(), export_opt_level: OnceLock::new(), features: OnceLock::new(), impl_view: OnceLock::new(), root_path, context, env: None,
            });
        }
        macro_rules! get { ($($f:ident),+) => { $(p.$f = Codec::get(&mut r)?;)+ }; }
        p.defs = crate::arena::Arena::Mapped(image.slice(1, 1)?);
        p.macros = crate::collected::Deferred::mapped(image.bytes(2, 2)?);
        get!(collected_starts, lines_loaded, boot_files, file_paths, file_crate, prim_defs, prelude_crate,
            imports_of_module, front_dep_names, front_probes, front_macro_fragments,
            part_interned, deferred_imports, deferred_waits, deferred_binds, legacy_const_attrs);
        p.skipped_files = Vec::<(u32, (String, (String, bool)))>::get(&mut r)?.into_iter()
            .map(|(m, (path, (dir, mod_rs)))| (m, (path, dir, mod_rs))).collect();
        p.global_asms = Vec::<(u32, (crate::ast::ItemId, u32))>::get(&mut r)?.into_iter().map(|(f, (i, m))| (f, i, m)).collect();
        let (mut k, mut id) = (6, 6);
        macro_rules! table { ($($f:ident),+) => { $(p.$f = crate::collected::ImageMap::read_image(&image, &mut k, &mut id)?;)+ }; }
        tables!(table);
        macro_rules! list { ($($f:ident),+) => { $(p.$f = crate::collected::ImageVec::read_image(&image, &mut k, &mut id)?;)+ }; }
        lists!(list);
        p.repeat_expr_counts = crate::collected::ImageSet::read_image(&image, &mut k, &mut id)?;
        p.collected_definitions = crate::collected::ImageSet::read_image(&image, &mut k, &mut id)?;
        // (then the late names, read first)
        if k + 1 != image.len() { return None; }
        phase("bindings");
        let n = usize::get(&mut r)?;
        if n != p.file_paths.len() || n != p.file_crate.len() || n != p.file_blocks.len() { return None; }
        let mut metas = Vec::with_capacity(n);
        let mut seeds: Vec<(u128, u128)> = Vec::with_capacity(n);
        for i in 0..n {
            let meta = FileMeta {
                path: p.file_paths[i].clone(), module: String::new(), hash: Codec::get(&mut r)?, numbering: Codec::get(&mut r)?,
                edition: Codec::get(&mut r)?, src_len: Codec::get(&mut r)?, token_input: Codec::get(&mut r)?,
                lazy: { let n = usize::get(&mut r)?; crate::parser::FileLazy::mapped(r.take(n)?) }, shared: false,
                used: crate::macros::MacroUse::from_image(Default::default(), Default::default()),
                prep: FilePrep { idents: Vec::new(), blocks: Default::default(), lines: 0 },
                replay: Default::default(),
            };
            let k = p.file_crate[i];
            if k as usize >= p.crates.len() { return None; }
            seeds.push((meta.hash, meta.numbering));
            metas.push((k, meta));
        }
        phase("file metadata");
        p.files = files(&p.crates, metas)?;
        if p.files.len() != n { return None; }
        // each file's source hash as the recording run wrote it (`source_hash` of this text and
        // path), and its numbering: the cache's file identities take them instead of hashing
        // every file again
        for (i, (h, num)) in seeds.into_iter().enumerate() {
            p.files[i].seed_source_hash(p.file_paths[i].clone(), h);
            p.files[i].seed_numbering(num);
        }
        p.recount_lazy_files();
        phase("files");
        for krate in &mut p.crates {
            krate.recursion_limit = recursion_limit(&p.files[p.mods[krate.root_mod as usize].file as usize]);
        }
        if !r.bytes.is_empty() { return None; }
        p.front_restored = vec![true; p.crates.len()];
        p.front_ahead.resize_with(p.crates.len(), Vec::new);
        p.imports_done = true;
        // the reload index is built from the restored tables by its first user
        p.reload = OnceLock::new();
        Some(p)
    }
}

impl crate::collected::ImageKey for crate::def_collector::NodeId {
    const BITS: u32 = 35;
    const RECONSTRUCT: bool = true;
    fn image_key(&self) -> u128 {
        use crate::def_collector::NodeId::*;
        let (tag, id) = match *self {
            AnonConst(x) => (0u128, x.0), InlineConst(x) => (1, x.0), OpaqueTy(x) => (2, x.0),
            AsyncReturn(x) => (3, x.0), AsyncBody(x) => (4, x.0), Closure(x) => (5, x.0), Field(x) => (6, x),
        };
        tag << 32 | id as u128
    }
    fn from_image_key(key: u128) -> Option<Self> {
        use crate::def_collector::NodeId::*;
        let id = key as u32;
        Some(match key >> 32 {
            0 => AnonConst(ExprId(id)), 1 => InlineConst(ExprId(id)), 2 => OpaqueTy(TyId(id)),
            3 => AsyncReturn(ItemId(id)), 4 => AsyncBody(ItemId(id)), 5 => Closure(ExprId(id)),
            6 => Field(id), _ => return None,
        })
    }
}
impl crate::collected::ImageKey for (DefId, DefKind, Option<Sym>) {
    const BITS: u32 = 71;
    const RECONSTRUCT: bool = true;
    fn image_key(&self) -> u128 {
        ((self.0.0 as u128) << 39) | (def_kind_key(self.1) << 33) | self.2.map_or(0, |s| s as u128 + 1)
    }
    fn from_image_key(key: u128) -> Option<Self> {
        let parent = DefId(u32::try_from(key >> 39).ok()?);
        let kind = def_kind_from_key((key >> 33) & 0x3f)?;
        let raw_sym = key & ((1u128 << 33) - 1);
        let sym = if raw_sym == 0 { None } else { Some(u32::try_from(raw_sym - 1).ok()?) };
        Some((parent, kind, sym))
    }
}
impl crate::collected::ImageKey for (DefId, DefKind, Option<Sym>, u32) {
    const BITS: u32 = 103;
    const RECONSTRUCT: bool = true;
    fn image_key(&self) -> u128 { (self.0, self.1, self.2).image_key() << 32 | self.3 as u128 }
    fn from_image_key(key: u128) -> Option<Self> {
        let (p, dk, sym) = <(DefId, DefKind, Option<Sym>)>::from_image_key(key >> 32)?;
        Some((p, dk, sym, key as u32))
    }
}

fn def_kind_key(kind: DefKind) -> u128 {
    match kind {
        DefKind::Mod => 0,
        DefKind::Fn => 1,
        DefKind::Struct => 2,
        DefKind::Union => 3,
        DefKind::Enum => 4,
        DefKind::Variant => 5,
        DefKind::Const => 6,
        DefKind::Static => 7,
        DefKind::Trait => 8,
        DefKind::Impl => 9,
        DefKind::TypeAlias => 10,
        DefKind::AssocFn => 11,
        DefKind::AssocConst => 12,
        DefKind::AssocTy => 13,
        DefKind::ForeignFn => 14,
        DefKind::ForeignStatic => 15,
        DefKind::ForeignTy => 16,
        DefKind::AnonConst => 17,
        DefKind::OpaqueTy => 18,
        DefKind::Closure => 19,
        DefKind::Field => 20,
        DefKind::MacroRules => 21,
        DefKind::Prim(p) => 22 + p as u128,
    }
}

fn def_kind_from_key(k: u128) -> Option<DefKind> {
    Some(match k {
        0 => DefKind::Mod,
        1 => DefKind::Fn,
        2 => DefKind::Struct,
        3 => DefKind::Union,
        4 => DefKind::Enum,
        5 => DefKind::Variant,
        6 => DefKind::Const,
        7 => DefKind::Static,
        8 => DefKind::Trait,
        9 => DefKind::Impl,
        10 => DefKind::TypeAlias,
        11 => DefKind::AssocFn,
        12 => DefKind::AssocConst,
        13 => DefKind::AssocTy,
        14 => DefKind::ForeignFn,
        15 => DefKind::ForeignStatic,
        16 => DefKind::ForeignTy,
        17 => DefKind::AnonConst,
        18 => DefKind::OpaqueTy,
        19 => DefKind::Closure,
        20 => DefKind::Field,
        21 => DefKind::MacroRules,
        22 => DefKind::Prim(Prim::Bool),
        23 => DefKind::Prim(Prim::Char),
        24 => DefKind::Prim(Prim::Str),
        25 => DefKind::Prim(Prim::I8),
        26 => DefKind::Prim(Prim::I16),
        27 => DefKind::Prim(Prim::I32),
        28 => DefKind::Prim(Prim::I64),
        29 => DefKind::Prim(Prim::I128),
        30 => DefKind::Prim(Prim::Isize),
        31 => DefKind::Prim(Prim::U8),
        32 => DefKind::Prim(Prim::U16),
        33 => DefKind::Prim(Prim::U32),
        34 => DefKind::Prim(Prim::U64),
        35 => DefKind::Prim(Prim::U128),
        36 => DefKind::Prim(Prim::Usize),
        37 => DefKind::Prim(Prim::F32),
        38 => DefKind::Prim(Prim::F64),
        _ => return None,
    })
}

#[cfg(test)]
mod collected_key_tests {
    use super::*;
    use crate::collected::ImageKey;
    use crate::def_collector::{LegacyConstArgs, LegacyOwner, NodeId};

    #[test]
    fn image_keys_round_trip_and_fit_compact_widths() {
        let nodes = [
            NodeId::AnonConst(ExprId(0)), NodeId::AnonConst(ExprId(u32::MAX)),
            NodeId::InlineConst(ExprId(7)), NodeId::OpaqueTy(TyId(99)),
            NodeId::AsyncReturn(ItemId(3)), NodeId::AsyncBody(ItemId(4)),
            NodeId::Closure(ExprId(555)), NodeId::Field(12345),
        ];
        for n in nodes {
            let k = (42u32, n).image_key();
            assert!(k <= u64::MAX as u128, "small file + NodeId fits in u64");
            assert_eq!(<(u32, NodeId)>::from_image_key(k), Some((42u32, n)));
            let wide = (u32::MAX, n).image_key();
            assert_eq!(<(u32, NodeId)>::from_image_key(wide), Some((u32::MAX, n)));
        }
        let all_kinds: Vec<DefKind> = [
            DefKind::Mod, DefKind::Fn, DefKind::Struct, DefKind::Union, DefKind::Enum, DefKind::Variant,
            DefKind::Const, DefKind::Static, DefKind::Trait, DefKind::Impl, DefKind::TypeAlias,
            DefKind::AssocFn, DefKind::AssocConst, DefKind::AssocTy, DefKind::ForeignFn,
            DefKind::ForeignStatic, DefKind::ForeignTy, DefKind::AnonConst, DefKind::OpaqueTy,
            DefKind::Closure, DefKind::Field, DefKind::MacroRules,
        ].into_iter().chain(PRIMS.iter().map(|&(_, p)| DefKind::Prim(p))).collect();
        for kind in all_kinds {
            for sym in [None, Some(0), Some(123_456), Some(crate::program::LATE_SYM + 9), Some(u32::MAX)] {
                let d3 = (DefId(500_000), kind, sym);
                let k3 = d3.image_key();
                assert!(k3 <= u64::MAX as u128, "normal DefId + DefKind + Option<Sym> fits in u64");
                assert_eq!(<(DefId, DefKind, Option<Sym>)>::from_image_key(k3), Some(d3));
                let d3_max = (DefId(u32::MAX), kind, sym);
                assert_eq!(<(DefId, DefKind, Option<Sym>)>::from_image_key(d3_max.image_key()), Some(d3_max));
                let d4 = (DefId(500_000), kind, sym, 77u32);
                assert_eq!(<(DefId, DefKind, Option<Sym>, u32)>::from_image_key(d4.image_key()), Some(d4));
            }
        }
    }

    #[test]
    fn compact_codecs_round_trip() {
        // LegacyOwner: empty (2-3 bytes!) and populated
        let empty_owner = LegacyOwner { file: 4200, ranges: vec![], calls: Default::default(), children: vec![], restricted: vec![] };
        let eb = crate::crate_image::encode(&empty_owner);
        assert!(eb.len() <= 3, "empty LegacyOwner should encode in <=3 bytes, got {}", eb.len());
        let eback: LegacyOwner = crate::crate_image::decode(&eb).unwrap();
        assert_eq!(eback.file, 4200);
        assert!(eback.ranges.is_empty() && eback.calls.is_empty() && eback.children.is_empty() && eback.restricted.is_empty());

        let mut calls = HashMap::default();
        calls.insert(ExprId(9), LegacyConstArgs { callee: DefId(3), positions: vec![1], const_args: vec![ExprId(10)], value_args: vec![ExprId(11)], invalid: false });
        let full_owner = LegacyOwner { file: 7, ranges: vec![(1, 20)], calls, children: vec![(ExprId(10), DefId(88))], restricted: vec![4, 8] };
        let fb = crate::crate_image::encode(&full_owner);
        let fback: LegacyOwner = crate::crate_image::decode(&fb).unwrap();
        assert_eq!((fback.file, &fback.ranges, &fback.children, &fback.restricted), (7, &vec![(1, 20)], &vec![(ExprId(10), DefId(88))], &vec![4, 8]));
        assert_eq!(fback.calls[&ExprId(9)].callee, DefId(3));

        // ImplData
        let imp = ImplData { def: DefId(100), file: 12, item: ItemId(34), module: 5, items: vec![DefId(101), DefId(102), DefId(99), DefId(105)] };
        let ib = crate::crate_image::encode(&imp);
        let iback: ImplData = crate::crate_image::decode(&ib).unwrap();
        assert_eq!((iback.def, iback.file, iback.item, iback.module, iback.items), (imp.def, imp.file, imp.item, imp.module, imp.items));

        // Import
        let im = Import { module: 9, global: true, segs: vec![(SegKind::Crate, 1), (SegKind::Ident, 200), (SegKind::Super, 3)], bind: Some(400), glob: false, is_pub: true, done: true, file: 15, pos: 9876, ext: false, bound: 3 };
        let imb = crate::crate_image::encode(&im);
        let imback: Import = crate::crate_image::decode(&imb).unwrap();
        assert_eq!((imback.module, imback.global, &imback.segs, imback.bind, imback.glob, imback.is_pub, imback.done, imback.file, imback.pos, imback.ext, imback.bound),
            (im.module, im.global, &im.segs, im.bind, im.glob, im.is_pub, im.done, im.file, im.pos, im.ext, im.bound));

    }

    #[test]
    fn module_size_and_codec_wire_roundtrip() {
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<Module>(), 56);
        fn roundtrip(m: &Module, flags: u8) -> Module {
            let bytes = crate::crate_image::encode(m);
            assert_eq!(bytes[0], flags, "module wire flags");
            let back: Module = crate::crate_image::decode(&bytes).unwrap();
            assert_eq!((back.def, back.normal, back.krate, back.file, back.lexical_parent, back.parent_mod),
                (m.def, m.normal, m.krate, m.file, m.lexical_parent, m.parent_mod));
            assert_eq!((&back.types, &back.values, back.macros()), (&m.types, &m.values, m.macros()));
            assert_eq!((back.globs(), back.anon_traits()), (m.globs(), m.anon_traits()));
            assert_eq!(back.extra.as_ref().map(|e| (&e.import_pub, &e.import_vis)),
                m.extra.as_ref().map(|e| (&e.import_pub, &e.import_vis)));
            assert_eq!(crate::crate_image::encode(&back), bytes);
            back
        }
        let mut m = Module { def: DefId(1), normal: 0, krate: 2, file: 3, lexical_parent: None, parent_mod: Some(0),
            types: SymMap::default(), values: SymMap::default(), extra: None };
        assert_eq!(crate::crate_image::encode(&m), [2, 1, 0, 0, 2, 3]);
        assert!(roundtrip(&m, 2).extra.is_none());

        // The original wire order sorts symbols and delta-encodes symbols and definitions.
        m.types.insert(20, DefId(48));
        m.types.insert(10, DefId(50));
        assert_eq!(crate::crate_image::encode(&m), [6, 1, 0, 0, 2, 3, 2, 10, 100, 10, 3]);
        assert!(roundtrip(&m, 6).extra.is_none());

        m.anon_traits_mut().push((DefId(7), true));
        roundtrip(&m, 6 | 64);
        m.lexical_parent = Some(3);
        for i in 0..9 { m.values.insert(i, DefId(i + 63)); }
        m.macros_mut().insert(100, DefId(19));
        m.globs_mut().extend([(DefId(4), None), (DefId(5), Some(3))]);
        m.set_import_pub((10, true), IMPORT_PUB, None);
        m.set_import_pub((10, false), IMPORT_RESTRICTED, Some(7));
        let back = roundtrip(&m, 255);
        assert!(matches!(back.values.0.as_deref(), Some(SymMapInner::Large(_))));
        assert_eq!(back.import_vis_get(&(10, false)), Some(7));
        m.set_import_pub((10, false), IMPORT_PUB, None);
        assert_eq!(roundtrip(&m, 255).import_vis_get(&(10, false)), None);
    }
}
