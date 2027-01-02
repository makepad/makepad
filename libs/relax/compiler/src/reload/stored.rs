//! Stored code and values of retired versions: closures, vtables, type queries.

use super::*;

use crate::cache::pool_cert::{self, Cert, Coverage, Fact, FactEnv, ReadKind, Subject};
use crate::cache::pool_bind::{crate_of, named_paths, names_shown, owner_def, owner_instance, owner_paths, Bridge, Installed};
use crate::cache::pool_identity::DefPathId;
use crate::cache::pool_symbols::{DefBytes, SymArena, SymRef, TwinBorrow};
use crate::fxhash::{HashMap, HashSet};
use relax_pool_wire::index::{FunctionEntry, Selection};
use relax_pool_wire::{Digest32, LoweringMode};
use std::sync::{Arc, Weak};

/// Only the installed identity and edges without a home in Unit. The copy, summary,
/// const-reader and vtable-maker lists are the same ones fresh lowering writes.
/// Code starts survive rollback. A store election never changes an install.
#[derive(Default)]
struct PoolIndex {
    // Structural edges require no local definition numbers. Keep the
    // installation address so a rollback can reuse its original proof.
    struct_by_sym: Sharded<u32>,
    struct_by_key: Sharded<(ReadKind, u32)>,
    by_owner: Sharded<u32>,
    blind_installed: HashSet<(u32, u64)>,
    pending: HashSet<(u32, u64)>,
    source: Option<relax_pool_wire::SourceFence>,
    installed: HashMap<(u32, u64), Selection>,
    incomplete: HashSet<(u32, u64)>,
    hosts: HashMap<u32, Vec<u32>>,
    /// The bodies an edit found to hold a copy that handles one of these types (copied_handlers).
    copied: Option<(Vec<DefId>, Vec<u32>)>,
    definitions: HashMap<DefId, Vec<u32>>,
    files: HashMap<u32, Vec<u32>>,
    interfaces: HashMap<u32, Vec<u32>>,
    type_consts: HashSet<DefId>,
    vtables: HashMap<u64, (TyId, TyId)>,
    effects: Option<Arc<EffectsSession>>,
    /// Per slot: the pool body `index_body` last took in, and the (code, version) `pool_linked`
    /// last found to have its row or to need none.
    indexed: Vec<u64>,
    linked: Vec<(u64, u32)>,
}

/// The code tables, unlike the front, stay with the running unit across attach.
/// A weak key cannot alias a later unit allocated at the same address.
type PoolUnit = (Weak<std::sync::RwLock<jit::CodeTables>>, PoolIndex);
static POOL_UNITS: relax_session::sync::Mutex<Vec<PoolUnit>> = relax_session::sync::Mutex::new(Vec::new());

fn pool_index<R>(u: &Unit, read: impl FnOnce(&PoolIndex) -> R) -> Option<R> {
    let units = POOL_UNITS.lock().unwrap_or_else(|e| e.into_inner());
    units.iter().find(|(code, _)| code.as_ptr() == Arc::as_ptr(&u.code)).map(|(_, index)| read(index))
}

fn update_pool<R>(u: &Unit, write: impl FnOnce(&mut PoolIndex) -> R) -> R {
    let _keep = crate::zone_alloc::kept();
    let mut units = POOL_UNITS.lock().unwrap_or_else(|e| e.into_inner());
    units.retain(|(code, _)| code.strong_count() != 0);
    let at = units.iter().position(|(code, _)| code.as_ptr() == Arc::as_ptr(&u.code)).unwrap_or_else(|| {
        units.push((Arc::downgrade(&u.code), PoolIndex::default()));
        units.len() - 1
    });
    write(&mut units[at].1)
}

/// What the running unit's last installed patch knew of its bodies' effects.
pub(super) fn effects_session(u: &Unit) -> Option<Arc<EffectsSession>> {
    pool_index(u, |p| p.effects.clone()).flatten()
}

pub(super) fn keep_effects_session(u: &Unit, session: Option<EffectsSession>) {
    update_pool(u, |p| p.effects = session.map(Arc::new));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PoolInput {
    Conflict,
    Definition(DefId),
    TypeConst(DefId),
    File(u32),
    Interface(u32),
    Vtable(u64, TyId, TyId),
    Storage,
    IndexedProof,
}

/// The front join supplies the local identities of non-code certificate subjects.
/// The installer must start a registration even when reload_deps_ref is missing.
/// Dropping it unfinished leaves a restart barrier, never a partial graph.
pub struct PoolReload<'a> {
    unit: &'a mut Unit,
    slot: u32,
    at: u64,
    selected: Selection,
    inputs: HashMap<Digest32, PoolInput>,
}

impl Unit {
    /// Owner thread, at pre-front install log replay or lazy publication. Pass the
    /// code start and selection from the install itself, before releasing the owner.
    pub fn pool_reload(&mut self, slot: u32, at: u64, selected: Selection) -> Result<PoolReload<'_>, &'static str> {
        if slot as usize >= self.fns.len() { return Err("unknown pool slot"); }
        let f = &self.fns[slot as usize];
        let slot = if f.is_borrowed() && !f.is_compiled() { self.plain_twin_of(slot).ok_or("missing borrowed twin")? } else { slot };
        let f = &self.fns[slot as usize];
        if !f.is_compiled() || f.code != at || at == 0 { return Err("pool code is no longer installed"); }
        if let Some(hit) = self.hydrate.pool_bridge().and_then(|b| b.installed(slot)).filter(|h| h.code == at) {
            if hit.object.entry().map(|e| e.selection()) != Some(selected) { return Err("wrong installed pool selection"); }
        }
        update_pool(self, |p| {
            if let Some(old) = p.installed.get(&(slot, at)) {
                if *old != selected { return Err("different object at installed pool address"); }
                if p.pending.remove(&(slot, at)) { p.incomplete.insert((slot, at)); }
            } else {
                p.installed.insert((slot, at), selected);
                p.incomplete.insert((slot, at));
            }
            Ok(())
        })?;
        Ok(PoolReload { unit: self, slot, at, selected, inputs: Default::default() })
    }

    /// The actual installed selection, including after a rollback. A deferred
    /// writer additionally has to match its epoch, slot version and source.
    pub fn pool_selection(&self, slot: u32) -> Option<Selection> {
        if slot as usize >= self.fns.len() { return None; }
        let f = &self.fns[slot as usize];
        let slot = if f.is_borrowed() && !f.is_compiled() { self.plain_twin_of(slot)? } else { slot };
        let f = &self.fns[slot as usize];
        let key = (slot, f.code);
        pool_index(self, |p| p.installed.get(&key).copied().filter(|_| f.is_compiled() && !p.incomplete.contains(&key) && !p.blind_installed.contains(&key))).flatten()
    }

    pub fn pool_write_current(&self, slot: u32, version: u32, epoch: u64, selected: Selection) -> bool {
        if slot as usize >= self.fns.len() || jit::patch_epoch() != epoch
            || jit::PATCH_OPEN.load(Ordering::Acquire) || jit::RELOADING.load(Ordering::Acquire) != 0 { return false; }
        let f = &self.fns[slot as usize];
        if let Some(b) = self.hydrate.pool_bridge() {
            if !b.boot.current.try_read().is_ok_and(|s| *s == b.boot.launch.source) { return false; }
        }
        f.is_compiled() && f.version == version && f.patch_gen() == 0 && self.prog.is_current_version(f.file) && !self.prog.is_edit_version(f.file)
            && self.pool_selection(slot) == Some(selected)
    }
}

impl PoolReload<'_> {
    fn input(&mut self, key: Digest32, value: PoolInput) {
        let old = self.inputs.entry(key).or_insert(value);
        // A proof asks the image's constants for their layout and for their value.
        let both = [PoolInput::Storage, PoolInput::IndexedProof];
        if *old != value { *old = if both.contains(old) && both.contains(&value) { PoolInput::Storage } else { PoolInput::Conflict }; }
    }

    /// A keyed fact or the owner of an inline-only input with no local slot.
    pub fn definition(&mut self, key: Digest32, d: DefId) { self.input(key, PoolInput::Definition(d)); }
    pub fn type_const(&mut self, key: Digest32, d: DefId) { self.input(key, PoolInput::TypeConst(d)); }
    pub fn file(&mut self, key: Digest32, file: u32) { self.input(key, PoolInput::File(file)); }
    pub fn interface(&mut self, key: Digest32, krate: u32) { self.input(key, PoolInput::Interface(krate)); }
    pub fn vtable(&mut self, key: Digest32, addr: u64, src: TyId, dy: TyId) { self.input(key, PoolInput::Vtable(addr, src, dy)); }

    /// Resolve against the frozen symbol map, including slots without standalone
    /// code. Validate every question (context and fact included) before publishing.
    pub fn bind(self, entry: &FunctionEntry, cert: &Cert, env: &dyn FactEnv, arena: &SymArena, owner: SymRef,
        slot_of: impl Fn(SymRef) -> Option<u32>) -> Result<(), &'static str> {
        if owner.index() >= arena.len() || !cert.validate(&arena.sym(owner), env).is_hit() {
            return Err("stale pool reload certificate");
        }
        self.bind_validated(entry, cert, arena, owner, slot_of)
    }

    /// Direct publication validates the environment above. Bridge::publish
    /// already validated its immutable proof against the launch environment.
    fn bind_validated(self, entry: &FunctionEntry, cert: &Cert, arena: &SymArena, owner: SymRef,
        slot_of: impl Fn(SymRef) -> Option<u32>) -> Result<(), &'static str> {
        use ReadKind::*;
        let Self { unit: u, slot, at, selected, inputs } = self;
        if entry.selection() != selected || selected.object_id.is_zero() || entry.fn_code_key.is_zero()
            || cert.digest() != selected.cert_digest || cert.summary_digest() != entry.dep_summary_digest {
            return Err("pool reload record does not match installed object");
        }
        let kind = u.code.read().unwrap_or_else(|e| e.into_inner()).kind_of(at);
        let gate = u.hydrate.clone();
        let joined = gate.pool_bridge().and_then(|b| b.installed(slot)).filter(|h| h.code == at);
        if let Some(hit) = joined {
            if hit.object.entry() != Some(*entry) || entry.cert_digest.is_zero()
                || gate.pool_bridge().and_then(|b| b.symbol(slot)) != Some(arena.sym(owner)) {
                return Err("wrong pool join record");
            }
        }
        if (joined.is_none() || kind != jit::CodeKind::default()) && (!matches!(kind.origin, jit::origin::IMAGE | jit::origin::CACHE)
            || jit::CodeKind::from_pool_tier(entry.verdict, kind.origin) != Some(kind))
            || u.pool_verdict(slot).is_some_and(|v| v != entry.verdict) {
            return Err("wrong installed pool tier or origin");
        }
        let resolve = |r: SymRef| {
            if r.index() >= arena.len() { return None; }
            let r = arena.resolve(r);
            let id = slot_of(r)?;
            if id as usize >= u.fns.len() || !arena.node(r).has_code() { return None; }
            let mode = match *u.fns[id as usize].key() {
                FnKey::Glue(jit::GLUE_UNNAMED, _) if joined.is_some() => arena.mode(r),
                FnKey::Plain(_) => LoweringMode::Plain,
                FnKey::Sandbox(_) => LoweringMode::Sandbox,
                FnKey::Ctfe(_) => LoweringMode::Ctfe,
                _ => LoweringMode::Normal,
            };
            (arena.mode(r) == mode).then_some(id)
        };
        if resolve(owner) != Some(slot) || !arena.node(owner).has_code() || !entry.verdict.verified
            || pool_cert::admit(arena.mode(owner), &entry.verdict).is_err() {
            return Err("wrong pool reload owner or lowering mode");
        }
        if let FnKey::Plain(base) = *u.fns[slot as usize].key() {
            let crate::cache::pool_symbols::Node::Plain { base: b } = arena.node(owner) else { return Err("missing Plain symbol") };
            if resolve(*b) != Some(base) || TwinBorrow::new(arena, *b, owner).is_err() { return Err("wrong Plain base"); }
        }
        if cert.coverage() != Coverage::Exact {
            return Err("blind or stale pool reload certificate");
        }
        let mut own = false;
        let mut edges = Vec::new();
        let mut keys = Vec::new();
        let mut tables = Vec::new();
        let mut refs = jit::RefList::default();
        // restore_pool_bodies already published the relocation, copy
        // and summary rows. Only supplement the missing reverse edges.
        if let Some(hit) = joined {
            let links = &hit.object.links;
            edges.extend(links.taken.iter().map(|&s| (AddressTaken, s)));
            edges.extend(links.kept.iter().map(|&s| (KeptCall, s)));
        }
        for r in cert.reads() {
            let k = r.kind;
            if k == OwnLowering {
                if r.subject != Subject::SelfRef || !matches!(r.fact, Fact::Digest(_)) { return Err("invalid lowering proof"); }
                own = true;
                continue;
            }
            if k == InlineCopy && r.context != pool_cert::inline_context()
                && !(joined.is_some() && r.context == pool_cert::retained_context()) {
                return Err("missing inline copy context");
            }
            // The producer names the maker as the code subject and puts
            // the table identity in the context, beside its Layout read.
            if k == VtableMaker && r.subject == Subject::Code(arena.sym(owner)) {
                let hit = joined.ok_or("missing pool maker")?;
                let table = gate.pool_bridge().and_then(|b| b.boot.storage.images.as_ref())
                    .and_then(|g| g.image(hit.object.domain, r.context)).ok_or("missing pool vtable image")?;
                if inputs.get(&r.context) != Some(&PoolInput::Storage) || !hit.object.links.makes.contains(&table.address)
                    || !u.syms.is_vtable(table.address) { return Err("unbound pool maker"); }
                tables.push(table.address);
                continue;
            }
            let target = match r.subject {
                Subject::SelfRef => slot,
                Subject::Code(sym) => arena.lookup(&sym).and_then(resolve).ok_or("unbound pool callee")?,
                Subject::InlineOnly(sym) => {
                    let callee = arena.lookup(&sym).ok_or("unknown inline input")?;
                    if let Some(id) = resolve(callee) { id } else {
                        if !arena.node(arena.resolve(callee)).has_code() || r.proof_input().is_none() {
                            return Err("invalid inline input");
                        }
                        match inputs.get(&sym) {
                            Some(&PoolInput::Definition(d)) if u.prog.has_def(d) => keys.push(PoolInput::Definition(d)),
                            Some(PoolInput::IndexedProof) if joined.is_some() => {}
                            _ => return Err("unbound inline input"),
                        }
                        continue;
                    }
                }
                Subject::Symbolic(sym) if !matches!(k, FoldedLoad | Allocator) => {
                    let s = arena.lookup(&sym).ok_or("unknown symbolic input")?;
                    if !matches!(arena.node(s), crate::cache::pool_symbols::Node::Symbolic { .. })
                        || !matches!(k, KeptCall | CallContract | Nounwind | Nocapture | IpSummary | RealtimeNote | AddressTaken) {
                        return Err("invalid symbolic input");
                    }
                    continue;
                }
                Subject::Key(key) | Subject::Symbolic(key) => {
                    let input = *inputs.get(&key).ok_or("unbound pool reload input")?;
                    match input {
                        PoolInput::Definition(d) | PoolInput::TypeConst(d) if u.prog.has_def(d) => {
                            let constant = matches!(u.prog.def(d).kind, DefKind::Const | DefKind::AssocConst | DefKind::Static | DefKind::AnonConst);
                            if matches!(k, ConstValue | AssocConst | FoldedLoad) && !constant { return Err("invalid constant binding"); }
                            if !matches!(k, Source | Layout | ConstReader | ConstValue | AssocConst | FoldedLoad | Allocator | Projection | TraitImpl | NameLookup | Specialization | CallContract)
                                || matches!(input, PoolInput::TypeConst(_)) && !constant { return Err("invalid definition binding"); }
                        }
                        PoolInput::Storage if k == Layout && joined.is_some() => {}
                        // An edit of the const finds this reader in the index.
                        PoolInput::IndexedProof | PoolInput::Storage if k == ConstReader && joined.is_some() => continue,
                        PoolInput::File(f) if (f as usize) < u.prog.files.len() && matches!(k, Source | CoarseFile) => {}
                        PoolInput::Interface(c) if (c as usize) < u.prog.crates.len() && matches!(k, CoarseInterface | NameLookup | TraitImpl | Specialization | Projection | Allocator | Layout) => {}
                        PoolInput::Vtable(a, src, dy) if k == VtableMaker && u.syms.is_vtable(a)
                            && !src.is_scratch() && !dy.is_scratch() && u.tcx.tys.contains(src)
                            && u.tcx.tys.contains(dy) && matches!(u.tcx.tys.kind(dy), crate::types::TyKind::Dyn(..)) => {
                            let name = u.syms.data_at(a).and_then(|s| match u.syms.kind(s.id)? {
                                crate::syms::SymKind::Data(i) => u.syms.obj_name(i),
                                _ => None,
                            });
                            let (ty, dyn_ty) = name.as_deref().and_then(crate::syms::vtable_name_parts).ok_or("unnamed pool vtable")?;
                            if ty != crate::syms::stable_ty(u, src) || dyn_ty != crate::syms::stable_ty(u, dy) {
                                return Err("wrong pool vtable types");
                            }
                            tables.push(a);
                        }
                        _ => return Err("invalid pool reload input"),
                    }
                    keys.push(input);
                    continue;
                }
            };
            match k {
                CoarseFile | CoarseInterface | VtableMaker => return Err("missing pool data binding"),
                AddressTaken | KeptCall | GuardedTarget => refs.slot(target, k == AddressTaken),
                ConstValue | ConstReader | FoldedLoad | AssocConst => {
                    if let Some((d, _)) = slot_instance(u, target) {
                        if matches!(u.prog.def(d).kind, DefKind::Const | DefKind::AssocConst | DefKind::Static | DefKind::AnonConst) {
                            keys.push(PoolInput::Definition(d));
                        } else if k != ConstReader { return Err("unbound const value"); }
                    } else if k != ConstReader { return Err("missing const owner"); }
                }
                _ => {}
            }
            edges.push((k, target));
        }
        if !own { return Err("missing pool lowering proof"); }
        let mut makers = Vec::new();
        let mut seen = HashSet::default();
        while let Some(t) = tables.pop() {
            if !seen.insert(t) { continue; }
            let Some(crate::syms::SymKind::Data(i)) = u.syms.data_at(t).and_then(|s| u.syms.kind(s.id)) else {
                return Err("missing pool vtable symbol");
            };
            refs.data.push(i);
            makers.push(t);
            crate::syms::vtable_supers(u, t, &mut tables);
            for s in crate::syms::vtable_thunks(u, t) {
                if s as usize >= u.fns.len() { return Err("unbound pool vtable method"); }
                edges.push((VtableMaker, s));
            }
        }
        if pool_index(u, |p| !p.incomplete.contains(&(slot, at))) == Some(true) { return Ok(()); }
        let _keep = crate::zone_alloc::kept();
        let mut inline: Vec<_> = edges.iter().filter_map(|&(k, s)| (k == InlineCopy).then_some(s)).collect();
        if let Some(hit) = joined {
            inline.extend_from_slice(&hit.object.links.inlined);
            inline.sort_unstable();
            inline.dedup();
        }
        // Preserve the relocation references a lazy install already collected.
        // Joined image bodies may not have any until this point.
        {
            let mut code = u.code.write().unwrap_or_else(|e| e.into_inner());
            // (a slab's body no real-time code reached has no reference record, and gets no partial one)
            let unread = joined.is_some_and(|hit| hit.object.slab_only) && code.refs_at(at).is_none();
            let mut supplement = joined.is_none_or(|hit| inline.len() != hit.object.links.inlined.len());
            if let Some(old) = code.refs_at(at) {
                supplement |= refs.slots.iter().any(|s| old.slots().binary_search(s).is_err())
                    || refs.taken.iter().any(|s| old.taken().binary_search(s).is_err())
                    || refs.data.iter().any(|s| old.data().binary_search(s).is_err());
                refs.slots.extend_from_slice(old.slots());
                refs.taken.extend_from_slice(old.taken());
                refs.data.extend_from_slice(old.data());
                refs.statics.extend_from_slice(old.statics());
                refs.notes.extend_from_slice(old.notes());
            }
            if supplement && unread { code.note_inlined(at, &inline); }
            else if supplement { code.attach_snapshot_deps(at, refs, Some(&inline)); }
        }
        for &s in &inline {
            if s != slot && joined.is_none_or(|hit| !hit.object.links.inlined.contains(&s)) { jit::note_inlined_copy(u, s, slot); }
        }
        u.fact_deps.record_inlined(slot, inline.iter().copied());
        u.restore_linked_twin_inputs(slot, &inline);
        let deps = |kind| edges.iter().filter_map(move |&(k, s)| (k == kind).then_some(s));
        u.fact_deps.record_nounwind(slot, deps(Nounwind));
        u.fact_deps.record_nocapture(slot, deps(Nocapture));
        u.fact_deps.record_ip_summary(slot, deps(IpSummary));
        u.note_vtable_makers(&makers, slot);
        let mut readers = u.const_readers.lock().unwrap_or_else(|e| e.into_inner());
        for &input in &keys {
            if let PoolInput::Definition(d) | PoolInput::TypeConst(d) = input {
                if matches!(u.prog.def(d).kind, DefKind::Const | DefKind::AssocConst | DefKind::Static | DefKind::AnonConst) {
                    readers.note(d, slot);
                }
            }
        }
        drop(readers);
        update_pool(u, |p| {
            for (k, s) in edges {
                if s != slot && !matches!(k, Nounwind | Nocapture | IpSummary | InlineCopy) {
                    p.hosts.entry(s).or_default().push(slot);
                }
            }
            for input in keys {
                match input {
                    PoolInput::TypeConst(d) => { p.type_consts.insert(d); }
                    PoolInput::Definition(d) if matches!(u.prog.def(d).kind, DefKind::Const | DefKind::AssocConst | DefKind::AnonConst) => {}
                    PoolInput::Definition(d) => p.definitions.entry(d).or_default().push(slot),
                    PoolInput::Conflict | PoolInput::IndexedProof => unreachable!(),
                    PoolInput::Storage => {}
                    PoolInput::File(f) => p.files.entry(u.prog.first_version(f)).or_default().push(slot),
                    PoolInput::Interface(c) => p.interfaces.entry(c).or_default().push(slot),
                    PoolInput::Vtable(a, src, dy) => { p.vtables.insert(a, (src, dy)); }
                }
            }
            p.incomplete.remove(&(slot, at));
        });
        jit::jit_obs().inc_dep_records_materialized(1);
        Ok(())
    }
}

/// By address so a restored table and a newly lowered one of the same type both count.
pub(super) fn stored_vtables(u: &Unit) -> HashMap<u64, (TyId, TyId)> {
    let mut tables = pool_index(u, |p| p.vtables.clone()).unwrap_or_default();
    tables.extend(u.vtables.snapshot().into_iter().map(|(types, a)| (a, types)));
    tables
}

pub(super) fn pool_holders(u: &Unit) -> Vec<u32> {
    pool_index(u, |p| {
        let mut holders = Vec::new();
        for &(s, _) in p.installed.keys() {
            holders.push(s);
            holders.extend_from_slice(u.fact_deps.inlined_of(s));
        }
        holders
    }).unwrap_or_default()
}

pub(super) fn pool_type_const(u: &Unit, d: DefId) -> bool {
    pool_index(u, |p| p.type_consts.contains(&d)).unwrap_or(false)
}

const MISSING: &str = "missing, blind or incomplete reload dependencies for installed pool code -- restart the app";

/// A build input moved. A source transaction advances its own fence only
/// after all fallible checks, under the same owner as the slot install.
pub(super) fn advance_pool_source(gate: &jit::HydrateGate) {
    if let Some(b) = gate.pool_bridge() {
        let mut current = b.boot.current.write().unwrap_or_else(|e| e.into_inner());
        current.sequence = current.sequence.wrapping_add(1);
    }
}

pub(super) fn pool_source(u: &Unit) -> Option<relax_pool_wire::SourceFence> {
    let b = u.hydrate.pool_bridge()?;
    let current = *b.boot.current.try_read().ok()?;
    let running = pool_index(u, |p| p.source).flatten().unwrap_or(b.boot.launch.source);
    (current == running).then_some(running)
}

pub(super) fn publish_pool_source(u: &Unit, current: &mut relax_pool_wire::SourceFence) {
    current.sequence = current.sequence.wrapping_add(1);
    update_pool(u, |p| p.source = Some(*current));
}

fn owner_key(a: &SymArena, r: SymRef) -> Option<Digest32> {
    Some(crate::cache::pool_pack::digest(&owner_def(a, r)?.0))
}

fn impl_query(kind: ReadKind) -> bool {
    matches!(kind, ReadKind::TraitImpl | ReadKind::Specialization | ReadKind::Projection
        | ReadKind::NameLookup | ReadKind::CoarseInterface)
}

/// Rows by digest in a fixed number of maps, each filled by one worker.
struct Sharded<V>([HashMap<Digest32, Vec<V>>; SHARDS]);
const SHARDS: usize = 16;

impl<V> Default for Sharded<V> {
    fn default() -> Self { Sharded(std::array::from_fn(|_| HashMap::default())) }
}

impl<V> Sharded<V> {
    fn shard(key: &Digest32) -> usize { key.0[0] as usize % SHARDS }
    fn get(&self, key: &Digest32) -> Option<&Vec<V>> { self.0[Self::shard(key)].get(key) }
    fn iter(&self) -> impl Iterator<Item = (&Digest32, &Vec<V>)> { self.0.iter().flatten() }
}

/// Rows on their way into a [`Sharded`], in the order their bodies were read.
struct Rows<V>([Vec<(Digest32, V)>; SHARDS]);

impl<V> Default for Rows<V> {
    fn default() -> Self { Rows(std::array::from_fn(|_| Vec::new())) }
}

impl<V> Rows<V> {
    fn push(&mut self, key: Digest32, v: V) { self.0[Sharded::<V>::shard(&key)].push((key, v)); }
}

#[derive(Clone, Copy)]
struct Callee { at: SymRef, slot: Option<u32>, owner: Option<Digest32> }

/// What a run of bodies adds to the index, read apart from the index and from every other run.
#[derive(Default)]
struct Edges {
    bodies: Vec<BodyRow>,
    by_sym: Rows<u32>,
    by_key: Rows<(ReadKind, u32)>,
    by_owner: Rows<u32>,
    /// What the run's bodies read, each looked up once.
    callees: HashMap<Digest32, Option<Callee>>,
}

struct BodyRow { install: (u32, u64), selection: Option<Selection>, proven: bool, blind: bool }

impl Edges {
    fn of(u: &Unit, b: &Bridge, run: &[(u32, &Installed)]) -> Edges {
        let mut edges = Edges::default();
        for &(slot, hit) in run { edges.body(u, b, slot, hit); }
        edges.callees = HashMap::default();
        edges
    }

    /// The first look at a callee files its slot under its owner.
    fn callee(&mut self, a: &SymArena, b: &Bridge, sym: Digest32) -> Option<Callee> {
        if let Some(&known) = self.callees.get(&sym) { return known; }
        let callee = a.lookup(&sym).map(|at| Callee { at, slot: b.slot(sym), owner: owner_key(a, at) });
        if let Some(Callee { slot: Some(id), owner: Some(key), .. }) = callee { self.by_owner.push(key, id); }
        self.callees.insert(sym, callee);
        callee
    }

    fn body(&mut self, u: &Unit, b: &Bridge, slot: u32, hit: &Installed) {
        let mut row = BodyRow { install: (slot, hit.code), selection: hit.object.entry().map(|e| e.selection()), proven: false, blind: true };
        let owner = b.ready_arena().and_then(|a| Some((a, a.lookup(&b.symbol(slot)?)?)));
        if let (Some(_), Some((a, owner))) = (row.selection, owner) {
            if let Some(cert) = PoolIndex::body_cert(hit) {
                row.proven = true;
                row.blind = self.reads(u, b, a, owner, slot, hit, &cert).is_none();
            }
        }
        self.bodies.push(row);
    }

    /// None: a read the index cannot take.
    #[allow(clippy::too_many_arguments)]
    fn reads(&mut self, u: &Unit, b: &Bridge, a: &SymArena, owner: SymRef, slot: u32, hit: &Installed, cert: &Cert) -> Option<()> {
        if let Some(key) = owner_key(a, owner) { self.by_owner.push(key, slot); }
        for &alias in u.aliased_by.get(&slot).into_iter().flatten() {
            if let Some(key) = b.symbol(alias).and_then(|s| a.lookup(&s)).and_then(|r| owner_key(a, r)) {
                self.by_owner.push(key, alias);
            }
        }
        let mut read = HashSet::default();
        for r in cert.reads() {
            match r.subject {
                Subject::Code(sym) | Subject::InlineOnly(sym) => {
                    // A contextual read and a retained copy are one edit edge.
                    if read.contains(&sym) && r.proof_input().is_some() { continue; }
                    let callee = self.callee(a, b, sym)?;
                    read.insert(sym);
                    self.by_sym.push(sym, slot);
                    if callee.slot.is_some() {
                        if let Some(key) = callee.owner { self.by_key.push(key, (r.kind, slot)); }
                    } else {
                        r.proof_input()?;
                        for key in crate::cache::pool_bind::proof_keys(a, callee.at)? { self.by_key.push(key, (r.kind, slot)); }
                    }
                }
                Subject::Key(key) | Subject::Symbolic(key) => self.by_key.push(key, (r.kind, slot)),
                Subject::SelfRef if impl_query(r.kind) => self.by_key.push(a.sym(owner), (r.kind, slot)),
                Subject::SelfRef => {}
            }
        }
        let links = &hit.object.links;
        for &hash in &links.summary_files {
            self.by_key.push(pool_cert::key_of(b"relax-summary-file-v1", &[&hash.to_le_bytes()]), (ReadKind::CoarseFile, slot));
        }
        for s in links.inlined.iter().chain(&links.kept).chain(&links.nounwind).chain(&links.nocapture)
            .chain(&links.taken).chain(&links.body_calls).copied() {
            if let Some(sym) = b.symbol(s) {
                self.by_sym.push(sym, slot);
                if let Some(Callee { slot: named, owner: Some(key), .. }) = self.callee(a, b, sym) {
                    if named != Some(s) { self.by_owner.push(key, s); }
                }
            }
        }
        Some(())
    }
}

impl PoolIndex {
    /// The body's certificate for the index, read apart from everything but the body itself.
    /// None: it does not prove what the body was built from.
    fn body_cert(hit: &Installed) -> Option<Cert> {
        let entry = hit.object.entry()?;
        let cert = hit.object.proof.detached();
        let sound = !entry.cert_digest.is_zero() && cert.coverage() == Coverage::Exact
            && cert.digest() == entry.cert_digest && cert.summary_digest() == entry.dep_summary_digest
            && cert.reads().iter().any(|r| r.kind == ReadKind::OwnLowering && r.subject == Subject::SelfRef
                && matches!(r.fact, Fact::Digest(d) if !d.is_zero()));
        sound.then_some(cert)
    }

    /// Takes in what `runs` read. Each map gets its rows in the runs' order from one worker, so
    /// neither the number of workers nor their pace shows in the index.
    fn take(&mut self, runs: &[Edges]) {
        let bodies: usize = runs.iter().map(|r| r.bodies.len()).sum();
        self.installed.reserve(bodies);
        self.pending.reserve(bodies);
        for row in runs.iter().flat_map(|r| &r.bodies) {
            if let Some(selection) = row.selection { self.installed.insert(row.install, selection); }
            if row.proven { self.pending.insert(row.install); }
            if row.blind { self.blind_installed.insert(row.install); }
        }
        let fill = |k: usize, syms: &mut HashMap<_, Vec<_>>, keys: &mut HashMap<_, Vec<_>>, owners: &mut HashMap<_, Vec<_>>| {
            let _keep = crate::zone_alloc::kept();
            for r in runs {
                for &(key, v) in &r.by_sym.0[k] { syms.entry(key).or_default().push(v); }
                for &(key, v) in &r.by_key.0[k] { keys.entry(key).or_default().push(v); }
            }
            // Every run that reads a callee files it.
            let mut filed: Vec<_> = runs.iter().flat_map(|r| &r.by_owner.0[k]).copied().collect();
            filed.sort_unstable();
            filed.dedup();
            for (key, v) in filed { owners.entry(key).or_default().push(v); }
        };
        let shards = self.struct_by_sym.0.iter_mut().zip(&mut self.struct_by_key.0).zip(&mut self.by_owner.0).enumerate();
        if runs.len() < 2 || crate::preload::jobs() < 2 {
            for (k, ((syms, keys), owners)) in shards { fill(k, syms, keys, owners); }
            return;
        }
        let fill = &fill;
        crate::pool::scope(|scope| {
            for (k, ((syms, keys), owners)) in shards { scope.spawn(move || fill(k, syms, keys, owners)); }
        });
    }
}

/// A later store winner has no bearing on the proof of installed code.
/// Demand can install a new body even after attachment, so visit the journal
/// again on subsequent edits. Only new cells contribute edges.
pub(super) fn pool_linked(u: &mut Unit) -> Result<usize, &'static str> {
    if let Some(b) = u.hydrate.pool_bridge() {
        let _decoded = b.decoded();
        let new: Vec<_> = update_pool(u, |p| {
            p.indexed.resize(u.fns.len(), u64::MAX);
            let mut new = Vec::new();
            for (slot, hit) in b.bodies() {
                let seen = p.indexed.get_mut(slot as usize).is_some_and(|at| std::mem::replace(at, hit.code) == hit.code);
                if !seen && !p.installed.contains_key(&(slot, hit.code)) { new.push((slot, hit)); }
            }
            new
        });
        // The first edit finds every body new: the workers read them, a part at a time (the rows
        // of all of them at once would be as large as the index).
        for part in new.chunks(16384) {
            let runs: Vec<_> = part.chunks(256).collect();
            let edges = crate::lint::par_each(&runs, |run| crate::zone_alloc::kept_with(|| Edges::of(u, b, run)));
            update_pool(u, |p| p.take(&edges));
        }
        trace_count("pool_indexed", new.len());
    }
    if u.cache.is_none() || u.hydrate.pool_bridge().is_some() {
        let code = u.code.read().unwrap_or_else(|e| e.into_inner());
        let known = update_pool(u, |p| {
            p.linked.resize(u.fns.len(), (0, 0));
            u.fns.iter().zip(&mut p.linked).enumerate().all(|(i, (f, seen))| {
                if !f.is_compiled() || *seen == (f.code, f.version) || f.alias_of().is_some() { return true; }
                let known = !matches!(code.kind_of(f.code).origin, jit::origin::CACHE | jit::origin::IMAGE) || p.installed.contains_key(&(i as u32, f.code));
                if known { *seen = (f.code, f.version); }
                known
            })
        });
        drop(code);
        if !known { return Err(MISSING); }
    }
    pool_index(u, |p| {
        if !p.incomplete.is_empty() || !p.blind_installed.is_empty() {
            return Err(MISSING);
        }
        Ok(p.installed.len())
    }).unwrap_or(Ok(0))
}

fn pool_definition_key(u: &Unit, d: DefId, anchors: &crate::dirs::Anchors) -> Option<Digest32> {
    let krate = u.pool_logical(u.prog.def(d).krate).or_else(|| {
        if u.prog.crates.len() != 1 || u.prog.codedb_generation().is_some() { return None; }
        Some(u.hydrate.pool_bridge()?.boot.launch.root)
    })?;
    DefPathId::of(&u.prog, krate, d, anchors).ok().map(|p| p.digest())
}

fn file_keys(path: &str, anchors: &crate::dirs::Anchors) -> impl Iterator<Item = Digest32> {
    let hash = jit::DepGraph::file_path_hash(path);
    std::iter::once(pool_cert::key_of(b"relax-summary-file-v1", &[&hash.to_le_bytes()]))
        .chain(crate::cache::pool_runtime::pool_file_id(anchors, path))
}

fn interface_keys(u: &Unit, krate: u32) -> impl Iterator<Item = Digest32> {
    let id = crate::cache::cache_crate_ident(&u.prog, krate as usize);
    std::iter::once(pool_cert::key_of(b"relax-crate-v1", &[&id.to_le_bytes()]))
        .chain(u.pool_logical(krate).map(|id| id.0))
}

/// Reverse lookups shared by the affected bodies for this edit only.
#[derive(Default)]
struct PoolLookups {
    touched: HashMap<Digest32, DefId>,
    interfaces: std::cell::OnceCell<HashMap<Digest32, u32>>,
    statics: std::cell::OnceCell<HashMap<u64, DefId>>,
}

/// Resolve only requested inputs. Unresolved keyed reads must not turn
/// into a negative answer just because their defining file isn't resident.
fn pool_input(u: &Unit, b: &Bridge, hit: &Installed, kind: ReadKind, key: Digest32,
    anchors: &crate::dirs::Anchors, lookups: &PoolLookups, reachable: &impl Fn(Digest32) -> bool) -> Option<PoolInput> {
    use ReadKind::*;
    if matches!(kind, CoarseFile | Source) {
        for (f, path) in u.prog.file_paths.iter().enumerate() {
            if file_keys(path, anchors).any(|k| k == key) { return Some(PoolInput::File(f as u32)); }
        }
    }
    if matches!(kind, CoarseInterface | NameLookup | TraitImpl | Specialization | Projection | Allocator | Layout) {
        let interfaces = lookups.interfaces.get_or_init(|| {
            let mut ids = HashMap::default();
            for k in 0..u.prog.crates.len() as u32 {
                for id in interface_keys(u, k) { ids.entry(id).or_insert(k); }
            }
            ids
        });
        if let Some(&k) = interfaces.get(&key) { return Some(PoolInput::Interface(k)); }
    }
    if let Some(image) = b.boot.storage.images.as_ref().and_then(|g| g.image(hit.object.domain, key)) {
        if kind == VtableMaker {
            let ((src, dy), addr) = u.vtables.snapshot().into_iter().find(|(_, addr)| *addr == image.address)?;
            return Some(PoolInput::Vtable(addr, src, dy));
        }
        let statics = lookups.statics.get_or_init(|| {
            let mut ids = HashMap::default();
            for (&d, &addr) in u.statics.iter() { ids.entry(addr).or_insert(d); }
            ids
        });
        if let Some(&d) = statics.get(&image.address) { return Some(PoolInput::Definition(d)); }
        if kind == Layout { return reachable(key).then_some(PoolInput::Storage); }
    }
    let def = if let Some(&d) = lookups.touched.get(&key) { d } else if kind == ConstReader {
        return Some(PoolInput::IndexedProof);
    } else {
        let mut matching = (0..u.prog.defs.len() as u32).map(DefId)
            .filter(|&d| !matches!(u.prog.def(d).kind, DefKind::Prim(_)) && pool_definition_key(u, d, anchors) == Some(key));
        let def = matching.next()?;
        if matching.next().is_some() { return None; }
        def
    };
    Some(if kind == Layout && matches!(u.prog.def(def).kind, DefKind::Const | DefKind::AssocConst | DefKind::AnonConst) {
        PoolInput::TypeConst(def)
    } else { PoolInput::Definition(def) })
}

fn bind_pool_body(u: &mut Unit, b: &Bridge, slot: u32, hit: &Installed, anchors: &crate::dirs::Anchors,
    lookups: &PoolLookups) -> Result<(), &'static str> {
    let a = b.ready_arena().ok_or(MISSING)?;
    let owner = b.symbol(slot).and_then(|s| a.lookup(&s)).ok_or(MISSING)?;
    let cert = &hit.object.proof;
    // The certificate follows initializers transitively. The installed
    // relocation list names only roots. Walk it once on the first nested read.
    let direct = std::cell::OnceCell::<HashSet<_>>::new();
    let nested = std::cell::OnceCell::new();
    let reachable = |key| direct.get_or_init(|| hit.object.data.ids().collect()).contains(&key)
        || nested.get_or_init(|| jit::pool_demand::initializer_reach(b, &hit.object)).as_ref().is_ok_and(|seen| seen.contains(&key));
    let mut inputs = Vec::new();
    for r in cert.reads() {
        let (key, subject) = match r.subject {
            Subject::Key(k) => (k, k),
            Subject::Symbolic(k) if matches!(r.kind, ReadKind::FoldedLoad | ReadKind::Allocator) => (k, k),
            Subject::InlineOnly(sym) if b.slot(sym).is_none() => {
                // index_body walked the complete identity before accepting
                // this install. An edit need not open unrelated source here.
                inputs.push((sym, PoolInput::IndexedProof));
                continue;
            }
            _ => continue,
        };
        let input = pool_input(u, b, hit, r.kind, subject, anchors, lookups, &reachable).ok_or(MISSING)?;
        inputs.push((key, input));
    }
    let entry = hit.object.entry().ok_or(MISSING)?;
    let mut reload = u.pool_reload(slot, hit.code, entry.selection()).map_err(|_| MISSING)?;
    for (key, input) in inputs { reload.input(key, input); }
    reload.bind_validated(&entry, cert, a, owner, |r| b.slot(a.sym(r))).map_err(|_| MISSING)
}

/// Binds the installed pool body of `slot` as the first edit that reaches it does.
#[cfg(all(test, unix))]
pub(crate) fn bind_installed(u: &mut Unit, slot: u32) -> Result<(), &'static str> {
    let gate = u.hydrate.clone();
    let b = gate.pool_bridge().ok_or(MISSING)?;
    let hit = b.installed(slot).ok_or(MISSING)?;
    bind_pool_body(u, b, slot, hit, &crate::dirs::Anchors::current(&crate::std_dir()), &PoolLookups::default())
}

pub(super) enum PoolBindings {
    Bound(Vec<u32>),
    NeedSlots(Vec<u32>),
}

/// The longest an edit of a running program is held up to name installed code: each name needs the sources its code
/// sees looked through, which takes longer the larger the program (a fraction of a millisecond to
/// more than a hundred).
pub(super) const NAMING: std::time::Duration = std::time::Duration::from_secs(3);

/// What naming took per slot when last measured, in nanoseconds (0: not yet), and the batch being
/// measured: when it was asked for, and how many.
static NAMING_EACH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static NAMING_BATCH: std::sync::Mutex<Option<(std::time::Instant, usize)>> = std::sync::Mutex::new(None);
/// Whether the edit under way has named a batch to measure.
static NAMING_TRIED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// An edit's transaction begins: it may measure once what naming takes.
pub(super) fn naming_starts() {
    NAMING_TRIED.store(false, std::sync::atomic::Ordering::Relaxed);
    *NAMING_BATCH.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// The slots to name now of `missing`: all of them, or a first few whose naming tells what the rest
/// will take. None: longer than NAMING, which a unit that is not running yet (`apply_staged`) may take.
///
/// The names stay after a refusal, and the sources read for them serve the next ones. So where a few
/// batches are left, each edit names one and measures again: a rate that holds the reading of the
/// first sources would refuse every later edit of that fn too.
fn name_in_time<'a>(u: &Unit, missing: &'a [u32]) -> Option<&'a [u32]> {
    const FEW: usize = 4 * Unit::POOL_BIND_BATCH;
    if u.unentered { return Some(missing); }
    let each = NAMING_EACH.load(std::sync::atomic::Ordering::Relaxed);
    // (a millisecond each, or more, where it is not yet known)
    if missing.len() as u128 > NAMING.as_millis() && each == 0 { return None; }
    let batch = missing.len() > Unit::POOL_BIND_BATCH;
    if !batch && each == 0 || each != 0 && u128::from(each) * missing.len() as u128 <= NAMING.as_nanos() { return Some(missing); }
    if each != 0 && (missing.len() > FEW || NAMING_TRIED.swap(true, std::sync::atomic::Ordering::Relaxed)) { return None; }
    NAMING_TRIED.store(true, std::sync::atomic::Ordering::Relaxed);
    let few = &missing[..missing.len().min(Unit::POOL_BIND_BATCH)];
    *NAMING_BATCH.lock().unwrap_or_else(|e| e.into_inner()) = Some((std::time::Instant::now(), few.len()));
    Some(few)
}

/// The crates of the running generation that cannot name an item of `files`.
fn hidden_crates(u: &Unit, files: &[u32]) -> Result<HashSet<Digest32>, &'static str> {
    let Some(db) = u.pool_reader() else { return Ok(HashSet::default()) };
    let crates = &db.root().recipe.crates;
    let mut changed = Vec::new();
    for &file in files {
        let id = u.pool_logical(u.prog.file_crate[file as usize]).ok_or(MISSING)?;
        let k = crates.iter().position(|c| c.id.logical == id.0).ok_or(MISSING)?;
        changed.push(k as u32);
    }
    Ok(crates.iter().enumerate().filter(|(k, _)| changed.iter().all(|&d| db.sees(*k as u32, d) == Some(false)))
        .map(|(_, c)| c.id.logical).collect())
}

fn digest(def: &DefBytes) -> Digest32 { crate::cache::pool_pack::digest(&def.0) }

/// What handles a value (Handlers::any_named): told the definition of the code, None for glue, and
/// the items its arguments name, None without arguments.
type Handles<'a> = &'a dyn Fn(Option<DefId>, Option<&[DefId]>) -> bool;

/// The installed code of the running generation asked by its identity, which a slot has before it
/// has a name: whether it may handle a value of one of `held` (Handlers).
pub(super) struct PoolCode<'a> {
    u: &'a Unit,
    bridge: Arc<Bridge>,
    anchors: crate::dirs::Anchors,
    hidden: HashSet<Digest32>,
    held: Option<HashSet<Digest32>>,
    /// per crate asked for: its items by their paths
    defs: std::cell::RefCell<HashMap<Digest32, HashMap<Digest32, DefId>>>,
    known: std::cell::RefCell<HashMap<Digest32, bool>>,
}

impl<'a> PoolCode<'a> {
    pub(super) fn new(u: &'a Unit, held: &[DefId]) -> Option<Self> {
        let bridge = u.hydrate.pool_bridge()?.clone();
        let files: Vec<u32> = held.iter().map(|&d| u.prog.def(d).file).collect();
        let anchors = crate::dirs::Anchors::current(&crate::std_dir());
        // (unreadable: nothing is hidden, and all code may)
        let hidden = hidden_crates(u, &files).unwrap_or_default();
        let held = held.iter().map(|&d| pool_definition_key(u, d, &anchors)).collect();
        Some(PoolCode { u, bridge, anchors, hidden, held, defs: Default::default(), known: Default::default() })
    }

    /// What cannot be read, or names what is not known here, may.
    fn may(&self, sym: Digest32, handles: Handles<'_>) -> bool {
        if let Some(&may) = self.known.borrow().get(&sym) { return may; }
        let may = self.reads(sym, handles).unwrap_or(true);
        self.known.borrow_mut().insert(sym, may);
        may
    }

    /// Whether the code names an item of a crate that can name one of `held`, or cannot be read.
    fn shown(&self, sym: &Digest32) -> bool {
        self.bridge.ready_arena().and_then(|a| Some(names_shown(a, a.lookup(sym)?, &self.hidden))).unwrap_or(true)
    }

    fn reads(&self, sym: Digest32, handles: Handles<'_>) -> Option<bool> {
        let (a, held) = (self.bridge.ready_arena()?, self.held.as_ref()?);
        let r = a.lookup(&sym)?;
        if !self.shown(&sym) { return Some(false); }
        let paths = named_paths(a, r)?;
        if paths.iter().any(|d| held.contains(&digest(d))) { return Some(true); }
        let Some((def, args, _)) = owner_instance(a, r) else {
            let named: Vec<DefId> = paths.iter().map(|d| self.definition(d)).collect::<Option<_>>()?;
            return Some(handles(None, Some(&named)));
        };
        let (_, named, _) = owner_paths(a, r).ok()??;
        let named: Vec<DefId> = named.iter().map(|d| self.definition(d)).collect::<Option<_>>()?;
        Some(handles(Some(self.definition(def)?), (!args.is_empty()).then_some(&named[..])))
    }

    fn definition(&self, def: &DefBytes) -> Option<DefId> {
        let prog = &self.u.prog;
        let krate = crate_of(def)?;
        let mut crates = self.defs.borrow_mut();
        crates.entry(krate).or_insert_with(|| {
            let path = DefPathId::batch_for(prog, &self.anchors, 0);
            let local: Vec<bool> = (0..prog.crates.len() as u32).map(|k| self.u.pool_logical(k).is_some_and(|id| id.0 == krate)).collect();
            (0..prog.defs.len() as u32).map(DefId)
                .filter(|&d| local[prog.def(d).krate as usize] && prog.is_current_version(prog.def(d).file))
                .filter_map(|d| Some((path(crate::cache::pool_identity::CrateLogicalId(krate), d).ok()?.digest(), d))).collect()
        }).get(&digest(def)).copied()
    }

    /// Whether the program has every impl of the crates that can name one of `held`: no source file
    /// of theirs that has one is still unread.
    pub(super) fn impls_known(&self) -> bool {
        let Some(db) = self.u.pool_reader() else { return false };
        let prog = &self.u.prog;
        db.root().recipe.crates.iter().enumerate().filter(|(_, c)| !self.hidden.contains(&c.id.logical)).all(|(k, c)| {
            let Ok(meta) = db.crate_meta(k as u32) else { return false };
            let known: HashSet<String> = prog.file_crate.iter().zip(&prog.file_paths)
                .filter(|(k, _)| self.u.pool_logical(**k).is_some_and(|id| id.0 == c.id.logical)).map(|(_, p)| self.anchors.anchored(p).unwrap_or_else(|| p.clone())).collect();
            let unread: HashSet<u32> = meta.files.iter().filter(|(_, f)| !known.contains(f.path.as_str())).map(|(&i, _)| i).collect();
            unread.is_empty() || !meta.definitions.values().any(|d| d.kind == DefKind::Impl && unread.contains(&d.file))
        })
    }

    fn unnamed(&self, slot: u32) -> bool {
        matches!(*self.u.fns[slot as usize].key(), FnKey::Glue(jit::GLUE_UNNAMED, _))
    }

    /// The slots without a name yet, of code, of a copy of it or of a vtable's method, that may.
    pub(super) fn unnamed_users(&self, handles: Handles<'_>) -> Vec<u32> {
        let u = self.u;
        let mut slots: Vec<u32> = (0..u.fns.len() as u32).filter(|&s| {
            let f = &u.fns[s as usize];
            self.unnamed(s) && (f.is_compiled() || f.alias_of().is_some() || u.has_copies(s))
        }).collect();
        for (addr, _) in u.syms.vtable_objs() {
            slots.extend(crate::syms::vtable_thunks(u, addr).into_iter().filter(|&s| self.unnamed(s)));
        }
        slots.sort_unstable();
        slots.dedup();
        // (past what name_in_time lets be named, how many more there are changes nothing)
        let (start, mut users) = (std::time::Instant::now(), 0u128);
        slots.retain(|&s| {
            let may = !u.unentered && (users > NAMING.as_millis() || start.elapsed() > NAMING) || self.bridge.symbol(s).is_none_or(|sym| self.may(sym, handles));
            users += u128::from(may);
            may
        });
        slots
    }

    /// The bodies that hold a copy of code no slot is asked for (none stands for it, or it records no
    /// copy) that may. A slot that does is told by its name, and one without a name that may has
    /// made the edit a restart (unnamed_users_of).
    pub(super) fn hosts_of_unslotted(&self, handles: Handles<'_>) -> Vec<u32> {
        let (u, b) = (self.u, &self.bridge);
        let slotted = |sym| b.slot(sym).is_some_and(|s| u.has_copies(s));
        let copies = |slot: u32, of: &dyn Fn(Digest32) -> bool| b.installed(slot).is_some_and(|hit| u.fns[slot as usize].code == hit.code
            && hit.object.proof.reads().iter().any(|r| r.kind == ReadKind::InlineCopy && matches!(r.subject, Subject::InlineOnly(sym) if of(sym))));
        // (the readers of a body whose reads the index could not take are not in it)
        let (read, blind) = pool_index(u, |p| (
            p.struct_by_sym.iter().filter(|(sym, _)| !slotted(**sym) && self.shown(sym)).map(|(sym, v)| (*sym, v.clone())).collect::<Vec<_>>(),
            p.blind_installed.iter().map(|&(slot, _)| slot).collect::<Vec<_>>(),
        )).unwrap_or_default();
        let mut hosts: Vec<u32> = read.into_iter().filter(|&(sym, _)| self.may(sym, handles))
            .flat_map(|(sym, readers)| readers.into_iter().filter(move |&s| copies(s, &|x| x == sym)))
            .chain(blind.into_iter().filter(|&s| copies(s, &|sym| !slotted(sym) && self.may(sym, handles)))).collect();
        hosts.sort_unstable();
        hosts.dedup();
        hosts
    }
}

/// `find` (PoolCode::hosts_of_unslotted) for the types `held`, asked once per edit: before its commit,
/// of the text the code was built from, where the checks of its bodies are still at hand.
pub(super) fn copied_handlers(u: &Unit, held: &[DefId], find: impl FnOnce() -> Vec<u32>) -> Vec<u32> {
    let mut held = held.to_vec();
    held.sort_unstable_by_key(|d| d.0);
    held.dedup();
    if let Some(found) = pool_index(u, |p| p.copied.as_ref().filter(|(of, _)| *of == held).map(|(_, v)| v.clone())).flatten() { return found; }
    let found = find();
    update_pool(u, |p| p.copied = Some((held, found.clone())));
    found
}

/// The slots without a name yet among those a rebuild of `slots` reaches: what holds a copy of one.
fn unnamed_hosts(u: &Unit, slots: impl IntoIterator<Item = u32>) -> Vec<u32> {
    let mut work: Vec<u32> = slots.into_iter().collect();
    let mut seen = HashSet::default();
    while let Some(slot) = work.pop() {
        if !seen.insert(slot) { continue; }
        work.extend(u.copies_of(slot).iter().copied());
        work.extend(twins_of(u, slot));
    }
    seen.into_iter().filter(|&s| matches!(*u.fns[s as usize].key(), FnKey::Glue(jit::GLUE_UNNAMED, _))).collect()
}

/// The slots without a name an edit of the types `held` has to rebuild: their users, then, once
/// each of these has a name, what holds a copy of one.
fn unnamed_rebuilt(u: &Unit, held: Vec<DefId>) -> Vec<u32> {
    let h = Handlers::new(u, &held);
    let users = h.unnamed();
    if users.is_empty() { unnamed_hosts(u, h.slots(&[])) } else { users }
}

/// Why an edit that moves the layout of one of `types`, or its need to drop, needs a restart:
/// installed code that may handle one, or holds a copy that may, has no name to rebuild it by.
pub(super) fn unnamed_users_of(u: &Unit, types: Vec<DefId>) -> Option<String> {
    let first = *types.first()?;
    let n = unnamed_rebuilt(u, holding_any(u, types)).len();
    (n != 0).then(|| format!("up to {n} precompiled fns with code for values of `{}` have not been read, which would take over {} s -- restart the app", u.prog.def_path(first), NAMING.as_secs()))
}

/// The ADT `imp` is an impl for.
pub(super) fn impl_adt(u: &Unit, imp: DefId) -> Option<DefId> {
    match *u.tcx.tys.kind(u.tcx.impl_self(&u.prog, imp)?) { crate::types::TyKind::Adt(d, ..) => Some(d), _ => None }
}

/// Identify any missing local identities before touching the installed
/// dependencies. The reload worker can then select their sources off-owner.
pub(super) fn pool_bind_affected(u: &mut Unit, files: &[u32], defs: &[DefId], names: bool, impls: bool, layout: bool) -> Result<PoolBindings, String> {
    let Some(b) = u.hydrate.pool_bridge().cloned() else { return Ok(PoolBindings::Bound(Vec::new())) };
    if let Some((t, n)) = NAMING_BATCH.lock().unwrap_or_else(|e| e.into_inner()).take() {
        NAMING_EACH.store((t.elapsed().as_nanos() as u64 / n as u64).max(1), std::sync::atomic::Ordering::Relaxed);
    }
    if layout || impls { update_pool(u, |p| p.copied = None); }
    let arena = b.ready_arena().ok_or(MISSING)?;
    let anchors = crate::dirs::Anchors::current(&crate::std_dir());
    let mut keys = Vec::new();
    let mut touched = HashMap::default();
    for &d in defs {
        if let Some(key) = pool_definition_key(u, d, &anchors) {
            if touched.insert(key, d).is_some_and(|old| old != d) { return Err(MISSING.into()); }
            keys.push(key);
        } else if u.prog.codedb_generation().is_some() { return Err(MISSING.into()); }
    }
    for &file in files {
        keys.extend(file_keys(&u.prog.file_paths[file as usize], &anchors));
        keys.extend(interface_keys(u, u.prog.file_crate[file as usize]));
    }
    // Work in generation ordinals here. The edited front may not contain
    // a single caller yet. Unknown owners must still be checked.
    let hidden = if names { hidden_crates(u, files)? } else { HashSet::default() };
    let mut work = u.slots_of_defs(defs.iter().copied());
    let mut roots = Vec::new();
    pool_index(u, |p| {
        for key in &keys {
            if let Some(v) = p.by_owner.get(key) { work.extend(v); }
            if let Some(v) = p.struct_by_key.get(key) { roots.extend(v.iter().map(|&(_, s)| s)); }
        }
        if names {
            // A new blanket impl has no previous DefId. Prior negative
            // answers and specialization/lookup reads are dependencies too.
            for &(kind, slot) in p.struct_by_key.iter().flat_map(|(_, readers)| readers) {
                if !(impls && impl_query(kind) || matches!(kind, ReadKind::NameLookup | ReadKind::CoarseInterface)) { continue; }
                let owner = b.symbol(slot).and_then(|s| arena.lookup(&s)).map(|r| arena.krate(r));
                if owner.is_some_and(|id| hidden.contains(&id)) { continue; }
                roots.push(slot);
            }
        }
        work.extend_from_slice(&roots);
        let mut seen = HashSet::default();
        while let Some(slot) = work.pop() {
            if !seen.insert(slot) { continue; }
            if let Some(v) = b.symbol(slot).and_then(|s| p.struct_by_sym.get(&s)) {
                work.extend(v);
                roots.extend_from_slice(v);
            }
            work.extend(u.copies_of(slot).iter().copied());
            if let Some(id) = u.fns[slot as usize].alias_of() { work.push(id); }
            if let Some(v) = u.aliased_by.get(&slot) { work.extend(v); }
        }
        work.extend(seen);
    });
    work.sort_unstable();
    let unnamed = |slots: &mut Vec<u32>| {
        slots.retain(|&s| matches!(*u.fns[s as usize].key(), FnKey::Glue(jit::GLUE_UNNAMED, _)));
        slots.sort_unstable();
        slots.dedup();
    };
    let mut missing = work.clone();
    // Neither a key nor a kept call need name a type whose values a body handles, nor does a
    // vtable's maker: name the code that may before its types, and the live values, are asked.
    let is_adt = |d: &DefId| matches!(u.prog.def(*d).kind, DefKind::Struct | DefKind::Enum | DefKind::Union);
    if layout {
        missing.extend(unnamed_rebuilt(u, holding_any(u, defs.iter().copied().filter(is_adt).collect())));
    }
    unnamed(&mut missing);
    // An added impl says only after the commit whether it is one of `Drop`, and for which type:
    // most likely one of its file. Left out where naming takes too long (refuse_copy_to_drop).
    let mut hinted = Vec::new();
    if impls {
        let removed = defs.iter().filter(|d| u.prog.def(**d).kind == DefKind::Impl).filter_map(|&d| impl_adt(u, d));
        let own = (0..u.prog.defs.len() as u32).map(DefId).filter(|d| files.contains(&u.prog.def(*d).file) && is_adt(d));
        hinted = missing.clone();
        hinted.extend(unnamed_rebuilt(u, holding_any(u, removed.chain(own).collect())));
        unnamed(&mut hinted);
    }
    let ask = match name_in_time(u, &hinted) {
        Some(slots) if !slots.is_empty() => slots,
        _ => name_in_time(u, &missing).ok_or_else(|| format!("up to {} precompiled fns the edit may reach have to be read first, which would take over {} s -- restart the app", missing.len(), NAMING.as_secs()))?,
    };
    if !ask.is_empty() {
        // A published key is immutable. A contradictory entry could
        // never make progress by requesting the same slot again.
        if u.pool_reader().is_none() || ask.iter().any(|&s| u.published_slot_key(s).is_some()) { return Err(MISSING.into()); }
        return Ok(PoolBindings::NeedSlots(ask.to_vec()));
    }
    crate::zone_alloc::with_transient_job("pool reload binding", u.session.runtime.burst_arena, || {
        let lookups = PoolLookups { touched, ..Default::default() };
        for slot in work {
            let Some(hit) = b.installed(slot) else { continue };
            if u.fns[slot as usize].code != hit.code { continue; }
            if pool_index(u, |p| p.pending.contains(&(slot, hit.code))) == Some(true) {
                bind_pool_body(u, &b, slot, hit, &anchors, &lookups)?;
            }
        }
        Ok::<_, &'static str>(())
    })?;
    roots.sort_unstable();
    roots.dedup();
    Ok(PoolBindings::Bound(roots))
}

pub(super) fn pool_readers(u: &Unit, files: &[u32], defs: &[DefId], visible: &[bool]) -> Vec<u32> {
    // Analysis can discover secondary layout and const changes. Match
    // them to slotless readers as well, outside the installed-index lock.
    let keys = if u.hydrate.pool_bridge().is_some() {
        let anchors = crate::dirs::Anchors::current(&crate::std_dir());
        defs.iter().filter(|&&d| u.prog.has_def(d)).filter_map(|&d| pool_definition_key(u, d, &anchors)).collect::<Vec<_>>()
    } else { Vec::new() };
    pool_index(u, |p| {
        let mut roots = Vec::new();
        for &file in files {
            if let Some(v) = p.files.get(&u.prog.first_version(file)) { roots.extend_from_slice(v); }
        }
        for (&krate, v) in &p.interfaces {
            if visible[krate as usize] { roots.extend_from_slice(v); }
        }
        for d in defs {
            if let Some(v) = p.definitions.get(d) { roots.extend_from_slice(v); }
        }
        for key in keys {
            if let Some(v) = p.struct_by_key.get(&key) {
                roots.extend(v.iter().map(|&(_, slot)| slot));
            }
        }
        roots.sort_unstable();
        roots.dedup();
        roots
    }).unwrap_or_default()
}

/// A frame's slot runs text the program no longer has (JP-L F2): a fn an edit removed or
/// replaced (its def stays in a version of its file that is no longer current), or a closure or
/// coroutine inside one, up the chain of its parents; a twin as its slot. Or a closure a patch
/// kept on its old code while its parent stays (Unit::kept_old). Such a slot is never checked
/// against the new definitions, so a layout patch cannot know what its frame holds. The answer
/// names the fn and its version, or the patch that kept it. Glue and shims are code of types,
/// not text: None.
pub(crate) fn retired_text(u: &Unit, id: u32) -> Option<String> {
    let mut s = id;
    for _ in 0..64 {
        if s as usize >= u.fns.len() {
            return None;
        }
        if let Some(&(gen, why)) = u.kept_old.get(&s) {
            return Some(format!("in the code patch gen {gen} kept it on ({why})"));
        }
        match u.fns[s as usize].key() {
            FnKey::Inst(d, _) => {
                // (a body-local definition is in its skeleton owner's text: named by it, not opened)
                let d = &d.skeleton();
                if d.0 as usize >= u.prog.defs.len() {
                    return None;
                }
                let file = u.prog.def(*d).file;
                if u.prog.is_current_version(file) {
                    return None;
                }
                let (k, now) = u.prog.version_number(file);
                let path = u.prog.file_paths.get(file as usize).map_or("?", |p| p.rsplit('/').next().unwrap_or(p));
                return Some(format!("in text an edit retired (`{}` of version {k} of {path}; the program's is version {now})", def_name(&u.prog, *d)));
            }
            FnKey::Closure(_, _, parent) => s = *parent,
            FnKey::Sandbox(t) | FnKey::Plain(t) | FnKey::Ctfe(t) => s = *t,
            _ => return None,
        }
    }
    None
}

/// What of retired text a value of type `t` can still run (JP-L T3c, K2 and K3): a closure a
/// patch kept on its old code (Unit::kept_at), or a fn item or closure of a fn the program no
/// longer has (retired_text's binding rule), held by value or behind a pointer, through ADT
/// and closure arguments, captures, tuples, arrays, slices, fn pointers, trait-object and alias
/// arguments. Some: what it is, for the refusal; a type nested past the cap counts as one.
pub(super) fn retired_in(u: &Unit, t: TyId, depth: u32) -> Option<String> {
    retired_hit(u, t, depth).map(|h| h.0)
}

/// How likely a value of closure slot `k` is to exist, as a rank (lower first): its first code
/// came from a call (its parent's code ran and called it), it has code, then by slot.
pub(super) fn closure_rank(u: &Unit, k: u32) -> u64 {
    let f = &u.fns[k as usize];
    ((!f.is_first_by_call(Ordering::Acquire)) as u64) << 33 | ((!f.is_compiled()) as u64) << 32 | k as u64
}

/// retired_in with the rank of what it found (closure_rank; a fn item or an unnamed closure after
/// every named one): a check that finds several says the likeliest.
pub(super) fn retired_hit(u: &Unit, t: TyId, depth: u32) -> Option<(String, u64)> {
    use crate::types::TyKind::*;
    const UNNAMED: u64 = 3 << 32;
    if depth > 16 {
        return Some(("a value nested too deep to read".to_string(), UNNAMED));
    }
    let tys = &u.tcx.tys;
    let any = |l: crate::types::TyList| tys.list(l).iter().find_map(|a| retired_hit(u, *a, depth + 1));
    let gone = |d: DefId| { let d = d.skeleton(); (d.0 as usize) < u.prog.defs.len() && !u.prog.is_current_version(u.prog.def(d).file) };
    match tys.kind(t).clone() {
        Adt(_, args, _) => any(args),
        Ref(_, x, _) | Ptr(_, x) | Slice(x) | Array(x, _) => retired_hit(u, x, depth + 1),
        Tuple(v) => any(v),
        FnPtr(ps, r, _, _) => any(ps).or_else(|| retired_hit(u, r, depth + 1)),
        FnDef(d, args, _) => if gone(d) { Some((format!("`{}`, of text an edit retired", u.prog.def_path(d)), UNNAMED)) } else { any(args) },
        Closure(file, expr, c) => {
            if u.kept_at.contains(&(file, expr)) {
                let kept = u.kept_old.iter().filter(|e| matches!(*u.fns[*e.0 as usize].key(), FnKey::Closure(f, x, _) if (f, x) == (file, expr))).min_by_key(|e| *e.0);
                return Some(match kept {
                    Some((k, (gen, why))) => (format!("{}, which patch gen {gen} kept on its old code ({why})", slot_shown(u, *k)), closure_rank(u, *k)),
                    None => ("a closure a patch kept on its old code".to_string(), UNNAMED),
                });
            }
            match tys.kind(c.parent_args).clone() {
                FnDef(d, _, _) if gone(d) => {
                    // (a closure has a slot per parent slot that lowered it: the one with code)
                    let slot = u.closures_of_files(&[file]).into_iter().filter(|&k| matches!(*u.fns[k as usize].key(), FnKey::Closure(f, e, _) if (f, e) == (file, expr))).min_by_key(|&k| (!u.fns[k as usize].is_compiled(), k));
                    return Some(match slot {
                        Some(k) => (format!("{}, of text an edit retired", slot_shown(u, k)), closure_rank(u, k)),
                        None => (format!("a closure of `{}`, of text an edit retired", u.prog.def_path(d)), UNNAMED),
                    });
                }
                FnDef(_, args, _) => if let Some(x) = any(args) { return Some(x) },
                _ => {}
            }
            retired_hit(u, c.tupled_upvars_ty, depth + 1)
        }
        Dyn(_, args, bounds, ..) => any(args).or_else(|| tys.list(bounds).iter().find_map(|b| retired_hit(u, b.1, depth + 1))),
        Alias(_, a) => any(a.args),
        _ => None,
    }
}

pub(super) fn twins_of(u: &Unit, s: u32) -> impl Iterator<Item = u32> {
    crate::sandbox::twin_of(u, s).into_iter().chain(crate::ctfe_twin::twin_of(u, s)).chain(u.plain_twin_of(s))
}

/// Slot `s`'s hosts: the slots whose code took its body in, as a copy (`inlined_into`) or as an
/// answer read from it without a copy (`facts`: a callee's nocapture or nounwind answer,
/// Unit::fact_deps). A change of its body builds them again, as their next call needs: a caller's
/// sibling call made on a callee keeping no copy of a frame address would hand a dangling one to
/// a new body that keeps it, and a call made on a callee that cannot unwind has no landing for a
/// new body that panics.
///
/// A host linked from the disk cache or the startup image also stood on the answers of callees
/// this session has not compiled, whose own answers no list here names yet. Such a host is one of
/// `s`'s when `s` is in a file its answers reach (`DepGraph::summary_file_hosts`) and one of its
/// direct nounwind callees is still unbuilt: the chain from it to `s` passes through that callee.
/// Once every direct callee is built or linked, their own lists carry the chain and the file is
/// not asked.
pub(super) fn hosts_of(u: &Unit, s: u32, facts: &FactReaders) -> Vec<u32> {
    let mut v = u.copies_of(s).into_owned();
    let coarse = !u.fact_deps.summary_file_hosts.is_empty();
    let readers = facts.of(s);
    if readers.is_empty() && !coarse {
        return v;
    }
    let mut have: crate::fxhash::HashSet<u32> = v.iter().copied().collect();
    v.extend(readers.into_iter().filter(|&c| have.insert(c)));
    if coarse {
        if let Some(file) = slot_source_file(u, s).and_then(|f| u.prog.file_paths.get(f as usize)) {
            let hosts = u.fact_deps.summary_hosts_for_file(crate::jit::DepGraph::file_path_hash(file));
            v.extend(hosts.iter().copied().filter(|&h| h != s && have.insert(h)));
        }
    }
    v
}

/// The source file slot `s`'s body is in (a twin's: its base's). None: a shim or glue.
fn slot_source_file(u: &Unit, mut s: u32) -> Option<u32> {
    loop {
        if s as usize >= u.fns.len() {
            return None;
        }
        match u.fns[s as usize].key() {
            FnKey::Plain(b) | FnKey::Sandbox(b) | FnKey::Ctfe(b) => s = *b,
            FnKey::Inst(d, _) => return Some(u.prog.def(*d).file),
            FnKey::Closure(file, ..) => return Some(*file),
            _ => return None,
        }
    }
}

/// Per slot, the slots whose build stood on an answer read from its body ([`fact_readers`]): one
/// chain of readers per slot through a flat list, as a patch asks for a few of the program's slots.
#[derive(Default)]
pub(super) struct FactReaders {
    /// per slot, its newest entry in `readers`, plus one (0: none)
    newest: Vec<u32>,
    /// (reader, the slot's entry before it, plus one)
    readers: Vec<(u32, u32)>,
}

impl FactReaders {
    fn add(&mut self, slot: u32, reader: u32) {
        if slot as usize >= self.newest.len() { self.newest.resize(slot as usize + 1, 0); }
        let newest = &mut self.newest[slot as usize];
        self.readers.push((reader, *newest));
        *newest = u32::try_from(self.readers.len()).expect("fewer than 2^32 readers");
    }

    /// The readers of `slot`: each once, in slot order.
    pub(super) fn of(&self, slot: u32) -> Vec<u32> {
        let mut found = Vec::new();
        let mut at = self.newest.get(slot as usize).copied().unwrap_or(0);
        while at != 0 {
            let (reader, before) = self.readers[at as usize - 1];
            found.push(reader);
            at = before;
        }
        found.sort_unstable();
        found.dedup();
        found
    }
}

/// The readers of every slot's answers (`Unit::fact_deps`' nocapture, nounwind and callee-summary
/// lists the other way round): one pass per patch.
pub(super) fn fact_readers(u: &Unit) -> FactReaders {
    let mut m = FactReaders { newest: vec![0; u.fns.len()], readers: Vec::new() };
    let summaries = u.summary_deps();
    for deps in [&summaries.nocapture, &summaries.nounwind] {
        for (&caller, deps) in deps {
            for &d in deps {
                if let Some(slot) = u.resolve_callee(d).as_slot() {
                    if slot != caller { m.add(slot, caller); }
                }
            }
        }
    }
    for (&caller, deps) in &u.fact_deps.ip_summary {
        for &d in deps { m.add(d, caller); }
    }
    pool_index(u, |p| {
        for (&s, hosts) in &p.hosts {
            for &host in hosts { m.add(s, host); }
        }
        // Rollback restores the old code word. Staging may already have
        // consumed its reverse copies, so recover them from the forward list.
        for &(host, at) in p.installed.keys() {
            if u.fns[host as usize].code != at { continue; }
            for &s in u.fact_deps.inlined_of(host) { m.add(s, host); }
            if let FnKey::Plain(base) = *u.fns[host as usize].key() {
                if u.fns[base as usize].is_borrowed() { m.add(host, base); }
            }
        }
    });
    m
}

/// The code to build again for the closures and async bodies `rebind` pairs (old, new), each old
/// one marked patched first (never inlined again: a build calls it, and its forwarder runs the new
/// version): every slot that inlined one (`inlined_into`: its RIR or code holds a copy) or stood on an
/// answer read from its body (`hosts_of`: the forwarder runs another body), their
/// twins built from their RIR, and theirs in turn -- a slot `rebuilt` already holds included (built
/// before the pairing, it may have taken the copy in again). Not the old closures of the rebuilt
/// parents (rebound: their code is a forwarder; kept: their own old code) nor those parents (their
/// new code lowers the new closures).
pub(super) fn rebound_hosts(u: &mut Unit, rebind: &[(u32, u32)], rebuilt: &[u32]) -> Vec<u32> {
    u.fold_linked_copies();
    let parent = |c: u32| match *u.fns[c as usize].key() { FnKey::Closure(_, _, p) => Some(p), _ => None };
    let olds: Vec<u32> = u.closures_of_slots(rebuilt.iter().copied()).into_iter().filter(|&c| !lowered_now(u, c)).chain(rebind.iter().map(|x| x.0)).collect();
    let mut seen: crate::fxhash::HashSet<u32> = olds.iter().copied().collect();
    seen.extend(olds.iter().filter_map(|&c| parent(c)));
    for &(o, _) in rebind {
        jit::mark_patched(u, o);
    }
    let mut hosts = Vec::new();
    let mut work: Vec<u32> = rebind.iter().map(|x| x.0).collect();
    let facts = if work.is_empty() { Default::default() } else { fact_readers(u) };
    while let Some(s) = work.pop() {
        let mut deps = hosts_of(u, s, &facts);
        // (a rebound version's own twins are other builds of its old body, not hosts)
        if !rebind.iter().any(|x| x.0 == s) {
            deps.extend(twins_of(u, s));
        }
        for d in deps {
            if seen.insert(d) {
                hosts.push(d);
                work.push(d);
            }
        }
    }
    hosts
}

/// K2: frame slot `slot` (a twin as its slot) can still call code of retired text after the
/// install: its key's types (an instance's generic arguments, a closure's owner's, a shim's, a
/// glue's type) hold one (retired_in): a generic `pump::<F>` over a kept closure.
pub(crate) fn over_retired(u: &Unit, slot: u32) -> Option<String> {
    key_types(u, slot).into_iter().find_map(|t| retired_in(u, t, 0))
}

/// The types slot `slot`'s code was built over: an instance's generic arguments (a closure's:
/// its owner's), a shim's, a glue's type; a twin's are its slot's.
pub(super) fn key_types(u: &Unit, slot: u32) -> Vec<TyId> {
    let mut s = slot;
    for _ in 0..64 {
        if s as usize >= u.fns.len() {
            break;
        }
        match u.fns[s as usize].key() {
            FnKey::Inst(_, args) => return args.clone(),
            FnKey::Shim(sh) => return sh.args.clone(),
            FnKey::Glue(_, t) => return vec![*t],
            FnKey::Closure(_, _, parent) => s = *parent,
            FnKey::Sandbox(t) | FnKey::Plain(t) | FnKey::Ctfe(t) => s = *t,
        }
    }
    Vec::new()
}

/// A trait object the running code made of a type in which `ty_hit` finds something (the
/// vtables this run lowered, by their source type), or whose code `slot_hit` finds it in (those
/// linked from the disk cache or placed from the startup image, by the slots they hold: their
/// source type is not kept): the object's type and what was found. `ty_hit` ranks what it finds
/// (lower first, 0: take it): of several lowered vtables the lowest, then by the object's type.
/// Only trait objects that were made count (their vtables' made cells, MadeVtables): one only
/// code that never ran would make holds nothing, so nothing waits for a restart for it.
pub(super) fn stored_in_objects(u: &Unit, ty_hit: &dyn Fn(TyId) -> Option<(String, u64)>, slot_hit: &dyn Fn(u32) -> Option<String>) -> Option<(String, String)> {
    let lowered = u.vtables.snapshot();
    // the source types a trait object of which was made, as any of its traits (an upcast reaches
    // the supertraits' vtables through it): a type ty_hit can hit holds code an edit retires, so
    // every coercion of it sets its vtable's made cell (lower.rs note_made)
    let made_src: crate::fxhash::HashSet<TyId> = lowered.iter().filter(|(_, &a)| u.syms.data_at(a).is_some_and(|s| u.syms.is_made(s))).map(|((src, _), _)| *src).collect();
    let mut best: Option<(u64, String, String)> = None;
    for (src, _) in lowered.keys() {
        if !made_src.contains(src) && may_hold_code(&u.tcx.tys, *src, 0) {
            continue;
        }
        let Some((h, rank)) = ty_hit(*src) else { continue };
        let of = object_type_name(u, *src);
        if best.as_ref().is_none_or(|b| (rank, &of) < (b.0, &b.1)) {
            best = Some((rank, of, h));
        }
        if rank == 0 {
            break;
        }
    }
    if let Some((_, of, h)) = best {
        return Some((of, h));
    }
    let lowered: crate::fxhash::HashSet<u64> = lowered.values().copied().collect();
    let cached = u.syms.vtable_objs();
    let mut made = MadeVtables::default();
    let mut thunks = Vec::new();
    for (a, n) in &cached {
        let a = *a;
        if lowered.contains(&a) || !made.is_made(u, &cached, a) {
            continue;
        }
        if let Some((src, _)) = pool_index(u, |p| p.vtables.get(&a).copied()).flatten() {
            if let Some((h, _)) = ty_hit(src) { return Some((object_type_name(u, src), h)); }
        }
        thunks.clear();
        crate::syms::data_thunks(u, a, &mut thunks);
        if let Some(h) = thunks.iter().find_map(|&sl| slot_hit(sl)) {
            let of = stored_vtable_type_name(u, a).unwrap_or_else(|| format!("`{}`", vtable_name_types(n).map_or_else(|| n.clone(), |t| t.0)));
            return Some((of, h));
        }
    }
    None
}

/// Whether trait objects with a vtable the disk cache or the startup image linked may exist, by
/// address: its made cell is set (code made one, a twin that can make one was built, or linked
/// data points at it), or a made vtable points at it (a supertrait's, which an upcast reaches), or
/// it has no cell and none points at it (its makers set none: a type that holds no code an edit
/// retires). A vtable only code that never ran would make is not. Asked per patch, per vtable.
#[derive(Default)]
pub(super) struct MadeVtables {
    /// vtable -> the vtables that point at it (made on first need: one pass over them all)
    pub(super) parents: Option<crate::fxhash::HashMap<u64, Vec<u64>>>,
}

impl MadeVtables {
    pub(super) fn is_made(&mut self, u: &Unit, all: &[(u64, String)], a: u64) -> bool {
        self.made_in(u, all, a, 0)
    }

    pub(super) fn made_in(&mut self, u: &Unit, all: &[(u64, String)], a: u64, depth: u32) -> bool {
        let Some(s) = u.syms.data_at(a) else { return true };
        if u.syms.is_made(s) {
            return true;
        }
        let parents = self.parents.get_or_insert_with(|| {
            let mut m: crate::fxhash::HashMap<u64, Vec<u64>> = Default::default();
            let mut sup = Vec::new();
            for (p, _) in all {
                sup.clear();
                crate::syms::vtable_supers(u, *p, &mut sup);
                for &x in &sup {
                    m.entry(x).or_default().push(*p);
                }
            }
            m
        });
        let ps = parents.get(&a).cloned().unwrap_or_default();
        if ps.is_empty() {
            return !u.syms.has_made_cell(s);
        }
        // (a trait's supertraits are few and acyclic: the depth only guards a malformed chain)
        depth < 64 && ps.into_iter().any(|p| self.made_in(u, all, p, depth + 1))
    }
}

/// Whether a value of type `t` can hold code an edit can retire: a closure or a fn item, by the
/// walk retired_hit makes (a type nested past its cap counts). A coercion of such a value to a
/// trait object sets the vtable's made cell (lower.rs note_made); one of any other type sets
/// none, and its trait objects count as made (stored_in_objects).
pub(crate) fn may_hold_code(tys: &crate::types::Types, t: TyId, depth: u32) -> bool {
    use crate::types::TyKind::*;
    if depth > 16 {
        return true;
    }
    let any = |l: crate::types::TyList| tys.list(l).iter().any(|a| may_hold_code(tys, *a, depth + 1));
    match tys.kind(t).clone() {
        Closure(..) | FnDef(..) => true,
        Adt(_, args, _) => any(args),
        Ref(_, x, _) | Ptr(_, x) | Slice(x) | Array(x, _) => may_hold_code(tys, x, depth + 1),
        Tuple(v) => any(v),
        FnPtr(ps, r, _, _) => any(ps) || may_hold_code(tys, r, depth + 1),
        Dyn(_, args, bounds, ..) => any(args) || tys.list(bounds).iter().any(|b| may_hold_code(tys, b.1, depth + 1)),
        Alias(_, a) => any(a.args),
        _ => false,
    }
}

/// K3: a value that can run code of retired text may be stored where no frame shows it, so a
/// layout patch cannot know what that code holds: a trait object made of a type holding one
/// (retired_in; the vtables this run lowered, and those linked from the disk cache or placed from
/// the startup image, by the code they hold), or a retired slot whose address is taken (a fn
/// pointer to a removed fn, a closure coerced to one). Decided before the threads are paused.
pub(super) fn kept_stored(u: &Unit) -> Option<String> {
    let ty_hit = |t: TyId| retired_hit(u, t, 0);
    let slot_hit = |sl: u32| retired_text(u, sl).map(|r| format!("{} {r}", slot_shown(u, sl))).or_else(|| over_retired(u, sl));
    if let Some((of, x)) = stored_in_objects(u, &ty_hit, &slot_hit) {
        return Some(format!("the running code made trait objects of {of}, which hold {x}"));
    }
    let taken = u.code.read().unwrap_or_else(|e| e.into_inner()).taken_slots();
    taken.into_iter().find_map(|sl| retired_text(u, sl).map(|r| format!("the address of {} is taken, and a stored pointer can still run it {r}", slot_shown(u, sl))))
}

/// The def of closure slot `c`'s owning fn: up its parents to the instance (a twin as its slot).
pub(super) fn closure_owner_def(u: &Unit, c: u32) -> Option<DefId> {
    let mut s = c;
    for _ in 0..64 {
        match u.fns[s as usize].key() {
            FnKey::Closure(_, _, p) => s = *p,
            FnKey::Sandbox(t) | FnKey::Plain(t) | FnKey::Ctfe(t) => s = *t,
            // (a body-local definition's owning fn is its skeleton owner)
            FnKey::Inst(d, _) => { let d = d.skeleton(); return ((d.0 as usize) < u.prog.defs.len()).then_some(d) }
            _ => return None,
        }
    }
    None
}

/// Closure slot `c` is what a lowering of its owning fn makes today (JP-L T3c, state A): its key
/// is the file version its owner's def is in, and that version is current. Otherwise its key is
/// an older version: its parent's running code still makes it while no patch has rebuilt the
/// parent since its def moved on (state B: `retarget_file` moved the def, the text is the same),
/// or a patch superseded it (state C: a forwarder to a state-A closure, or a Unit::kept_old
/// entry). The rebind blocks pair state-A closures of a rebuilt parent with its others, and
/// kept_retired is the complement.
pub(crate) fn lowered_now(u: &Unit, c: u32) -> bool {
    let FnKey::Closure(file, _, _) = *u.fns[c as usize].key() else { return false };
    closure_owner_def(u, c).is_some_and(|d| {
        let now = u.prog.def(d).file;
        now == file && u.prog.is_current_version(now)
    })
}

/// Whether old closure `o` of a rebuilt parent, which the patch did not rebind, is now code of a
/// text the program no longer has while its owning fn stays the program's (Unit::kept_old): the
/// owner's def is bound in a current version, and `o` is not what its lowering makes
/// (lowered_now). An owner the patch removed or replaced: retired_text answers through the
/// owner, no entry.
pub(super) fn kept_retired(u: &Unit, o: u32) -> bool {
    let Some(d) = closure_owner_def(u, o) else { return false };
    def_is_bound(&u.prog, d) && u.prog.is_current_version(u.prog.def(d).file) && !lowered_now(u, o)
}

/// Rebuilt parents a patch left with a compiled old closure and no closure of their current
/// lowering (no closure at all in the new text, or the new lowering not made when the rebind
/// block decided: JP-L T3c correction 4). Read by tests and the hot-failure ledger.
pub(crate) static UNLOWERED_PARENTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether `d` is still the program's (bound in its module, or in its impl's or bound trait's
/// item list): an edit that replaced or removed a fn unbinds it, while code in flight keeps its
/// slots. An item an edit dropped from a fn body it changed (an inner struct's impl) is left in
/// the version it came from, and is no longer the program's either.
pub(super) fn def_is_bound(prog: &crate::program::Program, d: DefId) -> bool {
    let def = prog.def(d);
    if !prog.is_current_version(def.file) {
        return false;
    }
    let parent = def.parent;
    if parent != crate::program::NO_DEF && prog.def(parent).kind == DefKind::Impl {
        return prog.impls.get(prog.def(parent).sub as usize).map_or(false, |i| i.items.contains(&d));
    }
    if parent != crate::program::NO_DEF && prog.def(parent).kind == DefKind::Trait {
        return prog.traits.get(prog.def(parent).sub as usize).is_some_and(|v| v.contains(&d)) && def_is_bound(prog, parent);
    }
    prog.mods.get(def.scope as usize).map_or(false, |m| m.values.get(&def.name) == Some(&d) || m.types.get(&def.name) == Some(&d))
}

/// The two types a vtable's data name gives (syms::VTABLE_NAME: `vtable:<type>#<hash>:<dyn
/// type>#<hash>`, jit.rs Unit::vtable), as printed, without their hashes.
pub(super) fn vtable_name_types(name: &str) -> Option<(String, String)> {
    let (t, dy) = crate::syms::vtable_name_parts(name)?;
    let bare = |t: &str| t.rsplit_once('#').map_or(t, |x| x.0).to_string();
    Some((bare(t), bare(dy)))
}

/// "T` as `dyn Tr" from a vtable's data name, for a message's backquotes.
pub(super) fn vtable_types(name: &str) -> String {
    match vtable_name_types(name) {
        Some((t, d)) => format!("{t}` as `{d}"),
        None => name.to_string(),
    }
}

/// A trait object's type as a person reads it in a restart's reason, in the program's own terms:
/// a closure (or async block) by the fn that defines it and where it is, any other type by its
/// path, in backquotes. Another crate's closure or type (std's thread start, an iterator adapter)
/// that holds one of the program's own is named by that one, then by itself: `the closure in
/// `app::main` at src/main.rs:12:24, passed to `std::thread::Builder::spawn_unchecked_``.
pub(super) fn object_type_name(u: &Unit, t: TyId) -> String {
    use crate::types::TyKind::*;
    match u.tcx.tys.kind(t).clone() {
        Closure(file, e, c) => {
            let owner = closure_owner(u, c.parent_args);
            closure_desc(u, file, e, owner.as_ref().map(|(d, args)| (*d, &args[..])), Some(c.tupled_upvars_ty))
        }
        Adt(d, args, _) if !own_def(u, d) => match u.tcx.tys.list(args).iter().find_map(|x| own_part(u, *x, 1)) {
            Some(inner) => format!("{}, inside `{}`", inner, crate::typeck::item_path(&u.prog, &u.tcx, d)),
            None => format!("`{}`", crate::typeck::type_name(&u.prog, &u.tcx, t)),
        },
        _ => format!("`{}`", crate::typeck::type_name(&u.prog, &u.tcx, t)),
    }
}

/// Whether `d` is of the program's own crates (the run's app crates: CrateInfo::validate).
pub(super) fn own_def(u: &Unit, d: DefId) -> bool {
    u.prog.crates.get(u.prog.def(d).krate as usize).is_some_and(|c| c.validate)
}

/// A closure type's defining fn and its instance's generic arguments (its `parent_args`).
pub(super) fn closure_owner(u: &Unit, parent_args: TyId) -> Option<(DefId, Vec<TyId>)> {
    match u.tcx.tys.kind(parent_args) {
        crate::types::TyKind::FnDef(d, args, _) => Some((*d, u.tcx.tys.list(*args).to_vec())),
        _ => None,
    }
}

/// Closure `e` of `file` (`owner` its defining fn with its instance's arguments, `upvars` what
/// it captures) in the program's own terms (object_type_name): a closure of another crate's fn
/// that holds one of the program's is named by that one, then as passed to its fn.
pub(super) fn closure_desc(u: &Unit, file: u32, e: u32, owner: Option<(DefId, &[TyId])>, upvars: Option<TyId>) -> String {
    if let Some((d, args)) = owner.filter(|(d, _)| !own_def(u, *d)) {
        if let Some(inner) = args.iter().copied().chain(upvars).find_map(|x| own_part(u, x, 1)) {
            return format!("{}, passed to `{}`", inner, crate::typeck::item_path(&u.prog, &u.tcx, d));
        }
    }
    closure_name(u, file, e, owner)
}

/// The program's own closure or type `t` is or holds, the outermost first (another crate's
/// wrappers peeled), named as object_type_name names it. None: it holds none.
pub(super) fn own_part(u: &Unit, t: TyId, depth: u32) -> Option<String> {
    use crate::types::TyKind::*;
    if depth > 16 {
        return None;
    }
    let tys = &u.tcx.tys;
    let first = |l: crate::types::TyList| tys.list(l).iter().find_map(|x| own_part(u, *x, depth + 1));
    match tys.kind(t).clone() {
        Closure(file, e, c) => {
            let owner = closure_owner(u, c.parent_args);
            match &owner {
                Some((d, args)) if own_def(u, *d) => Some(closure_name(u, file, e, Some((*d, &args[..])))),
                _ => owner.iter().flat_map(|(_, args)| args.iter().copied()).chain([c.tupled_upvars_ty]).find_map(|x| own_part(u, x, depth + 1)),
            }
        }
        Adt(d, args, _) => {
            if own_def(u, d) {
                Some(format!("`{}`", crate::typeck::type_name(&u.prog, &u.tcx, t)))
            } else {
                first(args)
            }
        }
        Ref(_, x, _) | Ptr(_, x) | Slice(x) | Array(x, _) => own_part(u, x, depth + 1),
        Tuple(v) => first(v),
        FnDef(_, args, _) => first(args),
        _ => None,
    }
}

/// Closure (or async block) `e` of `file` as a person reads it: `the closure in `f` at
/// src/a.rs:12:9`, `f` its defining fn (with the generic arguments its instance has).
pub(super) fn closure_name(u: &Unit, file: u32, e: u32, owner: Option<(DefId, &[TyId])>) -> String {
    let in_fn = owner.map_or_else(String::new, |(d, args)| {
        let args = if args.is_empty() { String::new() } else { format!("::<{}>", args.iter().map(|a| crate::typeck::type_name(&u.prog, &u.tcx, *a)).collect::<Vec<_>>().join(", ")) };
        format!(" in `{}{}`", crate::typeck::item_path(&u.prog, &u.tcx, d), args)
    });
    // an async fn's body is named by its fn's place
    if e & crate::tcx::ASYNC_FN_BODY != 0 {
        let at = owner.map_or_else(|| "source position unknown".to_string(), |(d, _)| {
            let def = u.prog.def(d);
            u.pos_str(def.file, u.prog.files[def.file as usize].ast.item(def.item).lo)
        });
        return format!("the body{} at {}", in_fn, at);
    }
    let x = u.prog.files.get(file as usize).filter(|f| f.ast.has_expr(crate::ast::ExprId(e))).map(|f| f.ast.expr(crate::ast::ExprId(e)));
    let what = if x.is_some_and(|x| matches!(x.kind(), crate::ast::ExprKind::Async(..))) { "the async block" } else { "the closure" };
    let at = x.map_or_else(|| "source position unknown".to_string(), |x| u.pos_str(file, x.lo));
    format!("{}{} at {}", what, in_fn, at)
}

/// The type of the trait objects of vtable `a` (one this run did not lower) as a person reads it
/// (object_type_name), from the code it holds: its drop glue's type, else a closure's body or a
/// shim over a closure. None when its code does not say (the data name's type then).
pub(super) fn stored_vtable_type_name(u: &Unit, a: u64) -> Option<String> {
    let mut thunks = Vec::new();
    crate::syms::data_thunks(u, a, &mut thunks);
    let keys = || thunks.iter().map(|&s| u.fns[s as usize].key());
    if let Some(t) = keys().find_map(|k| match k {
        FnKey::Glue(crate::jit::GLUE_DROP, t) => Some(*t),
        _ => None,
    }) {
        return Some(object_type_name(u, t));
    }
    keys().find_map(|k| match k {
        FnKey::Closure(file, e, p) => Some(closure_desc(u, *file, *e, slot_instance(u, *p), None)),
        FnKey::Shim(sh) => sh.args.iter().find(|t| matches!(u.tcx.tys.kind(**t), crate::types::TyKind::Closure(..))).map(|t| object_type_name(u, *t)),
        _ => None,
    })
}

/// A fn of a trait impl that stays (not in `removed`): its impl and the trait's item it implements.
pub(super) fn override_of(prog: &crate::program::Program, tcx: &crate::tcx::Tcx, d: DefId, removed: &[DefId]) -> Option<(DefId, DefId)> {
    let def = prog.def(d);
    if def.kind != DefKind::AssocFn || def.parent == crate::program::NO_DEF || prog.def(def.parent).kind != DefKind::Impl || !tcx.impl_trait(prog, def.parent).is_some() || removed.contains(&def.parent) {
        return None;
    }
    Some((def.parent, *prog.trait_item_def_id.get(&d)?))
}

/// Slot `s` as a restart's reason names it: a closure (or async block) by the fn that makes it and
/// its place, a library's closure by the program's closure it carries (closure_desc), anything
/// else by its path in backticks. A closure's own name (`{closure#462}@21`) is the JIT's number.
pub(crate) fn slot_shown(u: &Unit, s: u32) -> String {
    match u.fns[s as usize].key() {
        FnKey::Closure(file, e, _) => closure_desc(u, *file, *e, slot_instance(u, s), None),
        _ => format!("`{}`", u.fns[s as usize].name()),
    }
}

/// The instance slot `s` is code of (a closure's: its fn's).
pub(super) fn slot_instance(u: &Unit, s: u32) -> Option<(DefId, &[TyId])> {
    let mut k = s;
    for _ in 0..64 {
        if k as usize >= u.fns.len() { return None; }
        match u.fns[k as usize].key() {
            FnKey::Closure(_, _, p) | FnKey::Plain(p) | FnKey::Sandbox(p) | FnKey::Ctfe(p) => k = *p,
            FnKey::Inst(d, args) => return Some((*d, args)),
            _ => return None,
        }
    }
    None
}

/// Whether slot `s` is code of a fn that is no longer the program's (`removed` by this edit, or
/// replaced by an earlier one), or a closure an earlier patch superseded (Unit::superseded): code
/// in flight, which keeps its slots and is never rebuilt against the new definitions (its old text
/// need not check against them).
pub(super) fn in_flight_only(u: &Unit, s: u32, removed: &[DefId]) -> bool {
    if u.superseded(s) {
        return true;
    }
    let Some((d, _)) = slot_instance(u, s) else { return false };
    let def = u.prog.def(d);
    if removed.contains(&d) {
        return true;
    }
    // a trait's provided method is its trait's
    if def.parent != crate::program::NO_DEF && u.prog.def(def.parent).kind == DefKind::Trait {
        return removed.contains(&def.parent) || !def_is_bound(&u.prog, d);
    }
    matches!(def.kind, DefKind::Fn | DefKind::AssocFn) && !def_is_bound(&u.prog, d)
}

/// Whether type `t` names an ADT of one of `crates`.
pub(super) fn ty_in_crates(u: &Unit, t: TyId, crates: &[u32], depth: u32) -> bool {
    use crate::types::TyKind::*;
    if depth > 16 {
        return true;
    }
    match u.tcx.tys.kind(t).clone() {
        Adt(d, args, _) => crates.contains(&u.prog.def(d).krate) || u.tcx.tys.list(args).iter().any(|a| ty_in_crates(u, *a, crates, depth + 1)),
        Ref(_, x, _) | Ptr(_, x) | Slice(x) | Array(x, _) => ty_in_crates(u, x, crates, depth + 1),
        Tuple(v) => u.tcx.tys.list(v).iter().any(|a| ty_in_crates(u, *a, crates, depth + 1)),
        Closure(..) | FnDef(..) | Dyn(..) | Alias(..) => true,
        _ => false,
    }
}

/// Whether `key` is an instance of crates no edit touched, so the disk cache's code for it is
/// this session's (its keys hold the crates' fingerprints from the run's start).
pub(super) fn unedited_inst(u: &Unit, key: &FnKey) -> bool {
    match key {
        FnKey::Inst(d, args) => {
            let ed = edited_crates();
            !ed.contains(&u.prog.def(*d).krate) && !args.iter().any(|a| ty_in_crates(u, *a, &ed, 0))
        }
        _ => false,
    }
}

/// Whether type `t` names one of the ADTs `ds` (by value, through references, generics, tuples).
pub(super) fn ty_mentions(u: &Unit, t: TyId, ds: &[DefId], depth: u32) -> bool {
    use crate::types::TyKind::*;
    if depth > 16 {
        return false;
    }
    match u.tcx.tys.kind(t).clone() {
        Adt(d, args, _) => ds.contains(&d) || u.tcx.tys.list(args).iter().any(|a| ty_mentions(u, *a, ds, depth + 1)),
        Ref(_, x, _) | Ptr(_, x) | Slice(x) | Array(x, _) => ty_mentions(u, x, ds, depth + 1),
        Tuple(v) => u.tcx.tys.list(v).iter().any(|a| ty_mentions(u, *a, ds, depth + 1)),
        _ => false,
    }
}

/// The ADTs type `t` names (as ty_mentions walks it).
pub(super) fn ty_adts(u: &Unit, t: TyId, out: &mut Vec<DefId>, depth: u32) {
    use crate::types::TyKind::*;
    if depth > 16 {
        return;
    }
    match u.tcx.tys.kind(t).clone() {
        Adt(d, args, _) => {
            if !out.contains(&d) {
                out.push(d);
            }
            for a in u.tcx.tys.list(args).iter() {
                ty_adts(u, *a, out, depth + 1);
            }
        }
        Ref(_, x, _) | Ptr(_, x) | Slice(x) | Array(x, _) => ty_adts(u, x, out, depth + 1),
        Tuple(v) => for a in u.tcx.tys.list(v).iter() { ty_adts(u, *a, out, depth + 1) },
        _ => {}
    }
}

/// This module's part of reload::reset_statics.
pub(super) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&POOL_UNITS, relax_session::sync::Mutex::new(Vec::new()));
    reset(&UNLOWERED_PARENTS, std::sync::atomic::AtomicU64::new(0));
    reset(&NAMING_EACH, std::sync::atomic::AtomicU64::new(0));
    reset(&NAMING_BATCH, std::sync::Mutex::new(None));
    reset(&NAMING_TRIED, std::sync::atomic::AtomicBool::new(false));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An edit of a callee builds again every slot that stood on an answer read from it, though
    /// the callee holds no copy record of them: its nounwind answer (a new body that panics
    /// would unwind into a call with no landing) and its nocapture answer, beside the hosts that
    /// inlined it. A host linked from the cache whose answers reach the edited file through a
    /// callee not built this session is among them until that callee's own lists exist.
    #[test]
    fn dep_graph_separates_answer_readers_into_hosts() {
        isolated_test!(dep_graph_separates_answer_readers_into_hosts);
        let (mut u, [a, b, c, d, e, mid, host]) = crate::jit::tests::dep_fixture();
        let facts = fact_readers(&u);
        assert_eq!(hosts_of(&u, c, &facts), [a], "an edit of a nounwind callee builds its caller again");
        assert_eq!(hosts_of(&u, d, &facts), [a], "and an edit of a nocapture callee");
        assert_eq!(hosts_of(&u, b, &facts), [a], "and an edit of an inlined body, once");
        assert!(hosts_of(&u, e, &facts).is_empty(), "a callee that may unwind was assumed nothing of");
        assert!(facts.of(b).is_empty() && facts.of(e).is_empty());
        // both answers of one callee: the reader is named once
        u.fact_deps.record_nocapture(a, [c]);
        assert_eq!(fact_readers(&u).of(c), [a]);
        // `host` is linked code: it stood on `mid` not unwinding, and `mid` (not built this
        // session) on callees in this file
        let file = crate::jit::DepGraph::file_path_hash(&u.prog.file_paths[slot_source_file(&u, c).unwrap() as usize]);
        u.restore_linked_summary_deps(host, &[mid], &[], &[file]);
        let facts = fact_readers(&u);
        assert_eq!(hosts_of(&u, c, &facts), [a, host], "the linked host is built again while its callee's answers are unknown");
        assert_eq!(hosts_of(&u, mid, &facts), [host], "its direct callee names it exactly");
        // `mid` is built: its own list carries the direct chain, and `host` stays covered by the
        // file backstop (needed for sealed callees, exact-slot cap overflow, and mixed-tier hops).
        u.fact_deps.record_nounwind(mid, [c]);
        let facts = fact_readers(&u);
        assert_eq!(hosts_of(&u, c, &facts), [a, mid, host]);
        assert_eq!(hosts_of(&u, mid, &facts), [host]);
        assert_eq!(hosts_of(&u, e, &facts), [host], "e shares the file covered by host's summary backstop");
        drop(u);
    }
}
