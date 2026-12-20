//! A mapping can be shared across units. Its identity bytes are immutable,
//! but slot numbers and decoded types belong to one unit and patch epoch.

use super::*;
use std::sync::{Arc, OnceLock, atomic::{AtomicU32, AtomicU64}};

pub(super) struct IdentView {
    pub(super) store: Arc<Store>,
    pub(super) epoch: u64,
    lineage: OnceLock<u8>,
    existing: OnceLock<Arc<FxHashMap<Vec<u8>, u32>>>,
    pub(super) slot: Box<[AtomicU32]>,
    pub(super) code_row: Box<[AtomicU64]>,
    /// A thunk and a counter can name the same identity with different symbols.
    symbols: Box<[[OnceLock<u32>; 2]]>,
    decoded_key: Box<[OnceLock<Option<DecodedIdentity>>]>,
}

/// The owner can take the key as soon as it decodes. Neither the proof nor
/// the name is required for binding, so the owner never waits for either.
struct DecodedIdentity {
    key: image::LinkKey,
    extra: OnceLock<Option<PreparedIdentity>>,
}

enum PreparedIdentity {
    Verified(Box<image::VerifiedDomain>),
    PlanName(Arc<str>),
}

impl IdentView {
    pub(super) fn open(store: Arc<Store>) -> Self {
        let n = store.ident_table().len();
        Self {
            store, lineage: OnceLock::new(), existing: OnceLock::new(), epoch: crate::jit::patch_epoch(),
            slot: (0..n).map(|_| AtomicU32::new(u32::MAX)).collect(),
            symbols: (0..n).map(|_| [OnceLock::new(), OnceLock::new()]).collect(),
            code_row: (0..n).map(|_| AtomicU64::new(u64::MAX)).collect(),
            decoded_key: (0..n).map(|_| OnceLock::new()).collect(),
        }
    }

    pub(super) fn len(&self) -> usize { self.slot.len() }

    pub(super) fn column_bytes(&self) -> usize {
        std::mem::size_of_val(&*self.slot) + std::mem::size_of_val(&*self.code_row)
            + std::mem::size_of_val(&*self.symbols) + std::mem::size_of_val(&*self.decoded_key)
            + self.decoded_key.iter().filter_map(|cell| cell.get()?.as_ref()?.extra.get()?.as_ref()).map(|item| match item {
                PreparedIdentity::Verified(v) => std::mem::size_of_val(&**v) + v.crates.len() * 4,
                PreparedIdentity::PlanName(name) => name.len(),
            }).sum::<usize>()
    }

    pub(super) fn symbol(&self, tag: u8, word: &[u8]) -> Option<&OnceLock<u32>> {
        let i = u32::from_le_bytes(word.try_into().ok()?) as usize;
        let column = match tag { 7 => 0, 12 => 1, _ => return None };
        Some(&self.symbols.get(i)?[column])
    }

    #[cfg(test)]
    pub(super) fn symbol_count(&self) -> usize {
        self.symbols.iter().flatten().filter(|cell| cell.get().is_some()).count()
    }

    pub(super) fn table_id(&self) -> u128 { self.store.ident_table().table_id() }

    pub(super) fn bytes(&self, id: u32) -> Option<&[u8]> {
        self.store.ident_table().bytes(&self.store, id)
    }

    pub(super) fn hash(&self, id: u32) -> Option<u128> {
        self.store.ident_table().hash(&self.store, id)
    }

    /// Keep a checked slice of the row for probe provenance, including
    /// skipped inputs. A torn part invalidates any mention in the suffix.
    pub(super) fn word<'a>(&self, d: &mut D<'a>) -> Option<&'a [u8]> {
        let start = d.p;
        ((d.u32()? as usize) < self.len()).then(|| &d.b[start..d.p])
    }

    pub(super) fn bind_code_row(&self, id: u32, (p, i): (u32, u32)) {
        self.code_row[id as usize].store((p as u64) << 32 | i as u64, Ordering::Release);
    }

    /// A decoder can defer to the owner, e.g. for a closure's parent.
    /// A deferred decode is also memoized, until the owner binds the slot.
    pub(super) fn decode(&self, id: u32, decoder: &mut image::WorkerDecoder<'_>) -> Option<&image::LinkKey> {
        let mut fresh = None;
        let item = self.decoded_key.get(id as usize)?.get_or_init(|| crate::zone_alloc::slots_with(|| {
            let bytes = self.bytes(id)?;
            let key = decoder.link_key(bytes)?;
            fresh = Some(bytes);
            Some(DecodedIdentity { key, extra: OnceLock::new() })
        })).as_ref()?;
        // Only the worker that published the key does the optional work.
        if let Some(bytes) = fresh {
            item.extra.get_or_init(|| crate::zone_alloc::slots_with(|| match &item.key {
                image::LinkKey::Plain(_) => decoder.verified_domain(&item.key, bytes, self.hash(id)?)
                    .map(|proof| PreparedIdentity::Verified(Box::new(proof))),
                image::LinkKey::Plans(plans) => Some(PreparedIdentity::PlanName(decoder.plan_name(plans))),
            }));
        }
        Some(&item.key)
    }

    pub(super) fn decoded(&self, id: u32) -> Option<&image::LinkKey> {
        Some(&self.decoded_key.get(id as usize)?.get()?.as_ref()?.key)
    }

    pub(super) fn plan_name(&self, id: u32) -> Option<&Arc<str>> {
        let item = self.decoded_key.get(id as usize)?.get()?.as_ref()?;
        let PreparedIdentity::PlanName(name) = item.extra.get()?.as_ref()? else { return None };
        (self.epoch == crate::jit::patch_epoch()).then_some(name)
    }

    /// Check the final key of the slot returned by fn_id_with. This also
    /// rejects aliases from constructor rewrites and folded drop glue.
    pub(super) fn verified(&self, id: u32, slot: u32, key: &FnKey) -> Option<&image::VerifiedDomain> {
        let item = self.decoded_key.get(id as usize)?.get()?.as_ref()?;
        let PreparedIdentity::Verified(proof) = item.extra.get()?.as_ref()? else { return None };
        let image::LinkKey::Plain(decoded) = &item.key else { return None };
        (decoded == key && self.slot[id as usize].load(Ordering::Acquire) == slot).then_some(proof)
    }
}

#[test]
fn ident_view_key_is_available_during_name_initialization() {
    isolated_test!(ident_view_key_is_available_during_name_initialization);
    use super::tests::{open_test_cache, slot, snapshot_dir, unit_over};
    use crate::lower::drop_plan::{plan_key, DropPlan};
    let dir = snapshot_dir("plan_cell", "#![no_std] pub fn host() {}");
    let (u, index) = unit_over(&dir, &[("app", &[])]);
    let host = slot(&u, index["app"], "host");
    let plan = DropPlan::Flat { user_drop: None, steps: Vec::new() };
    let key = plan_key(&u, u.drop_plans.intern(plan));
    let target = u.fn_id(key.clone());
    let mut writer = open_test_cache(&u, &dir.join("cache"));
    let bytes = writer.slot_bytes(&u, target).unwrap();
    let call = RelocAt { at: 0, kind: RelocKind::Imm32, target: Reloc::Call(target) };
    writer.record(&u, host, &[0; 4], &[call], &[], 1);
    writer.flush().unwrap();
    drop(writer);

    let mut cache = open_test_cache(&u, &dir.join("cache"));
    let view = cache.ident_views.iter().find(|v| v.len() != 0).unwrap().clone();
    let id = (0..view.len() as u32).find(|&id| view.bytes(id) == Some(bytes.as_slice())).unwrap();
    let pin = cache.link_symbols(&u).cloned().unwrap();
    let mut worker = LinkWorker::default();
    worker.with_reader(&u, Some(&pin), |r| {
        let reader = r.unwrap();
        let other = IdentView::open(view.store.clone());
        let decoded = reader.link_key(&bytes).unwrap();
        let item = other.decoded_key[id as usize].get_or_init(|| Some(DecodedIdentity {
            key: decoded, extra: OnceLock::new(),
        })).as_ref().unwrap();
        item.extra.get_or_init(|| {
            assert!(other.plan_name(id).is_none());
            assert!(std::ptr::eq(other.decoded(id).unwrap(), &item.key));
            assert!(std::ptr::eq(other.decode(id, reader).unwrap(), &item.key));
            None
        });
        assert!(view.decode(id, reader).is_some());
        assert_eq!(view.plan_name(id).unwrap().as_ref(), crate::lower::fn_name(&u, &key));
        assert_eq!(view.slot[id as usize].load(Ordering::Acquire), u32::MAX);
        crate::jit::bump_patch_epoch();
        assert!(view.plan_name(id).is_none());
    });
    drop((cache, view, pin, u));
    std::fs::remove_dir_all(dir).unwrap();
}

/// Numbers are append-only within a table. A store index or mapping
/// address alone cannot identify the bytes in an old frame.
#[derive(Default)]
pub(crate) struct IdentLineageRegistry {
    by_table_id: FxHashMap<u128, u8>,
    entries: Vec<LineageEntry>,
    initial: Option<Arc<FxHashMap<Vec<u8>, u32>>>,
    overflow: bool,
}

struct LineageEntry {
    view: Arc<IdentView>,
    has_copy: Vec<std::sync::atomic::AtomicBool>,
}

impl IdentLineageRegistry {
    fn entry(&self, c: Callee) -> Option<(&LineageEntry, u32)> {
        let (lin, id) = c.as_ident()?;
        Some((self.entries.get(lin as usize)?, id))
    }

    pub(crate) fn set_copy(&self, c: Callee, value: bool) {
        if let Some((e, id)) = self.entry(c) {
            e.has_copy[id as usize].store(value, Ordering::Relaxed);
        }
    }

    pub(crate) fn has_copy(&self, c: Callee) -> bool {
        self.entry(c).is_some_and(|(e, id)| e.has_copy[id as usize].load(Ordering::Relaxed))
    }
}

impl IdentView {
    /// An entry point or an explicitly requested helper can have a slot
    /// before the first stored relocation publishes any dense bindings.
    pub(super) fn inline_callee(&self, id: u32) -> Option<Callee> {
        let c = self.ident(id)?;
        if let Some(keys) = self.existing.get().filter(|keys| !keys.is_empty()) {
            if let Some(&slot) = keys.get(self.bytes(id)?) { return Some(Callee::from_slot(slot)); }
        }
        Some(c)
    }

    pub(super) fn ident(&self, id: u32) -> Option<Callee> {
        Callee::try_from_ident(*self.lineage.get()? as u32, id)
    }

    pub(super) fn callee(&self, id: u32) -> Option<Callee> {
        match self.slot.get(id as usize)?.load(Ordering::Acquire) {
            u32::MAX => self.ident(id),
            s => Some(Callee::from_slot(s)),
        }
    }
}

#[derive(Default)]
pub(crate) struct IdentDefIndex {
    by_def: FxHashMap<DefId, Vec<Callee>>,
    by_file: FxHashMap<u64, Vec<Callee>>,
}

impl Unit {
    pub(super) fn register_ident_view(&mut self, view: &Arc<IdentView>, cache: &mut Cache) {
        if view.lineage.get().is_some() || view.table_id() == 0 { return; }
        self.invalidate_copy_marks();
        let _slots = crate::zone_alloc::slots();
        // Share one snapshot across all store files. Repeating this after
        // each new mapping would also encode the slots made by the walk.
        if self.ident_lineages.initial.is_none() {
            let keys = (0..self.fns.len() as u32)
                .filter_map(|s| cache.slot_bytes(self, s).map(|key| (key, s))).collect();
            self.ident_lineages.initial = Some(Arc::new(keys));
        }
        view.existing.get_or_init(|| self.ident_lineages.initial.as_ref().unwrap().clone());
        let r = &mut self.ident_lineages;
        let lin = *r.by_table_id.entry(view.table_id()).or_insert(r.entries.len() as u8);
        if lin >= 127 || view.len() > 1 << 24 {
            if !r.overflow {
                r.overflow = true;
                eprintln!("relax: stored identity exceeds compact callee range, using eager slots");
            }
            if lin >= 127 { view.lineage.get_or_init(|| 127); return; }
        }
        if lin as usize == r.entries.len() {
            r.entries.push(LineageEntry { view: view.clone(), has_copy: Vec::new() });
        }
        let entry = &mut r.entries[lin as usize];
        // Never retire a suffix an older caller can still reference.
        if view.len() >= entry.has_copy.len() {
            if view.len() > entry.has_copy.len() {
                self.ident_def_index = None;
                entry.has_copy.resize_with(view.len(), Default::default);
            }
            entry.view = view.clone();
        }
        view.lineage.get_or_init(|| lin);
    }

    pub(crate) fn callee_bytes(&self, c: Callee) -> Option<&[u8]> {
        let (e, id) = self.ident_lineages.entry(c)?;
        e.view.bytes(id)
    }

    pub(crate) fn resolve_callee(&self, c: Callee) -> Callee {
        let Some((entry, id)) = self.ident_lineages.entry(c) else { return c };
        entry.view.callee(id).unwrap_or(c)
    }

    /// Cold owner queries can also find a demand-created slot which did
    /// not come through this view's dense binding column.
    pub(crate) fn callee_slot(&self, c: Callee) -> Option<u32> {
        self.resolve_callee(c).as_slot().or_else(|| self.fn_map.get(&self.callee_key(c)?))
    }

    pub(crate) fn same_callee(&self, a: Callee, b: Callee) -> bool {
        let (a, b) = (self.resolve_callee(a), self.resolve_callee(b));
        if a == b { return true; }
        match (a.as_slot(), b.as_slot()) {
            (Some(x), None) => self.callee_slot(b) == Some(x),
            (None, Some(x)) => self.callee_slot(a) == Some(x),
            (None, None) => self.callee_bytes(a).is_some_and(|bytes| Some(bytes) == self.callee_bytes(b)),
            _ => false,
        }
    }

    pub(crate) fn materialize_callee(&mut self, c: Callee) -> Option<u32> {
        if let Some(slot) = self.resolve_callee(c).as_slot() { return Some(slot); }
        let (entry, id) = self.ident_lineages.entry(c)?;
        let view = entry.view.clone();
        let cache = self.cache.as_ref()?;
        // A retired mapping still names the identity, but cannot supply a
        // code-row hint for a different mapping now occupying its position.
        let pos = cache.stores.iter().position(|s| Arc::ptr_eq(s, &view.store));
        // SAFETY: the owner holds the unit exclusively, with no cache borrow.
        let mut link = unsafe { Linker::new(cache.get()) };
        if let Some(p) = pos {
            link.slot_of_ident(self, &view, id, p as u32, false, None)
        } else {
            let slot = link.slot_of_bytes(self, view.bytes(id)?)?;
            view.slot[id as usize].store(slot, Ordering::Release);
            self.bind_ident_copies(c, slot);
            Some(slot)
        }
    }

    /// Build only at the first edit or inspection. Walk wire atoms directly:
    /// even a closure with no parent slot names the enclosing definition.
    fn ensure_ident_def_index(&mut self) {
        if self.ident_def_index.is_some() { return; }
        let _slots = crate::zone_alloc::slots();
        let mut index = IdentDefIndex::default();
        if let Some(cell) = self.cache.as_ref() {
            // SAFETY: owner-only query before the transaction mutates the
            // program. No cache reference escapes the scan.
            let cache = unsafe { &mut *cell.get() };
            for entry in &self.ident_lineages.entries {
                let view = &entry.view;
                for id in 0..view.len() as u32 {
                    let Some(c) = view.ident(id) else { break };
                    let Some(b) = view.bytes(id) else { continue };
                    let mut d = D { b, p: 0 };
                    let mut file = |f: u32| {
                        if let Some(path) = self.prog.file_paths.get(f as usize) {
                            let hash = crate::jit::DepGraph::file_path_hash(path);
                            let list = index.by_file.entry(hash).or_default();
                            if list.last() != Some(&c) { list.push(c); }
                        }
                    };
                    let mut closure = matches!(b.first().and_then(|b| KeyKind::of(*b)), Some(KeyKind::Closure | KeyKind::ClosureInFile));
                    let _ = image::skip_fnkey(&mut d, 0, &mut |atom| match atom {
                        image::Atom::Def(ci, key) | image::Atom::BodyLocal(ci, key, _) => {
                            if let Some(def) = cache.dec_def_key(self, ci, key) {
                                let list = index.by_def.entry(def).or_default();
                                if list.last() != Some(&c) { list.push(c); }
                                if closure {
                                    file(self.prog.def(def).file);
                                    closure = false;
                                }
                            }
                        }
                        image::Atom::File(ident) => {
                            if let Some(f) = cache.file_by_ident(self, ident) { file(f); }
                        }
                    });
                }
            }
        }
        self.ident_def_index = Some(index);
    }

    /// Layout and impl checks inspect the original concrete types, including
    /// arguments of library instances over an edited workspace type. The
    /// wire walk indexed those arguments as well as each defining item.
    pub(crate) fn bind_structural_inputs(&mut self, visible: &[bool]) -> Result<(), String> {
        if self.ident_lineages.entries.is_empty() { return Ok(()); }
        self.fold_linked_copies();
        self.ensure_ident_def_index();
        let Some(index) = &self.ident_def_index else { return Ok(()) };
        let mut wanted = FxHashSet::default();
        for (&d, inputs) in &index.by_def {
            if visible.get(self.prog.def(d).krate as usize).copied().unwrap_or(true) {
                wanted.extend(inputs.iter().copied());
            }
        }
        let deps = self.summary_deps();
        let mut inputs: Vec<_> = self.ident_copy_inputs()
            .chain(deps.nounwind.values().chain(deps.nocapture.values()).flatten().copied())
            .filter(|c| wanted.contains(c)).collect();
        inputs.sort_unstable();
        inputs.dedup();
        for c in inputs {
            if self.materialize_callee(c).is_none() {
                return Err("a stored input needed to check the running layout could not be decoded".into());
            }
        }
        self.fold_linked_copies();
        Ok(())
    }

    pub(crate) fn ident_copy_defs(&mut self) -> Vec<DefId> {
        if self.ident_lineages.entries.is_empty() { return Vec::new(); }
        self.fold_linked_copies();
        self.ensure_ident_def_index();
        let Some(index) = &self.ident_def_index else { return Vec::new() };
        index.by_def.iter().filter_map(|(&d, list)| list.iter()
            .any(|&c| self.ident_lineages.has_copy(c)).then_some(d)).collect()
    }

    pub(crate) fn ident_callees_for(&mut self, defs: &[DefId], files: &[u32]) -> Vec<Callee> {
        if self.ident_lineages.entries.is_empty() { return Vec::new(); }
        self.ensure_ident_def_index();
        let Some(index) = &self.ident_def_index else { return Vec::new() };
        let mut result = Vec::new();
        for d in defs {
            if let Some(list) = index.by_def.get(&d.skeleton()) { result.extend_from_slice(list); }
        }
        for &f in files {
            if let Some(path) = self.prog.file_paths.get(f as usize) {
                let hash = crate::jit::DepGraph::file_path_hash(path);
                if let Some(list) = index.by_file.get(&hash) { result.extend_from_slice(list); }
            }
        }
        result.sort_unstable();
        result.dedup();
        result
    }
}
