//! One recorder for every producer of a target's pool: a resident program's builds (through the
//! cache's capture hook) and a target walk, which compiles ahead and never installs. They share
//! one dictionary, one admission and one publication shape (cache_target::TargetPool). All roots
//! must have eligible code. Cold slots may have only a lookup identity.
use super::*;
use crate::jit::cache_target::TargetBaseline;

// A dynamic thread local and a domain static both read the TLS block.
// Fixed TLS offsets use the thread pointer directly, with no helper.
#[derive(Default)]
struct TlsRelocs {
    key: bool,
    slow: bool,
    block: bool,
    fixed: bool,
}

impl TlsRelocs {
    fn complete(&self, native_arm: bool) -> bool {
        self.key == self.block && self.slow == self.block && (native_arm || !self.block && !self.fixed)
    }
}

// The target walk has no installed code or v1 entries. Resident builds arrive
// through the cache hook. They share the dictionary and the final admission.
use crate::jit::{cache_target::{MakepadOsTarget, TargetFacts, TargetPool}, pool_link::dictionary};
use pool_capture::{CaptureDict, CapturedBytes, CapturedFn, UnlinkedBuild};
use pool_data::{Identity, ImportPolicy, PoolSymDesc as Desc, SymbolIds};
use pool_identity::{CrateLogicalId, DefPathId};
use pool_runtime::{crate_logical_ids, pool_file_id, pool_import_abi, pool_provided_abi, pool_rt_abi};
use pool_symbols::{Arg, DefBytes, Node, SymArena, SymRef, TyBytes};
use relax_pool_wire::{Digest32 as Id, LoweringMode, WireError, recipe::AppSeal, record};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};

#[path = "pool_adopt.rs"]
mod adopt;
#[path = "pool_checkpoint.rs"]
mod checkpoint;

#[cfg(all(test, unix))]
pub(super) fn checkpoint_entries(pin: &pool_runtime::desktop::Lease, entry: &relax_pool_wire::page::PageEntry,
    seal: &AppSeal) -> Result<Vec<relax_pool_wire::index::FunctionEntry>, String> {
    Ok(checkpoint::Resume::open(pin, entry, |s, _| s == seal)?.ok_or("checkpoint of another seal")?.entries())
}


fn invalid(field: &'static str) -> WireError { WireError::Invalid { field } }

/// Slots are dense indices in the current unit. The hot relocation walk
/// can look up their structural references without a second hash table.
#[derive(Default)]
struct SlotNames(Vec<Option<SymRef>>);

impl SlotNames {
    fn get(&self, slot: &u32) -> Option<&SymRef> {
        self.0.get(*slot as usize)?.as_ref()
    }

    fn contains_key(&self, slot: &u32) -> bool { self.get(slot).is_some() }
}

impl std::ops::Index<&u32> for SlotNames {
    type Output = SymRef;
    fn index(&self, slot: &u32) -> &SymRef { self.get(slot).expect("unnamed slot") }
}

#[derive(Default)]
struct Names {
    arena: SymArena,
    slots: SlotNames,
    // The arena already indexes digests. Most symbols share one of a
    // handful of dependency scopes, even across different substitutions.
    scopes: Vec<Option<Arc<pool_dag::Scope>>>,
    /// By `env`, the digest of the other fields.
    shared_scopes: FxHashMap<Id, Arc<pool_dag::Scope>>,
    index: Option<pool_identity::DefPathIndex>,
    /// Lowest structural slot by symbol. The arena also holds non-slot nodes.
    first_slot: Vec<u32>,
    paths: pool_identity::DefPaths,
    /// Valid only for this recorder's sealed program.
    by_def: FxHashMap<DefId, Id>,
    defs: FxHashMap<Id, Arc<[u8]>>,
    types: FxHashMap<TyId, TyBytes>,
    compacted: usize,
    objects: FxHashMap<u32, Id>,
    /// Data objects, by index, that a front capture could not name. The owner's
    /// entry in `objects`, if it makes one, overrules this.
    owner_only: FxHashSet<u32>,
    /// Origin and pointer offsets of a writable site reached through immutable tables.
    origin: Option<StorageOrigin>,
    visiting: Vec<Visit>,
    places: FxHashMap<(Id, Writable), Place>,
    /// Launch objects by their address in this unit. Their
    /// original allocation site can be outside a delta's closure.
    placed: FxHashMap<u64, (Id, pool_data::Provenance)>,
    /// statics and their thread-local templates
    statics: FxHashMap<(DefId, bool), Id>,
    pending: Vec<PendingImage>,
    queued: FxHashMap<Id, u32>,
    baked: pool_data::BakedRefs,
    images: Images,
    /// Function symbols needed by measured reads or captured initializers.
    pending_bindings: FxHashSet<Id>,
    vtables: FxHashMap<Id, VtableMakers>,
    symbols: Descriptors,
    /// Resident captures can bind a cold slot before it has any body.
    unkeyed: Vec<u32>,
    families: FxHashMap<u32, Id>,
    /// Only target completion and resident upgrades need the reverse index.
    physical: std::sync::OnceLock<FxHashMap<Id, u32>>,
    files: FxHashMap<u32, Option<Id>>,
    /// an item's closures, in order
    closures: FxHashMap<DefId, Arc<[u32]>>,
    ordinals: FxHashMap<(DefId, u32, u32), (u32, u64)>,
    closure_labels: FxHashMap<u32, Arc<str>>,
    writes: Vec<TyTree>,
    spare: Vec<TyTree>,
    /// Set during `TypeEncoder::ty` when a non-coroutine closure is encoded; such types can switch
    /// to coroutine encoding later in the same wave and must not stay memoized in `types`.
    saw_non_coroutine: bool,
    encoding: TypeBuffers,
}

/// What `TypeEncoder::ty` writes a type in, under the dictionary's lock, before it has its size.
#[derive(Default)]
struct TypeBuffers {
    bytes: E,
    crates: Vec<u32>,
}

impl TypeBuffers {
    /// A larger buffer, one giant type's, goes.
    const KEEP_BYTES: usize = 64 << 10;

    /// Empty, with their first storage in the slot arena: they live as long as the names.
    fn take(&mut self) -> Self {
        let mut own = std::mem::take(self);
        if own.bytes.0.capacity() == 0 { crate::zone_alloc::slots_with(|| own.bytes.0.reserve(256)); }
        if own.crates.capacity() == 0 { crate::zone_alloc::slots_with(|| own.crates.reserve(16)); }
        own
    }

    fn keep(&mut self, mut bytes: E, mut crates: Vec<u32>) {
        bytes.0.clear();
        crates.clear();
        if bytes.0.capacity() <= Self::KEEP_BYTES { self.bytes = bytes; }
        if crates.capacity() * size_of::<u32>() <= Self::KEEP_BYTES { self.crates = crates; }
    }
}

/// A captured vtable's makers. The image names those lowered before its capture, which depends
/// on the order of the builds: the walk asks for the rest.
#[derive(Default)]
struct VtableMakers {
    /// The unit's tables with this content, and how many makers of each are named.
    tables: Vec<(u64, usize)>,
    /// A captured body or initializer reaches the table.
    reached: bool,
    /// The makers the image does not name.
    late: Vec<Id>,
}

impl VtableMakers {
    fn made_by(&self, u: &Unit, slot: u32) -> bool {
        let makers = u.vtable_makers.lock().unwrap_or_else(|e| e.into_inner());
        self.tables.iter().any(|(addr, _)| makes_vtable(&makers, *addr, slot))
    }
}

fn makes_vtable(makers: &FxHashMap<u64, Vec<u32>>, addr: u64, slot: u32) -> bool {
    makers.get(&addr).is_some_and(|slots| slots.contains(&slot))
}

/// The desktop walk keeps only the current wave of decoded descriptors.
/// Referenced symbols can be read again for later proofs or publication.
#[derive(Default)]
struct Descriptors {
    pending: FxHashMap<Id, Desc>,
    /// Shared with the checkpoint writer. A wave that finds it still held copies the index.
    mapped: Arc<FxHashMap<Id, (Arc<crate::pack::Bytes>, std::ops::Range<usize>)>>,
    scratch: crate::pack::Scratch,
}

impl Descriptors {
    fn share(&self) -> Self { Self { pending: self.pending.clone(), mapped: self.mapped.clone(), scratch: Default::default() } }

    fn get(&self, id: &Id) -> Result<Option<std::borrow::Cow<'_, Desc>>, WireError> {
        if let Some(desc) = self.pending.get(id) { return Ok(Some(std::borrow::Cow::Borrowed(desc))); }
        let Some((file, range)) = self.mapped.get(id) else { return Ok(None) };
        Desc::decode(&file[range.clone()]).map(|d| Some(std::borrow::Cow::Owned(d)))
    }

    /// The encoded descriptor of an earlier wave.
    fn spilled(&self, id: &Id) -> Option<&[u8]> {
        if self.pending.contains_key(id) { return None; }
        self.mapped.get(id).map(|(file, range)| &file[range.clone()])
    }

    fn spill(&mut self, dir: &std::path::Path) -> std::io::Result<()> {
        if self.pending.is_empty() { return Ok(()); }
        let mut offsets = Vec::with_capacity(self.pending.len());
        let file = Arc::new(self.scratch.append(dir, |out| {
            let mut buf = Vec::new();
            let mut start = 0;
            for (&id, desc) in &self.pending {
                buf.clear();
                desc.encode(&mut buf).map_err(|e| std::io::Error::other(e.to_string()))?;
                out.write_all(&buf)?;
                let end = start + buf.len();
                offsets.push((id, start..end));
                start = end;
            }
            Ok(())
        })?);
        self.pending = Default::default();
        let mapped = Arc::make_mut(&mut self.mapped);
        mapped.reserve(offsets.len());
        for (id, range) in offsets { mapped.insert(id, (file.clone(), range)); }
        Ok(())
    }
}

/// A data object's record, taken while every initializer it was made from is still as built.
#[derive(Clone)]
struct Image {
    bytes: Vec<u8>,
    meta: pool_data::DataMeta,
}

// A later wave can encounter an initializer again, including a vtable
// with additional makers. Promote just that row before merging it.
#[derive(Default)]
struct Images {
    pending: FxHashMap<Id, Image>,
    /// Shared as [`Descriptors::mapped`] is.
    mapped: Arc<FxHashMap<Id, MappedImage>>,
    scratch: crate::pack::Scratch,
}

#[derive(Clone)]
struct MappedImage {
    file: Arc<crate::pack::Bytes>,
    start: usize,
    meta: usize,
    end: usize,
}

impl MappedImage {
    fn bytes(&self) -> &[u8] { &self.file[self.start..self.meta] }

    fn read(&self) -> Result<Image, WireError> {
        let record = record::DataRecord::decode_hot(self.bytes())?;
        let meta = pool_data::DataMeta::decode(&self.file[self.meta..self.end], &record)?;
        Ok(Image { bytes: self.bytes().to_vec(), meta })
    }
}

impl Images {
    fn share(&self) -> Self { Self { pending: self.pending.clone(), mapped: self.mapped.clone(), scratch: Default::default() } }

    fn bytes(&self, id: &Id) -> Option<&[u8]> {
        self.pending.get(id).map(|v| v.bytes.as_slice()).or_else(|| self.mapped.get(id).map(MappedImage::bytes))
    }

    /// The record and its metadata as the journal stores them.
    fn encoded(&self, id: &Id) -> Result<Option<(&[u8], std::borrow::Cow<'_, [u8]>)>, WireError> {
        use std::borrow::Cow;
        if let Some(image) = self.pending.get(id) {
            let mut meta = Vec::new();
            image.meta.encode(&mut meta)?;
            return Ok(Some((&image.bytes, Cow::Owned(meta))));
        }
        Ok(self.mapped.get(id).map(|row| (row.bytes(), Cow::Borrowed(&row.file[row.meta..row.end]))))
    }

    fn records(&self) -> impl Iterator<Item = (Id, &[u8])> {
        self.pending.iter().map(|(&id, image)| (id, image.bytes.as_slice()))
            .chain(self.mapped.iter().map(|(&id, image)| (id, image.bytes())))
    }

    fn get(&self, id: &Id) -> Result<Option<std::borrow::Cow<'_, Image>>, WireError> {
        if let Some(image) = self.pending.get(id) { return Ok(Some(std::borrow::Cow::Borrowed(image))); }
        self.mapped.get(id).map(|row| row.read().map(std::borrow::Cow::Owned)).transpose()
    }

    fn spill(&mut self, dir: &std::path::Path) -> std::io::Result<()> {
        if self.pending.is_empty() { return Ok(()); }
        let mut offsets = Vec::with_capacity(self.pending.len());
        let file = Arc::new(self.scratch.append(dir, |out| {
            let mut metadata = Vec::new();
            let mut start = 0;
            for (&id, image) in &self.pending {
                metadata.clear();
                image.meta.encode(&mut metadata).map_err(|e| std::io::Error::other(e.to_string()))?;
                out.write_all(&image.bytes)?;
                out.write_all(&metadata)?;
                let meta = start + image.bytes.len();
                let end = meta + metadata.len();
                offsets.push((id, start, meta, end));
                start = end;
            }
            Ok(())
        })?);
        // Only move the index once the entire wave is readable.
        self.pending = Default::default();
        let mapped = Arc::make_mut(&mut self.mapped);
        mapped.reserve(offsets.len());
        for (id, start, meta, end) in offsets {
            mapped.insert(id, MappedImage { file: file.clone(), start, meta, end });
        }
        Ok(())
    }
}

/// What a checkpoint reads of the names, while the walk goes on adding to them.
struct SharedNames {
    symbols: Descriptors,
    images: Images,
    defs: FxHashMap<Id, Arc<[u8]>>,
}

impl Names {
    fn share(&self) -> SharedNames {
        SharedNames { symbols: self.symbols.share(), images: self.images.share(), defs: self.defs.clone() }
    }

    fn scope(&self, sym: &Id) -> Option<pool_dag::Scope> {
        self.scopes.get(self.arena.lookup(sym)?.index())?.as_deref().copied()
    }

    fn note_scope(&mut self, r: SymRef, scope: pool_dag::Scope) {
        let scope = self.shared_scopes.entry(scope.env).or_insert_with(|| Arc::new(scope)).clone();
        self.share_scope(r, scope);
    }

    fn share_scope(&mut self, r: SymRef, scope: Arc<pool_dag::Scope>) {
        if self.scopes.len() <= r.index() { self.scopes.resize(r.index() + 1, None); }
        self.scopes[r.index()] = Some(scope);
    }

    fn note_slot(&mut self, slot: u32, r: SymRef) {
        if slot as usize >= self.slots.0.len() { self.slots.0.resize(slot as usize + 1, None); }
        self.slots.0[slot as usize] = Some(r);
        if r.index() >= self.first_slot.len() { self.first_slot.resize(r.index() + 1, u32::MAX); }
        self.first_slot[r.index()] = self.first_slot[r.index()].min(slot);
    }

    fn first(&self, r: SymRef) -> Option<u32> {
        self.first_slot.get(r.index()).copied().filter(|&id| id != u32::MAX)
    }

    /// The live name of a closure contains a process-local parent slot. Use the
    /// same owner and ordinal as the structural key, even in inline frames.
    fn label_closure(&mut self, u: &Unit, slot: u32, owner: u32, ordinal: u32) {
        let label = format!("{}::{{closure#{ordinal}}}", u.display_name(owner));
        self.closure_labels.insert(slot, label.into());
    }

    /// Whether a front capture is known to fail on symbol `sym`.
    fn needs_owner(&self, u: &Unit, sym: u32) -> bool {
        match u.syms.kind_ref(sym) {
            Some(SymKind::Rt(_) | SymKind::Provided(_) | SymKind::Site(_) | SymKind::Thunk(_) | SymKind::TierRec(_)
                | SymKind::Note(_) | SymKind::Foreign(_) | SymKind::Missing(_)) => false,
            Some(&SymKind::Data(i)) => self.owner_only.contains(&i) && !u.syms.is_pure_ro_bytes(i, |sym| self.objects.contains_key(&sym)),
            Some(&SymKind::Made(inner)) => self.needs_owner(u, inner),
            Some(&SymKind::Static(d)) => !self.statics.contains_key(&(d, false)),
            _ => true,
        }
    }

    fn slot_for(&self, sym: &Id) -> Option<u32> {
        self.first(self.arena.lookup(sym)?)
    }

    fn call_target(&self, sym: &Id) -> Option<u32> {
        let r = self.arena.lookup(sym)?;
        self.first(self.arena.resolve(r))
    }

    fn label(&self, u: &Unit, slot: u32) -> Option<Arc<str>> {
        let f = &u.fns[slot as usize];
        if matches!(f.key(), FnKey::Closure(..)) { return self.closure_labels.get(&slot).cloned(); }
        if !f.is_name_pending(Ordering::Acquire) { return f.name.clone(); }
        u.hydrate.pool_bridge()?.slot_name(slot).filter(|n| !n.is_empty()).map(Arc::from)
    }

    /// Only physical slots name a family. The lowest one stands for it.
    pub(super) fn note_family(&mut self, u: &Unit, slot: u32, key: Id) {
        if u.fns[slot as usize].alias_of().is_some() { return; }
        let old = self.families.insert(slot, key);
        debug_assert!(old.is_none() || old == Some(key));
        if let Some(physical) = self.physical.get_mut() {
            physical.entry(key).and_modify(|id| *id = (*id).min(slot)).or_insert(slot);
        }
    }

    fn physical(&self) -> &FxHashMap<Id, u32> {
        self.physical.get_or_init(|| {
            let mut index = FxHashMap::default();
            for (&slot, &key) in &self.families {
                index.entry(key).and_modify(|id: &mut u32| *id = (*id).min(slot)).or_insert(slot);
            }
            index
        })
    }

    fn record_symbols(&mut self, body: &CapturedFn) -> Result<(), String> {
        for (id, desc) in &body.symbols {
            match self.symbols.get(id).map_err(|e| e.to_string())?.as_deref() {
                Some(old) if old != desc => return Err("conflicting pool symbols".into()),
                Some(_) => {}
                None => { self.symbols.pending.insert(*id, desc.clone()); }
            }
        }
        Ok(())
    }

    /// A measured desktop walk needs a family only for a body or a retained
    /// family fact. Structural owners and boolean summaries can stay unkeyed.
    pub(super) fn measured_family(&mut self, u: &Unit, slot: u32, sym: Id, mode: LoweringMode, abi: Id) -> Result<Id, String> {
        if let Some(&family) = self.families.get(&slot) { return Ok(family); }
        let own = self.scope(&sym).and_then(|s| s.own(sym, abi)).ok_or("unmeasured pool family")?;
        let family = pool_cert::fn_code_key(&sym, &own, &abi, mode).map_err(|e| format!("pool family: {e:?}"))?;
        self.note_family(u, slot, family);
        Ok(family)
    }

    // Adoption can provide an image before this compiler has a local symbol for it.
    fn store_image(&mut self, id: Id, image: Image) -> Result<(), WireError> {
        if let Some(row) = self.images.mapped.get(&id) {
            self.images.pending.insert(id, row.read()?);
            Arc::make_mut(&mut self.images.mapped).remove(&id);
        }
        let Some(old) = self.images.pending.get_mut(&id) else {
            self.images.pending.insert(id, image);
            return Ok(());
        };
        if old.bytes != image.bytes || old.meta.layout != image.meta.layout || old.meta.name != image.meta.name
            || old.meta.initialized != image.meta.initialized {
            return Err(invalid("conflicting storage"));
        }
        match (&mut old.meta.vtable, image.meta.vtable) {
            (Some(a), Some(b)) if (a.concrete, a.dyn_type, a.made) == (b.concrete, b.dyn_type, b.made) => {
                if image.meta.owner == pool_data::Owner::MadeVtable { old.meta.owner = image.meta.owner; }
                a.makers.extend(b.makers);
                a.makers.sort_unstable();
                a.makers.dedup();
            }
            (None, None) if old.meta.owner == image.meta.owner => {}
            _ => return Err(invalid("conflicting storage metadata")),
        }
        Ok(())
    }
}


/// Local lookup keys. Different emissions can inline the same temporary.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Writable {
    Block(u32),
    Object(u32),
}

#[derive(Clone, Copy)]
struct Place {
    sym: u32,
    site: Id,
}

/// Aliases and backedges share a site within one function or static initializer.
/// The immediate parent supplies the path to a newly discovered site.
#[derive(Clone, Copy)]
struct StorageOrigin {
    root: Id,
    parent: Id,
    ordinal: u64,
    /// The tier of a body that names its own writable block. A re-lowering
    /// can allocate fresh storage at the same ordinal.
    lowering: Option<u8>,
}

struct PendingImage {
    id: Id,
    root: Id,
    sym: u32,
    tls: bool,
}

#[derive(Default)]
struct Visit {
    sym: u32,
    off: u32,
    member: Option<Id>,
    cyclic: bool,
    scoped: bool,
}

/// A cycle member's rooted graph, numbered in pointer-offset order.
#[derive(Default)]
struct RodataCycle {
    queue: Vec<u32>,
    labels: FxHashMap<u32, Id>,
}

impl RodataCycle {
    fn label(&mut self, sym: u32) -> Id {
        *self.labels.entry(sym).or_insert_with(|| {
            let ordinal = self.queue.len() as u64;
            self.queue.push(sym);
            pool_cert::key_of(b"relax-rodata-edge-v1", &[&ordinal.to_le_bytes()])
        })
    }
}

struct TypeEncoder<'a> {
    front: bool,
    names: &'a mut Names,
    recorder: &'a PoolRecorder,
}

impl IdentityEncoder for TypeEncoder<'_> {
    fn type_writes(&mut self) -> (&mut Vec<TyTree>, &mut Vec<TyTree>) {
        (&mut self.names.writes, &mut self.names.spare)
    }

    fn write_def(&mut self, u: &Unit, d: DefId, out: &mut E, _: &mut Vec<u32>) -> Option<()> {
        out.bytes(self.path(u, d)?.1);
        Some(())
    }

    /// The type codec records a coroutine tag, owner, signature and upvars.
    /// The poll slot additionally binds its lowered state layout.
    fn closure_place(&mut self, u: &Unit, owner: Option<DefId>, file: u32, expr: u32) -> Option<ClosurePlace> {
        let coroutine = u.tcx.coroutines.contains(&(file, expr));
        if coroutine && !u.cache_target_only { return None; }
        if !coroutine { self.names.saw_non_coroutine = true; }
        let (ordinal, fingerprint) = self.ordinal(u, owner?, file, expr)?;
        Some(ClosurePlace::Ordinal(ordinal, fingerprint))
    }
}

impl TypeEncoder<'_> {
    /// All instances of one definition share its canonical path.
    fn path(&mut self, u: &Unit, d: DefId) -> Option<(Id, &Arc<[u8]>)> {
        let krate = self.recorder.logical(u, u.prog.def(d).krate)?;
        let id = if let Some(&id) = self.names.by_def.get(&d) {
            id
        } else {
            let path = match &self.names.index {
                Some(index) => index.path(&u.prog, krate, d),
                None => DefPathId::of(&u.prog, krate, d, &self.recorder.anchors),
            }.ok()?;
            let id = path.digest();
            let prior = self.names.defs.entry(id).or_insert_with(|| path.shared_bytes());
            if prior.as_ref() != path.bytes() { return None; }
            self.names.paths.bind(path, d).ok()?;
            self.names.by_def.insert(d, id);
            id
        };
        let bytes = self.names.defs.get(&id)?;
        // A later expansion may have made this path ambiguous.
        if DefPathId::namespace(bytes) != Some(krate.0) || self.names.paths.resolve(bytes) != Some(d) { return None; }
        Some((id, bytes))
    }

    fn def(&mut self, u: &Unit, d: DefId) -> Option<DefBytes> {
        Some(DefBytes(self.path(u, d)?.1.clone()))
    }

    /// The closure's ordinal in the item `owner` is in, and its text, as Decoder::closure_at reads them.
    fn ordinal(&mut self, u: &Unit, owner: DefId, file: u32, expr: u32) -> Option<(u32, u64)> {
        let item = closure_item(u, owner);
        if u.prog.def(item).file != file { return None; }
        if u.cache_target_only {
            if let Some(&known) = self.names.ordinals.get(&(item, file, expr)) { return Some(known); }
        }
        let closures = match self.names.closures.entry(item) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) =>
                e.insert(pool_closure_ords(u, file, crate::program::item_in_version(&u.prog, item, file)?)?),
        };
        let ordinal = closures.iter().position(|&e| e == expr)?;
        let place = (ordinal as u32, closure_text_only_fp(u, file, expr)?);
        if u.cache_target_only { self.names.ordinals.insert((item, file, expr), place); }
        Some(place)
    }

    fn ty(&mut self, u: &Unit, ty: TyId) -> Option<TyBytes> {
        // A whole-program recording uses one immutable type universe.
        // Scratch indices and later live compiler generations can be reused.
        let share = u.cache_target_only && !ty.is_scratch();
        if share {
            if let Some(bytes) = self.names.types.get(&ty) { return Some(bytes.clone()); }
        }
        self.names.saw_non_coroutine = false;
        // (out of the names meanwhile: a type encoded inside this one finds none and makes its own)
        let TypeBuffers { bytes: mut out, mut crates } = self.names.encoding.take();
        let done = self.enc_ty(u, ty, &mut out, &mut crates, 0);
        let bytes = done.map(|()| TyBytes(out.0.as_slice().into()));
        self.names.encoding.keep(out, crates);
        let bytes = bytes?;
        if share && !self.names.saw_non_coroutine { self.names.types.insert(ty, bytes.clone()); }
        Some(bytes)
    }

    fn args(&mut self, u: &Unit, args: &[TyId]) -> Option<Vec<Arg>> {
        let mut encoded = Vec::with_capacity(args.len());
        for &t in args { encoded.push(Arg::Ty(self.ty(u, t)?)); }
        Some(encoded)
    }

    fn slot(&mut self, u: &Unit, slot: u32) -> Option<SymRef> {
        if let Some(&r) = self.names.slots.get(&slot) { return Some(r); }
        // The dictionary survives the front and every lowering wave.
        // Keep those identities with the slots that name them.
        let _slot = u.cache_target_only.then(crate::zone_alloc::slots);
        if slot as usize >= u.fns.len() { return None; }
        let f = &u.fns[slot as usize];
        // The inverse alias map and drop plan arena belong to the owner.
        // A registered identity needs neither of them.
        if self.front && (f.alias_of().is_some() || matches!(f.key(), FnKey::Glue(g, _) if crate::jit::is_drop_plan_glue(*g))) {
            return None;
        }
        let r = if let Some(physical) = f.alias_of() {
            if physical as usize >= u.fns.len() || u.fns[physical as usize].alias_of().is_some()
                || !u.aliased_by.get(&physical)?.contains(&slot) { return None; }
            let FnKey::Inst(def, args) = f.key() else { return None };
            let target = self.slot(u, physical)?;
            if self.names.arena.mode(target) != LoweringMode::Normal { return None; }
            let kind = match u.prog.def(*def).kind {
                DefKind::Struct => pool_symbols::AliasKind::TupleCtor,
                DefKind::Variant => pool_symbols::AliasKind::VariantCtor,
                _ => pool_symbols::AliasKind::MonoFold,
            };
            let namespace = self.recorder.logical(u, u.prog.def(*def).krate)?.0;
            let node = Node::Alias { target, kind, def: self.def(u, *def)?, args: self.args(u, args)? };
            self.names.arena.intern(namespace, node).ok()?
        } else { self.key(u, f.key(), slot)? };
        if let Some(graph) = &self.recorder.graph {
            if self.names.scopes.get(r.index()).is_none_or(Option::is_none) {
                // A plain twin or capture-free closure adds no revisions to
                // its owner's set. The owner may be in an archived wave.
                let arena = &self.names.arena;
                let base = match arena.node(r) {
                    Node::Plain { base } => Some(*base),
                    node => node.closure().filter(|(owner, _, captures)| captures.is_empty() && arena.krate(*owner) == arena.krate(r)).map(|c| c.0),
                };
                let inherited = base.and_then(|b| self.names.scopes.get(b.index())?.as_deref().copied());
                let paths = &self.names.paths;
                let texts = |path: &[u8]| paths.resolve(path).map_or(items::ItemText::Unknown, |d| self.recorder.texts.of(&u.prog, d));
                let scope = inherited.or_else(|| graph.symbol(arena, r, &texts))?;
                self.names.note_scope(r, scope);
            }
        }
        self.names.note_slot(slot, r);
        if !u.cache_target_only || self.recorder.target.is_some() || self.recorder.graph.is_none() {
            self.names.unkeyed.push(slot);
        }
        Some(r)
    }

    fn key(&mut self, u: &Unit, key: &FnKey, slot: u32) -> Option<SymRef> {
        use crate::jit::{GLUE_CLONE, GLUE_CTOR, GLUE_DROP, GLUE_DROP_PLAN_BASE};
        use relax_types::instance::{ReifyReason, ShimKind};
        let krate = |d: DefId| self.recorder.logical(u, u.prog.def(d).krate).map(|c| c.0);
        let (namespace, node) = match key {
            FnKey::Inst(d, args) => (krate(*d)?, Node::Instance { def: self.def(u, *d)?, args: self.args(u, args)? }),
            FnKey::Shim(s) => {
                let args = self.args(u, &s.args)?;
                match s.kind {
                    ShimKind::DropGlue(..) | ShimKind::Clone(..) => return None,
                    ShimKind::VTable(d) => (krate(d)?, Node::VTableShim { def: self.def(u, d)?, args }),
                    ShimKind::Reify(d, reason) => (krate(d)?, Node::ReifyShim { def: self.def(u, d)?, args,
                        reason: match reason {
                            None => pool_symbols::ReifyReason::Absent,
                            Some(ReifyReason::FnPtr) => pool_symbols::ReifyReason::FnPtr,
                            Some(ReifyReason::Vtable) => pool_symbols::ReifyReason::Vtable,
                        } }),
                    ShimKind::FnPtr(d, t) => (krate(d)?, Node::FnPtrShim { def: self.def(u, d)?, fn_ptr: Box::new(self.ty(u, t)?), args }),
                    ShimKind::FnPtrAsPtr(d, t) => (krate(d)?, Node::FnPtrAsPtrShim { def: self.def(u, d)?, fn_ptr: Box::new(self.ty(u, t)?), args }),
                    ShimKind::FnPtrFromPtr(d, t) => (krate(d)?, Node::FnPtrFromPtrShim { def: self.def(u, d)?, fn_ptr: Box::new(self.ty(u, t)?), args }),
                    ShimKind::ClosureOnce { call_once, closure, track_caller } => (krate(call_once)?, Node::ClosureOnceShim {
                        call_once: self.def(u, call_once)?, closure: self.def(u, closure)?, track_caller, args }),
                }
            }
            FnKey::Glue(g, t) => (self.recorder.logical(u, u.core_crate)?.0, match *g {
                g if crate::jit::is_drop_plan_glue(g) => self.plan(u, crate::jit::drop_plan_id(g), slot)?,
                GLUE_DROP => Node::DropGlue { ty: self.ty(u, *t)? },
                GLUE_CLONE => Node::CloneGlue { ty: self.ty(u, *t)? },
                n if (GLUE_CTOR..GLUE_DROP_PLAN_BASE).contains(&n) =>
                    Node::CtorGlue { variant: n - GLUE_CTOR, fn_ptr: self.ty(u, *t)? },
                _ => return None,
            }),
            FnKey::Closure(file, expr, parent) => {
                let (at, def) = super::closure_owner(u, *parent)?;
                let owner = self.slot(u, *parent)?;
                let (ordinal, fingerprint) = self.ordinal(u, def, *file, *expr)?;
                self.names.label_closure(u, slot, at, ordinal);
                let place = pool_symbols::OwnerPlace::Ordinal { ordinal, fingerprint };
                // Its captures follow from its owner's arguments and the sealed source. The type check
                // that lists them is dropped once the owner has its code.
                let node = if u.tcx.coroutines.contains(&(*file, *expr)) {
                    // Offline compilation records only the final frame. A live
                    // edit cannot reuse a partially lowered state machine.
                    if !u.cache_target_only { return None; }
                    let ty = u.tcx.coro_slot_ty.get(&slot)?;
                    if !matches!(u.tcx.tys.kind(ty), TyKind::Closure(f, e, _) if (*f, *e) == (*file, *expr)) { return None; }
                    let shape = relax_pool_wire::Digest32(u.tcx.coro_shapes.get(&ty).filter(|s| *s != crate::lower::UNNAMED_STATE)?);
                    let (size, align) = u.tcx.coro_frames.get(&ty)?;
                    let ty = pool_pack::digest(&self.ty(u, ty)?.0);
                    Node::Coroutine(Box::new(pool_symbols::CoroutineNode { owner, place, captures: Vec::new(), frame: pool_symbols::CoroFrame { size, align, shape, ty } }))
                } else {
                    Node::Closure { owner, place, captures: Vec::new() }
                };
                (self.names.arena.krate(owner), node)
            }
            FnKey::Plain(base) if (*base as usize) < u.fns.len() => {
                let f = &u.fns[*base as usize];
                if matches!(f.key(), FnKey::Plain(_)) || f.alias_of() == Some(slot) { return None; }
                let base = self.slot(u, *base)?;
                (self.names.arena.krate(base), Node::Plain { base })
            }
            _ => return None,
        };
        self.names.arena.intern(namespace, node).ok()
    }

    fn plan(&mut self, u: &Unit, id: crate::jit::DropPlanId, slot: u32) -> Option<Node> {
        use crate::lower::drop_plan::{self, DropCallee, DropPlan, EnumDropKind};
        use pool_symbols::{DropShape, DropStep, TagAt, UserDrop};
        if id.0 as usize >= u.drop_plans.len() { return None; }
        let plan = u.drop_plans.get_ref(id);
        let user_drop = match plan {
            DropPlan::Flat { user_drop, .. } | DropPlan::Enum { user_drop, .. } => match user_drop {
                Some(d) => Some(UserDrop { key: self.key(u, &d.key, slot)?, may_unwind: d.may_unwind }),
                None => None,
            }
        };
        let mut steps = |items: &[drop_plan::DropStep]| items.iter().map(|s| {
            let callee = match &s.callee {
                DropCallee::Key(key) => self.key(u, key, slot)?,
                DropCallee::Plan(child) if child.0 < id.0 => self.key(u, &drop_plan::plan_key(u, *child), slot)?,
                _ => return None,
            };
            Some(DropStep { callee, off: s.off, may_unwind: s.may_unwind, packed_copy: s.packed_copy,
                count: s.count, stride: s.stride })
        }).collect::<Option<Vec<_>>>();
        let tag = |off, bytes, signed| TagAt { off, bytes, signed };
        let shape = match plan {
            DropPlan::Flat { steps: s, .. } => DropShape::Flat(steps(s)?),
            DropPlan::Enum { kind, .. } => match *kind {
                EnumDropKind::Direct { tag_off, tag_bytes, tag_signed, ref variants } => DropShape::Direct {
                    tag: tag(tag_off, tag_bytes, tag_signed),
                    variants: variants.iter().map(|(v,s)| Some((*v, steps(s)?))).collect::<Option<_>>()?,
                },
                EnumDropKind::NicheUntaggedOnly { tag_off, tag_bytes, tag_signed, start, span, steps: ref s } =>
                    DropShape::NicheUntaggedOnly { tag: tag(tag_off, tag_bytes, tag_signed), start, span, steps: steps(s)? },
                EnumDropKind::NicheGeneral { tag_off, tag_bytes, tag_signed, start, span, ref untagged_steps, ref niche_variants } =>
                    DropShape::NicheGeneral { tag: tag(tag_off, tag_bytes, tag_signed), start, span,
                        untagged: steps(untagged_steps)?,
                        niche: niche_variants.iter().map(|(v,s)| Some((*v, steps(s)?))).collect::<Option<_>>()?,
                    },
            },
        };
        Some(Node::DropPlan(Box::new(pool_symbols::DropPlanNode { user_drop, shape })))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Burst { FirstCalls(Option<u32>), Pending }

/// One lock for the dictionary and the stream, as a body's names and its place in the stream
/// go together. Every worker of a walk wants it for every body. Under it, look up and insert:
/// `capture_facts` comes before it, and `Encode::run` after it.
///
/// It is the outer lock. A holder may take a `Receipt`, and for a moment one of the Unit's tables
/// (`vtable_makers`, `syms.*`, `code`), whose holders never ask for this one. A worker that holds
/// the front for reading only tries it (`try_captures`).
#[derive(Default)]
struct Captures {
    names: Names,
    stream: Option<Box<pool_stream::Stream>>,
    /// Opened ahead for `reuse`.
    first: Option<adopt::FirstImage>,
    reuse: Option<Box<adopt::Reuse>>,
    pin: Option<pool_runtime::desktop::Lease>,
    journal: Option<Box<Checkpoints>>,
    spill: crate::pack::Scratch,
    bodies: BTreeMap<u32, Arc<CapturedFn>>,
    /// First calls waiting for their first receipt, ahead of the tier walk.
    demand: BTreeSet<u32>,
    /// A held build can be refused before the first call installs it.
    provisional: BTreeSet<u32>,
    /// Only actual calls need a rebuild. A busy slot rejoins at the back.
    retry: std::collections::VecDeque<u32>,
    /// Last first-call sequence checked against already admitted builds.
    checked_calls: u64,
    /// A later first call can arrive while the frozen install is being written.
    frozen: bool,
    /// Last acknowledged stamped identity for each physical slot.
    committed: FxHashMap<u32, Id>,
}

/// Bodies between two checkpoints of a walk, unless [`CHECKPOINT_AGE`] passes first.
const CHECKPOINT_BODIES: usize = 262_144;
/// Time between saves after the first checkpoint.
const CHECKPOINT_AGE: std::time::Duration = std::time::Duration::from_secs(20);

struct Checkpoints {
    session: std::sync::Weak<pool_runtime::LivePoolSession>,
    saved: usize,
    attempted: usize,
    resume_count: Option<usize>,
    journal: checkpoint::Journal,
}

impl Checkpoints {
    /// Take back what the writer made of the last save. Whether there was one.
    fn settle(&mut self, stream: &mut pool_stream::Stream) -> Result<bool, String> {
        // The journal can advance only from its last acknowledged prefix.
        // A failed asynchronous stage leaves the immutable code intact.
        self.journal.join(stream).or_else(|why| {
            if self.sources_moved() { return Err(why); }
            eprintln!("relax precompile: retrying checkpoint: {why}");
            self.reset();
            Ok(false)
        })
    }

    fn reset(&mut self) {
        self.journal = checkpoint::Journal::default();
        self.saved = 0;
    }

    fn save(&mut self, names: &Names, stream: &mut pool_stream::Stream, seal: &AppSeal, global: Option<Id>, u: &Unit,
        deferred: bool, spill: bool) -> Result<(), String> {
        let start = u.session.options.verbose.then(std::time::Instant::now);
        self.settle(stream)?;
        // A second interruption early in a resumed walk must not replace
        // the prior journal with a shorter prefix.
        if stream.emitted <= self.saved || self.resume_count.is_none_or(|n| stream.placed.unpublished <= n) { return Ok(()); }
        // An adopted body skips its original frontend queries. Do not
        // checkpoint a wave whose diagnostics still need to be reported.
        if !u.tcx.errors.is_empty() || !u.errors.is_empty() || u.query_errors.err_count() != 0 {
            return Err("precompile diagnostics pending".into());
        }
        let session = self.session.upgrade().ok_or("retired precompile session")?;
        let publish = session.prepare_checkpoint(u, *seal)?;
        self.journal.save(names, stream, seal, global.ok_or("unmeasured checkpoint graph")?, deferred, spill, start, publish)?;
        self.saved = stream.emitted;
        Ok(())
    }

    /// No later save or publication of this pass can succeed.
    fn sources_moved(&self) -> bool {
        self.session.upgrade().is_some_and(|s| s.sources_moved().is_some())
    }
}

fn try_captures(captured: &Mutex<Captures>) -> Option<std::sync::MutexGuard<'_, Captures>> {
    match captured.try_lock() {
        Ok(c) => Some(c),
        Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

/// `try_captures` for a body already built: most holders name one body, in microseconds. The
/// wait is bounded, since a holder can itself wait for this thread's front read.
fn spin_captures(captured: &Mutex<Captures>) -> Option<std::sync::MutexGuard<'_, Captures>> {
    for _ in 0..SPIN_ROUNDS {
        if let Some(c) = try_captures(captured) { return Some(c); }
        for _ in 0..SPIN_PAUSES { std::hint::spin_loop(); }
    }
    try_captures(captured)
}

const SPIN_ROUNDS: usize = 32;
const SPIN_PAUSES: usize = 32;

/// The ordinal after each bound identity's own, zero where nothing binds it.
enum Ordinals {
    Dense(Vec<u32>),
    /// An update binds few of the arena's symbols.
    Sparse(FxHashMap<SymRef, u32>),
}

impl Ordinals {
    /// For at most `bound` identities of an arena of `symbols`.
    fn new(bound: usize, symbols: usize) -> Self {
        if bound.saturating_mul(8) >= symbols { return Self::Dense(vec![0; symbols]); }
        Self::Sparse(FxHashMap::with_capacity_and_hasher(bound, Default::default()))
    }

    fn after(&mut self, r: SymRef) -> &mut u32 {
        match self { Self::Dense(rows) => &mut rows[r.index()], Self::Sparse(rows) => rows.entry(r).or_default() }
    }

    fn get(&self, r: SymRef) -> Option<u32> {
        match self { Self::Dense(rows) => rows.get(r.index()), Self::Sparse(rows) => rows.get(&r) }?.checked_sub(1)
    }
}

struct LaunchRoots<'a> {
    main: u32,
    lang: Option<u32>,
    ctors: &'a [u32],
    observed: &'a [u32],
}

/// All that the packed bodies of a complete install name. The caller puts every table in its own
/// order, so the worker that reaches a row first leaves no trace.
struct Reached {
    slots: Vec<bool>,
    symbols: Vec<(Id, Desc)>,
    images: Vec<(Id, Image)>,
    makers: FxHashMap<Id, BTreeSet<Id>>,
}

/// Gives each identity to the one worker that follows it.
struct Claims(Vec<Mutex<FxHashSet<Id>>>);

impl Claims {
    fn new() -> Self { Self((0..256).map(|_| Mutex::default()).collect()) }

    fn first(&self, id: Id) -> bool {
        self.0[usize::from(id.0[Id::LEN - 1])].lock().unwrap_or_else(|e| e.into_inner()).insert(id)
    }
}

impl Names {
    fn reach(&self, bodies: &[(u32, pool_stream::Packed)], extent: usize) -> Result<Reached, String> {
        let workers = crate::cache::image_workers();
        match self.reach_with(bodies, extent, workers) {
            // Dynamic ownership of shared symbols cannot decide which error wins.
            Err(_) if workers > 1 => self.reach_with(bodies, extent, 1),
            result => result,
        }
    }

    fn reach_with(&self, bodies: &[(u32, pool_stream::Packed)], extent: usize, workers: usize) -> Result<Reached, String> {
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        const CHUNK: usize = 256;
        let next = AtomicUsize::new(0);
        let (claimed, stored) = (Claims::new(), Claims::new());
        let slots: Vec<_> = (0..extent).map(|_| AtomicBool::new(false)).collect();
        let include = |sym: &Id| {
            let slot = self.slot_for(sym).and_then(|id| slots.get(id as usize)).ok_or("pool symbol without a slot")?;
            slot.store(true, Ordering::Relaxed);
            Ok::<_, String>(())
        };
        let work = || {
            let (mut symbols, mut images, mut makers) = (Vec::new(), Vec::new(), Vec::new());
            let (mut seen, mut todo) = (FxHashSet::default(), Vec::new());
            while let Some(part) = bodies.chunks(CHUNK).nth(next.fetch_add(1, Ordering::Relaxed)) {
                for (_, f) in part {
                    for id in f.inputs() { include(&id)?; }
                    makers.extend(f.makers().map(|table| (table, Id(*f.owner()))));
                    todo.extend(f.refs());
                    while let Some(sym) = todo.pop() {
                        if !seen.insert(sym) || !claimed.first(sym) { continue; }
                        let Some(desc) = self.symbols.get(&sym).map_err(|_| "invalid spilled pool descriptor")? else {
                            include(&sym)?;
                            continue;
                        };
                        let desc = desc.into_owned();
                        if let Some(slot) = code_slot(&desc) { include(slot)?; }
                        if let Some(id) = desc.storage() {
                            if self.baked.contains_key(&id) { return Err("baked reference requires its launch image".into()); }
                            if stored.first(id) {
                                let image = self.images.get(&id).map_err(|e| e.to_string())?.ok_or("pool data without an image")?.into_owned();
                                let record = record::DataRecord::decode_hot(&image.bytes).map_err(|e| e.to_string())?;
                                todo.extend(record.syms.iter().filter(|id| *id != record::SELF_SYM));
                                todo.extend(image.meta.vtable.iter().map(|v| v.made));
                                images.push((id, image));
                            }
                        }
                        symbols.push((sym, desc));
                    }
                }
            }
            Ok::<_, String>((symbols, images, makers))
        };
        let workers = workers.min(bodies.len().div_ceil(CHUNK)).max(1);
        let parts = crate::pool::scope(|scope| {
            let work = &work;
            let jobs: Vec<_> = (1..workers).map(|_| scope.spawn(work)).collect();
            let mut parts = vec![work()?];
            for job in jobs { parts.push(job.join().map_err(|_| "pool reference worker failed")??); }
            Ok::<_, String>(parts)
        })?;
        let mut symbols = Vec::with_capacity(parts.iter().map(|(s, ..)| s.len()).sum());
        let mut images = Vec::with_capacity(parts.iter().map(|(_, i, _)| i.len()).sum());
        let mut owners = Vec::with_capacity(parts.len());
        let makers = crate::pool::scope(|scope| {
            let mut found = Vec::with_capacity(parts.len());
            for (s, i, m) in parts {
                found.push(s);
                images.extend(i);
                owners.push(m);
            }
            let symbols = &mut symbols;
            let merged = scope.spawn(move || found.into_iter().for_each(|s| symbols.extend(s)));
            // Only a table the image holds needs its makers.
            let mut makers: FxHashMap<Id, BTreeSet<Id>> = images.iter()
                .filter_map(|(id, image)| {
                    let late = self.vtables.get(id).map_or(&[][..], |v| &v.late);
                    Some((*id, image.meta.vtable.as_ref()?.makers.iter().chain(late).copied().collect()))
                }).collect();
            for (table, owner) in owners.iter().flatten() {
                if let Some(all) = makers.get_mut(table) { all.insert(*owner); }
            }
            for maker in makers.values().flatten() { include(maker)?; }
            merged.join().map_err(|_| "pool reference worker failed")?;
            Ok::<_, String>(makers)
        })?;
        Ok(Reached { slots: slots.into_iter().map(AtomicBool::into_inner).collect(), symbols, images, makers })
    }
}

/// One observation of the running unit. The owner resolved the live
/// bindings and copied only the data and names those bindings use. The
/// writer can encode the remaining rows without borrowing the recorder.
pub(super) struct FrozenImage {
    image: TargetPool,
    arena: pool_symbols::FrozenSymbols,
    labels: Vec<(SymRef, Id, Option<Arc<str>>)>,
    pub(super) unbuilt: Vec<u32>,
    rows: Vec<DictionaryRow>,
    objects: Vec<(Id, pool_data::DataMeta)>,
    symbols: Vec<(Id, Desc)>,
    counts: Option<(usize, usize)>,
}

type DictionaryRow = ((u16, Id), pool_pack::BindingBytes);

fn dictionary_row(tag: u16, key: Id, payload: &[u8]) -> Result<DictionaryRow, String> {
    Ok(((tag, key), dictionary::row(tag, key, payload)?.into()))
}

/// A streamed install keeps this dictionary as a whole. Store adjacent
/// identities and their digests in the same blocks as the slot columns.
fn dictionary_rows<T>(tag: u16, streamed: bool, mut items: impl ExactSizeIterator<Item = T>,
    mut encode: impl FnMut(T, &mut Vec<u8>) -> Result<Id, String>) -> Result<Vec<DictionaryRow>, String> {
    let mut rows = Vec::with_capacity(items.len());
    let mut payload = Vec::new();
    let mut spans = Vec::new();
    while items.len() != 0 {
        let mut bytes = Vec::new();
        for item in &mut items {
            payload.clear();
            let namespace = encode(item, &mut payload)?;
            if !streamed {
                rows.push(dictionary_row(tag, namespace, &payload)?);
                continue;
            }
            relax_pool_wire::index::Identity { namespace, tag, payload: &payload }
                .encode(&mut bytes).map_err(|e| e.to_string())?;
            spans.push((namespace, bytes.len()));
            if bytes.len() >= pool_pack::PackGoals::PACK_RAW as usize { break; }
        }
        if spans.is_empty() { break; }
        let block = pool_pack::BindingBlock::new(bytes, spans.iter().map(|&(_, end)| end));
        rows.extend(spans.drain(..).enumerate().map(|(i, (key, _))| ((tag, key), pool_pack::BindingBytes::Block(block.clone(), i))));
    }
    Ok(rows)
}

/// The FILE row of file identity `id` (pool_file_id): the spelling that identity is of. Two
/// spellings of one file (a module another crate declares with `#[path]`) are one identity, so
/// one row.
fn file_row(id: Id, path: &str) -> Result<DictionaryRow, String> {
    let path = crate::vfs::normalize_path(path);
    if path.is_empty() || path.contains('\0') { return Err("invalid pool file path".into()); }
    dictionary_row(dictionary::FILE, id, path.as_bytes())
}

fn lap_ms(start: &mut Option<std::time::Instant>) -> f64 {
    start.as_mut().map_or(0.0, |t| {
        let now = std::time::Instant::now();
        now.duration_since(std::mem::replace(t, now)).as_secs_f64() * 1e3
    })
}

/// Slot order interleaves spilled waves. Reachability and dictionary
/// construction can both visit a whole mapping and release its pages
/// before faulting in the next. Neither pass assigns ordinals here.
fn visit_captures<'a>(mut bodies: impl Iterator<Item = &'a Arc<CapturedFn>>, offline: bool,
    mut visit: impl FnMut(&'a CapturedFn) -> Result<(), String>) -> Result<(), String> {
    if !offline { return bodies.try_for_each(|f| visit(f)); }
    let mut scan: Vec<_> = bodies.collect();
    scan.sort_unstable_by_key(|f| f.bytes.as_ptr());
    let mut wave: Option<&crate::pack::Bytes> = None;
    for f in scan {
        if let CapturedBytes::Mapped(file, ..) = &f.bytes {
            if let Some(previous) = wave.replace(file) {
                if !std::ptr::eq(previous, file.as_ref()) { previous.release_wave(); }
            }
        }
        visit(f)?;
    }
    if let Some(last) = wave { last.release_wave(); }
    Ok(())
}

fn metadata(identity: pool_pack::BindingBytes) -> pool_pack::BindingSpec {
    pool_pack::BindingSpec { identity, fn_code_key: Id::ZERO, mode: LoweringMode::Normal }
}

/// Checkpointed proofs are immutable until publication. Keep the exact rows
/// in private scratch mappings so the next wave can reclaim their pages.
/// A failed spill leaves the original certificates available for publication.
fn spill_certificates(bodies: &mut [(u32, pool_stream::Packed)]) -> std::io::Result<()> {
    let mut indices = Vec::new();
    let mut rows = Vec::new();
    for (i, (_, b)) in bodies.iter().enumerate() {
        if !b.mapped() {
            indices.push(i);
            rows.push(metadata(b.shape.certificate.clone()));
        }
    }
    if rows.is_empty() { return Ok(()); }
    pool_pack::BindingSpec::spill(&mut rows, &crate::dirs::cache_dir())?;
    for (i, row) in indices.into_iter().zip(rows) {
        bodies[i].1.shape.certificate = row.identity;
    }
    Ok(())
}

impl FrozenImage {
    /// All referenced bindings have a body and no more captures can arrive.
    /// The caller can retire the discovery tables alongside projection.
    /// Keep a separate lease on the staged locations through publication.
    pub(super) fn take_dictionary(&mut self, recorder: &PoolRecorder) -> impl FnOnce() + Send + 'static {
        let mut captured = recorder.captured.lock().unwrap_or_else(|e| e.into_inner());
        let reuse = captured.reuse.take();
        let Captures { stream, names, journal, .. } = &mut *captured;
        if let Some(stream) = stream {
            // The placements leave the recorder below. Certification refuses moved sources itself.
            if let Some(Err(why)) = journal.as_mut().map(|j| j.settle(stream)) { eprintln!("relax precompile: checkpoint lost: {why}"); }
            if let Some(reuse) = &reuse { reuse.retain_initializers(names, stream); }
        }
        captured.pin = reuse.as_ref().map(|r| r.pin());
        let mut names = std::mem::take(&mut captured.names);
        let journal = captured.journal.take();
        let placements = if let Some(stream) = &mut captured.stream {
            let mut placed = std::mem::take(&mut stream.placed);
            placed.seal = Some(recorder.seal);
            // The final frontier has closed. Release the discovery edges
            // while reporting the physical slots in dictionary order.
            let per = placed.bodies.len().div_ceil(crate::cache::image_workers()).max(1);
            crate::pool::scope(|scope| {
                for part in placed.bodies.chunks_mut(per) {
                    scope.spawn(move || {
                        // Proofs stay in completion order in their original
                        // mappings until the final page consumes them.
                        for (_, body) in part { body.retire_edges(); }
                    });
                }
                if self.counts.is_some() {
                    adopt::Reuse::report(reuse.as_deref(), &names.arena, self.labels.iter().map(|l| l.0));
                }
            });
            Some(Arc::new(placed))
        } else { None };
        self.image.checked.arena = std::mem::take(&mut names.arena).into();
        self.image.checked.placed = placements;
        // The labels already have the final slot order and family keys.
        let (seal, image) = (self.image.recipe.seal, &mut self.image);
        if image.checked.placed.is_some() && seal.key.profile_digest != pool_publish::release_profile() {
            image.checked.proofs = pool_publish::ProofJob::start(&image.checked, &seal, image.abi, self.labels.iter().map(|&(r, family, _)| (r, family)).collect());
        }
        move || drop((names, journal, reuse))
    }

    pub(super) fn finish(self) -> Result<TargetPool, String> {
        let Self { mut image, arena, labels, rows: other, objects, symbols, counts, .. } = self;
        let mut start = counts.map(|_| std::time::Instant::now());
        // The labels are in checked slot order. Preserve ordinals even
        // when workers finish their slices in a different order.
        let n = labels.len();
        let extra = image.functions.len() + symbols.len() + objects.len() + other.len();
        let install = image.checked.is_install();
        let placed = image.checked.placed.as_deref();
        let projection = placed.filter(|_| image.recipe.seal.key.profile_digest != pool_publish::release_profile());
        let projected = projection.is_some();
        let capacity = n + extra + if projected { image.checked.packed_count() } else { n + image.checked.packed_count() };
        // Initializers and their descriptors form a closed data graph.
        // Its validation and encoding need no slot or certificate rows.
        let streamed = placed.is_some();
        let initializers = &image.data;
        let baked = &image.checked.baked;
        let data_rows = move || {
            let mut start = counts.map(|_| std::time::Instant::now());
            if objects.len() != initializers.len() { return Err("pool initializer count".into()); }
            let mut rows = other;
            rows.reserve(objects.len() + symbols.len());
            let mut records = Vec::with_capacity(objects.len());
            let mut digests = Vec::with_capacity(if projected { objects.len() } else { 0 });
            crate::pool::scope(|scope| {
                let descriptors = scope.spawn(move || {
                    let mut symbols = symbols;
                    pool_pack::sort_rows(&mut symbols, pool_pack::pack_workers(), |a, b| a.0.cmp(&b.0));
                    let per = symbols.len().div_ceil(pool_pack::pack_workers()).max(1);
                    let rows = crate::pool::scope(|scope| {
                        let jobs: Vec<_> = symbols.chunks(per).map(|part| scope.spawn(move || {
                            dictionary_rows(dictionary::SYMBOL, streamed, part.iter(), |(id, desc), bytes| {
                                desc.encode(bytes).map_err(|e| e.to_string())?;
                                Ok(*id)
                            })
                        })).collect();
                        jobs.into_iter().map(|job| job.join().map_err(|_| "pool symbol worker failed")?).collect::<Result<Vec<_>, String>>()
                    })?;
                    Ok::<_, String>((symbols, rows))
                });
                // Initializers already follow identity order. Verify and
                // encode disjoint slices, retaining that order for the graph.
                let per = objects.len().div_ceil(pool_pack::pack_workers()).max(1);
                let mut objects = objects.into_iter();
                let jobs: Vec<_> = initializers.chunks(per).map(|part| {
                    let metadata: Vec<_> = objects.by_ref().take(part.len()).collect();
                    scope.spawn(move || {
                        let mut records = Vec::with_capacity(part.len());
                        let mut digests = Vec::with_capacity(if projected { part.len() } else { 0 });
                        let rows = dictionary_rows(dictionary::DATA, streamed, metadata.into_iter().zip(part), |((id, meta), (bytes, _)), payload| {
                            let (checked, digest) = pool_data::CheckedData::for_publication(bytes, meta).map_err(|e| e.to_string())?;
                            let (record, meta) = checked.parts();
                            if record.data_id != id { return Err("pool data changed identity".into()); }
                            payload.extend_from_slice(&digest.0);
                            meta.encode(payload).map_err(|e| e.to_string())?;
                            if projected { digests.push((id, digest)); }
                            records.push(checked);
                            Ok(id)
                        })?;
                        Ok::<_, String>((rows, records, digests))
                    })
                }).collect();
                for job in jobs {
                    let (data, verified, hashes) = job.join().map_err(|_| "pool initializer worker failed")??;
                    rows.extend(data);
                    records.extend(verified);
                    digests.extend(hashes);
                }
                let records = records.as_slice();
                let packs = projection.map(|placed| scope.spawn(move ||
                    pool_pack::PreparedData::new(initializers, records, digests, placed, &pool_publish::desktop_goals())));
                let (symbols, descriptors) = descriptors.join().map_err(|_| "pool descriptor worker failed")??;
                for part in descriptors { rows.extend(part); }
                let metadata_ms = lap_ms(&mut start);
                pool_data::DataGraph::check_publication(records, &symbols, baked).map_err(|e| e.to_string())?;
                let graph_ms = lap_ms(&mut start);
                let packs = packs.map(|job| job.join().map_err(|_| "pool initializer pack worker failed")?.map_err(|e| e.to_string())).transpose()?;
                Ok::<_, String>((rows, packs, symbols, metadata_ms, graph_ms))
            }).map(|(rows, packs, symbols, metadata_ms, graph_ms)| (rows, packs, (symbols, records), metadata_ms, graph_ms))
        };
        let installed = &image.checked.arena;
        let encode = |part: std::ops::Range<usize>| {
            let first = part.start == 0;
            let mut bindings = Vec::with_capacity(if first { capacity } else { part.len() });
            let mut checked = Vec::with_capacity(if !install { 0 } else if first { n } else { part.len() });
            let mut rows = Vec::with_capacity(if projected { 0 } else if first { n } else { part.len() });
            let mut scratch = Vec::new();
            if projected {
                // For a projected install, the name already carries the full
                // structural symbol. Elect by family and mode with that row.
                // Keep the arena reference for the canonical permutation.
                let part = &labels[part];
                let names = dictionary_rows(dictionary::NAME, true, part.iter(), |&(r, _, ref name), bytes| {
                    bytes.extend_from_slice(name.as_deref().unwrap_or("").as_bytes());
                    Ok(installed.sym(r))
                })?;
                for (&(reference, fn_code_key, _), (_, identity)) in part.iter().zip(names) {
                    checked.push(pool_publish::CheckedSlot::new(reference, &identity));
                    bindings.push(pool_pack::BindingSpec { identity, fn_code_key, mode: installed.mode(reference) });
                }
            } else {
                for &(r, fn_code_key, ref name) in &labels[part] {
                    let (row, mode, sym) = arena.binding(r, &mut scratch);
                    let mut bytes = Vec::with_capacity(row.encoded_len());
                    row.encode(&mut bytes).map_err(|e| e.to_string())?;
                    let identity = bytes.into();
                    if install { checked.push(pool_publish::CheckedSlot::new(r, &identity)); }
                    bindings.push(pool_pack::BindingSpec { identity, fn_code_key, mode });
                    rows.push(dictionary_row(dictionary::NAME, sym, name.as_deref().unwrap_or("").as_bytes())?);
                }
            }
            Ok::<_, String>((bindings, rows, checked))
        };
        let per = n.div_ceil(crate::cache::image_workers()).max(1);
        let (bindings, bound, mut rows, checked, prepared, graph, metadata_ms, graph_ms) = crate::pool::scope(|scope| {
            // The frozen labels already have the final slot order and family keys.
            let dict = projected.then(|| scope.spawn(|| image.checked.dictionary()));
            let data = scope.spawn(data_rows);
            let encode = &encode;
            let jobs: Vec<_> = (per..n).step_by(per).map(|start| {
                scope.spawn(move || encode(start..n.min(start + per)))
            }).collect();
            let (mut bindings, mut rows, mut checked) = encode(0..n.min(per))?;
            for job in jobs {
                let (b, r, slots) = job.join().map_err(|_| "pool identity worker failed")??;
                bindings.extend(b);
                rows.extend(r);
                checked.extend(slots);
            }
            // These columns are independent of the initializer graph.
            // Preserve slot order for names and completion order for proofs.
            let bound = bindings.len();
            let mut duplicate = false;
            if let Some(placed) = placed {
                bindings.extend(std::mem::take(&mut rows).into_iter().map(|(_, identity)| metadata(identity)));
                let mut certificates = FxHashSet::with_capacity_and_hasher(placed.bodies.len(), Default::default());
                for (_, body) in &placed.bodies {
                    if !certificates.insert(body.entry.cert_digest) { duplicate = true; break; }
                    bindings.push(metadata(body.shape.certificate.clone()));
                }
            }
            let (rest, packs, graph, metadata_ms, graph_ms) = data.join().map_err(|_| "pool data worker failed")??;
            if duplicate { return Err("duplicate packed certificate".into()); }
            if streamed { rows = rest; } else { rows.extend(rest); }
            let prepared = if let Some(dict) = dict {
                let dict = dict.join().map_err(|_| "pool dictionary worker failed")?.map_err(|e| e.to_string())?;
                Some((dict, packs.ok_or("missing initializer packs")?))
            } else { None };
            Ok::<_, String>((bindings, bound, rows, checked, prepared, graph, metadata_ms, graph_ms))
        })?;
        let (graph, records) = graph;
        image.checked.bind(checked, prepared);
        image.bindings = bindings;
        let identities_ms = lap_ms(&mut start);
        // A later slot's build of a bound symbol is another candidate for its binding.
        visit_captures(image.functions.iter(), image.checked.is_install(), |f| {
            let key = record::StampedFnRecord::decode_hot(&f.bytes).map_err(|e| e.to_string())?.body.cert_digest;
            rows.push(dictionary_row(dictionary::CERT, key, &f.bytes.proof())?);
            Ok(())
        })?;
        // Nothing reads the graph again. Free it beside the sort.
        crate::pool::scope(|scope| {
            scope.spawn(move || drop(graph));
            scope.spawn(move || drop(records));
            scope.spawn(move || drop((labels, arena)));
            pool_pack::sort_rows(&mut rows, pool_pack::pack_workers(), |a, b| a.0.cmp(&b.0));
        });
        if rows.windows(2).any(|p| p[0].0 == p[1].0 && p[0].1 != p[1].1) {
            return Err("conflicting pool dictionary rows".into());
        }
        rows.dedup_by_key(|row| row.0);
        let sort_ms = lap_ms(&mut start);
        image.bindings.extend(rows.into_iter().map(|(_, identity)| metadata(identity)));
        if image.checked.is_install() && image.checked.placed.is_none() {
            crate::pack::release_scratch();
            pool_pack::BindingSpec::spill(&mut image.bindings, &crate::dirs::cache_dir())
                .map_err(|e| format!("pool identity spill: {e}"))?;
            crate::memstat::release_unused_heap_pages();
        }
        if let Some((baseline, pgo)) = counts {
            eprintln!("relax pool: snapshot ms identities and data {identities_ms:.1} (metadata {metadata_ms:.1}, graph {graph_ms:.1}), sort {sort_ms:.1}, rows {:.1}", lap_ms(&mut start));
            eprintln!("relax pool: snapshot {} bodies (O3 baseline {baseline}, PGO {pgo}), {} startup, {bound} function bindings, {} rows, {} data",
                image.functions.len() + image.checked.packed_count(), image.recipe.startup.len(), image.bindings.len(), image.data.len());
        }
        Ok(image)
    }
}

#[derive(Default)]
struct StartupSeed {
    kept: bool,
    direct: bool,
    drop_path: bool,
    dispatch: bool,
    escaped: bool,
    cancelled: bool,
    pending: bool,
    answered: bool,
}

/// Intersect the actual vtable words named by startup code with the
/// concrete trait objects made before the first frame. Either can arrive
/// first. A declared impl or a vtable's unused method alone is no seed.
#[derive(Default)]
struct StartupDispatch {
    notes: FxHashSet<u32>,
    made: FxHashSet<u64>,
    keys: FxHashMap<String, DispatchKey>,
    tables: Vec<(u64, String)>,
    todo: std::collections::VecDeque<(u32, u64, u32)>,
    refresh: bool,
    indexed: bool,
    seeded: usize,
}

#[derive(Default)]
struct DispatchKey {
    tables: Vec<u64>,
    calls: Vec<(u32, u32)>,
}

impl StartupDispatch {
    fn note(&mut self, u: &Unit, from: u32, note: u32) {
        if !self.notes.insert(note) { return; }
        let Some(crate::syms::SymKind::Note(name)) = u.syms.kind_ref(note) else { return };
        let Some(crate::jit::RtNote::Virtual(key, word)) = crate::jit::RtNote::parse(name) else { return };
        // Drop is already followed from the table itself.
        if word == 0 { return; }
        let entry = self.keys.entry(key.into()).or_default();
        entry.calls.push((from, word));
        self.todo.extend(entry.tables.iter().map(|&addr| (from, addr, word)));
    }

    fn table(&mut self, u: &Unit, addr: u64, name: &str) {
        if self.made.contains(&addr) || !u.syms.data_at(addr).is_some_and(|s| u.syms.is_made(s)) { return; }
        self.made.insert(addr);
        for key in crate::syms::vtable_name_keys(name) {
            let entry = self.keys.entry(key.into()).or_default();
            entry.tables.push(addr);
            self.todo.extend(entry.calls.iter().map(|&(from, word)| (from, addr, word)));
        }
    }
}

/// Cold alternatives of the startup calls. A probable path can vary with
/// thread timing, hash collisions or numeric values. Follow the actual code's
/// relocations, never the whole set of instantiated functions. Once a worker
/// has built a seed, its uninstalled code can expose the next calls.
#[derive(Default)]
pub(crate) struct DesktopCalls {
    observed: usize,
    root_code: Vec<u64>,
    following: bool,
    teardown: bool,
    observed_edges: FxHashSet<(DefId, DefId)>,
    dispatch: StartupDispatch,
    fallbacks: FxHashSet<u32>,
    origins: [usize; 7],
    objects: FxHashSet<u32>,
    seen: FxHashMap<u32, StartupSeed>,
    completed: u64,
    pending: std::collections::VecDeque<u32>,
    later: std::collections::VecDeque<u32>,
    // Keep no strong references between owner turns. A first call can
    // take the slot's Arc and defer its record during that interval.
    held: std::collections::VecDeque<u32>,
}

#[derive(Clone, Copy, PartialEq)]
enum Edge { Call, Forward, Sole, InlinedClosure, Pointer, Table, Virtual }

fn local_closure(u: &Unit, from: u32, key: &FnKey) -> bool {
    matches!(*key, FnKey::Closure(_, _, parent) if u.resolve_alias(parent) == from)
}

fn native_entry(u: &Unit, d: DefId) -> bool {
    match u.prog.def(d).kind {
        DefKind::ForeignFn | DefKind::ForeignStatic => true,
        DefKind::Fn | DefKind::AssocFn => u.tcx.fn_abi(&u.prog, d).is_some_and(|abi| abi != crate::types::Abi::Rust),
        _ => false,
    }
}

fn trait_default(u: &Unit, d: DefId) -> bool {
    let def = u.prog.def(d);
    def.kind == DefKind::AssocFn && u.prog.def(def.parent).kind == DefKind::Trait
}

/// A trait method can delegate to the same method on a field or to
/// a different method of the trait on its underlying implementation.
fn trait_delegate(u: &Unit, caller: &FnKey, target: &FnKey) -> bool {
    let (FnKey::Inst(a, _), FnKey::Inst(b, _)) = (caller, target) else { return false };
    let method = |d: DefId| u.prog.trait_item_def_id.get(&d.skeleton()).copied().or_else(|| trait_default(u, d).then_some(d));
    let (Some(left), Some(right)) = (method(*a), method(*b)) else { return false };
    u.prog.def(left).parent == u.prog.def(right).parent
}

fn callback(u: &Unit, key: &FnKey) -> bool {
    match key {
        FnKey::Closure(..) | FnKey::Shim(_) => true,
        FnKey::Inst(d, args) => native_entry(u, *d) || args.iter().any(|&t| u.closure_in(t).is_some()),
        _ => false,
    }
}

/// A constructor can leave its result alive through the event loop.
/// Only consider drop slots that its machine code already names. Drop
/// calls for unrelated local temporaries and unwind cleanup stay lazy.
fn returned_drop(u: &Unit, caller: &FnKey, ty: TyId) -> bool {
    let FnKey::Inst(d, args) = caller else { return false };
    let tys = &u.tcx.tys;
    if ty == tys.unit { return false; }
    let Some(sig) = u.tcx.fn_sig(&u.prog, *d) else { return false };
    let result = tys.subst_erasing_regions(sig.ret, args);
    if result == ty { return true; }
    let TyKind::Adt(id, params, _) = tys.kind(result) else { return false };
    let params = tys.list(*params);
    params.contains(&ty) || u.tcx.adts.get(id).is_some_and(|adt| adt.variants.iter()
        .flat_map(|v| v.fields.iter()).any(|field| tys.subst_erasing_regions(field.ty, params) == ty))
}

/// A function that takes a value drops it on each path that does not move
/// it out (`None => T::default()`). Which path runs depends on the value.
/// `glue` is a slot key: a parameter's drop compares in its folded form.
fn consumed_drop(u: &Unit, caller: &FnKey, glue: &FnKey) -> bool {
    let FnKey::Inst(d, args) = caller else { return false };
    let tys = &u.tcx.tys;
    let Some(sig) = u.tcx.fn_sig(&u.prog, *d) else { return false };
    let folded = crate::lower::mono_fold::enabled();
    sig.params(tys).iter().any(|&param| {
        let key = u.slot_key_form(FnKey::Glue(crate::jit::GLUE_DROP, tys.subst_erasing_regions(param, args)));
        (if folded { crate::lower::mono_fold::canonicalize_fn_key(u, key) } else { key }) == *glue
    })
}

/// The tiered drop that ran inlined this helper (`header_of`, `NonNull::as_ptr`),
/// but a baseline body of it calls the helper out of line. Relax core's
/// functions count as hinted, as std marks its small helpers.
fn inline_companion(u: &Unit, d: DefId, id: u32) -> bool {
    (u.prog.def(d).krate == u.core_crate || crate::jit::inline_attrs(&u.prog, d) & relax_codegen::opt::ATTR_HINT != 0)
        && !crate::jit::inline_never(&u.prog, d) && crate::jit::inline_source_wanted(u, id, true)
}

/// Only the actual Drop implementation can pass its receiver or a
/// pointer to its owned value along this edge. A helper reached this
/// way cannot grant that permission again.
fn drop_delegate(u: &Unit, caller: &FnKey, target: &FnKey) -> bool {
    let (FnKey::Inst(a, aa), FnKey::Inst(b, ba)) = (caller, target) else { return false };
    if u.prog.def(*a).kind != DefKind::AssocFn { return false; }
    let tys = &u.tcx.tys;
    let receiver = |d, args: &[TyId]| {
        let sig = u.tcx.fn_sig(&u.prog, d)?;
        if sig.ret != tys.unit { return None; }
        Some(tys.subst_erasing_regions(*sig.params(tys).first()?, args))
    };
    let Some(this) = receiver(*a, aa) else { return false };
    let TyKind::Ref(_, ty, _) = tys.kind(this) else { return false };
    let TyKind::Adt(owner, ..) = tys.kind(*ty) else { return false };
    if !u.tcx.adt_destructor(*owner).is_some_and(|drop| drop.did == *a) { return false; }
    match u.prog.def(*b).kind {
        DefKind::AssocFn => receiver(*b, ba) == Some(this),
        // Only the last shared owner frees its backing block. The pointer
        // helper must be for the very same specialization.
        DefKind::Fn if !aa.is_empty() && aa == ba => u.tcx.fn_sig(&u.prog, *b).is_some_and(|sig| {
            let [p] = sig.params(tys) else { return false };
            sig.ret == tys.unit && matches!(tys.kind(tys.subst_erasing_regions(*p, ba)), TyKind::Ptr(_, t) if aa.contains(t))
        }),
        _ => false,
    }
}

/// Who releases a shared resource first can change between runs. Keep a
/// direct cleanup on the very same receiver, even when the path that ran
/// only checked the state and left the cleanup to its peer.
fn receiver_cleanup(u: &Unit, caller: &FnKey, target: &FnKey) -> bool {
    let (FnKey::Inst(a, aa), FnKey::Inst(b, ba)) = (caller, target) else { return false };
    if a == b || aa.is_empty() || aa != ba { return false; }
    let (from, to) = (u.prog.def(*a), u.prog.def(*b));
    if to.kind == DefKind::Fn { return drop_delegate(u, caller, target); }
    if from.kind != DefKind::AssocFn || to.kind != DefKind::AssocFn || from.parent != to.parent { return false; }
    let tys = &u.tcx.tys;
    let Some(helper) = u.tcx.fn_sig(&u.prog, *b) else { return false };
    let [receiver] = helper.params(tys) else { return false };
    if helper.ret != tys.unit || !matches!(tys.kind(*receiver), TyKind::Ref(..)) { return false; }
    u.tcx.fn_sig(&u.prog, *a).is_some_and(|sig| sig.params(tys).first() == Some(receiver))
}

/// A fast operation can delegate individual values to another implementation
/// of the same operation. Keep its non-generic helper calls in that module
/// family, even if the first value happened to use the fast path.
fn fallback_call(u: &Unit, from: &FnKey, to: &FnKey, inside: bool) -> bool {
    let (FnKey::Inst(a, aa), FnKey::Inst(b, ba)) = (from, to) else { return false };
    if !aa.is_empty() || !ba.is_empty() || a == b { return false; }
    let (caller, target) = (u.prog.def(*a), u.prog.def(*b));
    if caller.krate != target.krate || !matches!(target.kind, DefKind::Fn | DefKind::AssocFn) { return false; }
    if !inside && (caller.kind != DefKind::Fn || target.kind != DefKind::Fn || caller.name != target.name) { return false; }
    if caller.scope == target.scope { return inside; }
    let Some(parent) = u.prog.mods[caller.scope as usize].parent_mod else { return false };
    if u.prog.mods[target.scope as usize].parent_mod != Some(parent) { return false; }
    if inside { return true; }
    let (Some(a), Some(b)) = (u.tcx.fn_sig(&u.prog, *a), u.tcx.fn_sig(&u.prog, *b)) else { return false };
    let tys = &u.tcx.tys;
    a.header == b.header && tys.erase_regions(a.ret) == tys.erase_regions(b.ret)
        && a.params(tys).iter().map(|&t| tys.erase_regions(t)).eq(b.params(tys).iter().map(|&t| tys.erase_regions(t)))
}

fn sole_target(mut slots: impl Iterator<Item = u32>) -> Option<u32> {
    let first = slots.next()?;
    slots.all(|id| id == first).then_some(first)
}

fn cold_pool(u: &Unit) -> bool {
    !u.prog.has_edit_versions() && u.immutable_dispatch() && u.hydrate.pool_bridge().is_none()
        && u.cache.as_ref().is_some_and(|c| c.pool_only())
}

impl DesktopCalls {
    fn observed_pair(&self, caller: &FnKey, callee: &FnKey) -> bool {
        matches!((caller, callee), (FnKey::Inst(a, _), FnKey::Inst(b, _)) if self.observed_edges.contains(&(*a, *b)))
    }

    fn edge(&mut self, u: &Unit, from: u32, target: u32, edge: Edge, root: bool, calls: &mut Vec<u32>) {
        let id = u.resolve_alias(target);
        let f = &u.fns[id as usize];
        let caller = &u.fns[from as usize];
        let direct = matches!(edge, Edge::Call | Edge::Forward | Edge::Sole | Edge::InlinedClosure | Edge::Virtual);
        // A closure coerced to a function pointer escapes through a
        // call-once shim. An ahead install may already own the shim.
        let pointer = root && edge == Edge::Pointer && match f.key() {
            FnKey::Closure(..) => true,
            FnKey::Shim(s) => matches!(s.kind, relax_types::instance::ShimKind::ClosureOnce { .. }),
            _ => false,
        };
        let installed = f.is_compiled();
        if installed {
            let ran = f.is_first_by_call(Ordering::Acquire);
            if root && direct && ran {
                if let (FnKey::Inst(a, _), FnKey::Inst(b, args)) = (caller.key(), f.key()) {
                    if !args.is_empty() { self.observed_edges.insert((*a, *b)); }
                }
            }
            // An uncalled ahead install can still expose a continuation,
            // just like a worker finishing the same seed after discovery.
            if ran || !direct && !pointer || self.teardown { return; }
        }
        if f.patch_gen() != 0 || f.meta().build_err.is_some() { return; }
        // A marked path (e.g. collision or growth handling) keeps its
        // helpers, including other source files. A callback has its own
        // direct calls, without marking everything its application does.
        // A second visit can promote an ordinary edge to a marked one.
        let glue = matches!(f.key(), FnKey::Glue(..));
        let wrapper = edge == Edge::InlinedClosure || matches!(caller.key(), FnKey::Closure(..) | FnKey::Shim(_));
        let from_host = || matches!(*caller.key(), FnKey::Inst(d, _) if native_entry(u, d));
        let inside = self.fallbacks.contains(&from);
        // A marked path keeps its whole tree, also inside a fallback family.
        let fallback = direct && (root || inside) && !crate::jit::keep_reachable(u, from) && fallback_call(u, caller.key(), f.key(), inside);
        if fallback { self.fallbacks.insert(id); }
        let origin = self.seen.get(&from);
        // Only generated glue authorizes its Drop impl. The impl itself
        // can expose a nested drop, never an arbitrary application tree.
        let drop_caller = !root && origin.is_some_and(|s| s.drop_path);
        let drop_path = match *f.key() {
            FnKey::Glue(k, ty) if crate::jit::is_drop_glue(k) => direct && drop_caller
                || root && !self.teardown && (edge == Edge::Table
                    || direct && (returned_drop(u, caller.key(), ty) || consumed_drop(u, caller.key(), f.key()))),
            FnKey::Inst(d, _) if drop_caller && direct => (matches!(caller.key(), FnKey::Glue(..))
                && u.prog.def(d).kind == DefKind::AssocFn) || drop_delegate(u, caller.key(), f.key())
                || inline_companion(u, d, id),
            _ => false,
        };
        let inherited = fallback || direct && !glue && (!wrapper && !inside && origin.is_some_and(|s| s.kept)
            || crate::jit::keep_reachable(u, from));
        // A sole local implementation (for example the inner of a
        // synchronization wrapper) can itself invoke a generic callback.
        let forward = !drop_caller && (matches!(edge, Edge::Forward | Edge::Sole) && matches!(f.key(), FnKey::Inst(..))
            || !root && direct && !glue && (origin.is_some_and(|s| s.dispatch || s.escaped) || trait_delegate(u, caller.key(), f.key())));
        // Follow a registered closure through its adapters and single
        // continuation. At a choice, keep the direct alternatives only.
        let escaped = pointer || !drop_caller && direct && !glue && origin.is_some_and(|s| s.escaped)
            && (wrapper || edge == Edge::Sole || matches!(f.key(), FnKey::Closure(..)) && callback(u, caller.key()));
        // A direct call to a closure defined inside an alternative runs
        // part of that same body. Its helpers can be needed even when
        // both the parent and closure finished compiling ahead of use.
        let local = direct && !wrapper && !drop_caller && origin.is_some_and(|s| s.direct)
            && local_closure(u, from, f.key());
        let neighbor = root && direct && !glue || forward || local;
        if let Some(s) = self.seen.get(&id) {
            let promoted = inherited && !s.kept || neighbor && !s.direct || drop_path && !s.drop_path
                || edge == Edge::Virtual && !s.dispatch || escaped && !s.escaped;
            if !promoted { return; }
        }
        let kept = inherited || crate::jit::keep_reachable(u, id);
        // A callback or adapter named by speculative code is not itself
        // evidence for another callback tree. Follow the actual caller's
        // alternatives and their implementations. Further steps require
        // a marked path, a known invocation or a forwarding helper.
        let repeated = direct && self.observed_pair(caller.key(), f.key());
        let follow = root || kept || drop_path || forward || repeated && !drop_caller
            || direct && origin.is_some_and(|s| s.direct) && receiver_cleanup(u, caller.key(), f.key());
        if !follow && !origin.is_some_and(|s| s.direct) && !from_host() { return; }
        if !direct && !root && !kept && !from_host() { return; }
        let eligible = match f.key() {
            FnKey::Inst(d, args) if matches!(u.prog.def(*d).kind, DefKind::Fn | DefKind::AssocFn) => {
                let adapter = || args.iter().any(|&t| u.closure_in(t).is_some());
                match edge {
                    // An escaped vtable is not evidence that all the methods
                    // run. Its closure adapters and destructors can run.
                    Edge::Table => adapter(),
                    Edge::Pointer => native_entry(u, *d) || adapter() || crate::jit::keep_reachable(u, from)
                        || root && (from_host() || trait_default(u, *d) || u.prog.trait_item_def_id.contains_key(&d.skeleton())),
                    // Enter all direct alternatives of an observed call.
                    // From a worker's uncalled alternative, follow local
                    // forwarding, other instances of a caller/callee pair
                    // that ran, and implementations behind callbacks.
                    Edge::Call | Edge::Forward | Edge::Sole | Edge::InlinedClosure | Edge::Virtual => follow || repeated || wrapper || adapter() || from_host() || trait_default(u, *d),
                }
            }
            // A checked parent can be reclaimed after its own compile.
            // The closure's front restores it and checks the expression.
            FnKey::Closure(..) => true,
            // Unwinding arms of startup code name many destructors.
            // Actual teardown calls can still take alternate drop arms,
            // and native callbacks (e.g. TLS cleanup) can initiate a drop.
            FnKey::Glue(k, _) => crate::jit::is_drop_glue(*k)
                && (drop_path || root && (self.teardown || wrapper || crate::jit::keep_reachable(u, from)) || from_host()),
            FnKey::Shim(_) => true,
            _ => false,
        };
        if !eligible { return; }
        if trace_on() {
            let role = match edge { Edge::Pointer => "address", Edge::Table => "table", Edge::Virtual => "virtual",
                _ if f.file == caller.file => "local", _ => "direct" };
            let phase = if root { "neighbor" } else { "follow" };
            trace_lookup(u, id, &format!("{phase} {role} {}", caller.name()));
        }
        let seed = self.seen.entry(id).or_default();
        seed.escaped |= escaped;
        seed.kept |= kept;
        seed.direct |= !glue && (neighbor || kept);
        seed.drop_path |= drop_path;
        if edge == Edge::Virtual && !seed.dispatch {
            seed.dispatch = true;
            self.dispatch.seeded += 1;
        }
        if self.teardown { return; }
        if !seed.pending && !seed.answered {
            let group = if drop_path { 6 } else if glue { 0 } else if root { 1 } else if kept { 2 }
                else if matches!(f.key(), FnKey::Closure(..) | FnKey::Shim(_)) { 3 } else { 4 };
            self.origins[group] += 1;
        }
        // A direct or marked edge can arrive while a seed waits in the
        // same pass. Revisit an answer only under its new reachability.
        if !seed.pending {
            seed.pending = true;
            self.pending.push_back(id);
        }
        if installed { return; }
        if f.meta().spec.is_some() {
            // A speculative first body won the race with discovery.
            f.set_baseline_hint(true, Ordering::Relaxed);
            return;
        }
        if f.meta().spec_depth != u8::MAX && f.is_baseline_hint(Ordering::Relaxed) { return; }
        // The worker queue favors older seeds. A collision, a new value
        // or a native callback can force a call almost immediately next
        // launch. Offer those ahead of ordinary helpers and teardown.
        let early = kept || match f.key() {
            FnKey::Inst(_, args) => !direct || !args.is_empty(),
            FnKey::Closure(..) | FnKey::Shim(_) => true,
            _ => false,
        };
        if early { calls.push(id); } else { self.later.push_back(id); }
    }

    /// Take one pass over the pending wave. A slow job stays queued for
    /// another pass, without delaying publication or a requested shutdown.
    pub(crate) fn pending(&self) -> usize { self.pending.len() }

    pub(crate) fn completed(&self) -> u64 { self.completed }

    pub(crate) fn origins(&self) -> [usize; 7] { self.origins }

    pub(crate) fn fallbacks(&self) -> usize { self.fallbacks.len() }

    pub(crate) fn virtual_targets(&self) -> usize { self.dispatch.seeded }

    /// Once the queues drain, a split front that gave up on a direct
    /// startup call is still owed a turn on the owner.
    pub(crate) fn unserved(&self) -> std::collections::VecDeque<u32> {
        self.pending.iter().copied().filter(|id| self.seen[id].direct).collect()
    }

    pub(crate) fn after_present(&mut self) {
        if !self.dispatch.indexed { self.dispatch.refresh = true; }
    }

    pub(crate) fn direct(&self, id: u32) -> bool {
        let seed = &self.seen[&id];
        seed.direct || seed.drop_path
    }

    /// Catch an install whose first-call mark came after a drain, or a
    /// higher tier whose relocated calls differ from its original body.
    pub(crate) fn revisit_changed(&mut self) -> bool {
        if self.following || std::mem::take(&mut self.observed) == 0 { return false; }
        self.dispatch.refresh = true;
        true
    }

    /// Once the first snapshot starts, keep just the outstanding workers'
    /// answers. Later UI activity can no longer introduce additional roots.
    pub(crate) fn close_roots(&mut self) { self.following = true; }

    pub(crate) fn more(&self, end: usize, remaining: usize) -> bool {
        !self.following && self.observed < end || remaining != 0 || !self.later.is_empty() || !self.held.is_empty()
            || self.dispatch.refresh || !self.dispatch.tables.is_empty() || !self.dispatch.todo.is_empty()
    }

    /// Cleanup can take a different branch next time, for example when
    /// the other end of a channel disconnects first. The startup order
    /// freezes at quit, so its complement identifies these late callers.
    /// The request causing the close can run just before that boundary.
    /// Include its marked branches and callbacks without taking ordinary
    /// alternatives of everything the app did after startup.
    /// An earlier caller can also have cold code that run-ahead compiled
    /// before a seed, whose first-call record is still held by its slot.
    pub(crate) fn shutdown(&mut self, u: &Unit) -> Vec<u32> {
        let mut earlier = vec![false; u.fns.len()];
        let mut late = vec![false; u.fns.len()];
        let mut callbacks = FxHashSet::default();
        let end = crate::jit::ORDER_PRESENT_LEN.load(Ordering::Acquire);
        for (i, &id) in u.start_order.iter().enumerate() {
            earlier[id as usize] = true;
            late[id as usize] = i >= end;
            let f = &u.fns[id as usize];
            if let FnKey::Closure(file, expr, _) = *f.key() {
                if f.is_first_by_call(Ordering::Acquire) { callbacks.insert((file, expr)); }
            }
        }
        self.teardown = true;
        let mut selected = Vec::new();
        let mut dispatch = Vec::new();
        let code = u.code.read().unwrap_or_else(|e| e.into_inner());
        for (i, f) in u.fns.iter().enumerate() {
            if f.patch_gen() != 0 { continue; }
            if !f.is_compiled() {
                // A closure in another instance of a generic function
                // may have been called only on a collision. Its parent
                // must have run here too, and the callable already exist.
                let sibling = matches!(*f.key(), FnKey::Closure(file, expr, parent)
                    if (parent as usize) < i && callbacks.contains(&(file, expr)) && u.fns[parent as usize].is_first_by_call(Ordering::Acquire));
                if !sibling && !f.is_baseline_hint(Ordering::Relaxed) { continue; }
                // A seed may lose to run-ahead, or quit may discard it.
                if let Some(spec) = &f.meta().spec {
                    if spec.held.is_some() { selected.push(i as u32); }
                } else if !f.is_inflight(Ordering::Acquire) && f.alias_of().is_none() && f.meta().build_err.is_none()
                    && (sibling || matches!(*f.key(), FnKey::Inst(d, _) if native_entry(u, d))) {
                    selected.push(i as u32);
                }
                continue;
            }
            if !f.is_first_by_call(Ordering::Acquire) { continue; }
            let Some(r) = code.refs_at(f.code) else { continue };
            let marked = late[i] && crate::jit::keep_reachable(u, i as u32);
            for &id in r.slots() {
                if r.taken().binary_search(&id).is_ok() && !f.meta().calls.contains(&id) { continue; }
                let mut cancelled = false;
                if earlier[i] && !marked {
                    let target = &u.fns[u.resolve_alias(id) as usize];
                    let held = !matches!(target.key(), FnKey::Glue(..))
                        && target.meta().spec.as_ref().is_some_and(|s| s.held.is_some());
                    let callback = late[i] && matches!(target.key(), FnKey::Closure(..) | FnKey::Shim(_));
                    // A close can overtake a direct seed. The worker has
                    // stopped and the ordinary queue discarded its tail.
                    cancelled = !late[i] && !matches!(target.key(), FnKey::Glue(..))
                        && target.is_baseline_hint(Ordering::Relaxed) && !target.is_compiled()
                        && target.meta().spec.is_none() && !target.is_inflight(Ordering::Acquire);
                    if !held && !callback && !cancelled && !fallback_call(u, f.key(), target.key(), false)
                        && (target.is_compiled() || !receiver_cleanup(u, f.key(), target.key())) { continue; }
                }
                self.edge(u, i as u32, id, Edge::Call, true, &mut selected);
                if cancelled {
                    if let Some(seed) = self.seen.get_mut(&u.resolve_alias(id)) { seed.cancelled = true; }
                }
            }
            if late[i] && !r.data().is_empty() {
                dispatch.clear();
                crate::syms::obj_thunks_seen(u, r.data().to_vec(), &mut dispatch, true, &mut self.objects);
                for &id in &dispatch {
                    if matches!(u.fns[id as usize].key(), FnKey::Closure(..) | FnKey::Shim(_)) {
                        self.edge(u, i as u32, id, Edge::Table, true, &mut selected);
                    }
                }
            }
        }
        selected.extend(self.seen.keys().copied()
            .filter(|&id| self.fallbacks.contains(&id) || u.fns[id as usize].meta().spec.as_ref().is_none_or(|s| s.held.is_some())));
        selected.sort_unstable();
        selected.dedup();
        selected
    }

    pub(crate) fn batch(&mut self, u: &mut Unit, end: usize, remaining: &mut usize) -> Vec<u32> {
        const BATCH: usize = 32;
        let t = crate::jit::wall_ns();
        let mut calls = Vec::new();
        if !self.held.is_empty() {
            // Run-ahead retains these records for the first actual call.
            // Queue a shared reference before expiry or quit. Keep each
            // owner turn as short as a normal deferred-record drain.
            if cold_pool(u) {
                while let Some(id) = self.held.pop_front() {
                    if let Some(record) = u.fns[id as usize].meta().spec.as_ref().and_then(|s| s.held.as_ref()) {
                        u.defer_shared_cache_record(record.clone());
                        self.origins[5] += 1;
                    }
                    if crate::owner::request_waiting() || crate::jit::wall_ns() - t >= 500_000 { break; }
                }
            } else { self.held.clear(); }
            return calls;
        }
        let mut refs = crate::jit::RefList::default();
        let mut dispatch = Vec::new();
        let mut helpers = FxHashSet::default();
        if std::mem::take(&mut self.dispatch.refresh) {
            self.dispatch.indexed = true;
            self.dispatch.tables = u.syms.vtable_objs();
        }
        let code = u.code.read().unwrap_or_else(|e| e.into_inner());
        let mut started = false;
        while self.more(end, *remaining) {
            if started && (yield_turn(t) || !calls.is_empty() && crate::owner::request_waiting() || calls.len() + self.held.len() >= BATCH) { break; }
            started = true;
            if let Some((from, addr, word)) = self.dispatch.todo.pop_front() {
                if let Some(id) = crate::syms::vtable_word_thunk(u, addr, word) {
                    self.edge(u, from, id, Edge::Virtual, true, &mut calls);
                }
                continue;
            }
            if let Some((addr, name)) = self.dispatch.tables.pop() {
                self.dispatch.table(u, addr, &name);
                continue;
            }
            let root = !self.following && self.observed < end;
            let from = if root {
                let id = u.start_order[self.observed];
                self.observed += 1;
                id
            } else if *remaining != 0 {
                *remaining -= 1;
                self.pending.pop_front().unwrap()
            } else {
                let count = self.later.len().min(BATCH - calls.len());
                // Demand may already have reached these in a later
                // startup frame. Avoid setting a new speculation hint.
                calls.extend(self.later.drain(..count).filter(|&id| {
                    let f = &u.fns[id as usize];
                    !self.seen[&id].kept && !f.is_compiled() && f.meta().spec.is_none()
                        && (f.meta().spec_depth == u8::MAX || !f.is_baseline_hint(Ordering::Relaxed))
                }));
                break;
            };
            if root && !u.fns[from as usize].is_first_by_call(Ordering::Acquire) { continue; }
            let request = from;
            let from = u.resolve_alias(request);
            let f = &u.fns[from as usize];
            if root {
                if self.root_code.len() < self.observed { self.root_code.resize(self.observed, 0); }
                if f.code != 0 && std::mem::replace(&mut self.root_code[self.observed - 1], f.code) == f.code { continue; }
            } else {
                if !f.is_compiled() && f.meta().spec.is_none() && f.meta().build_err.is_none() {
                    self.pending.push_back(request);
                    continue;
                }
                let seed = self.seen.get_mut(&request).unwrap();
                seed.pending = false;
                self.completed += 1;
                if !std::mem::replace(&mut seed.answered, true) {
                    if f.meta().spec.as_ref().is_some_and(|s| s.held.is_some()) { self.held.push_back(from); }
                }
                if matches!(f.key(), FnKey::Glue(..)) && !seed.drop_path { continue; }
            }
            let (slots, taken, data, notes) = if f.is_compiled() {
                let Some(r) = code.refs_at(f.code) else { continue };
                (r.slots(), r.taken(), r.data(), r.notes())
            } else if let Some(spec) = &f.meta().spec {
                refs.clear();
                for reloc in &spec.relocs { refs.reloc(reloc.target, &u.syms); }
                refs.taken.sort_unstable();
                (refs.slots.as_slice(), refs.taken.as_slice(), refs.data.as_slice(), refs.notes.as_slice())
            } else { continue };
            if root || self.seen.get(&request).is_some_and(|s| s.direct && !s.kept && !s.dispatch && !s.drop_path) {
                for &note in notes { self.dispatch.note(u, from, note); }
            }
            // External calls and small inline helpers can accompany a
            // unique local continuation (for example a numeric fallback).
            // They do not turn it into a choice of unrelated local branches.
            let pointer = |id| taken.binary_search(&id).is_ok() && !f.meta().calls.contains(&id);
            let mut local = slots.iter().copied().filter(|&id| {
                let target = &u.fns[id as usize];
                if target.file != f.file || target.is_compiled() || pointer(id) { return false; }
                let FnKey::Inst(d, args) = target.key() else { return false };
                !args.is_empty() || u.prog.def(*d).kind != DefKind::Fn
                    || crate::jit::inline_attrs(&u.prog, *d) & relax_codegen::opt::ATTR_HINT == 0
            });
            // With a unique continuation, include the small local helpers
            // too. Baseline code may still call every inline companion.
            let forward = !root && local.next().is_none_or(|first| local.all(|id| id == first));
            // An adapter with just one unresolved call can forward across
            // a module boundary. Never extend this to a choice of callees.
            let sole = if forward {
                sole_target(slots.iter().copied().filter(|&id| {
                    let g = &u.fns[id as usize];
                    !g.is_compiled() && matches!(g.key(), FnKey::Inst(..)) && !pointer(id)
                }))
            } else { None };
            // Inlining can move the closure's calls into its parent. Keep
            // the same reach there, restricted to emitted direct edges.
            helpers.clear();
            if !root && self.seen[&request].direct && !self.seen[&request].drop_path {
                for &id in f.meta().calls.iter() {
                    let callee = &u.fns[u.resolve_alias(id) as usize];
                    if local_closure(u, from, callee.key()) {
                        helpers.extend(callee.meta().calls.iter().copied());
                    }
                }
            }
            for &id in slots {
                // A function can be both taken as a pointer and called.
                // The relocation summary deduplicates its slot.
                let kind = if pointer(id) { Edge::Pointer }
                    else if sole == Some(id) { Edge::Sole }
                    else if forward && u.fns[id as usize].file == f.file { Edge::Forward }
                    else if helpers.contains(&id) { Edge::InlinedClosure }
                    else { Edge::Call };
                self.edge(u, from, id, kind, root, &mut calls);
            }
            if !data.is_empty() {
                dispatch.clear();
                crate::syms::obj_thunks_seen(u, data.to_vec(), &mut dispatch, true, &mut self.objects);
                for &id in &dispatch { self.edge(u, from, id, Edge::Table, root, &mut calls); }
            }
        }
        calls
    }
}

/// One owner's builds under one measured source, provider and codegen contract.
pub struct PoolRecorder {
    seal: AppSeal,
    facts: TargetFacts,
    graph: Option<pool_dag::Graph>,
    texts: pool_dag::Texts,
    policy: Id,
    target: Option<MakepadOsTarget>,
    /// what the target defines beside its runtime entries, and the functions a launch may lack
    exports: BTreeSet<String>,
    optional: BTreeSet<String>,
    crates: Vec<CrateLogicalId>,
    anchors: crate::dirs::Anchors,
    /// Orders of thread-locals already placed from this unit's launch image.
    tls: FxHashMap<Id, u64>,
    captured: Mutex<Captures>,
    // Only the embedded writers use this. A burst can project the exact
    // elected page onto its changed families without decoding it again.
    published: Mutex<Option<Arc<pool_publish::RecordedImage>>>,
}

pub type TargetRecorder = PoolRecorder;

/// A budget stop can be retried. A missing or invalid binding cannot.
#[derive(Debug)]
pub enum PrewarmSlotError {
    Paused(&'static str),
    Failed(String),
}

impl From<String> for PrewarmSlotError {
    fn from(why: String) -> Self { Self::Failed(why) }
}

struct Dictionary<'a> {
    front: bool,
    u: &'a Unit,
    recorder: &'a PoolRecorder,
    names: RefCell<&'a mut Names>,
}

impl CaptureDict for Dictionary<'_> {
    fn slot_sym(&self, slot: u32) -> Option<(Id, LoweringMode)> {
        let mut names = self.names.borrow_mut();
        let Some(r) = (TypeEncoder { front: self.front, names: &mut names, recorder: self.recorder }).slot(self.u, slot) else {
            if !self.front && self.u.session.options.verbose && self.u.cache_target_only && (slot as usize) < self.u.fns.len() {
                let f = &self.u.fns[slot as usize];
                eprintln!("relax precompile: missing identity for slot {slot} {} {:?}", f.name(), f.key());
            }
            return None;
        };
        Some((names.arena.sym(r), names.arena.mode(r)))
    }

    fn label(&self, u: &Unit, slot: u32) -> Option<Arc<str>> {
        if matches!(u.fns[slot as usize].key(), FnKey::Closure(..)) { self.slot_sym(slot)?; }
        self.names.borrow().label(u, slot)
    }

    fn own_inputs(&self, cache: &mut Cache, slot: u32) -> Option<pool_cert::OwnInputProof> {
        use pool_cert::OwnPart;
        if self.recorder.graph.is_some() {
            let sym = self.slot_sym(slot)?.0;
            return self.names.borrow().scope(&sym)?.own(sym, self.abi());
        }
        let env = self.recorder.facts.environment;
        let inputs = pool_cert::key_of(b"relax-target-inputs-v2", &[&env.0, &self.recorder.policy.0]);
        let mut parts = vec![(OwnPart::CompileInputs, inputs), (OwnPart::Resolution, env), (OwnPart::Layout, self.abi())];
        let f = &self.u.fns[slot as usize];
        if let FnKey::Inst(def, _) = *f.key() {
            let item = self.u.prog.def(def);
            if let Some(inputs) = cache.digest_of(self.u, item.file as usize).and_then(|d|
                items::own_input_parts(&self.u.prog.files[item.file as usize], &d, item.item)) {
                parts.extend(inputs.into_iter().map(|(kind, digest)| (kind, pool_cert::widen(digest))));
                return pool_cert::OwnInputProof::new(parts).ok();
            }
        }
        let sym = self.slot_sym(slot)?.0;
        parts.push((OwnPart::Body, pool_cert::key_of(b"relax-target-body-v1", &[&sym.0, &self.recorder.seal.source_seal.0])));
        pool_cert::OwnInputProof::new(parts).ok()
    }

    /// An embedded resident has no crate graph. Its image already names the
    /// families of its slots; only a slot it lacks is keyed by the app here.
    fn known_family(&self, slot: u32) -> Option<Id> {
        if let Some(&key) = self.names.borrow().families.get(&slot) { return Some(key); }
        if self.recorder.target.is_none() || self.recorder.graph.is_some() || self.u.fns[slot as usize].alias_of().is_some() { return None; }
        let row = self.u.hydrate.pool_bridge()?.slot_row(slot)?;
        if row.family.is_zero() || row.sym != self.slot_sym(slot)?.0 { return None; }
        self.note_family(slot, row.family);
        Some(row.family)
    }

    fn note_family(&self, slot: u32, key: Id) {
        self.names.borrow_mut().note_family(self.u, slot, key);
    }

    fn note_fn_sym(&self, fn_sym: Id, tier: u8, ordinal: u64, sym: u32) {
        // Front capture admits immutable pointer graphs, but no writable storage.
        if self.front { return; }
        // Equal initial bytes cannot establish aliasing. A block already
        // placed for this function keeps its site in every later tier.
        let lowering = matches!(self.u.syms.kind_ref(sym), Some(SymKind::Rw(_))).then_some(tier);
        self.names.borrow_mut().origin = Some(StorageOrigin { root: fn_sym, parent: fn_sym, ordinal, lowering });
        self.note_place(sym);
    }

    fn abi(&self) -> Id { self.recorder.facts.abi }

    /// A thread-local's own static is what a thread's first use copies: an object beside the template.
    fn describe(&self, u: &Unit, s: Sym) -> Result<(Desc, i64), WireError> {
        match u.syms.kind_ref(s.id) {
            // The placement tables are the owner's. What it named holds for every later body.
            Some(SymKind::Static(d)) if self.front => self.names.borrow().statics.get(&(*d, false))
                .map(|&id| (Desc::Static(id), s.off)).ok_or(invalid("static needs owner")),
            Some(SymKind::StaticAddr(_) | SymKind::ThreadLocal(_)) if self.front => Err(invalid("placement needs owner")),
            Some(SymKind::Foreign(_) | SymKind::Missing(_)) if u.cache_target_only => Ok((self.descriptor(s.id)?, s.off)),
            Some(SymKind::Static(d)) if u.tls_places.contains_key(d) => Ok((Desc::Static(self.static_image(*d, false)?), s.off)),
            _ => Desc::capture(u, s, self),
        }
    }
    fn graph_env(&self) -> Option<Id> { Some(self.recorder.facts.environment) }

    fn body_env(&self, owner: Id, reads: &pool_cert::CertBuilder, features: u64) -> Option<Id> {
        let Some(graph) = self.recorder.body_graph(self.u) else { return self.graph_env() };
        let names = self.names.borrow();
        graph.body(owner, reads.reads(), features, |id| names.scope(&id))
    }

    fn note_input(&self, owner: Id, read: &pool_cert::CertRead) {
        use pool_cert::Subject;
        if let Subject::Code(sym) | Subject::InlineOnly(sym) = read.subject {
            if read.proof_input().is_none() && sym != owner {
                self.names.borrow_mut().pending_bindings.insert(sym);
            }
        }
    }

    fn storage_symbol(&self, desc: &Desc) -> bool { desc.storage().is_some() }

    fn storage_reads(&self, owner: Id, slot: u32, symbols: &[(Id, Desc)], reads: &mut pool_cert::CertBuilder)
        -> Result<(), pool_capture::CaptureError> {
        use pool_cert::{Fact, ReadKind, Subject};
        use pool_capture::CaptureError;
        self.take_images().map_err(CaptureError::Initializer)?;
        let mut names = self.names.borrow_mut();
        let Names { images, symbols: descriptors, pending_bindings, vtables, baked, queued, .. } = &mut **names;
        let desktop = self.u.cache_target_only && self.recorder.target.is_none();
        let mut todo: Vec<_> = symbols.iter().map(|(key, desc)| (*key, std::borrow::Cow::Borrowed(desc), true)).collect();
        let mut seen = FxHashSet::default();
        while let Some((key, desc, direct)) = todo.pop() {
            let desc = desc.as_ref();
            let Some(id) = desc.storage() else {
                if let Desc::Thunk(slot) = desc {
                    reads.read(ReadKind::AddressTaken, Subject::Code(*slot), Id::ZERO, Fact::Bool(true));
                }
                if desktop {
                    if let Some(slot) = code_slot(desc) { pending_bindings.insert(*slot); }
                }
                continue;
            };
            if let Some(old) = baked.get(&id) {
                let row = old.row;
                let layout = pool_cert::key_of(b"relax-layout-v1", &[&id.0, &row.size.to_le_bytes(), &row.align.to_le_bytes()]);
                let first = seen.insert(id);
                // (a fresh constant can hold a table of the launch image, as below)
                if old.vtable && (direct || first && queued.get(&id).is_some_and(|&s| {
                    let makers = self.u.vtable_makers.lock().unwrap_or_else(|e| e.into_inner());
                    makes_vtable(&makers, self.u.syms.addr(Sym::new(s)), slot)
                })) {
                    reads.read(ReadKind::VtableMaker, Subject::Code(owner), id, Fact::Digest(layout));
                }
                if first {
                    reads.read(ReadKind::Layout, Subject::Key(id), Id::ZERO, Fact::Digest(layout));
                    reads.read(ReadKind::ConstReader, Subject::Key(id), key, Fact::Digest(row.init_digest));
                }
                continue;
            }
            let image = images.get(&id).map_err(CaptureError::Wire)?.ok_or(CaptureError::NoIdentity("object image"))?;
            if image.meta.const_copy(desc) {
                reads.read(ReadKind::ConstReader, Subject::Key(id), key, Fact::Digest(pool_pack::digest(&image.bytes)));
            }
            if direct && image.meta.vtable.is_some() {
                reads.read(ReadKind::VtableMaker, Subject::Code(owner), id, Fact::Digest(image.meta.layout));
            }
            if !seen.insert(id) { continue; }
            // A constant can hold the trait object, and no instruction names its table. The proof
            // says so too: it goes with the body to a checkpoint and to another build's image.
            if !direct && image.meta.vtable.is_some() && vtables.get(&id).is_some_and(|v| v.made_by(self.u, slot)) {
                reads.read(ReadKind::VtableMaker, Subject::Code(owner), id, Fact::Digest(image.meta.layout));
            }
            if desktop {
                if let Some(table) = &image.meta.vtable { pending_bindings.extend(table.makers.iter().copied()); }
                if let Some(table) = vtables.get_mut(&id) { table.reached = true; }
            }
            reads.read(ReadKind::Layout, Subject::Key(id), Id::ZERO, Fact::Digest(image.meta.layout));
            let record = record::DataRecord::decode(&image.bytes).map_err(CaptureError::Wire)?;
            for key in record.syms.iter().filter(|&key| key != record::SELF_SYM) {
                todo.push((key, descriptors.get(&key).map_err(CaptureError::Wire)?.ok_or(CaptureError::NoIdentity("initializer symbol"))?, false));
            }
        }
        Ok(())
    }
}

impl Dictionary<'_> {
    /// Where a function's or initializer's writable allocations are named.
    fn scope(&self, owner: Id) -> Id {
        match self.recorder.storage_graph() {
            // A nested initializer already carries its root's storage identity.
            Some(graph) => self.names.borrow().scope(&owner).map_or(graph.global, |s| s.env),
            None => self.recorder.facts.environment,
        }
    }

    fn tls_order(&self, d: DefId) -> Result<u64, WireError> {
        let def = self.definition(d)?;
        Ok(self.recorder.tls.get(&def).copied().unwrap_or_else(|| pool_data::Tls::definition_order(def)))
    }

    fn definition(&self, d: DefId) -> Result<Id, WireError> {
        let mut names = self.names.borrow_mut();
        TypeEncoder { front: self.front, names: &mut names, recorder: self.recorder }.path(self.u, d)
            .map(|(id, _)| id).ok_or(invalid("pool definition"))
    }

    fn file(&self, file: u32) -> Option<Id> {
        *self.names.borrow_mut().files.entry(file).or_insert_with(||
            pool_file_id(&self.recorder.anchors, self.u.prog.file_paths.get(file as usize)?))
    }

    // The recorder outlives failed builds. Memoize an identity only after its
    // storage has passed this check, so a retry cannot bypass a conflict.
    fn queue(&self, id: Id, root: Id, sym: u32, tls: bool) -> Result<(), WireError> {
        let mut names = self.names.borrow_mut();
        if let Some(&old) = names.queued.get(&id) {
            if old != sym { return Err(invalid("conflicting storage")); }
        } else {
            let images = self.u.hydrate.pool_bridge().and_then(|b| b.boot.storage.images.as_ref());
            let prior = images.map(|g| g.baked(id)).transpose()?.flatten();
            if let Some(row) = prior {
                let start = self.u.syms.addr(Sym::new(sym));
                if !tls && names.placed.get(&start).is_none_or(|(placed, _)| *placed != id) {
                    return Err(invalid("changed baked address"));
                }
                let vtable = matches!(self.u.syms.kind_ref(sym), Some(SymKind::Data(i)) if self.u.syms.is_vtable_obj(*i));
                names.baked.insert(id, pool_data::BakedRef { row, vtable });
            } else {
                names.pending.push(PendingImage { id, root, sym, tls });
            }
            names.queued.insert(id, sym);
        }
        Ok(())
    }

    fn static_image(&self, d: DefId, tls: bool) -> Result<Id, WireError> {
        if let Some(&id) = self.names.borrow().statics.get(&(d, tls)) { return Ok(id); }
        let start = *self.u.statics.get(&d).ok_or(invalid("unplaced static"))?;
        let s = self.u.static_sym_at(start).ok_or(invalid("static storage"))?;
        let def = self.definition(d)?;
        let scope = match self.recorder.storage_graph() {
            Some(graph) => {
                let logical = self.recorder.logical(self.u, self.u.prog.def(d).krate).ok_or(invalid("static crate"))?;
                graph.storage(logical.0, self.recorder.texts.of(&self.u.prog, d)).ok_or(invalid("static inputs"))?.env
            }
            None => self.recorder.facts.environment,
        };
        // The template and its static backing copy pointers to the same promoted objects.
        let root = pool_cert::key_of(b"relax-target-static-v2", &[&def.0, &scope.0]);
        let id = if tls { pool_cert::key_of(b"relax-target-tls-v2", &[&def.0, &scope.0]) } else { root };
        self.queue(id, root, s.id, tls)?;
        self.names.borrow_mut().statics.insert((d, tls), id);
        if !tls {
            let mut names = self.names.borrow_mut();
            let bytes = names.defs.get(&def).ok_or(invalid("static definition"))?.clone();
            names.defs.insert(id, bytes);
        }
        Ok(id)
    }

    fn image(&self, id: Id, sym: u32, tls: bool, mut cycle: Option<&mut RodataCycle>) -> Result<Image, WireError> {
        use pool_data::{Owner, Provenance};
        use record::DataKind as Kind;
        use pool_cert::key_of;
        let u = self.u;
        let mut name = None;
        let mut vtable = None;
        let mut immutable = None;
        let start = u.syms.addr(Sym::new(sym));
        let bridge = u.hydrate.pool_bridge();
        let private = bridge.and_then(|b| b.boot.storage.images.as_ref()).map(|g| &g.private);
        if let Some(SymKind::Rw(i)) = u.syms.kind_ref(sym) {
            if let Some((table, placed)) = private.and_then(|table| {
                let i = table.objects.binary_search_by_key(&id, |o| o.meta.data_id).ok()?;
                Some((table, &table.objects[i]))
            }) {
                if tls || placed.sym != sym { return Err(invalid("private storage")); }
                let edges = table.pointers.get(placed.pointers.clone()).ok_or(invalid("private initializer edges"))?;
                let mut pointers = Vec::with_capacity(edges.len());
                let mut ordinal = 0;
                for &(s, p) in edges {
                    if p.symbol != record::SELF_SYM {
                        // Attachment can replace a referenced static's placeholder.
                        let s = bridge.and_then(|b| b.bound_symbol(s)).unwrap_or(s);
                        self.names.borrow_mut().origin.as_mut().ok_or(invalid("initializer origin"))?.ordinal = ordinal;
                        self.note_place(s);
                        ordinal += 1;
                        self.symbol(s, Some(p.symbol))?;
                    }
                    pointers.push(p);
                }
                let initial = crate::sandbox::initial_bytes(u, sym).map_err(|_| invalid("missing initializer"))?;
                let pristine = if placed.kind.zero_filled() {
                    if initial.iter().any(|&b| b != 0) { return Err(invalid("nonzero BSS")); }
                    &[][..]
                } else { &initial };
                let bytes = pool_data::encode_initializer(&placed.meta, placed.kind, placed.align,
                    initial.len() as u64, pristine, Some(&pointers))?;
                return Ok(Image { bytes, meta: placed.meta.clone() });
            }
            // Promoted temporaries without a declared image start zeroed.
            if !tls && !u.syms.initial_data.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&sym) {
                let &(len, align) = u.syms.rw_blocks.lock().unwrap_or_else(|e| e.into_inner())
                    .get(*i as usize).ok_or(invalid("allocation"))?;
                let align = u32::try_from(align).map_err(|_| invalid("alignment"))?;
                let meta = pool_data::DataMeta { data_id: id, owner: Owner::Allocation, name: None, vtable: None,
                    provenance: Provenance::Bytes, initialized: vec![0..len],
                    layout: key_of(b"relax-layout-v1", &[&id.0, &len.to_le_bytes(), &align.to_le_bytes()]) };
                let bytes = pool_data::encode_initializer(&meta, Kind::Bss, align, len, &[], Some(&[]))?;
                return Ok(Image { bytes, meta });
            }
        }
        let (len, desc) = crate::syms::image_kind(u, start).ok_or(invalid("unknown storage"))?;
        let provenance = match desc {
            DataKind::Bytes => Provenance::Bytes,
            DataKind::Typed(_) => Provenance::Typed,
            DataKind::Words(_) => Provenance::Words,
            DataKind::Relocs(_) => self.names.borrow().placed.get(&start)
                .filter(|(source, _)| *source == id).map_or(Provenance::Relocs, |&(_, kind)| kind),
        };
        let (owner, kind, align) = match u.syms.kind_ref(sym) {
            Some(SymKind::Static(d)) => {
                let t = u.tcx.const_ty(&u.prog, *d).ok_or(invalid("static type"))?;
                let l = u.layout_of(t);
                if l.size as u64 != len { return Err(invalid("static extent")); }
                if tls {
                    let zero = u.tls_places.get(d).is_some_and(|place| place.init.is_none());
                    (Owner::ThreadLocal, if zero { Kind::TlsBss } else { Kind::Tls }, l.align as u64)
                }
                else { (Owner::Static, Kind::Data, l.align as u64) }
            }
            Some(SymKind::Rw(i)) if !tls => {
                let &(size, align) = u.syms.rw_blocks.lock().unwrap_or_else(|e| e.into_inner())
                    .get(*i as usize).ok_or(invalid("allocation"))?;
                if size != len { return Err(invalid("allocation extent")); }
                (Owner::Allocation, Kind::Data, align)
            }
            Some(SymKind::Data(i)) if !tls => {
                let (_, _, align, mutable) = u.syms.obj_info(*i).ok_or(invalid("object"))?;
                name = u.syms.obj_name(*i);
                if !mutable { immutable = Some(*i); }
                if u.syms.is_vtable_obj(*i) {
                    let (ty, dy) = name.as_deref().and_then(crate::syms::vtable_name_parts).ok_or(invalid("vtable"))?;
                    let made = pool_capture::sym_desc_id(&Desc::Made(id))?;
                    let slots = u.vtable_makers.lock().unwrap_or_else(|e| e.into_inner()).get(&start).cloned().unwrap_or_default();
                    let makers = slots.into_iter().map(|slot| self.stable(Identity::Slot(slot))).collect::<Result<_, _>>()?;
                    vtable = Some(pool_data::Vtable {
                        concrete: key_of(b"relax-concrete-v1", &[ty.as_bytes()]),
                        dyn_type: key_of(b"relax-dyn-v1", &[dy.as_bytes()]), made, makers,
                    });
                    let owner = if u.syms.is_made(Sym::new(sym)) { Owner::MadeVtable } else { Owner::Named };
                    (owner, Kind::Vtable, align)
                } else if mutable { (Owner::Allocation, Kind::Data, align) }
                else if name.is_some() { (Owner::Named, Kind::Rodata, align) }
                else { (Owner::Content, Kind::Rodata, align) }
            }
            _ => return Err(invalid("storage identity")),
        };
        let align = u32::try_from(align).map_err(|_| invalid("alignment"))?;
        let meta = pool_data::DataMeta { data_id: id, owner, name, vtable, provenance,
            layout: key_of(b"relax-layout-v1", &[&id.0, &len.to_le_bytes(), &align.to_le_bytes()]),
            initialized: if len == 0 { vec![] } else { vec![0..len] } };
        let bytes = if let Some(i) = immutable {
            let mut words = if matches!(desc, DataKind::Bytes) { Vec::new() }
                else { crate::syms::obj_pointer_words(u, i).ok_or(invalid("opaque initializer"))? };
            let raw = immutable_bytes(u, start, len)?;
            words.sort_unstable_by_key(|&(off, _)| off);
            let mut pointers = Vec::with_capacity(words.len());
            for (off, s) in words {
                use relax_pool_wire::{RelocField, RelocRole};
                // A zero-valued slot can still need a fixup. Only an explicit null is a constant.
                if matches!(u.syms.kind_ref(s.id), Some(SymKind::Rt("null"))) && s.off == 0 {
                    if raw.get(off as usize..).is_none_or(|b| !b.starts_with(&[0; 8])) { return Err(invalid("null initializer")); }
                    continue;
                }
                if let Some(v) = self.names.borrow_mut().visiting.last_mut() {
                    v.off = off;
                    // A cycle walk visits several tables at the same DFS depth.
                    v.member = cycle.as_deref().and_then(|walk| walk.labels.get(&sym).copied());
                }
                self.note_place(s.id);
                let alias = matches!(u.syms.kind_ref(s.id), Some(SymKind::Data(_))) && u.syms.addr(Sym::new(s.id)) == start;
                let symbol = if sym == s.id || alias { record::SELF_SYM }
                    else if let Some(walk) = cycle.as_deref_mut() { self.cycle_edge(walk, s.id)? }
                    else { self.symbol(s.id, None)? };
                let role = if matches!(u.syms.kind_ref(s.id), Some(SymKind::Thunk(_))) { RelocRole::Thunk } else { RelocRole::Sym };
                pointers.push(pool_data::Pointer { off, field: RelocField::Pool64, role, symbol, addend: s.off });
            }
            pool_data::encode_initializer(&meta, kind, align, len, raw, Some(&pointers))?
        } else {
            let mut ordinal = 0;
            pool_data::capture_initializer_at(u, sym, &meta, kind, align, |off, s| {
                self.names.borrow_mut().origin.as_mut().ok_or(invalid("initializer origin"))?.ordinal = ordinal;
                self.note_place(s);
                ordinal += 1;
                let expected = private.and_then(|table| {
                    let i = table.targets.binary_search_by_key(&(id, off), |t| t.0).ok()?;
                    Some(table.targets[i].1)
                });
                self.symbol(s, expected)
            })?
        };
        Ok(Image { bytes, meta })
    }

    fn cycle_edge(&self, walk: &mut RodataCycle, sym: u32) -> Result<Id, WireError> {
        let syms = &self.u.syms;
        let (target, desc): (_, fn(Id) -> Desc) = match syms.kind_ref(sym) {
            Some(SymKind::Data(_)) => (sym, Desc::Data),
            Some(SymKind::Made(s)) => (*s, Desc::Made),
            Some(SymKind::Rw(_)) => {
                let copy = syms.const_copies.lock().unwrap_or_else(|e| e.into_inner()).get(&sym).copied();
                let Some(s) = copy.and_then(|start| syms.data_at(start)) else { return self.symbol(sym, None) };
                (s.id, Desc::Rw)
            }
            _ => return self.symbol(sym, None),
        };
        let Some(SymKind::Data(i)) = syms.kind_ref(target) else { return Err(invalid("cycle target")) };
        let Some((start, _, _, false)) = syms.obj_info(*i) else { return self.symbol(sym, None) };
        let canonical = syms.data_at(start).ok_or(invalid("unregistered object"))?;
        pool_capture::sym_desc_id(&desc(walk.label(canonical.id)))
    }

    // Statics already break cycles by definition. For all-immutable cycles hash
    // each member's rooted graph so neither the caller nor the DFS root enters its ID.
    fn cycle_id(&self, sym: u32) -> Result<Id, WireError> {
        let mut walk = RodataCycle::default();
        walk.label(sym);
        let mut hashes = Vec::new();
        let mut cursor = 0;
        while let Some(&next) = walk.queue.get(cursor) {
            if let Some(v) = self.names.borrow_mut().visiting.iter_mut().find(|v| v.sym == next) { v.cyclic = true; }
            let image = self.rodata(next, Some(&mut walk))?;
            hashes.extend_from_slice(&pool_pack::digest(&image.bytes).0);
            cursor += 1;
        }
        Ok(pool_cert::key_of(b"relax-rodata-cycle-v1", &[&hashes]))
    }

    fn rodata(&self, sym: u32, cycle: Option<&mut RodataCycle>) -> Result<Image, WireError> {
        let Some(SymKind::Data(i)) = self.u.syms.kind_ref(sym) else { return Err(invalid("read-only object")) };
        let Some((_, len, align, false)) = self.u.syms.obj_info(*i) else { return Err(invalid("read-only object")) };
        let name = self.u.syms.obj_name(*i);
        // Keep the unpadded extent and named identity in the canonical record.
        let seed = pool_cert::key_of(b"relax-rodata-layout-v1", &[&len.to_le_bytes(), &align.to_le_bytes(),
            name.as_deref().unwrap_or_default().as_bytes()]);
        self.image(seed, sym, false, cycle)
    }

    fn object(&self, i: u32) -> Result<Id, WireError> {
        let syms = &self.u.syms;
        let (start, _, _, mutable) = syms.obj_info(i).ok_or(invalid("object"))?;
        let sym = syms.data_at(start).ok_or(invalid("unregistered object"))?.id;
        if mutable {
            if self.front {
                self.names.borrow_mut().owner_only.insert(i);
                return Err(invalid("mutable object on front"));
            }
            return self.allocation(Writable::Object(sym));
        }
        if let Some(&id) = self.names.borrow().objects.get(&sym) { return Ok(id); }
        let placed = self.names.borrow().placed.get(&start).map(|p| p.0);
        if let Some(id) = placed {
            if let Some(g) = self.u.hydrate.pool_bridge().and_then(|b| b.boot.storage.images.as_ref()) {
                if g.baked(id)?.is_some() {
                    self.queue(id, id, sym, false)?;
                    self.names.borrow_mut().objects.insert(sym, id);
                    return Ok(id);
                }
            }
        }
        if self.names.borrow().visiting.iter().any(|v| v.sym == sym) { return self.cycle_id(sym); }
        self.names.borrow_mut().visiting.push(Visit { sym, ..Visit::default() });
        let content = crate::stack::ensure_sufficient_stack(|| self.rodata(sym, None));
        let visit = self.names.borrow_mut().visiting.pop().ok_or(invalid("object path"))?;
        // A front names immutable graphs only. What reaches writable storage or an
        // identity the owner has yet to register fails before it is memoized.
        if self.front && content.is_err() { self.names.borrow_mut().owner_only.insert(i); }
        let Image { bytes, mut meta } = content?;
        // encode_initializer zeroes every pointer field and sorts both tables.
        // Its output binds the kind, alignment, addends and resolved descriptors.
        let id = if visit.cyclic { self.cycle_id(sym)? }
            else { pool_cert::key_of(b"relax-target-rodata-v1", &[&bytes]) };
        let mut record = record::DataRecord::decode_hot(&bytes)?;
        record.data_id = id;
        let mut encoded = Vec::with_capacity(bytes.len());
        record.encode(&mut encoded)?;
        meta.data_id = id;
        // A linked object's provenance is its explicit relocation table. Use
        // the same metadata when first lowering it as Typed or Words.
        meta.provenance = if record.relocs.is_empty() { pool_data::Provenance::Bytes } else { pool_data::Provenance::Relocs };
        let len = meta.initialized.last().map_or(0, |range| range.end);
        meta.layout = pool_cert::key_of(b"relax-layout-v1", &[&id.0, &len.to_le_bytes(), &record.align.to_le_bytes()]);
        if let Some(vtable) = &mut meta.vtable {
            vtable.made = pool_capture::sym_desc_id(&Desc::Made(id))?;
            let mut names = self.names.borrow_mut();
            names.symbols.pending.insert(vtable.made, Desc::Made(id));
            let tables = &mut names.vtables.entry(id).or_default().tables;
            if tables.iter().all(|t| t.0 != start) { tables.push((start, vtable.makers.len())); }
        }
        // Only canonical immutable records may coalesce across local symbols.
        let mut names = self.names.borrow_mut();
        if names.queued.contains_key(&id) && names.images.bytes(&id).is_none() { return Err(invalid("conflicting storage")); }
        names.store_image(id, Image { bytes: encoded, meta })?;
        names.queued.entry(id).or_insert(sym);
        // A table containing a promoted mutable site must be resolved again for another body.
        if !visit.scoped { names.objects.insert(sym, id); }
        Ok(id)
    }

    fn descriptor(&self, sym: u32) -> Result<Desc, WireError> {
        let u = self.u;
        if let Some(SymKind::Foreign(name) | SymKind::Missing(name)) = u.syms.kind_ref(sym) {
            let d = u.syms.foreign_def(sym).ok_or(invalid("import declaration"))?;
            let (kind, _) = u.pool_import(d, name).ok_or(invalid("import name"))?;
            let (abi, policy) = self.import(d)?;
            let kind = if kind == DefKind::ForeignFn { pool_data::ImportKind::Function } else { pool_data::ImportKind::Static };
            let import = pool_data::Import { name: name.clone(), kind, def: self.definition(d)?, abi, policy };
            return Ok(if policy == ImportPolicy::Optional { Desc::Missing(import) } else { Desc::Foreign(import) });
        }
        Ok(self.describe(u, Sym::new(sym))?.0)
    }

    fn note_place(&self, sym: u32) {
        let u = self.u;
        let (key, sym) = match u.syms.kind_ref(sym) {
            Some(SymKind::Rw(i)) => {
                if u.syms.const_copies.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&sym) { return; }
                (Writable::Block(*i), sym)
            }
            Some(SymKind::Data(i)) => {
                let Some((start, _, _, true)) = u.syms.obj_info(*i) else { return };
                let Some(s) = u.syms.data_at(start) else { return };
                (Writable::Object(s.id), s.id)
            }
            _ => return,
        };
        let mut names = self.names.borrow_mut();
        for v in &mut names.visiting { v.scoped = true; }
        // The origin is the last owner capture's, not this body's.
        if self.front { return; }
        let Some(StorageOrigin { root, parent, ordinal, lowering }) = names.origin else { return };
        if names.places.contains_key(&(root, key)) { return; }
        drop(names);
        let mut site = pool_cert::key_of(b"relax-storage-site-v2", &[&self.scope(parent).0, &parent.0, &ordinal.to_le_bytes()]);
        if let Some(tier) = lowering {
            site = pool_cert::key_of(b"relax-writable-lowering-v1", &[&site.0, &[tier]]);
        }
        for v in &self.names.borrow().visiting {
            if let Some(member) = v.member {
                site = pool_cert::key_of(b"relax-storage-cycle-v1", &[&site.0, &member.0]);
            }
            site = pool_cert::key_of(b"relax-storage-edge-v1", &[&site.0, &v.off.to_le_bytes()]);
        }
        self.names.borrow_mut().places.insert((root, key), Place { sym, site });
    }

    fn allocation(&self, key: Writable) -> Result<Id, WireError> {
        use record::DataKind as Kind;
        if self.front { return Err(invalid("allocation needs owner")); }
        let u = self.u;
        let root = self.names.borrow().origin.ok_or(invalid("allocation origin"))?.root;
        let &Place { sym, site } = self.names.borrow().places.get(&(root, key)).ok_or(invalid("unknown allocation site"))?;
        // A later body can reach launch storage from outside its original
        // root. Keep the identity the launch placed at this address.
        let placed = self.names.borrow().placed.get(&u.syms.addr(Sym::new(sym))).map(|&(id, _)| id);
        if let Some(id) = placed {
            self.queue(id, root, sym, false)?;
            return Ok(id);
        }
        let (len, align, kind) = match key {
            Writable::Block(i) => {
                let &(len, align) = u.syms.rw_blocks.lock().unwrap_or_else(|e| e.into_inner())
                    .get(i as usize).ok_or(invalid("allocation"))?;
                let has_image = u.syms.initial_data.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&sym);
                (len, align, if has_image { Kind::Data } else { Kind::Bss })
            }
            Writable::Object(_) => {
                let Some(SymKind::Data(i)) = u.syms.kind_ref(sym) else { return Err(invalid("object")) };
                let Some((_, len, align, true)) = u.syms.obj_info(*i) else { return Err(invalid("mutable object")) };
                (len, align, Kind::Data)
            }
        };
        let id = pool_cert::key_of(b"relax-target-allocation-v2", &[&site.0, &len.to_le_bytes(), &align.to_le_bytes(),
            &(kind as u16).to_le_bytes(), &[matches!(key, Writable::Block(_)) as u8]]);
        self.queue(id, root, sym, false)?;
        Ok(id)
    }

    fn symbol(&self, sym: u32, expected: Option<Id>) -> Result<Id, WireError> {
        let mut desc = self.descriptor(sym)?;
        let mut id = pool_capture::sym_desc_id(&desc)?;
        // A private Data edge and a domain-relative Rw edge share a live
        // symbol. Only the original checked site can select the former.
        if let Some(key) = expected {
            if id != key {
                let Desc::Rw(object) = desc else { return Err(invalid("initializer target")); };
                desc = Desc::Data(object);
                id = pool_capture::sym_desc_id(&desc)?;
                if id != key { return Err(invalid("private initializer target")); }
            }
        }
        self.names.borrow_mut().symbols.pending.insert(id, desc);
        Ok(id)
    }
}

impl SymbolIds for Dictionary<'_> {
    fn stable(&self, key: Identity<'_>) -> Result<Id, WireError> {
        let u = self.u;
        Ok(match key {
            Identity::Abi(name) => pool_rt_abi(self.abi(), name),
            Identity::Slot(s) => self.slot_sym(s).ok_or(invalid("slot identity"))?.0,
            Identity::Provided(n) => pool_provided_abi(self.recorder.seal.host_provided_abi, n),
            Identity::Definition(d) if u.prog.def(d).kind == DefKind::Static && !u.tls_places.contains_key(&d) =>
                self.static_image(d, false)?,
            Identity::Definition(d) => self.definition(d)?,
            Identity::File(f) => self.file(f).ok_or(invalid("unanchored site"))?,
            Identity::Object(i) => self.object(i)?,
            Identity::Allocation(i) => self.allocation(Writable::Block(i))?,
            Identity::InnerSymbol(_) | Identity::SandboxDomain => return Err(invalid("sandbox target")),
        })
    }

    fn import(&self, d: DefId) -> Result<(Id, ImportPolicy), WireError> {
        let name = self.u.link_name(d);
        let function = self.u.prog.def(d).kind == DefKind::ForeignFn;
        let PoolRecorder { exports, optional, .. } = self.recorder;
        let policy = pool_dag::import_policy(exports, optional, &name, function)
            .ok_or(invalid(if function { "missing required function" } else { "missing required data" }))?;
        if policy == ImportPolicy::Optional && self.recorder.graph.as_ref().is_some_and(|g| !g.holds_optional(self.u.prog.def(d).krate, &name)) {
            return Err(invalid("unmeasured optional import"));
        }
        Ok((pool_import_abi(self.abi(), self.definition(d)?, &name, function), policy))
    }

    fn tls(&self, d: DefId) -> Result<(u64, Id, pool_data::KeyShape, Id), WireError> {
        let order = self.tls_order(d)?;
        // Cross-target cache-only walks emit the target's fixed TLS key shape;
        // live host-compiled units emit the host runtime's own TLS key shape.
        let key = match self.recorder.target.filter(|_| self.u.cache_target_only) {
            Some(MakepadOsTarget::X86_64) => pool_data::KeyShape::X64Disp,
            Some(_) => pool_data::KeyShape::Arm64Signed,
            None => crate::jit::pool_link::tls_key_of(self.u).0,
        };
        Ok((order, self.static_image(d, true)?, key, self.stable(Identity::Abi("tls_slow"))?))
    }
}

fn immutable_bytes(u: &Unit, start: u64, len: u64) -> Result<&[u8], WireError> {
    if !matches!(u.syms.object_of(start), Some((at, size, _, false)) if at == start && size == len)
        || start == 0 || len > isize::MAX as u64 { return Err(invalid("read-only extent")); }
    // SAFETY: this is the exact registered immutable allocation in the live
    // Unit's arena. The owner or a pinned front reads it after initialization.
    Ok(unsafe { std::slice::from_raw_parts(start as *const u8, len as usize) })
}

impl Cache {
    /// Install the returned recorder with set_pool_capture for an in-process
    /// producer. A private target walk feeds the same recorder directly.
    pub fn target_recorder(&self, u: &Unit, target: MakepadOsTarget, seal: AppSeal,
        exports: &BTreeSet<String>, optional: &[&str]) -> Result<Arc<TargetRecorder>, String> {
        self.target_capture(u, target, seal, exports, optional, None)
    }

    /// A producer that measured the app's crates in `recipe` keys every body by them.
    pub(crate) fn target_capture(&self, u: &Unit, target: MakepadOsTarget, seal: AppSeal, exports: &BTreeSet<String>,
        optional: &[&str], recipe: Option<&crate::codedb::AppRecipe>) -> Result<Arc<TargetRecorder>, String> {
        let arch = crate::codegen_id::target_arch();
        let abi = crate::codegen_id::pool_abi_for(crate::codegen_id::id(), target.tag(), arch,
            Some(crate::cache_epoch::MAKEPADOS_PAL_VERSION)).0;
        target.check_partition(&seal)?;
        if crate::codegen_id::pool_abi().0 != abi { return Err("pool ABI mismatch".into()); }
        // Only code built for the partition's CPU class has ABI flags within the seal's. A
        // first call to any other body could never be recorded, and its launch never sealed.
        if u.prog.session.options.cpu != target.cpu() {
            return Err(format!("{} pool capture needs code built for its CPU class", target.tag()));
        }
        let mut recorder = self.recorder(u, Some(target), seal, exports, optional)?;
        if let Some(recipe) = recipe { recorder.measure(&u.prog, &u.tcx, recipe)?; }
        Ok(Arc::new(recorder))
    }

    /// Desktop and native resident builds, including deferred tier promotions, use
    /// the same pre-patch capture and dictionary as the installer.
    pub fn native_recorder(&mut self, u: &Unit, seal: AppSeal, exports: &BTreeSet<String>, optional: &[&str])
        -> Result<Arc<PoolRecorder>, String> {
        let hook = self.native_capture(u, seal, exports, optional, None)?;
        self.set_pool_capture(hook.clone())?;
        Ok(hook)
    }

    pub(super) fn native_capture(&self, u: &Unit, seal: AppSeal, exports: &BTreeSet<String>, optional: &[&str],
        graph: Option<pool_dag::Graph>) -> Result<Arc<PoolRecorder>, String> {
        if u.cache_target_only || seal.abi != crate::codegen_id::pool_abi().0
            || seal.feature_flags != u64::from(pool_runtime::host_abi_flags(&u.prog.session.options)) {
            return Err("incompatible native pool partition".into());
        }
        let mut recorder = self.recorder(u, None, seal, exports, optional)?;
        recorder.graph = graph;
        Ok(Arc::new(recorder))
    }

    fn recorder(&self, u: &Unit, target: Option<MakepadOsTarget>, seal: AppSeal,
        exports: &BTreeSet<String>, optional: &[&str]) -> Result<PoolRecorder, String> {
        if !u.immutable_dispatch() { return Err("legacy target dispatch".into()); }
        let bridge = u.hydrate.pool_bridge();
        let placed = bridge.map(|b| b.boot.storage.tls.iter().map(|(&def, t)| (def, t.order)).collect());
        let mut hook = PoolRecorder::new(&u.prog, target, seal, exports, optional, placed.unwrap_or_default())?;
        if let Some(images) = bridge.and_then(|b| b.boot.storage.images.as_ref()) {
            hook.captured.get_mut().unwrap_or_else(|e| e.into_inner()).names.placed = images.images()
                .filter_map(|(domain, id, image)| domain.is_none_or(|d| d == 0).then_some((image.address, (id, image.provenance))))
                .collect();
        }
        Ok(hook)
    }

    pub(crate) fn capture_target_baseline(&mut self, u: &Unit, recorder: &TargetRecorder, body: &TargetBaseline) -> Result<(), String> {
        let (encode, code) = Self::prepare_target(Some(self), u, recorder, body, true, || Some(recorder.captures()))?.ok_or("no dictionary")?;
        let candidate = encode.run(&code)?;
        recorder.captured.lock().unwrap_or_else(|e| e.into_inner()).admit(u.aux, body.slot, &candidate)
    }

    /// None if `lock` gives no dictionary. It is asked last: what needs no name comes before it.
    fn prepare_target<'a, 'r>(cache: Option<&mut Self>, u: &Unit, recorder: &'r PoolRecorder, body: &'a TargetBaseline, o3: bool,
        lock: impl FnOnce() -> Option<MutexGuard<'r, Captures>>) -> Result<Option<(Encode, Cow<'a, [u8]>)>, String> {
        let c = &body.compiled;
        let slot = body.slot;
        if !u.cache_target_only || slot as usize >= u.fns.len() || u.fns[slot as usize].is_compiled()
            || !c.part_calls.is_empty() || c.text_len == 0 {
            return Err("unproved target baseline".into());
        }
        let mut code = Cow::Borrowed(c.code.as_slice());
        if matches!(*u.fns[slot as usize].key(), FnKey::Inst(d, _) if u.prog.def(d).kind == DefKind::ForeignFn) {
            // Match the backend's word alignment before the empty frame
            // trailer. An x86 near jump occupies five bytes.
            let bytes = code.to_mut();
            bytes.resize(bytes.len().next_multiple_of(4), 0xcc);
            bytes.extend(relax_backend::rir::unwind_info_words(&[], &[], &[], 0).into_iter().flat_map(u32::to_le_bytes));
        }
        let kind = if o3 { RecKind::O3Baseline } else { RecKind::First };
        let (tier, _) = record_tier(u, slot, o3, kind, None);
        let build = UnlinkedBuild { slot, stage: pool_capture::BuildStage::of(kind, o3), tier, code: &code,
            pc_map: &c.pc_map, used_features: c.used_features, kept: &[], facts: Some(&body.facts),
            relocs: &c.relocs, nounwind: &body.nounwind, nocapture: Some(&[]), inlined: &body.inlined, deps: &[], built_unverified: false,
            digest: Some(body.digest.clone()) };
        let facts = capture_facts(u, &build, cache.is_none());
        let Some(mut captured) = lock() else { return Ok(None) };
        let encode = recorder.prepare(cache, u, &build, facts, &mut captured)?;
        drop(captured);
        Ok(Some((encode, code)))
    }
}

type Candidate = (Arc<CapturedFn>, relax_pool_wire::TierVerdict);

/// One privately encoded receipt per position in the current wave. Workers
/// never need the dictionary lock to hand completed records to the writer.
#[derive(Default)]
pub(crate) struct UnlinkedOutput(std::sync::OnceLock<(u32, bool, Mutex<Receipt>)>);

// The producer publishes once. Only the ordered stream consumer changes
// this state, after the writer has accepted the body. The join still needs
// the family for alias resolution and the length for accounting.
enum Receipt {
    Ready(Candidate),
    Staged(Id, usize),
}

impl UnlinkedOutput {
    fn take(self) -> Result<(u32, bool, Receipt), String> {
        let (slot, aux, receipt) = self.0.into_inner().ok_or("missing precompile output")?;
        Ok((slot, aux, receipt.into_inner().unwrap_or_else(|e| e.into_inner())))
    }
}

pub(crate) enum WaveBytes {
    Streamed(usize),
    Spilled(usize),
}

pub(crate) enum FrontRecord {
    Ready(Encode),
    Busy,
    Owner,
}

/// Prepared on the owner, encoded and verified by any free worker. The
/// receipt owns its code so no worker needs to pin another worker's arena.
pub(crate) struct UnlinkedEncoding {
    slot: u32,
    aux: bool,
    encode: Encode,
    code: Vec<u8>,
}

impl UnlinkedEncoding {
    pub(crate) fn finish(self, output: &UnlinkedOutput) -> Result<(), String> {
        let candidate = self.encode.run(&self.code)?;
        output.0.set((self.slot, self.aux, Mutex::new(Receipt::Ready(candidate)))).map_err(|_| "duplicate precompile output".to_string())
    }
}

impl PoolRecorder {
    fn captures(&self) -> MutexGuard<'_, Captures> { self.captured.lock().unwrap_or_else(|e| e.into_inner()) }

    pub(crate) fn has_reuse(&self) -> bool {
        self.captured.lock().unwrap_or_else(|e| e.into_inner()).reuse.is_some()
    }

    /// Initializers and guards can retain a binding after the last
    /// instruction-level reference was optimized away.
    pub(crate) fn follow_initializers(&self, u: &Unit, mut add: impl FnMut(u32)) -> Result<(), String> {
        let mut captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
        self.late_makers(u, &mut captured.names)?;
        let names = &mut captured.names;
        for sym in std::mem::take(&mut names.pending_bindings) {
            let slot = names.slot_for(&sym).filter(|&id| (id as usize) < u.fns.len()).ok_or("pool symbol without a slot")?;
            let physical = u.resolve_alias(slot);
            if physical as usize >= u.fns.len() { return Err("pool alias changed after capture".into()); }
            add(physical);
        }
        Ok(())
    }

    /// Binds the makers of the reached vtables that were lowered after the table's capture.
    fn late_makers(&self, u: &Unit, names: &mut Names) -> Result<(), String> {
        let mut late = Vec::new();
        {
            let makers = u.vtable_makers.lock().unwrap_or_else(|e| e.into_inner());
            for (&id, vtable) in names.vtables.iter_mut().filter(|(_, v)| v.reached) {
                for (addr, known) in &mut vtable.tables {
                    let Some(slots) = makers.get(addr).filter(|slots| slots.len() > *known) else { continue };
                    late.extend(slots[*known..].iter().map(|&slot| (slot, id)));
                    *known = slots.len();
                }
            }
        }
        late.sort_unstable();
        late.dedup();
        for (slot, id) in late {
            let dict = Dictionary { front: false, u, recorder: self, names: RefCell::new(&mut *names) };
            let sym = dict.stable(Identity::Slot(slot)).map_err(|e| e.to_string())?;
            drop(dict);
            names.vtables.get_mut(&id).expect("a captured vtable").late.push(sym);
            names.pending_bindings.insert(sym);
        }
        Ok(())
    }

    pub(crate) fn prepare_unlinked(&self, u: &Unit, body: TargetBaseline, o3: bool) -> Result<UnlinkedEncoding, String> {
        // SAFETY: this is the only access to the cache in this owner turn.
        let cache = unsafe { &mut *u.cache.as_ref().ok_or("missing pool cache")?.get() };
        let (encode, code) = Cache::prepare_target(Some(cache), u, self, &body, o3, || Some(self.captures()))?.ok_or("no dictionary")?;
        let code = match code { Cow::Owned(code) => code, Cow::Borrowed(_) => body.compiled.code };
        Ok(UnlinkedEncoding { slot: body.slot, aux: u.aux, encode, code })
    }

    /// A sealed desktop graph supplies the proof inputs without consulting
    /// the mutable Cache. Never wait for the dictionary under a front read.
    pub(crate) fn try_prepare_front(&self, u: &Unit, body: &TargetBaseline) -> FrontRecord {
        if self.target.is_some() || self.graph.is_none() || !u.cache_target_only || body.digest.holds_taken()
            || matches!(*u.fns[body.slot as usize].key(), FnKey::Inst(d, _) if u.prog.def(d).kind == DefKind::ForeignFn)
        { return FrontRecord::Owner; }
        // Only the owner names these, and it can be placing one now.
        if body.compiled.relocs.iter().any(|r| matches!(r.target, Reloc::Sym(s)
            if matches!(u.syms.kind_ref(s.id), Some(SymKind::ThreadLocal(_) | SymKind::StaticAddr(_) | SymKind::Rw(_)))))
        { return FrontRecord::Owner; }
        let mut refused = FrontRecord::Busy;
        let lock = || {
            let captured = spin_captures(&self.captured)?;
            let names = &captured.names;
            if !names.pending.is_empty() || !names.unkeyed.is_empty()
                || body.compiled.relocs.iter().any(|r| match r.target {
                    Reloc::Sym(s) => names.needs_owner(u, s.id),
                    _ => false,
                }) {
                refused = FrontRecord::Owner;
                return None;
            }
            Some(captured)
        };
        match Cache::prepare_target(None, u, self, body, !body.cold, lock) {
            Ok(None) => refused,
            Ok(Some((encode, Cow::Borrowed(_)))) => FrontRecord::Ready(encode),
            _ => FrontRecord::Owner,
        }
    }

    fn admit_unlinked(&self, u: &Unit, outputs: &mut Vec<UnlinkedOutput>) -> Result<(), String> {
        let mut captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
        for output in outputs.drain(..) {
            let (slot, aux, Receipt::Ready(candidate)) = output.take()? else { return Err("unexpected staged output".into()) };
            captured.names.note_family(u, slot, candidate.0.family);
            captured.admit(aux, slot, &candidate)?;
        }
        Ok(())
    }

    /// Offer only the complete, ordered prefix. On backpressure or a gap,
    /// the next worker or the joining thread resumes at the same position.
    /// The join owns alias resolution, publication and checkpoints.
    pub(crate) fn stage_ready(&self, outputs: &[UnlinkedOutput]) -> Result<(), String> {
        let Some(mut captured) = try_captures(&self.captured) else { return Ok(()) };
        if captured.reuse.as_ref().is_some_and(|r| r.checks_identical()) { return Ok(()); }
        let Captures { stream: Some(stream), names, .. } = &mut *captured else { return Ok(()) };
        for output in outputs.iter().skip(stream.staged_prefix) {
            let Some((id, _, receipt)) = output.0.get() else { break };
            let mut receipt = receipt.lock().unwrap_or_else(|e| e.into_inner());
            let Receipt::Ready((body, _)) = &*receipt else { return Err("duplicate staged output".into()) };
            if !stream.push(*id, body.clone(), false)? { break; }
            names.record_symbols(body)?;
            *receipt = Receipt::Staged(body.family, body.bytes.len());
            stream.staged_prefix += 1;
        }
        Ok(())
    }

    /// The completed receipts already own all their symbols. No Unit
    /// access is needed while the owner retires the compiler's inputs.
    pub(crate) fn compact_wave(&self) {
        let mut captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
        if captured.stream.is_none() { return; }
        let Names { types, arena, compacted, paths, symbols, images, .. } = &mut captured.names;
        types.clear();
        // Each store owns its spill file. Join all three before a checkpoint
        // or another wave can see the new mappings.
        let dir = crate::dirs::cache_dir();
        crate::pool::scope(|scope| {
            scope.spawn(|| {
                if let Err(why) = symbols.spill(&dir) {
                    eprintln!("relax precompile: keeping unspilled descriptors in memory: {why}");
                }
            });
            scope.spawn(|| {
                if let Err(why) = images.spill(&dir) {
                    eprintln!("relax precompile: keeping unspilled initializers in memory: {why}");
                }
            });
            if let Err(why) = arena.spill_wave(*compacted, &dir) {
                eprintln!("relax precompile: keeping unspilled symbols in memory: {why}");
                arena.compact_types(*compacted, paths);
            }
            *compacted = arena.len();
        });
    }

    pub(crate) fn pack_wave(&self, u: &Unit, slots: &[u32], outputs: &mut Vec<UnlinkedOutput>, flush: bool) -> Result<WaveBytes, String> {
        if crate::codegen_id::pool_abi().0 != self.facts.abi { return Err("pool ABI mismatch".into()); }
        let mut captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
        let Captures { stream, names, reuse, journal, .. } = &mut *captured;
        let Some(stream) = stream else {
            drop(captured);
            self.admit_unlinked(u, outputs)?;
            return self.spill(slots).map(WaveBytes::Spilled);
        };
        if let Some(checkpoints) = journal {
            // Before this wave's bodies join those the save covered.
            if checkpoints.settle(stream)? {
                if let Err(why) = spill_certificates(&mut stream.placed.bodies) {
                    eprintln!("relax precompile: keeping certificates in memory: {why}");
                }
            }
        }
        let mut bytes = 0;
        let staged = std::mem::take(&mut stream.staged_prefix);
        if staged > outputs.len() { return Err("incomplete staged wave".into()); }
        for (index, output) in outputs.drain(..).enumerate() {
            let (slot, aux, receipt) = output.take()?;
            if !aux { jit_obs().inc_dep_records_materialized(1); }
            let body = match receipt {
                Receipt::Staged(family, len) if index < staged => {
                    if self.graph.is_none() { names.note_family(u, slot, family); }
                    bytes += len;
                    continue;
                }
                Receipt::Ready((body, _)) if index >= staged => body,
                _ => return Err("incomplete staged wave".into()),
            };
            if self.graph.is_none() { names.note_family(u, slot, body.family); }
            names.record_symbols(&body)?;
            bytes += body.bytes.len();
            if let Some((packed, head)) = reuse.as_ref().and_then(|r| r.identical(&body)) {
                stream.retain(slot, packed, head)?;
            } else {
                stream.push(slot, body, true)?;
            }
        }
        stream.finish_wave(u, flush)?;
        let global = self.graph.as_ref().map(|g| g.global);
        let Captures { stream, journal, names, .. } = &mut *captured;
        if let (Some(stream), Some(checkpoints)) = (stream, journal) {
            // Protect a long first walk against edits during publication unless
            // a checkpoint or the installed images already hold most of it.
            let last = flush && checkpoints.saved == 0 && stream.placed.unpublished >= stream.placed.bodies.len().div_ceil(8);
            let fresh = if flush { 0 } else { stream.emitted.saturating_sub(checkpoints.attempted) };
            if checkpoints.journal.automatic(checkpoints.attempted == 0 && checkpoints.saved == 0, fresh, last)
                && (last || checkpoints.resume_count.is_some_and(|n| stream.emitted > n || stream.placed.unpublished > n)) {
                stream.finish_wave(u, true)?;
                checkpoints.attempted = stream.emitted;
                // A large last save runs beside the freeze, which joins it. Its proofs stay in
                // memory: the image takes them next.
                let deferred = !flush || stream.placed.bodies.iter().map(|(_, f)| f.shape.certificate.len() as u64).sum::<u64>() >= pool_pack::PackGoals::PACK_RAW;
                if let Err(why) = checkpoints.save(names, stream, &self.seal, global, u, deferred, !flush) {
                    // The pass cannot publish over moved sources. End it now and
                    // keep the checkpoints saved before the move.
                    if checkpoints.sources_moved() { return Err(why); }
                    // A checkpoint is optional. Its journal delta may have
                    // been only partially staged, so rebuild it on retry.
                    eprintln!("relax precompile: checkpoint deferred: {why}");
                    checkpoints.reset();
                }
            }
        }
        Ok(WaveBytes::Streamed(bytes))
    }

    pub(crate) fn checkpoint(&self, u: &Unit, outputs: &mut Vec<UnlinkedOutput>) -> Result<(), String> {
        if self.captured.lock().unwrap_or_else(|e| e.into_inner()).stream.is_none() { return Ok(()); }
        outputs.retain(|o| o.0.get().is_some());
        // Not the last wave of a walk: this save reports why it fails.
        self.pack_wave(u, &[], outputs, false)?;
        let global = self.graph.as_ref().map(|g| g.global);
        let mut captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
        let Captures { names, stream, journal, .. } = &mut *captured;
        if let (Some(stream), Some(checkpoints)) = (stream, journal) {
            stream.finish_wave(u, true)?;
            checkpoints.save(names, stream, &self.seal, global, u, false, false)?;
        }
        Ok(())
    }

    pub(super) fn end_stream(&self) {
        let mut captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
        let held = (captured.stream.take(), captured.reuse.take(), captured.journal.take(), captured.pin.take());
        drop(captured);
        drop(held);
    }
}

impl Captures {
    fn has(&self, slot: u32) -> bool {
        self.committed.contains_key(&slot) || self.bodies.contains_key(&slot)
    }

    // A speculative build can be admitted before the first call uses it.
    // Revisit only unacknowledged bodies, once per changed call sequence.
    fn notice_calls(&mut self, calls: u64, fns: &crate::conc::AppendVec<crate::jit::FnEntry>) {
        if self.checked_calls == calls { return; }
        for &slot in self.bodies.keys() {
            if !self.committed.contains_key(&slot) && fns[slot as usize].is_first_by_call(Ordering::Acquire) {
                self.demand.insert(slot);
            }
        }
        self.provisional.retain(|&slot| {
            if !fns[slot as usize].is_first_by_call(Ordering::Acquire) { return true; }
            if self.demand.insert(slot) { self.retry.push_back(slot); }
            false
        });
        self.checked_calls = calls;
    }

    /// An attached or frozen resident serves a called body's first receipt
    /// ahead of speculative upgrades. An unlinked walk never has demand.
    fn note_demand(&mut self, u: &Unit, slot: u32) {
        if self.bodies.contains_key(&slot) && !self.committed.contains_key(&slot)
            && u.fns[slot as usize].is_first_by_call(Ordering::Acquire) && (u.hydrate.pool_bridge().is_some() || self.frozen) {
            self.demand.insert(slot);
        }
    }

    fn admit(&mut self, aux: bool, slot: u32, (got, verdict): &Candidate) -> Result<(), String> {
        if self.committed.get(&slot) == Some(&got.object_id) { return Ok(()); }
        if let Some(old) = self.bodies.get(&slot) {
            let prior = record::StampedFnRecord::decode_hot(&old.bytes).map_err(|e| e.to_string())?.body.verdict;
            if old.family != got.family { return Err("pool slot changed family".into()); }
            // Exactly the order of index::select_candidate, including ties. The same body again
            // can have moved in its source: the later one's lines are right.
            let moved = || -> Result<bool, WireError> {
                Ok(got.object_id == old.object_id && got.stamped()?.body.diag.lines() != old.stamped()?.body.diag.lines())
            };
            match verdict.preference(&prior) {
                Some(std::cmp::Ordering::Greater) => {}
                Some(std::cmp::Ordering::Equal) if got.object_id < old.object_id || moved().map_err(|e| e.to_string())? => {}
                _ => return Ok(()),
            }
        }
        self.provisional.remove(&slot);
        if !aux { jit_obs().inc_dep_records_materialized(1); }
        self.bodies.insert(slot, got.clone());
        Ok(())
    }
}

pub(crate) struct Encode {
    input: pool_capture::Prepared,
    abi: Id,
    project: Option<Id>,
    feature_flags: u64,
}

impl Encode {
    pub(crate) fn finish_front(self, body: TargetBaseline, aux: bool, output: &UnlinkedOutput) -> Result<(), String> {
        UnlinkedEncoding { slot: body.slot, aux, encode: self, code: body.compiled.code }.finish(output)
    }

    fn run(mut self, code: &[u8]) -> Result<Candidate, String> {
        let _mem = crate::memstat::tag(crate::memstat::Tag::CacheStore);
        let facts = TargetFacts { abi: self.abi, environment: self.input.environment().ok_or("missing pool inputs")? };
        let mut got = pool_capture::encode_fn(self.input, code).map_err(|e| format!("{e:?}"))?;
        // The sealed walk just hashed and encoded these owned bytes. Read
        // the verdict and ABI without rehashing the body and diagnostics.
        let (stamped, cert) = if self.project.is_some() && !cfg!(any(test, debug_assertions)) {
            (record::StampedFnRecord::decode_hot(&got.bytes).map_err(|e| e.to_string())?,
                got.certificate().map_err(|e| e.to_string())?)
        } else { got.verified().map_err(|e| e.to_string())? };
        let rec = stamped.body;
        // (the processor features the code uses: within the target's)
        // AppFactEnv attests the same scope for every read. For a fresh
        // projection, project checks that scope (including exact replay)
        // below, so only the feature epoch still needs a separate check.
        let valid = if self.project.is_some() { !cert.retired() } else { cert.validate(&got.sym, &facts).is_hit() };
        if !rec.verdict.eligible() || rec.verdict.provisional || (u64::from(rec.abi_flags) & !self.feature_flags) != 0 || !valid {
            return Err("incompatible target record".into());
        }
        let verdict = rec.verdict;
        drop(cert);
        if let Some(app) = self.project {
            let CapturedBytes::Owned(_, cert) = &mut got.bytes else { return Err("unowned body".into()) };
            cert.project(got.sym, facts.environment, app).map_err(|e| format!("pool app proof: {e:?}"))?;
        }
        Ok((crate::zone_alloc::slots_with(|| Arc::new(got)), verdict))
    }
}

type Output = Arc<std::sync::OnceLock<Result<Candidate, String>>>;

pub(super) struct Reply {
    hook: std::sync::Weak<dyn pool_capture::Hook>,
    output: Output,
}

/// The original install remains in its queue position until admission. An
/// urgent synchronous flush can take it back without waiting for any encoder.
pub(crate) struct Pending {
    input: Arc<PendingRecord>,
    reply: Option<Reply>,
}

impl Pending {
    pub(crate) fn new(input: Arc<PendingRecord>) -> Self { Self { input, reply: None } }

    /// False leaves the install queued. Only the drain thread can wait for
    /// another drain's immutable result, after returning from the owner.
    pub(crate) fn step(&mut self, cache: &mut Cache, u: &Unit, mut batch: Option<&mut Batch>) -> bool {
        if let Some(prior) = &self.reply {
            let Some(hook) = prior.hook.upgrade() else { return true };
            if cache.pool_capture.as_ref().is_none_or(|h| !Arc::ptr_eq(h, &hook)) { return true; }
            if let Some(result) = prior.output.get() {
                let transfer = Transfer::Admit { result, batch: batch.as_deref_mut() };
                cache.record_pending_via(u, &self.input, Some(transfer));
                return batch.is_none_or(|b| b.waiting.is_none());
            }
            if let Some(batch) = batch {
                batch.waiting = Some(Wait::Record(prior.output.clone()));
                return false;
            }
        } else if let Some(batch) = batch {
            let transfer = Transfer::Queue { input: &self.input, batch, next: &mut self.reply };
            cache.record_pending_via(u, &self.input, Some(transfer));
            return self.reply.is_none() && batch.waiting.is_none();
        }
        cache.record_pending(u, &self.input);
        true
    }
}

pub(super) enum Transfer<'a> {
    Queue { input: &'a Arc<PendingRecord>, batch: &'a mut Batch, next: &'a mut Option<Reply> },
    Admit { result: &'a Result<Candidate, String>, batch: Option<&'a mut Batch> },
}

impl Transfer<'_> {
    pub(super) fn capture(mut self, recorder: &PoolRecorder, cache: &mut Cache, u: &Unit, b: &UnlinkedBuild<'_>) {
        let facts = if matches!(self, Self::Queue { .. }) { capture_facts(u, b, false) } else { Err(String::new()) };
        // A writer may be retiring an earlier snapshot. Keep the queue
        // position intact and let the drain wait for it outside the owner.
        let batch = match &mut self {
            Self::Queue { batch, .. } => Some(&mut **batch),
            Self::Admit { batch, .. } => batch.as_deref_mut(),
        };
        let mut captured = if let Some(batch) = batch {
            let Some(captured) = try_captures(&recorder.captured) else {
                batch.waiting = Some(Wait::Recorder(cache.pool_capture.as_ref().unwrap().clone()));
                return;
            };
            captured
        } else {
            recorder.captured.lock().unwrap_or_else(|e| e.into_inner())
        };
        let admitting = matches!(self, Self::Admit { .. });
        let result = match self {
            Self::Queue { input, batch, next } => recorder.prepare(Some(cache), u, b, facts, &mut captured).map(|encode| {
                let output = Output::default();
                let hook = Arc::downgrade(cache.pool_capture.as_ref().unwrap());
                batch.jobs.push(Job { input: input.clone(), encode: Some(encode), output: output.clone() });
                *next = Some(Reply { hook, output });
            }),
            Self::Admit { result, .. } => recorder.check(u, b, &mut captured).and_then(|()| {
                let candidate = result.as_ref().map_err(Clone::clone)?;
                if pool_capture::build_verdict(u, b).ok() != Some(candidate.1) {
                    return Err("pool verdict changed during encoding".into());
                }
                captured.admit(u.aux, b.slot, candidate)?;
                captured.note_demand(u, b.slot);
                Ok(())
            }),
        };
        drop(captured);
        if let Err(why) = result { recorder.reject(cache, u, b, &why); }
        else if admitting { cache.pool_capture.as_ref().unwrap().admitted(); }
    }
}

struct Job {
    input: Arc<PendingRecord>,
    encode: Option<Encode>,
    output: Output,
}

impl Job {
    fn run(&mut self) {
        let result = self.encode.take().unwrap().run(&self.input.code);
        let _ = self.output.set(result);
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        if self.output.get().is_none() {
            let _ = self.output.set(Err("cancelled pool encoding".into()));
        }
    }
}

enum Wait {
    Record(Output),
    Recorder(Arc<dyn pool_capture::Hook>),
}

/// A drain owns one bounded handoff. Its worker scope ends before its
/// compile job releases the allocator gate. Workers never borrow a Unit.
pub(crate) struct Batch {
    jobs: Vec<Job>,
    waiting: Option<Wait>,
    width: usize,
}

impl Batch {
    pub(crate) fn new(width: usize) -> Self {
        Self { jobs: Vec::new(), waiting: None, width: width.max(1) }
    }

    pub(crate) fn len(&self) -> usize { self.jobs.len() }

    pub(crate) fn full(&self, minimum: usize) -> bool {
        self.waiting.is_some() || self.jobs.len() >= self.width.max(minimum)
    }

    pub(crate) fn run(mut self) -> bool {
        debug_assert!(!crate::owner::is_owner());
        if self.jobs.is_empty() {
            let Some(wait) = self.waiting else { return false };
            let _budget = crate::pool::suspend();
            let _idle = crate::jit::JobIdle::enter();
            match &wait {
                Wait::Record(output) => { let _ = output.wait(); }
                Wait::Recorder(hook) => if let Some(recorder) = hook.recorder() {
                    drop(recorder.captured.lock().unwrap_or_else(|e| e.into_inner()));
                }
            }
            return true;
        }
        let width = self.width.min(self.jobs.len());
        if width == 1 {
            self.jobs.iter_mut().for_each(Job::run);
        } else {
            let chunk = self.jobs.len().div_ceil(width);
            crate::pool::scope(|scope| {
                let (first, rest) = self.jobs.split_at_mut(chunk);
                for jobs in rest.chunks_mut(chunk) {
                    scope.spawn(move || jobs.iter_mut().for_each(Job::run));
                }
                first.iter_mut().for_each(Job::run);
            });
        }
        true
    }
}

impl pool_capture::Hook for PoolRecorder {
    fn recorder(&self) -> Option<&PoolRecorder> { Some(self) }

    fn capture(&self, cache: &mut Cache, u: &Unit, build: &UnlinkedBuild<'_>) {
        if let Err(why) = self.record(cache, u, build) { self.reject(cache, u, build, &why); }
    }
}

/// At desktop shutdown the owner already holds the unit. A resident app
/// keeps running, so its writer borrows the unit only inside short turns.
enum StartupUnit<'a> {
    Borrowed(&'a mut Unit),
    Background(*mut Unit),
}

fn yield_turn(start: u64) -> bool {
    crate::owner::main_waiting() || crate::owner::program_waiting() || crate::jit::wall_ns() - start >= crate::jit::RECORD_BATCH_NS
}

pub(super) const SCAN: usize = 256;

impl StartupUnit<'_> {
    fn turn<R>(&mut self, step: impl FnOnce(&mut Unit) -> R) -> R {
        match self {
            Self::Borrowed(u) => step(u),
            Self::Background(up) => crate::owner::call(crate::owner::Class::Background, || {
                // SAFETY: freeze_cold pins this unit through the last turn.
                step(unsafe { &mut **up })
            }),
        }
    }

    /// A growing traversal can exhaust physical RAM before the first
    /// immutable write. Reclaim between turns, before reserving any seeds.
    fn room(&self) -> Result<(), &'static str> {
        let Self::Background(up) = self else { return Ok(()) };
        let spare = || crate::jit::available_ram().unwrap_or(0);
        if spare() != 0 { return Ok(()); }
        // SAFETY: the writer pins this resident and owns no turn or reservation.
        unsafe { crate::jit::reclaim_for_prewarm(*up); }
        if spare() == 0 { return Err("insufficient free RAM for cold pool capture"); }
        Ok(())
    }

    fn each<I: Iterator>(&mut self, mut ids: I, mut step: impl FnMut(&mut Unit, I::Item)) -> Result<(), &'static str> {
        if let Self::Borrowed(u) = self {
            for id in ids { step(u, id); }
            return Ok(());
        }
        while let Some(first) = ids.next() {
            self.room()?;
            let more = self.turn(|u| {
                if !cold_pool(u) || crate::preempt::is_stopped() { return false; }
                let t = crate::jit::wall_ns();
                for id in std::iter::once(first).chain(&mut ids) {
                    step(u, id);
                    if yield_turn(t) { break; }
                }
                true
            });
            if !more { break; }
        }
        Ok(())
    }

    fn flush(&mut self) {
        match self {
            Self::Borrowed(u) => u.flush_cache_records(),
            // SAFETY: freeze_cold runs off owner and pins the unit.
            Self::Background(up) => unsafe { crate::jit::with_background_cache_records(*up, |_| ()) },
        }
    }
}

/// An owner already borrowing the recorder can freeze directly, with any
/// packed precompile bodies. A writer snapshots the body Arcs once, then
/// follows the append-only dictionary without the unit. Only live alias
/// and slot checks need owner turns.
enum ImageSource<'a> {
    Borrowed(&'a Unit, &'a mut Names, Option<&'a pool_stream::Stream>),
    Background(*mut Unit, &'a Mutex<Captures>),
}

impl<'a> ImageSource<'a> {
    fn stream(&self) -> Option<&'a pool_stream::Stream> {
        match self {
            Self::Borrowed(_, _, stream) => *stream,
            Self::Background(..) => None,
        }
    }

    fn read<R>(&self, step: impl FnOnce(&Names) -> R) -> R {
        match self {
            Self::Borrowed(_, names, _) => step(names),
            Self::Background(_, captured) => step(&captured.lock().unwrap_or_else(|e| e.into_inner()).names),
        }
    }

    fn turn<R>(&mut self, step: impl FnOnce(&Unit, &mut Names) -> R) -> R {
        match self {
            Self::Borrowed(u, names, _) => step(u, names),
            Self::Background(up, captured) => {
                let mut step = Some(step);
                loop {
                    if let Some(result) = crate::owner::call(crate::owner::Class::Background, || {
                        let mut guard = try_captures(captured)?;
                        // SAFETY: the writer pins its resident through the last turn.
                        Some(step.take().unwrap()(unsafe { &**up }, &mut guard.names))
                    }) { return result; }
                    // A concurrent receipt may be retiring an earlier batch.
                    // Return the owner before waiting for its dictionary.
                    let _budget = crate::pool::suspend();
                    let _idle = crate::jit::JobIdle::enter();
                    drop(captured.lock().unwrap_or_else(|e| e.into_inner()));
                }
            }
        }
    }

    fn each<I: Iterator>(&mut self, mut items: I, mut step: impl FnMut(&Unit, &mut Names, I::Item) -> Result<(), String>) -> Result<(), String> {
        if let Self::Borrowed(u, names, _) = self {
            for item in items { step(u, names, item)?; }
            return Ok(());
        }
        while let Some(first) = items.next() {
            self.turn(|u, names| {
                let start = crate::jit::wall_ns();
                for item in std::iter::once(first).chain(&mut items) {
                    step(u, names, item)?;
                    if yield_turn(start) { break; }
                }
                Ok::<_, String>(())
            })?;
        }
        Ok(())
    }

    /// `step` of each item with what `read` finds for it, in order. Nothing else runs beside an
    /// `offline` walk's snapshot, so the workers can read its rows first.
    fn rows<T: Sync, R: Send>(&mut self, items: &[T], offline: bool, read: impl Fn(&Unit, &Names, &T) -> Result<R, String> + Sync,
        mut step: impl FnMut(&Unit, &mut Names, &T, R) -> Result<(), String>) -> Result<(), String> {
        let Self::Borrowed(u, names, _) = self else {
            return self.each(items.iter(), |u, names, item| { let row = read(u, names, item)?; step(u, names, item, row) });
        };
        if !offline { return items.iter().try_for_each(|item| { let row = read(u, names, item)?; step(u, names, item, row) }); }
        let (unit, known): (&Unit, &Names) = (u, names);
        let rows = pool_pack::map_data(items, |_, item| read(unit, known, item).map_err(Failed)).map_err(|Failed(why)| why)?;
        items.iter().zip(rows).try_for_each(|(item, row)| step(u, names, item, row))
    }
}

impl PoolRecorder {
    // A failed promotion cannot displace an eligible incumbent. Missing
    // compulsory bodies still fail the complete recipe check at finish.
    fn reject(&self, cache: &mut Cache, u: &Unit, build: &UnlinkedBuild<'_>, why: &str) {
        let f = &u.fns[build.slot as usize];
        if cache.verbose && (build.tier.level == TIER_O3 || f.is_first_by_call(Ordering::Acquire) || f.is_baseline_hint(Ordering::Relaxed)) {
            eprintln!("relax pool: {:?} {why}", build.stage);
        }
        cache.stats.unencodable += 1;
        let reason = if build.tier.level == TIER_O3 && build.used_features == 0 {
            RejectionReason::StaleEpoch
        } else { RejectionReason::CertificateStale };
        if !u.aux { jit_obs().record_rejections([u32::MAX], reason); }
        trace_lookup(u, build.slot, "unstorable:pool proof");
    }

    pub(super) fn new(prog: &crate::program::Program, target: Option<MakepadOsTarget>, seal: AppSeal,
        exports: &BTreeSet<String>, optional: &[&str], tls: FxHashMap<Id, u64>) -> Result<Self, String> {
        if prog.has_edit_versions() { return Err("target graph contains edited files".into()); }
        if prog.ptr_bytes != 8 { return Err("non-64-bit target".into()); }
        let facts = TargetFacts::new(&seal, crate::codegen_id::pool_abi().0)?;
        let anchors = crate::dirs::Anchors::current(&crate::std_dir());
        let optional = optional.iter().map(|s| s.to_string()).collect();
        let policy = pool_dag::imports(exports, &optional);
        Ok(Self { seal, facts, crates: crate_logical_ids(prog, &anchors)?, anchors, target, graph: None, texts: pool_dag::Texts::new(prog), policy,
            exports: exports.clone(), optional, tls, captured: Mutex::default(), published: Mutex::default() })
    }

    pub(super) fn measure(&mut self, prog: &crate::program::Program, tcx: &crate::tcx::Tcx,
        recipe: &crate::codedb::AppRecipe) -> Result<(), String> {
        self.graph = Some(pool_dag::Graph::measure(prog, tcx, recipe, &self.seal, &self.exports, &self.optional)?);
        Ok(())
    }

    /// The definitions of `prog` by path, for the stream this recorder begins.
    pub(super) fn index_paths(prog: &crate::program::Program) -> Result<impl FnOnce(&Self) + use<>, String> {
        let anchors = crate::dirs::Anchors::current(&crate::std_dir());
        let index = pool_identity::DefPathIndex::reversed(prog, &anchors, &crate_logical_ids(prog, &anchors)?)?;
        Ok(move |recorder: &Self| recorder.captured.lock().unwrap_or_else(|e| e.into_inner()).names.index = Some(index))
    }

    /// The crate scopes that certify `u`'s bodies. A sparse desktop repair keeps its
    /// page's slot namespace, but the live compiler can vouch only for this one app.
    fn body_graph(&self, u: &Unit) -> Option<&pool_dag::Graph> {
        self.graph.as_ref().filter(|_| u.cache_target_only || self.target.is_some())
    }

    /// The crate scopes that name storage. An embedded image proves its statics,
    /// thread locals and writable allocations by the app's own inputs, so none of
    /// their ids can name another app's address or TLS place.
    fn storage_graph(&self) -> Option<&pool_dag::Graph> { self.graph.as_ref().filter(|_| self.target.is_none()) }

    fn logical(&self, u: &Unit, krate: u32) -> Option<CrateLogicalId> {
        // Sparse attachment can materialize another crate after the recorder opens.
        u.pool_logical(krate).or_else(|| self.crates.get(krate as usize).copied())
    }

    fn record(&self, cache: &mut Cache, u: &Unit, build: &UnlinkedBuild<'_>) -> Result<(), String> {
        let facts = capture_facts(u, build, false);
        let encode = self.prepare(Some(cache), u, build, facts, &mut self.captures())?;
        let candidate = encode.run(build.code)?;
        let mut captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
        captured.admit(u.aux, build.slot, &candidate)?;
        captured.note_demand(u, build.slot);
        Ok(())
    }

    fn check(&self, u: &Unit, build: &UnlinkedBuild<'_>, captured: &mut Captures) -> Result<(), String> {
        let slot = build.slot;
        let f = &u.fns[slot as usize];
        let provisional = build.tier.pending || build.tier.unverified || build.built_unverified || f.is_unverified(Ordering::Acquire);
        // The sealed desktop walk pins one ABI from recorder creation
        // through publication. Recheck it at the wave barrier, outside
        // the per-body dictionary lock.
        let sealed = u.cache_target_only && self.graph.is_some() && self.target.is_none() && captured.stream.is_some();
        let stale = f.patch_gen() != 0 || f.meta().build_err.is_some() || u.prog.has_edit_versions()
            || (!sealed || cfg!(any(test, debug_assertions))) && crate::codegen_id::pool_abi().0 != self.facts.abi;
        if stale || provisional {
            if !stale && !u.aux && !u.cache_target_only && !captured.has(slot)
                && u.hydrate.pool_bridge().is_none_or(|b| b.installed(slot).is_none()) {
                if f.is_first_by_call(Ordering::Acquire) {
                    if captured.demand.insert(slot) { captured.retry.push_back(slot); }
                } else { captured.provisional.insert(slot); }
            }
            return Err(format!("provisional or stale pool slot {slot} {} (pending {}, unverified {})",
                f.name(), build.tier.pending, build.built_unverified));
        }
        if f.alias_of().is_some() { return Err("pool alias cannot own code".into()); }
        Ok(())
    }

    /// `facts` can be an error. A stale build says so first, and asks for its rebuild.
    fn prepare(&self, mut cache: Option<&mut Cache>, u: &Unit, build: &UnlinkedBuild<'_>, facts: Result<pool_capture::Facts, String>,
        captured: &mut Captures) -> Result<Encode, String> {
        self.check(u, build, captured)?;
        let slot = build.slot;
        let dict = Dictionary { front: cache.is_none(), u, recorder: self, names: RefCell::new(&mut captured.names) };
        let got = facts.and_then(|facts| dict.prepare(cache.as_deref_mut(), build, facts));
        if let Some(cache) = cache {
            // A refused build can have named data before failing its checks.
            if got.is_err() { dict.take_images()?; }
            dict.key_slots(cache)?;
        }
        let input = got.map_err(|why| format!("pool slot {slot} {}: {why}", u.fns[slot as usize].name()))?;
        if !input.has_environment() { return Err("missing pool inputs".into()); }
        Ok(Encode { input, feature_flags: self.seal.feature_flags,
            project: self.body_graph(u).map(|_| self.facts.environment), abi: self.facts.abi })
    }

    fn prepare_call(u: &mut Unit, slot: u32) {
        let slot = u.resolve_alias(slot);
        let f = &u.fns[slot as usize];
        if !f.is_compiled() && f.meta().build_err.is_none() && f.patch_gen() == 0 {
            // SAFETY: the owner holds the pinned resident at publication.
            unsafe { crate::jit::compile_slot(u, slot); }
        }
    }

    fn missing(&self, slot: u32) -> bool {
        let captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
        !captured.has(slot)
    }

    /// A failed speculative take can require the owner. Share the record
    /// drain's small turns, yielding to a waiting caller between builds.
    pub(super) fn recover_startup(&self, u: &mut Unit, slots: &mut std::collections::VecDeque<u32>) -> usize {
        if !cold_pool(u) || crate::preempt::is_stopped() { slots.clear(); return 0; }
        let t = crate::jit::wall_ns();
        let mut count = 0;
        while let Some(id) = slots.pop_front() {
            let slot = u.resolve_alias(id);
            let f = &u.fns[slot as usize];
            if !f.is_compiled() && !f.is_building() && !f.is_borrowed() && f.meta().spec.is_none()
                && !f.is_inflight(Ordering::Acquire) && f.is_baseline_hint(Ordering::Relaxed)
                && f.meta().build_err.is_none() && f.patch_gen() == 0 && self.missing(slot) {
                Self::prepare_call(u, slot);
                count += 1;
            }
            if crate::owner::request_waiting() || crate::jit::wall_ns() - t >= 500_000 { break; }
        }
        count
    }

    /// An uninstalled speculative build can have been refused while a
    /// dependency was pending. Its first call installs those bytes without
    /// recapturing them. Never certify installed bytes against a later
    /// lowering or change the running dispatch.
    pub(super) fn recover_calls(&self, u: &mut Unit, required: impl Iterator<Item = u32>, shutdown: bool, startup: Option<&DesktopCalls>) {
        self.recover_required(&mut StartupUnit::Borrowed(u), required, shutdown, startup).expect("borrowed startup");
    }

    fn recover_slot(u: &mut Unit, slot: u32, background: bool, calls: Option<&mut Vec<(u32, u32)>>) {
        if crate::preempt::is_stopped() || crate::jit::build_request_tainted() { return; }
        // SAFETY: the owner pins the resident through this fresh source build.
        if let Some((code, map, relocs, features)) = unsafe { crate::jit::compile_pool_recovery(u, slot) } {
            // A recovered closure may be the only caller of a helper.
            // Its adapter or trait dispatch can surface one build later.
            // Follow only emitted calls, never addresses taken as values.
            if let Some(calls) = calls {
                use relax_backend::rir::Reloc;
                let caller = u.fns[slot as usize].key();
                let outgoing = relocs.iter().filter_map(|r| match r.target {
                    Reloc::Call(id) | Reloc::Body(id) | Reloc::Slot(id) => Some(u.resolve_alias(id)),
                    _ => None,
                });
                let forward = sole_target(outgoing.clone());
                for target in outgoing {
                    let callee = u.fns[target as usize].key();
                    if matches!(callee, FnKey::Inst(..)) && (matches!(caller, FnKey::Closure(..))
                        || forward == Some(target) || callback(u, callee) || trait_delegate(u, caller, callee)) {
                        calls.push((slot, target));
                    }
                }
            }
            if background {
                if let Some(record) = u.cache.as_ref().and_then(|c| c.defer_record(u, slot, code, relocs, map, features, None)) {
                    u.defer_cache_record(record);
                }
            } else if let Some(mut cache) = u.cache.take() {
                cache.record(u, slot, &code, &relocs, &map, features);
                u.cache = Some(cache);
            }
        }
    }

    /// Retry a real call to refused code. Only a transiently busy input
    /// remains queued. Ordinary admission checks the new build independently.
    fn recover_late(&self, u: &mut Unit, slot: u32) -> bool {
        let Some(hook) = u.cache.as_ref().and_then(|c| c.pool_capture.as_ref()) else { return false };
        if !hook.recorder().is_some_and(|r| std::ptr::eq(r, self)) || u.prog.has_edit_versions()
            || u.hydrate.pool_bridge().is_some_and(|b| b.installed(slot).is_some()) { return false; }
        let f = &u.fns[slot as usize];
        if !f.is_compiled() || !f.is_first_by_call(Ordering::Acquire) { return false; }
        if f.is_building() || f.is_inflight(Ordering::Acquire) || matches!(u.verdict_state(slot), crate::jit::Verdict::Pending) {
            return true;
        }
        Self::recover_slot(u, slot, true, None);
        false
    }

    fn recover_required(&self, unit: &mut StartupUnit<'_>, required: impl Iterator<Item = u32>, fixed_point: bool, startup: Option<&DesktopCalls>)
        -> Result<(), &'static str> {
        if !unit.turn(|u| cold_pool(u) && !crate::preempt::is_stopped() && !crate::jit::build_request_tainted()) { return Ok(()); }
        unit.room()?;
        unit.flush();
        let t = std::time::Instant::now();
        let (mut recovered, mut tried, mut rounds) = (0usize, FxHashSet::default(), 0);
        let mut required = Some(required);
        let mut helpers = FxHashSet::default();
        let background = matches!(unit, StartupUnit::Background(_));
        loop {
            rounds += 1;
            let mut missing = Vec::new();
            // A rebuild can name new slots. Inspect each pass's original
            // extent and release the dictionary before yielding the owner.
            let end = unit.turn(|u| u.fns.len());
            unit.each((0..end).step_by(SCAN), |u, start| {
                let captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
                let needed = (start..end.min(start + SCAN)).filter_map(|i| {
                    let f = &u.fns[i];
                    let slot = i as u32;
                    if f.is_compiled() && f.is_first_by_call(Ordering::Acquire) || helpers.contains(&slot) { return Some(slot); }
                    // A speculative body can answer a direct startup seed
                    // before its provisional record is refused. Rebuild that
                    // alternative even if the first run took another branch.
                    if startup.is_some_and(|work| work.seen.get(&slot)
                        .is_some_and(|seed| seed.answered && (seed.direct || seed.drop_path)))
                        && captured.provisional.contains(&slot) { return Some(slot); }
                    // A saved iterator can call a predicate only when the input
                    // is nonempty. Use the actual named slot and a saved parent,
                    // even if speculative inlining hid the intermediate call.
                    if fixed_point {
                        if let FnKey::Closure(_, _, parent) = *f.key() {
                            if captured.names.slots.contains_key(&slot) && captured.has(u.resolve_alias(parent)) {
                                return Some(slot);
                            }
                        }
                    }
                    None
                });
                for id in required.take().into_iter().flatten().chain(needed) {
                    let slot = u.resolve_alias(id);
                    if captured.has(slot) || tried.contains(&slot) { continue; }
                    let physical = &u.fns[slot as usize];
                    match *physical.key() {
                        FnKey::Inst(d, _) if u.prog.def(d).kind == DefKind::ForeignFn => continue,
                        FnKey::Plain(_) | FnKey::Sandbox(_) | FnKey::Ctfe(_) => continue,
                        _ => {}
                    }
                    missing.push(slot);
                }
            })?;
            if missing.is_empty() { break; }
            missing.sort_unstable();
            missing.dedup();
            tried.extend(missing.iter().copied());
            let before = recovered;
            let mut calls = Vec::new();
            unit.each(missing.iter().copied(), |u, slot| Self::recover_slot(u, slot, background, fixed_point.then_some(&mut calls)))?;
            if background { unit.flush(); }
            let captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
            recovered += missing.iter().filter(|&&slot| captured.has(slot)).count();
            helpers.clear();
            helpers.extend(calls.into_iter().filter_map(|(parent, target)| captured.has(parent).then_some(target)));
            drop(captured);
            // A recovered closure's build can name another closure of a
            // saved parent (one it defines, for example).
            if !fixed_point || recovered == before { break; }
        }
        if !tried.is_empty() && unit.turn(|u| u.session.options.verbose) {
            eprintln!("relax pool: recovered {recovered} of {} required slots with fresh builds in {rounds} rounds, {:.1} ms",
                tried.len(), t.elapsed().as_secs_f64() * 1e3);
        }
        Ok(())
    }

    /// The desktop can close before its startup worker answers every seed.
    /// A resident starts this traversal at settle and has no close to rely on.
    fn finish_startup(&self, unit: &mut StartupUnit<'_>, work: &mut DesktopCalls) -> Result<(), &'static str> {
        let t = std::time::Instant::now();
        let background = matches!(unit, StartupUnit::Background(_));
        // Include genuine calls through settle as possible parents. Only
        // the observed present prefix enters the launch order at freeze.
        let end = unit.turn(|u| if background { u.start_order.len() } else {
            crate::jit::ORDER_PRESENT_LEN.load(Ordering::Acquire).min(u.start_order.len())
        });
        // A root's first-call mark can come after its turn, and a higher
        // tier can call what its first code did not. Walk the prefix again.
        work.following = false;
        work.observed = 0;
        work.dispatch.refresh = true;
        let (mut built, mut rounds) = (0, 0);
        loop {
            rounds += 1;
            let mut remaining = work.pending();
            let before = (built, work.completed(), remaining);
            let mut calls = Vec::new();
            while work.more(end, remaining) {
                unit.room()?;
                let seeds = unit.turn(|u| {
                    if background && (!cold_pool(u) || crate::preempt::is_stopped()) { return None; }
                    let batch = work.batch(u, end, &mut remaining);
                    if background { return Some(crate::jit::PoolSeed::reserve(u, &batch)); }
                    calls.extend(batch);
                    Some(Vec::new())
                });
                let Some(seeds) = seeds else { return Ok(()) };
                // Use the writer for split-front builds. Only an unserved
                // seed needs a synchronous owner build below.
                if !seeds.is_empty() {
                    let _compiler = crate::zone_alloc::compiler();
                    for seed in seeds { if !seed.run() { seed.defer(); } }
                }
            }
            unit.each(calls.into_iter().chain(work.pending.iter().copied()), |u, id| {
                let slot = u.resolve_alias(id);
                let f = &u.fns[slot as usize];
                if f.is_compiled() || f.meta().spec.is_some() || f.is_inflight(Ordering::Acquire) || !self.missing(slot) { return; }
                Self::prepare_call(u, slot);
                let f = &u.fns[slot as usize];
                if f.is_compiled() || f.meta().build_err.is_some() { built += 1; }
            })?;
            // An uncalled ahead install can reveal the next continuation
            // even when this round needed no synchronous builds.
            if (built, work.completed(), work.pending()) == before { break; }
        }
        if unit.turn(|u| u.session.options.verbose) {
            eprintln!("relax pool: finished the startup traversal: {built} seeds built in {rounds} rounds, {} left, {:.1} ms",
                work.pending(), t.elapsed().as_secs_f64() * 1e3);
        }
        Ok(())
    }

    pub(super) fn prepare_shutdown(&self, u: &mut Unit, startup: Option<&mut DesktopCalls>) {
        if !cold_pool(u) { return; }
        if let Some(work) = startup { self.finish_startup(&mut StartupUnit::Borrowed(u), work).expect("borrowed startup"); }
        let t = std::time::Instant::now();
        let mut work = DesktopCalls::default();
        let mut calls = work.shutdown(u);
        let scan_ms = t.elapsed().as_secs_f64() * 1e3;
        let mut seen: FxHashSet<_> = calls.iter().copied().collect();
        let mut held = Vec::new();
        let mut builds = [(0usize, 0.0); 4];
        let mut delayed = 0;
        let mut slowest = None;
        let (mut next, mut prepared) = (0, 0);
        while next < calls.len() {
            let id = calls[next];
            next += 1;
            let cancelled = work.seen.get(&id).is_some_and(|s| s.cancelled);
            if self.missing(id) {
                if let Some(spec) = &u.fns[id as usize].meta().spec {
                    if let Some(record) = &spec.held { held.push(record.clone()); }
                } else {
                    let start = u.session.options.verbose.then(std::time::Instant::now);
                    Self::prepare_call(u, id);
                    prepared += 1;
                    delayed += usize::from(cancelled);
                    if let Some(start) = start {
                        let f = &u.fns[id as usize];
                        let group = match f.key() {
                            FnKey::Glue(..) => 0,
                            key if callback(u, key) => 1,
                            _ if f.is_baseline_hint(Ordering::Relaxed) => 2,
                            _ => 3,
                        };
                        let elapsed = start.elapsed().as_secs_f64() * 1e3;
                        builds[group].0 += 1;
                        builds[group].1 += elapsed;
                        if slowest.is_none_or(|(_, ms)| ms < elapsed) { slowest = Some((id, elapsed)); }
                    }
                }
            }
            // A callback can wrap a second callback (a hash comparison).
            // For an alternative of a real shutdown call, include the
            // next generic call only when the same pair already ran, e.g.
            // one channel type taking the other end's disconnect branch.
            let f = &u.fns[id as usize];
            let wrapper = callback(u, f.key());
            let alternative = work.seen.contains_key(&id);
            let fallback = work.fallbacks.contains(&id);
            if wrapper || alternative || fallback {
                for &slot in f.meta().calls.iter() {
                    let slot = u.resolve_alias(slot);
                    let target = &u.fns[slot as usize];
                    if target.is_compiled() { continue; }
                    let via_wrapper = wrapper && matches!(target.key(), FnKey::Closure(..) | FnKey::Shim(_));
                    let helper = fallback && fallback_call(u, f.key(), target.key(), true);
                    if helper { work.fallbacks.insert(slot); }
                    // A close can pre-empt the forward step from a generic
                    // trait method to its local accessor with the same args.
                    let forward = cancelled && (trait_delegate(u, f.key(), target.key()) || f.file == target.file
                        && matches!((f.key(), target.key()), (FnKey::Inst(a, aa), FnKey::Inst(b, ba)) if !aa.is_empty()
                            && aa == ba && u.prog.def(*a).kind == DefKind::AssocFn && u.prog.def(*b).kind == DefKind::AssocFn));
                    let cleanup = alternative && receiver_cleanup(u, f.key(), target.key());
                    if (helper || (forward || via_wrapper || cleanup || alternative && work.observed_pair(f.key(), target.key()))
                        && target.meta().spec.as_ref().is_none_or(|s| s.held.is_some())) && seen.insert(slot) {
                        calls.push(slot);
                    }
                }
            }
        }
        if !held.is_empty() {
            // This cold pool has no bridge or legacy manifests. Presence
            // and execution are separate. Retain the original first-call
            // record and let verified O3 candidates compete as usual.
            for record in &held { u.defer_shared_cache_record(record.clone()); }
        }
        if u.session.options.verbose {
            let [(drops, drop_ms), (callbacks, cb_ms), (hinted, hint_ms), (other, other_ms)] = builds;
            eprintln!("relax pool: shutdown ms scan {scan_ms:.1}, {drops} drops {drop_ms:.1}, {callbacks} callbacks {cb_ms:.1}, {hinted} other seeds {hint_ms:.1}, {other} remaining calls {other_ms:.1}");
            if let Some((id, ms)) = slowest {
                eprintln!("relax pool: {delayed} direct startup seeds left at shutdown, slowest build {ms:.1} ms slot {id} {}", u.fns[id as usize].name());
            }
            eprintln!("relax pool: {} shutdown alternatives, {} held by run-ahead in {:.1} ms ({} alternate implementation slots)",
                prepared, held.len(), t.elapsed().as_secs_f64() * 1e3, work.fallbacks());
        }
    }

    /// Native code can enter a callback before any observed Rust call. Record
    /// its immediate call and function-pointer targets too.
    pub(super) fn prepare_desktop_calls(&self, u: &mut Unit, roots: &crate::jit::BootSlots, callbacks: &[u32]) {
        if !cold_pool(u) { return; }
        Self::prepare_entries(&mut StartupUnit::Borrowed(u), roots, callbacks).expect("borrowed startup");
    }

    fn prepare_entries(unit: &mut StartupUnit<'_>, roots: &crate::jit::BootSlots, callbacks: &[u32]) -> Result<(), &'static str> {
        unit.each(roots.entries(), Self::prepare_call)?;
        let mut direct = BTreeSet::new();
        unit.each(callbacks.iter().copied(), |u, slot| {
            Self::prepare_call(u, slot);
            let f = &u.fns[u.resolve_alias(slot) as usize];
            if let Some(refs) = u.code.read().unwrap_or_else(|e| e.into_inner()).refs_at(f.code) {
                direct.extend(refs.slots().iter().copied());
            }
        })?;
        unit.each(direct.into_iter(), Self::prepare_call)
    }

    /// SAFETY: the writer runs off owner and pins the resident until
    /// the startup walk and all of its bounded capture turns have ended.
    pub(super) unsafe fn freeze_cold(&self, up: *mut Unit, roots: &crate::jit::BootSlots, callbacks: &[u32]) -> Result<FrozenImage, String> {
        let mut unit = StartupUnit::Background(up);
        let aux = unit.turn(|u| cold_pool(u).then_some(u.aux)).ok_or("invalid cold pool resident")?;
        // The child's private precompile has already walked its roots.
        // Only the running program can seed from first calls or run tiers.
        if !aux {
            Self::prepare_entries(&mut unit, roots, callbacks)?;
            let mut work = DesktopCalls::default();
            self.finish_startup(&mut unit, &mut work)?;
            crate::jit::sweep_verdicts();
            let required = roots.entries().chain(callbacks.iter().copied());
            self.recover_required(&mut unit, required, true, Some(&work))?;
            unit.room()?;
        }
        // Take the execution window at the drain boundary. Until the first
        // commit a body can only gain a better candidate. Copy the handles
        // on the writer and acknowledge just the objects actually submitted.
        let capture = |u: &mut Unit| if aux { Ok(Vec::new()) } else { Self::observed(u, callbacks) };
        // SAFETY: the caller keeps the running unit pinned.
        let observed = unsafe { crate::jit::with_background_cache_records(up, capture) }?;
        let bodies = {
            let mut captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
            captured.frozen = true;
            captured.bodies.clone()
        };
        let launch = LaunchRoots { main: roots.main, lang: roots.lang, ctors: &roots.ctors, observed: &observed };
        self.image(ImageSource::Background(up, &self.captured), &bodies, Some(launch))
    }

    /// Freeze one execution window on the owner. Ahead installs, prewarm walks
    /// and the shutdown tail are not evidence of a first call.
    pub fn finish_resident(&self, u: &Unit, main: u32, lang: Option<u32>, ctors: &[u32]) -> Result<TargetPool, String> {
        self.freeze_resident(u, main, lang, ctors, &[])?.finish()
    }

    pub(super) fn freeze_resident(&self, u: &Unit, main: u32, lang: Option<u32>, ctors: &[u32], callbacks: &[u32]) -> Result<FrozenImage, String> {
        if u.cache_target_only {
            if self.target.is_some() { return Err("target walk cannot observe execution".into()); }
            // Native and allocator callbacks are compulsory launch roots.
            // There are no observed calls in an offline installation.
            return self.freeze(u, main, lang, ctors, callbacks);
        }
        self.freeze(u, main, lang, ctors, &Self::observed(u, callbacks)?)
    }

    fn observed(u: &Unit, callbacks: &[u32]) -> Result<Vec<u32>, String> {
        if u.cache_target_only { return Err("target walk cannot observe execution".into()); }
        Ok(u.startup_installs().iter().copied()
            .filter(|&id| u.fns[id as usize].is_first_by_call(Ordering::Acquire))
            .chain(callbacks.iter().copied()).collect())
    }

    /// A whole pool from what was captured, on the owner. Only a resident may supply observed
    /// execution, in its order.
    pub fn finish(&self, u: &Unit, main: u32, lang: Option<u32>, ctors: &[u32], observed: &[u32]) -> Result<TargetPool, String> {
        if u.cache_target_only && !observed.is_empty() { return Err("unobserved or stale target launch".into()); }
        self.freeze(u, main, lang, ctors, observed)?.finish()
    }

    fn freeze(&self, u: &Unit, main: u32, lang: Option<u32>, ctors: &[u32], startup: &[u32]) -> Result<FrozenImage, String> {
        let mut captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
        let Captures { names, bodies, stream, journal, .. } = &mut *captured;
        let launch = LaunchRoots { main, lang, ctors, observed: startup };
        let image = self.image(ImageSource::Borrowed(u, names, stream.as_deref()), bodies, Some(launch));
        // `take_dictionary` joins the last save. No image reaches it after an error.
        if let (Err(_), Some(stream), Some(checkpoints)) = (&image, stream, journal) {
            if let Err(why) = checkpoints.settle(stream) { eprintln!("relax precompile: checkpoint lost: {why}"); }
        }
        image
    }

    #[cfg(all(unix, test))]
    pub(super) fn fail_next_checkpoint(&self) {
        let mut captured = self.captured.lock().unwrap();
        captured.stream.as_mut().unwrap().emitted = CHECKPOINT_BODIES - 1;
        captured.journal.as_mut().unwrap().journal.fail_stage = true;
    }

    #[cfg(all(unix, test))]
    pub(super) fn tear_next_checkpoint(&self) -> Arc<std::sync::atomic::AtomicBool> {
        let mut captured = self.captured.lock().unwrap();
        captured.stream.as_mut().unwrap().emitted = CHECKPOINT_BODIES - 1;
        captured.journal.as_mut().unwrap().journal.tear_spill.insert(Default::default()).clone()
    }

    /// Whether the stream this recorder begins has an earlier image and the definitions by path.
    #[cfg(test)]
    pub(super) fn begins_ahead(&self) -> bool {
        let captured = self.captured.lock().unwrap();
        captured.first.is_some() && captured.names.index.is_some()
    }

    /// Whether a spill is still to be torn. Only a wave that is not a walk's last one spills.
    #[cfg(test)]
    pub(crate) fn tears_checkpoint(&self) -> bool {
        let captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
        captured.journal.as_ref().is_some_and(|c| c.journal.tear_spill.is_some())
    }

    #[cfg(all(unix, test))]
    pub(super) fn scratch_open(&self) -> bool {
        self.captured.lock().unwrap_or_else(|e| e.into_inner()).spill.is_open()
    }

    /// Between precompile waves, after joining the workers and before taking
    /// any snapshots. Leave all captures intact until the whole file maps.
    pub(crate) fn spill(&self, slots: &[u32]) -> Result<usize, String> {
        debug_assert!(!crate::owner::is_owner());
        let mut captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
        let mut wave = Vec::with_capacity(slots.len());
        for &slot in slots {
            let Some(body) = captured.bodies.get_mut(&slot) else { continue };
            if matches!(body.bytes, CapturedBytes::Mapped(..)) { continue; }
            if Arc::get_mut(body).is_none() {
                return Err(format!("pool spill: slot {slot} still shared"));
            }
            wave.push(slot);
        }
        if wave.is_empty() { return Ok(0); }
        wave.sort_unstable();
        wave.dedup();
        let Captures { names, bodies, spill, .. } = &mut *captured;
        // A conflict must leave the entire wave retryable, including the
        // earlier receipts and any new symbols in this wave.
        let mut additions = FxHashMap::default();
        for slot in &wave {
            for (id, desc) in &bodies[slot].symbols {
                match names.symbols.get(id).map_err(|e| e.to_string())?.as_deref().or_else(|| additions.get(id)) {
                    Some(old) if old != desc => return Err("conflicting pool symbols".into()),
                    Some(_) => {}
                    None => { additions.insert(*id, desc.clone()); }
                }
            }
        }
        // Inline-copy proofs can rival the executable in size. Keep them
        // together so re-reading the records for compression does not also
        // fault all their proofs back in after verification.
        let mut proofs = Vec::with_capacity(wave.len());
        let file = Arc::new(spill.append(&crate::dirs::cache_dir(), |out| {
            let mut start = 0;
            for slot in &wave {
                let bytes = &bodies[slot].bytes;
                out.write_all(bytes)?;
                start += bytes.len();
            }
            for slot in &wave {
                let proof = bodies[slot].bytes.proof();
                out.write_all(&proof)?;
                proofs.push(start..start + proof.len());
                start += proof.len();
            }
            Ok(())
        }).map_err(|e| format!("pool spill: {e}"))?);
        names.symbols.pending.extend(additions);
        let mut start = 0;
        for (slot, proof) in wave.into_iter().zip(proofs) {
            // The lock keeps every checked slot exclusive through replacement.
            let body = Arc::get_mut(bodies.get_mut(&slot).unwrap()).unwrap();
            let end = start + body.bytes.len();
            body.symbols = Vec::new();
            body.bytes = CapturedBytes::Mapped(file.clone(), start..end, proof);
            start = end;
        }
        Ok(file.len())
    }

    /// Only actual function bindings require code. Structural parents of
    /// closures can also own slots in the interner without being callable.
    pub(crate) fn unbuilt_targets(&self, image: &TargetPool) -> Result<Vec<u32>, String> {
        let mut wanted: HashSet<_> = image.bindings.iter().map(|b| b.fn_code_key).filter(|k| !k.is_zero()).collect();
        for f in &image.functions { wanted.remove(&f.family); }
        if wanted.is_empty() { return Ok(Vec::new()); }
        let captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
        let mut missing = wanted.iter().map(|family| captured.names.physical().get(family).copied()
            .ok_or("unknown target family")).collect::<Result<Vec<_>, _>>()?;
        missing.sort_unstable();
        Ok(missing)
    }

    /// Resolve authenticated symbols, never treating a recipe ordinal as a live slot.
    /// A cold resident or a later addition may have only the recorder's dictionary.
    ///
    /// # Safety
    /// Called off-owner. The caller pins the running Unit until all turns return.
    pub unsafe fn prewarm_slots(&self, up: *mut Unit, missing: &[relax_pool_wire::index::Binding],
        pause: &(dyn Fn() -> Result<bool, &'static str> + Sync)) -> Result<Vec<u32>, PrewarmSlotError> {
        use crate::owner;
        use PrewarmSlotError::{Failed, Paused};
        const TURN: usize = Unit::POOL_BIND_BATCH;
        if owner::is_owner() { return Err(Failed("select pool prewarm slots on a worker".into())); }
        // SAFETY: this stop flag stays pinned even during an owner handoff.
        let ended = unsafe { &*std::ptr::addr_of!((*up).code_ended) };
        let ready = || {
            if Unit::pool_turn_stopped(ended, owner::Class::Background) {
                return Err(Paused("pool prewarm stopped during shutdown"));
            }
            match pause() {
                Ok(false) => Ok(()),
                Ok(true) => Err(Paused("pool prewarm paused")),
                Err(reason) => Err(Paused(reason)),
            }
        };
        ready()?;
        if missing.is_empty() { return Ok(Vec::new()); }
        // The wire symbol hashes the encoded identity. The runtime interner
        // names the structural node instead. Both bind the same physical
        // family (symbol, own inputs, ABI and lowering mode), including aliases.
        // SAFETY: the gate and its pinned launch directory are immutable.
        let gate = unsafe { &*std::ptr::addr_of!((*up).hydrate) };
        let launched = gate.pool_bridge().map(|b| b.family_slots(&ready)).transpose()?;
        let mut roots = Vec::with_capacity(missing.len());
        for rows in missing.chunks(SCAN) {
            ready()?;
            let mut captured = None;
            for b in rows {
                let key = &b.fn_code_key;
                if let Some(&slot) = launched.and_then(|m| m.get(key)) {
                    roots.push(slot);
                } else {
                    let c = captured.get_or_insert_with(|| self.captured.lock().unwrap_or_else(|e| e.into_inner()));
                    roots.push(*c.names.physical().get(key).ok_or_else(|| Failed("unknown pool upgrade binding".into()))?);
                }
            }
        }
        let mut next = 0;
        let mut unnamed = Vec::with_capacity(TURN);
        let mut restored = Vec::with_capacity(TURN);
        while next < roots.len() {
            ready()?;
            unnamed.clear();
            restored.clear();
            let _ = owner::call_within(owner::Class::Background, 10, || {
                // SAFETY: only the owner changes aliases or arms counters.
                let u = unsafe { &mut *up };
                let bridge = u.hydrate.pool_bridge();
                let mut end = next;
                for id in roots[next..].iter_mut().take(TURN) {
                    if owner::main_waiting() || owner::program_waiting() { break; }
                    *id = u.resolve_alias(*id);
                    if u.published_slot_key(*id).is_none() { unnamed.push(*id); }
                    if let Some(hit) = bridge.and_then(|b| b.installed(*id)) {
                        restored.push((*id, hit.code));
                    }
                    end += 1;
                }
                // An explicit walk can race the idle counter pass. Register
                // its restored bodies before the O3 worker checks admission.
                if !restored.is_empty() {
                    if owner::main_waiting() || owner::program_waiting() {
                        unnamed.clear();
                        return;
                    }
                    restored.sort_unstable();
                    restored.dedup();
                    u.arm_pool_counters(restored.iter().copied());
                }
                next = end;
            });
            if !unnamed.is_empty() {
                // SAFETY: only the commit borrows the pinned Unit, on the owner.
                unsafe { Unit::materialize_pool_slots(up, owner::Class::Background, &unnamed, &ready) }?;
            }
        }
        Ok(roots)
    }

    pub(crate) fn has_pending(&self) -> bool {
        let captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
        !captured.bodies.is_empty() || captured.stream.is_some()
    }

    pub(super) fn desktop_delta(&self, u: &Unit) -> Result<FrozenImage, String> {
        let mut captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
        let Captures { names, bodies, committed, .. } = &mut *captured;
        if u.session.options.verbose {
            let mut phase = vec![2usize; u.fns.len()];
            let end = crate::jit::ORDER_PRESENT_LEN.load(Ordering::Acquire);
            for (i, &id) in u.start_order.iter().enumerate() {
                phase[id as usize] = usize::from(i >= end);
            }
            let mut counts = [0; 4];
            let mut unused = [0; 4];
            for &id in bodies.keys() {
                let f = &u.fns[id as usize];
                let called = f.is_first_by_call(Ordering::Acquire);
                counts[if called { phase[id as usize] } else { 3 }] += 1;
                if !called {
                    unused[if f.is_compiled() { 0 } else if f.is_baseline_hint(Ordering::Relaxed) { 1 }
                        else if f.meta().spec.is_some() { 2 } else { 3 }] += 1;
                }
            }
            let [startup, later, shutdown, other] = counts;
            eprintln!("relax pool: pending calls {startup} startup, {later} later, {shutdown} shutdown, {other} without a first call");
            let [installed, hinted, ready, cold] = unused;
            eprintln!("relax pool: uncalled {installed} installed, {hinted} seeded, {ready} other speculative, {cold} no resident body");
            if !committed.is_empty() && u.hydrate.pool_bridge().is_none() {
                let mut missing = [0; 3];
                let mut ctfe = 0;
                for (i, f) in u.fns.iter().enumerate() {
                    if !f.is_first_by_call(Ordering::Acquire) || !f.is_compiled() { continue; }
                    let slot = u.resolve_alias(i as u32);
                    if committed.contains_key(&slot) || bodies.contains_key(&slot) { continue; }
                    // Compile-time calls have no runtime launch record.
                    if matches!(f.key(), FnKey::Ctfe(_)) { ctfe += 1; continue; }
                    let n = &mut missing[phase[i]];
                    *n += 1;
                    if *n == 1 {
                        eprintln!("relax pool: called without a record: slot {slot} {} unverified={}", f.name(), f.is_unverified(Ordering::Acquire));
                    }
                    if trace_on() { trace_lookup(u, slot, "unrecorded call"); }
                }
                let [startup, later, shutdown] = missing;
                eprintln!("relax pool: calls without a record {startup} startup, {later} later, {shutdown} shutdown, {ctfe} compile-time only");
            }
        }
        self.image(ImageSource::Borrowed(u, names, None), bodies, None)
    }

    /// The pending upgrades a promotion takes now, at most `limit`. A body `promote` refuses
    /// is dropped: no generation takes it.
    fn promotable(captured: &mut Captures, burst: Burst, limit: usize,
        promote: &dyn Fn(Id, relax_pool_wire::TierVerdict) -> bool) -> Result<BTreeMap<u32, Arc<CapturedFn>>, String> {
        let Captures { bodies, demand, .. } = captured;
        let mut batch = BTreeMap::new();
        if limit == 0 { return Ok(batch); }
        let mut stored = Vec::new();
        // The call that woke the frontend may have a larger slot number
        // than all of the calls made during attachment. Serve it first.
        let urgent = match burst {
            Burst::FirstCalls(slot) => slot.filter(|s| demand.contains(s)),
            Burst::Pending => None,
        };
        let priority = urgent.iter().chain(demand.iter().filter(|&&s| Some(s) != urgent))
            .filter_map(|s| bodies.get_key_value(s));
        let rest = (burst == Burst::Pending).then(|| bodies.iter().filter(|(s, _)| !demand.contains(*s)));
        for (&slot, f) in priority.chain(rest.into_iter().flatten()) {
            let v = record::StampedFnRecord::decode_hot(&f.bytes).map_err(|e| e.to_string())?.body.verdict;
            if promote(f.family, v) {
                batch.insert(slot, f.clone());
                if batch.len() == limit { break; }
            } else {
                stored.push(slot);
            }
        }
        for slot in stored {
            bodies.remove(&slot);
            demand.remove(&slot);
        }
        Ok(batch)
    }

    /// How many pending upgrades a prewarm snapshot would take now, at most `limit`.
    ///
    /// # Safety
    /// Call off-owner with the live Unit pinned throughout the drain.
    pub unsafe fn prewarm_ready(&self, up: *mut Unit, limit: usize,
        promote: &dyn Fn(Id, relax_pool_wire::TierVerdict) -> bool) -> Result<usize, String> {
        // SAFETY: the caller keeps the Unit pinned for each background turn.
        unsafe { crate::jit::drain_pool_records(up) };
        let mut captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
        Self::promotable(&mut captured, Burst::Pending, limit, promote).map(|batch| batch.len())
    }

    /// Take a bounded proposal without consuming any pending upgrade before its commit.
    /// The selected launch supplies the real roots when the proposal is merged.
    ///
    /// # Safety
    /// Call off-owner with the live Unit pinned throughout the drain.
    pub unsafe fn prewarm_snapshot(&self, up: *mut Unit, limit: usize,
        promote: &dyn Fn(Id, relax_pool_wire::TierVerdict) -> bool) -> Result<Option<TargetPool>, String> {
        // SAFETY: the caller holds the resident through the drain.
        unsafe { self.snapshot_burst(up, Burst::Pending, limit, promote) }
    }

    /// A first call still needs recovery or a receipt. The writer checks
    /// this after a burst before retiring its first-call signal.
    pub fn post_miss_pending(&self) -> bool {
        !self.captured.lock().unwrap_or_else(|e| e.into_inner()).demand.is_empty()
    }

    /// Take only first calls. A burst of pending speculative upgrades
    /// should add no work to a demand receipt.
    ///
    /// # Safety
    /// Call off-owner with the live Unit pinned throughout the drain.
    pub unsafe fn post_miss_snapshot(&self, up: *mut Unit, limit: usize,
        promote: &dyn Fn(Id, relax_pool_wire::TierVerdict) -> bool) -> Result<Option<TargetPool>, String> {
        // SAFETY: the pinned unit's gate and its launch directory are immutable.
        let gate = unsafe { &*std::ptr::addr_of!((*up).hydrate) };
        let urgent = match (gate.first_demand(), gate.pool_bridge()) {
            (Some(crate::jit::HydrateDemand::Slot(id)), Some(b)) if (id as usize) < b.slot_count() => Some(b.physical(id)),
            _ => None,
        };
        // SAFETY: the caller holds the resident through the drain.
        unsafe { self.snapshot_burst(up, Burst::FirstCalls(urgent), limit, promote) }
    }

    unsafe fn snapshot_burst(&self, up: *mut Unit, burst: Burst, limit: usize,
        promote: &dyn Fn(Id, relax_pool_wire::TierVerdict) -> bool) -> Result<Option<TargetPool>, String> {
        let _job = crate::jit::compile_job();
        // SAFETY: the caller keeps the running unit pinned for each turn.
        unsafe { crate::jit::drain_pool_records(up) };
        let mut batch = {
            let mut captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(burst, Burst::FirstCalls(_)) {
                // SAFETY: the pinned slot table only grows. Read the atomic
                // flags on this worker, without borrowing mutable slot state.
                let calls = unsafe { crate::jit::pool_call_count(up) };
                let fns = unsafe { &*std::ptr::addr_of!((*up).fns) };
                captured.notice_calls(calls, fns);
            }
            if !captured.retry.is_empty() {
                // A busy build can outlast the first-call signal. Leave it
                // available to the idle writer behind any untried slots.
                // Keep demand visible through concurrent writer turns.
                let mut retry: Vec<_> = (0..limit.min(captured.retry.len())).filter_map(|_| {
                    let slot = captured.retry.pop_front()?;
                    (!captured.has(slot) && captured.demand.contains(&slot)).then_some((slot, false))
                }).collect();
                if !retry.is_empty() {
                    drop(captured);
                    let mut unit = StartupUnit::Background(up);
                    for (slot, busy) in &mut retry {
                        *busy = unit.turn(|u| self.recover_late(u, *slot));
                    }
                    // SAFETY: the same pinned resident owns the queued fresh builds.
                    unsafe { crate::jit::drain_pool_records(up) };
                    captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
                    for (slot, busy) in retry {
                        if captured.has(slot) || !captured.demand.contains(&slot) { continue; }
                        if busy { captured.retry.push_back(slot); } else { captured.demand.remove(&slot); }
                    }
                }
            }
            if let Burst::FirstCalls(first) = burst {
                // With a full front, a lazy call can compile instead of
                // consulting the pinned image. Keep an existing answer's
                // upgrade for the tier writer. The triggering miss always
                // goes first, even if its old directory row was refused.
                // SAFETY: this worker pins the immutable launch gate.
                let gate = unsafe { &*std::ptr::addr_of!((*up).hydrate) };
                if let Some(b) = gate.pool_bridge() {
                    let mut prior: Vec<_> = captured.demand.iter().copied().filter(|&id| Some(id) != first
                        && (id as usize) < b.slot_count() && captured.bodies.contains_key(&id)).collect();
                    if !prior.is_empty() {
                        // A mapped election can fault. Do it off the capture lock.
                        drop(captured);
                        let candidate = crate::jit::pool_demand::prelink_candidates(b);
                        prior.retain(|&id| b.installed(id).is_some() || candidate(b.physical(id)).is_some());
                        captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
                        for id in prior { captured.demand.remove(&id); }
                    }
                }
            }
            Self::promotable(&mut captured, burst, limit, promote)?
        };
        if batch.is_empty() { return Ok(None); }
        if self.target.is_some() {
            // SAFETY: this snapshot pins the unit through recovery and encoding.
            unsafe { self.upgrade_calls(up, &mut batch, burst, limit, promote) }?;
        }
        let frozen = self.image(ImageSource::Background(up, &self.captured), &batch, None)?;
        frozen.finish().map(Some)
    }

    // A first call can take a different branch next time and a new tier
    // can expose a previously inlined helper. Follow only direct calls of
    // observed parents, using the proposed code even where another tier runs.
    unsafe fn upgrade_calls(&self, up: *mut Unit, batch: &mut BTreeMap<u32, Arc<CapturedFn>>, burst: Burst, limit: usize,
        promote: &dyn Fn(Id, relax_pool_wire::TierVerdict) -> bool) -> Result<(), String> {
        use relax_pool_wire::RelocRole;
        // Preserve actual first calls. An uncalled alternative may use
        // spare room, but must never delay the call that woke the writer.
        let first_calls = matches!(burst, Burst::FirstCalls(_));
        let room = if first_calls { limit - batch.len() } else { limit };
        if room == 0 { return Ok(()); }
        // SAFETY: the snapshot pins this append-only table. Only read atomic flags here.
        let fns = unsafe { &*std::ptr::addr_of!((*up).fns) };
        let mut calls = FxHashSet::default();
        for (&slot, candidate) in batch.iter() {
            let f = &fns[slot as usize];
            if !f.is_first_by_call(Ordering::Acquire) && !f.is_ran_before(Ordering::Acquire) { continue; }
            let rec = record::StampedFnRecord::decode_hot(&candidate.bytes).map_err(|e| e.to_string())?.body;
            for r in rec.relocs.iter() {
                if matches!(r.role, RelocRole::Call | RelocRole::Body | RelocRole::Slot) {
                    let sym = rec.syms.get(r.local as usize).ok_or("missing call symbol")?;
                    if sym != record::SELF_SYM { calls.insert(sym); }
                }
            }
        }
        if calls.is_empty() { return Ok(()); }
        let mut unit = StartupUnit::Background(up);
        let bridge = unit.turn(|u| u.hydrate.pool_bridge().cloned());
        let mut targets = Vec::new();
        let mut names = calls.into_iter();
        while names.len() != 0 {
            let c = self.captured.lock().unwrap_or_else(|e| e.into_inner());
            for _ in 0..SCAN {
                let Some(sym) = names.next() else { break };
                let id = c.names.call_target(&sym).ok_or("call without a pool slot")?;
                if (!first_calls || !batch.contains_key(&id)) && !c.committed.contains_key(&id)
                    && !bridge.as_ref().is_some_and(|b| b.installed(id).is_some()) {
                    targets.push(id);
                }
            }
        }
        if targets.is_empty() { return Ok(()); }
        targets.sort_unstable();
        targets.dedup();
        // An uncalled mapped body can still serve the next launch. Check
        // its election outside the capture lock before rebuilding anything.
        if let Some(b) = bridge {
            let candidate = crate::jit::pool_demand::prelink_candidates(&b);
            targets.retain(|&id| candidate(id).is_none());
        }
        for &id in &targets {
            if !self.missing(id) { continue; }
            unit.turn(|u| {
                let Some(key) = u.published_slot_key(id) else { return };
                match key {
                    FnKey::Inst(d, _) if matches!(u.prog.def(d).kind, DefKind::Fn | DefKind::AssocFn) => {}
                    FnKey::Closure(..) | FnKey::Shim(_) => {}
                    _ => return,
                }
                Self::recover_slot(u, id, true, None);
            });
        }
        // SAFETY: the caller keeps the running unit pinned for each turn.
        unsafe { crate::jit::drain_pool_records(up) };
        // A tier upgrade can leave the incumbent in place until the next
        // burst. Install helpers before replacing that parent.
        let mut first = BTreeMap::new();
        for id in targets {
            if let Some(f) = batch.remove(&id) {
                first.insert(id, f);
            } else {
                let f = self.captured.lock().unwrap_or_else(|e| e.into_inner()).bodies.get(&id).cloned();
                let Some(f) = f else { continue };
                let v = record::StampedFnRecord::decode_hot(&f.bytes).map_err(|e| e.to_string())?.body.verdict;
                if promote(f.family, v) { first.insert(id, f); }
            }
            if first.len() == room { break; }
        }
        while batch.len() + first.len() > limit { batch.pop_last(); }
        batch.append(&mut first);
        Ok(())
    }

    /// Rebase against the latest selector, then acknowledge its actual
    /// winners. Another build of a submitted slot may have arrived meanwhile.
    pub fn publish_delta<B: pool_runtime::LiveBackend>(&self, image: &TargetPool, publisher: &pool_publish::PoolPublisher<B>,
        request: pool_publish::PublishRequest<'_>) -> pool_publish::PublishOutcome<pool_publish::Publication> {
        use pool_publish::PublishOutcome;
        if self.seal != image.recipe.seal || self.facts.abi != image.abi {
            return PublishOutcome::Failed { error: pool_pack::PoolOpError::SourceMoved, committed: None };
        }
        // The publisher checks the page, pack rows and seal under its
        // new lease before reusing this model. Never hold a recorder lock
        // across a proof check, a write or the destruction of an old model.
        let retained = self.published.lock().unwrap_or_else(|e| e.into_inner()).take();
        // A live coverage reader owns its snapshot. In that case rebase
        // normally, without copying its tables or waiting on the reader.
        let mut saved = retained.and_then(Arc::into_inner).map(Box::new);
        let result = publisher.publish_delta(request, image, &mut saved);
        if let PublishOutcome::Committed(done) = &result {
            self.acknowledge(&image.functions, done, saved);
        } else if let Some(model) = saved {
            // A fence rejection before the first election can leave the
            // previous receipt intact. A concurrent receipt takes priority.
            let model = Arc::from(model);
            let mut last = self.published.lock().unwrap_or_else(|e| e.into_inner());
            if last.is_none() { *last = Some(model); }
        }
        result
    }

    pub(super) fn acknowledge(&self, submitted: &[Arc<CapturedFn>], done: &pool_publish::Publication,
        saved: Option<Box<pool_publish::RecordedImage>>) {
        if let Some(mut model) = saved {
            model.selected = Some(done.selector.current);
            self.committed_objects(submitted, &done.report.refused, |family, id| model.winner(family, id));
            let model = Arc::from(model);
            let old = self.published.lock().unwrap_or_else(|e| e.into_inner()).replace(model);
            drop(old);
        }
        jit_obs().inc_pool_bytes(done.report.bytes_written);
    }

    /// Reuse an election only under a lease for the exact root that committed
    /// it. Do not hold the recorder lock over the reader or block a new delta.
    pub fn with_selection<T>(&self, lease: &impl relax_pool_wire::PoolLease, seal: &AppSeal,
        read: impl FnOnce(&pool_pack::IndexModel, &pool_pack::AppModel) -> T) -> Option<T> {
        let model = self.published.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
        if model.selected != Some(lease.selector().current) || *seal != self.seal { return None; }
        model.model.apps.get(&seal.key).filter(|app| app.recipe.seal == *seal)
            .map(|app| read(&model.model, app))
    }

    /// The receipt is only a writer cache. Release it between bursts or
    /// on memory pressure, retaining every unacknowledged capture.
    pub fn release_publication(&self) {
        let old = self.published.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(old);
    }

    pub(crate) fn committed_objects(&self, submitted: &[Arc<CapturedFn>], refused: &[Id],
        winner: impl Fn(Id, Id) -> Option<Id>) -> usize {
        // A refusal names the submitted encoding. Keep both stamped bodies
        // and their standalone projections dirty when either is refused.
        let refused: FxHashSet<_> = refused.iter().copied().collect();
        let resolved: FxHashMap<_, _> = submitted.iter().filter(|f| refused.is_empty()
            || !refused.contains(&f.object_id) && f.record().is_ok_and(|rec| !refused.contains(&rec.object_id)))
            .filter_map(|f| Some((f.object_id, winner(f.family, f.object_id)?))).collect();
        let stored = resolved.iter().filter(|(candidate, winner)| candidate == winner).count();
        let mut captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
        let Captures { bodies, committed, demand, .. } = &mut *captured;
        bodies.retain(|&slot, f| {
            let Some(&winner) = resolved.get(&f.object_id) else { return true };
            committed.insert(slot, winner);
            demand.remove(&slot);
            false
        });
        stored
    }

    fn image(&self, mut source: ImageSource<'_>, bodies: &BTreeMap<u32, Arc<CapturedFn>>,
        launch: Option<LaunchRoots<'_>>) -> Result<FrozenImage, String> {
        // Only an original target install copies every definition and file.
        // A delta never needs a second copy of every earlier capture.
        let target_install = self.target.is_some() && launch.is_some();
        let delta = launch.is_none();
        let desktop = self.target.is_none();
        // A delta has no roots of its own. Use a pending physical slot
        // until promotion remaps the authenticated roots.
        let LaunchRoots { main, lang, ctors, observed } = match launch {
            Some(roots) => roots,
            None => LaunchRoots { main: *bodies.keys().next().ok_or("no eligible pool builds")?, lang: None, ctors: &[], observed: &[] },
        };
        let stream = source.stream();
        let (extent, verbose, offline, gate) = source.turn(|u, _| {
            if u.prog.has_edit_versions() { return Err("unobserved or stale target launch".to_string()); }
            Ok((u.fns.len(), u.session.options.verbose, u.cache_target_only, u.hydrate.clone()))
        })?;
        let precompile = offline && desktop;
        // What a body only copied from needs no slot where the image's dictionary names it.
        let stored = gate.pool_bridge().filter(|_| delta && desktop).and_then(|b| b.ready_arena());
        let mut start = verbose.then(std::time::Instant::now);
        let mut lap = || lap_ms(&mut start);
        // Everything the bodies name, and what that names. A full install
        // keeps dense slot tables. Deltas can name only a handful of slots
        // in a large resident, and packed bodies exist only in a full install.
        let mut slots = if delta { Vec::new() } else { vec![false; extent] };
        let mut selected = BTreeSet::new();
        let mut include = |slot: u32| {
            if delta { selected.insert(slot); } else { slots[slot as usize] = true; }
        };
        let mut executable = if delta { Vec::new() } else { vec![None; extent] };
        if bodies.last_key_value().is_some_and(|(&slot, _)| slot as usize >= extent) {
            return Err("invalid pool body slot".into());
        }
        let packed = stream.into_iter().flat_map(|s| s.placed.bodies.iter());
        let entries = bodies.iter().map(|(&id, f)| (id, &f.sym.0, &f.family.0))
            .chain(packed.clone().map(|(id, f)| (*id, f.owner(), f.family())));
        source.each(entries, |u, names, (slot, sym, family)| {
            if !delta {
                let row = executable.get_mut(slot as usize).ok_or("invalid pool body slot")?;
                if row.replace((sym, family)).is_some() { return Err("duplicate packed slot".into()); }
            }
            include(slot);
            if let Some(aliases) = u.aliased_by.get(&slot) {
                for &alias in aliases {
                    if alias as usize >= extent { continue; }
                    let r = TypeEncoder { front: false, names, recorder: self }.slot(u, alias).ok_or("unsupported alias")?;
                    if names.arena.alias(r) != Some(names.slots[&slot]) {
                        return Err("pool alias changed after capture".into());
                    }
                    include(alias);
                }
            }
            Ok(())
        })?;
        let executable_of = |slot: u32| if delta { bodies.get(&slot).map(|f| (f.sym, f.family)) } else {
            executable[slot as usize].map(|(sym, family)| (Id(*sym), Id(*family)))
        };
        let n = source.read(|names| names.arena.len());
        let slot_of = |sym: &Id| source.read(|names| names.slot_for(sym))
            .filter(|&id| (id as usize) < extent).ok_or("pool symbol without a slot");
        // A spilled body keeps its descriptors in the dictionary instead.
        let resolve = |id: &Id| match source.read(|names| names.symbols.get(id).map(|d| d.map(|d| d.into_owned())))
            .map_err(|_| "invalid spilled pool descriptor")? {
            Some(desc) => Ok(Ok(desc)),
            None => slot_of(id).map(Err),
        };
        let mut symbols = FxHashMap::default();
        let mut used = FxHashSet::default();
        let mut images = Vec::new();
        // A complete streamed install closes its graph on the workers.
        let closed = stream.filter(|_| precompile && !delta && bodies.is_empty()).map(|s| s.placed.bodies.as_slice());
        if stream.is_some() && closed.is_none() {
            let count = source.read(|names| names.images.mapped.len() + names.images.pending.len());
            used.reserve(count);
            images.reserve(count);
        }
        let mut baked = pool_data::BakedRefs::default();
        let mut todo = Vec::new();
        let mut makers: FxHashMap<Id, BTreeSet<Id>> = FxHashMap::default();
        let (mut baseline, mut pgo) = (0, 0);
        let mut found = Vec::new();
        if let Some(bodies) = closed {
            let reached = source.read(|names| names.reach(bodies, extent))?;
            for (slot, _) in reached.slots.iter().enumerate().filter(|(_, &used)| used) { include(slot as u32); }
            baseline = bodies.len();
            (found, images, makers) = (reached.symbols, reached.images, reached.makers);
        }
        for (_, f) in packed.filter(|_| closed.is_none()) {
            baseline += 1;
            for id in f.refs() {
                if symbols.contains_key(&id) { continue; }
                match resolve(&id)? {
                    Ok(desc) => {
                        symbols.insert(id, desc);
                        todo.push(id);
                    }
                    Err(slot) => include(slot),
                }
            }
            for id in f.inputs() { include(slot_of(&id)?); }
            for table in f.makers() { makers.entry(table).or_default().insert(Id(*f.owner())); }
        }
        visit_captures(bodies.values(), offline, |f| {
            for (id, desc) in &f.symbols {
                if let Some(old) = symbols.get(id) {
                    if old != desc { return Err("conflicting pool symbols".into()); }
                } else {
                    symbols.insert(*id, desc.clone());
                    todo.push(*id);
                }
            }
            let rec = record::StampedFnRecord::decode_hot(&f.bytes).map_err(|e| e.to_string())?.body;
            match rec.verdict.rank {
                relax_pool_wire::TierRank::O3Baseline | relax_pool_wire::TierRank::O3Full => baseline += 1,
                relax_pool_wire::TierRank::O3Pgo => pgo += 1,
                _ => {}
            }
            for id in rec.syms.iter() {
                if symbols.contains_key(&id) { continue; }
                match resolve(&id)? {
                    Ok(desc) => {
                        symbols.insert(id, desc);
                        todo.push(id);
                    }
                    Err(slot) => include(slot),
                }
            }
            for read in f.certificate().map_err(|e| e.to_string())?.reads() {
                if let pool_cert::Subject::Code(sym) | pool_cert::Subject::InlineOnly(sym) = read.subject {
                    let id = slot_of(&sym)?;
                    if read.proof_input().is_none_or(|id| !precompile && stored.is_none_or(|a| a.lookup(&id).is_none())) { include(id); }
                    if read.kind == pool_cert::ReadKind::VtableMaker {
                        makers.entry(read.context).or_default().insert(sym);
                    }
                }
            }
            Ok(())
        })?;
        let bodies_ms = lap();
        while let Some(sym) = todo.pop() {
            let desc = &symbols[&sym];
            if let Some(slot) = code_slot(desc) { include(slot_of(slot)?); }
            let Some(id) = desc.storage() else { continue };
            if let Some(old) = source.read(|names| names.baked.get(&id).copied()) {
                if !delta { return Err("baked reference requires its launch image".into()); }
                if baked.insert(id, old).is_none() && old.vtable {
                    let all = makers.entry(id).or_default();
                    source.read(|names| all.extend(names.vtables.get(&id).into_iter().flat_map(|v| &v.late)));
                    for maker in all.iter() { include(slot_of(maker)?); }
                }
                continue;
            }
            if !used.insert(id) { continue; }
            let image = source.read(|names| names.images.get(&id).map(|image| image.map(|v| v.into_owned())))
                .map_err(|e| e.to_string())?.ok_or("pool data without an image")?;
            if let Some(vtable) = &image.meta.vtable {
                let all = makers.entry(id).or_default();
                all.extend(vtable.makers.iter().copied());
                source.read(|names| all.extend(names.vtables.get(&id).into_iter().flat_map(|v| &v.late)));
                for maker in all.iter() { include(slot_of(maker)?); }
            }
            let record = record::DataRecord::decode_hot(&image.bytes).map_err(|e| e.to_string())?;
            for id in record.syms.iter().filter(|id| *id != record::SELF_SYM).chain(image.meta.vtable.iter().map(|v| v.made)) {
                if symbols.contains_key(&id) { continue; }
                match resolve(&id)? {
                    Ok(desc) => {
                        symbols.insert(id, desc);
                        todo.push(id);
                    }
                    Err(slot) => include(slot),
                }
            }
            images.push((id, image));
        }
        drop(used);
        let data_ms = lap();
        // An unresolved cold function has a structural key and a thunk. It may
        // never stand in for the actual executable of a compulsory root.
        let roots = ctors.iter().copied().chain(lang).chain([main]).chain(observed.iter().copied());
        source.each(roots, |u, _, slot| {
            if slot as usize >= extent { return Err(format!("invalid launch slot {slot}")); }
            if executable_of(u.resolve_alias(slot)).is_none() {
                return Err(format!("missing launch body {slot} {}", u.fns[slot as usize].name()));
            }
            include(slot);
            Ok(())
        })?;
        // An alias can be the only reference to an unresolved physical
        // slot. Aliases never chain.
        let mut used_slots: Vec<_> = if delta { selected.into_iter().collect() } else {
            slots.iter().enumerate().filter_map(|(slot, &used)| used.then_some(slot as u32)).collect()
        };
        let mut targets = Vec::new();
        source.rows(&used_slots, precompile, |u, _, &slot| Ok(u.fns[slot as usize].alias_of()), |_, _, _, physical| {
            if let Some(physical) = physical {
                if physical as usize >= extent { return Err("pool alias changed after capture".into()); }
                if delta || !std::mem::replace(&mut slots[physical as usize], true) { targets.push(physical); }
            }
            Ok(())
        })?;
        if !targets.is_empty() {
            used_slots.extend(targets);
            used_slots.sort_unstable();
            used_slots.dedup();
        }
        let mut bound = Vec::with_capacity(used_slots.len());
        let mut canonical = Ordinals::new(used_slots.len(), n);
        source.rows(&used_slots, precompile, |u, names, &slot| {
            let r = *names.slots.get(&slot).ok_or("unnamed pool slot")?;
            let f = &u.fns[slot as usize];
            let unchanged = match names.arena.alias(r) {
                Some(target) => f.alias_of().and_then(|id| names.slots.get(&id)) == Some(&target),
                None => f.alias_of().is_none(),
            };
            if f.patch_gen() != 0 || f.meta().build_err.is_some() || !unchanged {
                return Err("changed pool binding".into());
            }
            if r.index() >= n { return Err("pool slot changed identity".into()); }
            Ok(r)
        }, |u, names, &slot, r| {
            let f = &u.fns[slot as usize];
            // Only a missing executable can require a second walk. A
            // complete installation already has every selected family.
            if precompile && self.graph.is_some() && executable_of(slot).is_none() && f.alias_of().is_none() {
                names.measured_family(u, slot, names.arena.sym(r), names.arena.mode(r), self.facts.abi)?;
            }
            let next = canonical.after(r);
            if *next == 0 {
                bound.push((slot, r));
                *next = bound.len() as u32;
            }
            let first = bound[*next as usize - 1].0;
            // The measured stream already owns the family of every emitted body.
            let family = |id| executable_of(id).map(|(_, key)| key).or_else(|| names.families.get(&id).copied());
            if first != slot && (family(first) != family(slot)
                || u.fns[first as usize].key() != f.key()) {
                return Err("conflicting structural function".into());
            }
            Ok(())
        })?;
        // A streamed install has no resident slot numbers. Stabilize the
        // physical rows before deriving any recipe ordinal. This keeps
        // unchanged code, labels and proofs in runs across edited walks.
        if precompile && stream.is_some() {
            let mut keyed = source.read(|names| pool_pack::map_data(&bound, |_, &(slot, r)|
                Ok::<_, WireError>((names.arena.alias(r).is_some(), names.arena.sym(r), slot, r)))).map_err(|e| e.to_string())?;
            pool_pack::sort_rows(&mut keyed, pool_pack::pack_workers(), |a, b| (a.0, a.1).cmp(&(b.0, b.1)));
            bound = keyed.into_iter().map(|(.., slot, r)| (slot, r)).collect();
            for (next, &(_, r)) in (1..).zip(&bound) { *canonical.after(r) = next; }
        }
        let ordinal_in = |names: &Names, id: u32| names.slots.get(&id).and_then(|r| canonical.get(*r)).map(u64::from)
            .ok_or_else(|| format!("unbound target slot {id}"));
        let ordinal = |id: u32| source.read(|names| ordinal_in(names, id));
        let stream = |ids: &[u32]| ids.iter().copied().map(ordinal).collect::<Result<Vec<_>, _>>();
        let mut recipe = pool_pack::RecipeSpec { seal: self.seal, entry: ordinal(lang.unwrap_or(main))?,
            main: ordinal(main)?, lang_item: lang.map(ordinal).transpose()?, ctors: stream(ctors)?, startup: stream(observed)?,
            cold: vec![], order: vec![], data: vec![], statics: vec![], vtables: vec![] };
        // Constructors are an invocation stream. Only execution observations
        // are a set, ordered by first execution in this startup window.
        let mut ordered = vec![false; bound.len()];
        recipe.startup.retain(|&n| !std::mem::replace(&mut ordered[n as usize], true));
        let mut order = Vec::with_capacity(bound.len());
        order.extend_from_slice(&recipe.startup);
        let mut launch = vec![false; bound.len()];
        for n in recipe.startup_slots() {
            launch[n as usize] = true;
            if precompile && !std::mem::replace(&mut ordered[n as usize], true) { order.push(n); }
        }
        // Group likely callees in the same packs as launch roots. Only
        // placement and prefetch use this order, never the observed prefix.
        if precompile {
            source.turn(|u, names| {
                let mut cursor = 0;
                while let Some(&n) = order.get(cursor) {
                    cursor += 1;
                    let id = u.resolve_alias(bound[n as usize].0);
                    let physical = ordinal_in(names, id)?;
                    if !std::mem::replace(&mut ordered[physical as usize], true) { order.push(physical); }
                    for &call in u.fns[id as usize].meta().calls.iter() {
                        let child = ordinal_in(names, call)?;
                        if !std::mem::replace(&mut ordered[child as usize], true) { order.push(child); }
                    }
                }
                Ok::<_, String>(())
            })?;
        }
        recipe.order = order;
        for n in 0..bound.len() {
            // Static prediction ends at the direct call graph. An address
            // taken by a data item can be called, but is no startup hint.
            if !precompile && !ordered[n] { recipe.order.push(n as u64); }
            if !launch[n] { recipe.cold.push(n as u64); }
        }
        let roots_ms = lap();
        // Function, type and closure identities encode their complete paths.
        // A separate definition row is needed when a descriptor or native
        // entry names a path by digest.
        let mut defs = FxHashSet::default();
        let mut labels = Vec::with_capacity(bound.len());
        let mut unbuilt = Vec::new();
        source.each(images.iter_mut().filter(|(_, image)| image.meta.vtable.is_some()), |u, names, (id, image)| {
            if names.queued.get(id).is_some_and(|&s| u.syms.is_made(Sym::new(s))) { image.meta.owner = pool_data::Owner::MadeVtable; }
            Ok(())
        })?;
        let rebind = desktop.then_some((self.facts.abi, self.facts.environment));
        // The launch image keeps the rows of its own vtables. The delta only adds makers to them.
        let added = baked.iter().filter(|(_, old)| old.vtable)
            .filter_map(|(id, _)| Some((*id, makers.remove(id)?.into_iter().collect()))).collect();
        // The data tables need neither the owner nor the recorder.
        let (labeled, tables) = crate::pool::scope(|scope| {
            let tables = scope.spawn(move || {
                found.extend(symbols);
                Tables::new(images, found, makers, rebind)
            });
            let row = |u: &Unit, names: &Names, (slot, r): (u32, SymRef)| {
                let mut entry = None;
                if !target_install {
                    if let FnKey::Inst(d, _) = u.fns[slot as usize].key() {
                        if native_entry(u, *d) { entry = Some(*names.by_def.get(d).ok_or("unnamed native entry")?); }
                    }
                }
                // An alias keeps its own identity and ordinal, but election and
                // UpgradeExact must prove the same executable as its physical slot.
                let physical = u.resolve_alias(slot);
                if physical as usize >= extent { return Err("pool alias changed after capture".into()); }
                let (family, missing) = match executable_of(physical) {
                    Some((sym, family)) if sym == names.arena.sym(names.arena.resolve(r)) => (family, None),
                    Some(_) => return Err("pool slot changed identity".into()),
                    // The dense table already knows which physical bindings
                    // have no code. Only those need another installer wave.
                    None => (*names.families.get(&physical).ok_or("pool slot without a family")?, Some(physical)),
                };
                Ok::<_, String>(((r, family, names.label(u, slot)), missing, entry))
            };
            let mut add = |(label, missing, entry)| {
                labels.push(label);
                if precompile { unbuilt.extend(missing); }
                defs.extend(entry);
            };
            let labeled = source.rows(&bound, precompile, |u, names, &slot| row(u, names, slot), |_, _, _, found| { add(found); Ok(()) });
            (labeled, tables.join())
        });
        labeled?;
        let tables = tables.map_err(|_| "pool table worker failed")??;
        // Copy a full install's prefix in slices: further interning between
        // them cannot change its child indices. A delta pins only its closure.
        let arena = if precompile && source.stream().is_some() && self.seal.key.profile_digest != pool_publish::release_profile() {
            // Certification hands the writer the entire arena.
            pool_symbols::FrozenSymbols::default()
        } else if delta {
            let roots = labels.iter().map(|&(r, ..)| r).collect();
            pool_symbols::FrozenSymbols::select(roots, |r| source.read(|names| names.arena.pin(r)))
        } else {
            let mut arena = pool_symbols::FrozenSymbols::with_capacity(n);
            for start in (0..n).step_by(SCAN) {
                source.read(|names| arena.extend_to(&names.arena, n.min(start + SCAN)));
            }
            arena
        };
        let mut rows = Vec::new();
        let identities_ms = lap();
        let Tables { data, objects, descriptors, defs: named, files, statics, vtables, plain } = tables;
        (recipe.statics, recipe.vtables, recipe.data) = (statics, vtables, plain);
        defs.extend(named);
        if target_install {
            // Build the set outside the recorder lock.
            defs.extend(source.read(|names| names.defs.keys().copied().collect::<Vec<_>>()));
        }
        for id in defs {
            rows.push(source.read(|names| {
                let bytes = names.defs.get(&id).ok_or("missing pool definition")?;
                dictionary_row(dictionary::DEF, id, bytes)
            })?);
        }
        let paths = source.read(|names| names.files.iter()
            .filter_map(|(&file, &id)| id.filter(|id| target_install || files.contains(id)).map(|id| (file, id)))
            .collect::<Vec<_>>());
        source.each(paths.into_iter(), |u, _, (file, id)| {
            let path = u.prog.file_paths.get(file as usize).ok_or("missing pool file path")?;
            rows.push(file_row(id, path)?);
            Ok(())
        })?;
        // Background turns release the owner, which can apply an edit.
        if source.turn(|u, _| u.prog.has_edit_versions()) { return Err("stale target launch".into()); }
        let mut image = TargetPool { abi: self.facts.abi, recipe, bindings: Vec::new(), checked: Default::default(),
            functions: bodies.values().cloned().collect(), data };
        image.checked.baked = baked;
        image.checked.makers = added;
        image.checked.global = self.graph.as_ref().filter(|_| desktop).map(|g| g.global);
        if verbose {
            eprintln!("relax pool: freeze ms bodies {bodies_ms:.1}, data {data_ms:.1}, roots {roots_ms:.1}, labels {identities_ms:.1}, symbols {:.1}", lap());
        }
        let counts = verbose.then_some((baseline, pgo));
        unbuilt.sort_unstable();
        unbuilt.dedup();
        Ok(FrozenImage { image, arena, labels, unbuilt, rows, objects, symbols: descriptors, counts })
    }
}

/// Why a worker of a snapshot stopped.
struct Failed(String);

impl From<WireError> for Failed {
    fn from(e: WireError) -> Self { Self(e.to_string()) }
}

/// The initializers and descriptors of an image in wire order, with the names they need.
struct Tables {
    data: Vec<(Vec<u8>, bool)>,
    objects: Vec<(Id, pool_data::DataMeta)>,
    descriptors: Vec<(Id, Desc)>,
    defs: FxHashSet<Id>,
    files: FxHashSet<Id>,
    statics: Vec<Id>,
    vtables: Vec<Id>,
    plain: Vec<Id>,
}

impl Tables {
    fn new(mut images: Vec<(Id, Image)>, mut descriptors: Vec<(Id, Desc)>, mut makers: FxHashMap<Id, BTreeSet<Id>>,
        rebind: Option<(Id, Id)>) -> Result<Self, String> {
        crate::pool::scope(|scope| {
            let described = scope.spawn(move || {
                let (mut defs, mut files) = (FxHashSet::default(), FxHashSet::default());
                for (_, desc) in &mut descriptors {
                    match desc {
                        Desc::ThreadLocal(t) => { defs.insert(t.def); }
                        Desc::Foreign(i) | Desc::Missing(i) => {
                            defs.insert(i.def);
                            if let Some((abi, environment)) = rebind { i.rebind(abi, environment)?; }
                        }
                        Desc::Site { file, .. } => { files.insert(*file); }
                        _ => {}
                    }
                }
                Ok::<_, String>((descriptors, defs, files))
            });
            // Walk references by identity, then put the closed graph in wire order once.
            pool_pack::sort_rows(&mut images, pool_pack::pack_workers(), |a, b| a.0.cmp(&b.0));
            let (mut data, mut objects) = (Vec::with_capacity(images.len()), Vec::with_capacity(images.len()));
            let (mut statics, mut vtables, mut plain) = (Vec::new(), Vec::new(), Vec::new());
            for (id, Image { bytes, mut meta }) in images {
                if let Some(vtable) = &mut meta.vtable {
                    vtable.makers = makers.remove(&id).unwrap_or_default().into_iter().collect();
                }
                let static_item = meta.owner == pool_data::Owner::Static;
                if static_item { statics.push(id); }
                else if meta.vtable.is_some() { vtables.push(id); }
                else { plain.push(id); }
                objects.push((id, meta));
                data.push((bytes, static_item));
            }
            let (descriptors, mut defs, files) = described.join().map_err(|_| "pool descriptor worker failed")??;
            defs.extend(&statics);
            Ok(Self { data, objects, descriptors, defs, files, statics, vtables, plain })
        })
    }
}

/// A symbol that requires a physical function binding.
fn code_slot(desc: &Desc) -> Option<&Id> {
    match desc {
        Desc::Thunk(slot) | Desc::TierRec { slot, .. } => Some(slot),
        _ => None,
    }
}

impl Dictionary<'_> {
    /// The image of every object named since the last call, and of those they name. The first
    /// failure, after all the others are in.
    fn take_images(&self) -> Result<(), String> {
        let mut failed = None;
        let previous = self.names.borrow().origin;
        loop {
            let Some(PendingImage { id, root, sym, tls }) = self.names.borrow_mut().pending.pop() else { break };
            self.names.borrow_mut().origin = Some(StorageOrigin { root, parent: if tls { root } else { id }, ordinal: 0, lowering: None });
            if let Err(e) = self.image(id, sym, tls, None).and_then(|image| self.names.borrow_mut().store_image(id, image)) {
                failed.get_or_insert_with(|| format!("target data {sym}: {e}"));
            }
        }
        self.names.borrow_mut().origin = previous;
        failed.map_or(Ok(()), Err)
    }

    /// The family key of every slot named since the last call. One that has none names no code.
    fn key_slots(&self, cache: &mut Cache) -> Result<(), String> {
        loop {
            let Some(slot) = self.names.borrow_mut().unkeyed.pop() else { return Ok(()) };
            if self.known_family(slot).is_some() { continue; }
            let (sym, mode) = self.slot_sym(slot).ok_or("pool slot identity")?;
            if self.u.fns[slot as usize].alias_of().is_some() { continue; }
            let own = self.own_inputs(cache, slot).ok_or("pool slot inputs")?;
            let family = pool_cert::fn_code_key(&sym, &own, &self.abi(), mode).map_err(|e| format!("{e:?}"))?;
            self.note_family(slot, family);
        }
    }
}

/// What a capture needs of `build` and no name for. Before the dictionary's lock.
fn capture_facts(u: &Unit, build: &UnlinkedBuild<'_>, front: bool) -> Result<pool_capture::Facts, String> {
    check_relocs(u, build, front)?;
    pool_capture::Facts::take(u, build).map_err(|e| format!("{e:?}"))
}

/// `front`: on a worker, beside an owner that may be placing a thread-local.
fn check_relocs(u: &Unit, build: &UnlinkedBuild<'_>, front: bool) -> Result<(), String> {
    let mut tls = TlsRelocs::default();
    for r in build.relocs {
        match r.target {
            Reloc::TlsKey => tls.key = true,
            Reloc::TlsSlow => tls.slow = true,
            Reloc::Body(_) if u.cache_target_only => return Err("target dispatch bypass".into()),
            _ => {}
        }
        if let Reloc::Sym(s) = r.target {
            match u.syms.kind_ref(s.id) {
                // TlsAddr adds this zero offset to the block obtained via TlsKey and TlsSlow.
                Some(SymKind::Rt("tls_base")) => {
                    if s != u.rs.tls_base || r.kind != RelocKind::Pool64 || u.syms.value(s) != 0 {
                        return Err("invalid TLS base offset".into());
                    }
                    tls.block = true;
                }
                Some(SymKind::Rt(_)) if !u.cache_target_only && u.syms.value(Sym::new(s.id)) == 0 => return Err("runtime symbol without an address".into()),
                Some(SymKind::Static(_) | SymKind::Rw(_)) => tls.block = true,
                Some(SymKind::ThreadLocal(d)) => {
                    let place = if front { u.front.tls.get(d) } else { u.tls_places.get(d).copied() }.ok_or("unplaced TLS")?;
                    if place.sym != s { return Err("TLS symbol mismatch".into()); }
                    tls.block |= !place.fixed;
                }
                _ => {}
            }
        }
    }
    if !tls.complete(true) { return Err("incomplete TLS relocation set".into()); }
    Ok(())
}

impl Dictionary<'_> {
    fn prepare(&self, cache: Option<&mut Cache>, build: &UnlinkedBuild<'_>, facts: pool_capture::Facts) -> Result<pool_capture::Prepared, String> {
        let u = self.u;
        let owner = self.slot_sym(build.slot).ok_or_else(|| format!("unsupported target function identity: {}", match u.fns[build.slot as usize].key() {
            FnKey::Inst(..) => "instance",
            FnKey::Shim(_) => "shim",
            FnKey::Closure(file, expr, _) if u.tcx.coroutines.contains(&(*file, *expr)) => "coroutine",
            FnKey::Closure(..) => "closure",
            FnKey::Glue(g, _) if crate::jit::is_drop_plan_glue(*g) => "drop plan",
            FnKey::Glue(..) => "glue",
            FnKey::Plain(_) => "unverified twin",
            FnKey::Ctfe(_) => "constant evaluation twin",
            FnKey::Sandbox(_) => "sandboxed twin",
        }))?;
        // The owner has just been interned. Both its family and its DAG
        // ask for the same scope, already indexed by the dense slot table.
        let scope = |sym| {
            let names = self.names.borrow();
            if sym != owner.0 { return names.scope(&sym); }
            let r = names.slots.get(&build.slot)?;
            names.scopes.get(r.index())?.as_deref().copied()
        };
        let measured = self.recorder.graph.as_ref().filter(|_| u.cache_target_only && self.recorder.target.is_none())
            .map(|graph| pool_capture::Measured { graph, scope: &scope });
        pool_capture::prepare_fn(cache, u, build, facts, self, owner, measured).map_err(|e| format!("{e:?}"))
    }
}

/// Run against the attached CodeDB fixture, which forbids unsafe code.
#[cfg(test)]
pub(crate) fn test_sparse_prewarm(u: &mut Unit, bytes: &[u8]) {
    use crate::owner::{self, Class};
    use std::sync::atomic::Ordering::SeqCst;
    let launch = &u.hydrate.pool_bridge().unwrap().boot.launch;
    let index = relax_pool_wire::index::Index::decode(bytes, launch.index, &relax_pool_wire::NeverCancel).unwrap();
    let app = index.app(launch.seal.key).unwrap();
    let expected = (3..131).collect::<Vec<u32>>();
    let missing: Vec<_> = expected.iter().map(|&id| index.binding(&app, id as u64).unwrap()).collect();
    let recorder = PoolRecorder::new(&u.prog, None, launch.seal, &BTreeSet::new(), &[], Default::default()).unwrap();
    let up = u as *mut Unit;
    let run = |count, pause: &(dyn Fn() -> Result<bool, &'static str> + Sync)| {
        // SAFETY: this test pins the attached Unit for the synchronous prewarm.
        unsafe { recorder.prewarm_slots(up, &missing[..count], pause) }
    };
    let before = jit_obs().snapshot().counters;
    assert!(matches!(run(missing.len(), &|| Err("cancelled")), Err(PrewarmSlotError::Paused("cancelled"))));
    let was_quitting = crate::jit::QUIT_SEEN.swap(true, SeqCst);
    let stopped = run(missing.len(), &|| Ok(false));
    crate::jit::QUIT_SEEN.store(was_quitting, SeqCst);
    assert!(matches!(stopped, Err(PrewarmSlotError::Paused("pool prewarm stopped during shutdown"))));
    let building = std::sync::atomic::AtomicBool::new(false);
    assert!(matches!(run(missing.len(), &|| Ok(building.swap(true, SeqCst))), Err(PrewarmSlotError::Paused(_))));
    assert_eq!(jit_obs().snapshot().counters.slots_bound, before.slots_bound);
    let mut invalid = missing[0];
    invalid.fn_code_key = Id::ZERO;
    // SAFETY: the same pinned fixture, with an unrecognized physical family.
    let result = unsafe { recorder.prewarm_slots(up, &[invalid], &|| Ok(false)) };
    assert!(matches!(result, Err(PrewarmSlotError::Failed(_))));

    // Queue ordinary program work and then a main request just after
    // accepting a commit. Neither may wait for even one background bind.
    let tid = crate::os::thread::current();
    for main in [false, true] {
        let bound = jit_obs().snapshot().counters.slots_bound;
        let (send, received) = std::sync::mpsc::channel();
        *owner::PICKED_TEST.lock().unwrap() = Some((tid, Box::new(move || {
            *owner::PICKED_TEST.lock().unwrap() = Some((tid, Box::new(move || {
                std::thread::spawn(move || {
                    let old = main.then(|| crate::jit::MAIN_TID.swap(crate::os::thread::current(), SeqCst));
                    owner::post_queued(Class::Program, move || send.send(jit_obs().snapshot().counters.slots_bound).unwrap());
                    if let Some(old) = old { crate::jit::MAIN_TID.store(old, SeqCst); }
                }).join().unwrap();
                assert!(owner::program_waiting());
                if main { assert!(owner::main_waiting()); }
            })));
        })));
        let pause = || {
            assert!(!owner::is_owner());
            Ok(jit_obs().snapshot().counters.slots_bound > bound)
        };
        let offset = (bound - before.slots_bound) as usize;
        // SAFETY: pinned by the same fixture for the remaining chunked work.
        let result = unsafe { recorder.prewarm_slots(up, &missing[offset..], &pause) };
        assert!(matches!(result, Err(PrewarmSlotError::Paused(_))));
        assert_eq!(received.try_recv().unwrap(), bound);
        let partial = jit_obs().snapshot().counters.slots_bound - bound;
        assert!((1..=16).contains(&partial));
        let end = offset + Unit::POOL_BIND_BATCH;
        assert_eq!(run(end, &|| Ok(false)).unwrap(), expected[..end]);
        let after = jit_obs().snapshot().counters;
        assert_eq!(after.sparse_defs_indexed, before.sparse_defs_indexed);
        assert_eq!(after.keys_decoded - before.keys_decoded, end as u64);
        assert_eq!(after.slots_bound - before.slots_bound, end as u64);
    }

    for count in [32, 64, 128, 128] {
        assert_eq!(run(count, &|| Ok(false)).unwrap(), expected[..count]);
        let after = jit_obs().snapshot().counters;
        assert_eq!(after.sparse_defs_indexed, before.sparse_defs_indexed);
        assert_eq!(after.keys_decoded - before.keys_decoded, count as u64);
        assert_eq!(after.slots_bound - before.slots_bound, count as u64);
    }

    // Repeat the projected slots through a whole device-sized burst.
    // Even an entirely named burst must give the budget a turn per chunk.
    let rows: Vec<_> = missing.iter().copied().cycle().take(2048).collect();
    let before = jit_obs().snapshot().counters;
    let turns = std::sync::atomic::AtomicUsize::new(0);
    let ready = || {
        assert!(!owner::is_owner());
        turns.fetch_add(1, SeqCst);
        Ok(false)
    };
    // SAFETY: the same attached Unit is pinned through the full replay.
    let roots = unsafe { recorder.prewarm_slots(up, &rows, &ready) }.unwrap();
    assert!(turns.load(SeqCst) >= rows.len().div_ceil(Unit::POOL_BIND_BATCH));
    assert!(roots.iter().eq(expected.iter().cycle().take(rows.len())));
    let after = jit_obs().snapshot().counters;
    assert_eq!(after.sparse_defs_indexed, before.sparse_defs_indexed);
    assert_eq!(after.keys_decoded, before.keys_decoded);
    assert_eq!(after.slots_bound, before.slots_bound);
}

#[cfg(test)]
mod pool_tests {
    use super::*;
    use crate::codegen_id::{self, TargetKeyOverride};
    use crate::owner::{call, Class};
    use relax_pool_wire::NeverCancel;

    #[test]
    fn ordinals_take_a_dense_table_only_for_a_good_part_of_the_arena() {
        let mut arena = SymArena::default();
        let rows: Vec<_> = (0..64u8).map(|i|
            arena.intern(Id([1; 32]), Node::Instance { def: DefBytes(vec![i].into()), args: vec![] }).unwrap()).collect();
        for (bound, dense) in [(1, false), (7, false), (8, true), (64, true)] {
            let mut ordinals = Ordinals::new(bound, arena.len());
            assert_eq!(matches!(ordinals, Ordinals::Dense(_)), dense);
            for (next, &r) in (1..).zip(rows.iter().rev().take(bound)) {
                assert_eq!(std::mem::replace(ordinals.after(r), next), 0);
            }
            let found: Vec<_> = rows.iter().rev().map_while(|&r| ordinals.get(r)).collect();
            assert_eq!(found, (0..bound as u32).collect::<Vec<_>>());
            assert_eq!(rows.iter().filter(|&&r| ordinals.get(r).is_some()).count(), bound);
        }
    }

    #[test]
    fn desktop_pool_prepares_drops_of_escaping_values_only() {
        isolated_test!(desktop_pool_prepares_drops_of_escaping_values_only);
        use crate::jit;
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = jit::tests::unit_of("desktop_drop", r#"#![no_std]
            #[lang = "drop"] pub trait Drop { fn drop(&mut self); }
            pub struct Token(*mut u64);
            pub struct Owner(Token);
            #[inline(never)] pub fn notify(ptr: *mut u64) { unsafe { *ptr = 37; } }
            impl Token { #[inline(never)] fn release(&mut self) { notify(self.0); } }
            impl Drop for Token { #[inline(never)] fn drop(&mut self) { self.release(); notify(self.0); } }
            pub fn token(ptr: *mut u64) -> Token { Token(ptr) }
            pub fn make(ptr: *mut u64) -> Owner { Owner(token(ptr)) }
            pub fn temporary(ptr: *mut u64) { let _local = token(ptr); }
            pub struct Shared<T>(*mut T, bool);
            #[inline(never)] fn free<T>(_: *mut T) {}
            #[inline(never)] fn inspect<T>(_: *mut T, _: bool) {}
            #[inline] fn last(_: *mut u64) -> bool { false }
            fn addr(p: *mut u64) -> usize { p as usize }
            impl<T> Drop for Shared<T> {
                #[inline(never)] fn drop(&mut self) {
                    if self.1 { free(self.0) } else { inspect(self.0, last(self.0 as *mut u64) && addr(self.0 as *mut u64) != 0) }
                }
            }
            pub fn shared(ptr: *mut u64) -> Shared<u64> { Shared(ptr, false) }
            pub enum Maybe<T> { Some(T), None }
            pub fn take(m: Maybe<Token>, ptr: *mut u64) -> Token { match m { Maybe::Some(t) => t, Maybe::None => token(ptr) } }
        "#, &["token", "make", "temporary", "notify", "shared", "take", "last", "addr"], false);
        let &[token, make, temporary, notify, shared, take, last, addr] = ids.as_slice() else { unreachable!() };
        call(Class::Program, || {
            let FnKey::Inst(def, _) = *u.fns[token as usize].key() else { unreachable!() };
            let ty = u.tcx.fn_sig(&u.prog, def).unwrap().ret;
            let glue = u.fn_id(FnKey::Glue(jit::GLUE_DROP, ty));
            let mut work = DesktopCalls::default();
            let mut calls = Vec::new();
            work.edge(&u, temporary, glue, Edge::Call, true, &mut calls);
            assert_eq!(work.pending(), 0, "an unrelated local remains lazy");
            work.edge(&u, make, glue, Edge::Call, true, &mut calls);
            assert!(work.direct(glue));
            work.edge(&u, token, glue, Edge::Call, true, &mut calls);
            assert_eq!(work.pending(), 1, "the owner and its field share the same drop");
            let drain = |u: &mut Unit, work: &mut DesktopCalls| {
                let mut out = Vec::new();
                let mut left = work.pending();
                while work.more(0, left) { out.extend(work.batch(u, 0, &mut left)); }
                out
            };
            calls.extend(drain(&mut u, &mut work));
            assert_eq!(calls, [glue]);
            // SAFETY: this test pins the fixture on the owner. Its
            // compiled functions are inspected without executing them.
            unsafe { jit::compile_slot(&mut *u, glue); }
            let calls = drain(&mut u, &mut work);
            assert_eq!(calls.len(), 1, "the generated glue reaches Drop::drop");
            let dtor = calls[0];
            assert!(work.direct(dtor));
            unsafe { jit::compile_slot(&mut *u, dtor); }
            assert!(u.fns[dtor as usize].meta().calls.contains(&notify));
            let calls = drain(&mut u, &mut work);
            assert_eq!(calls.len(), 1, "ordinary application calls of Drop stay lazy");
            assert!(u.fns[calls[0] as usize].name().ends_with("::release"));

            let FnKey::Inst(def, _) = *u.fns[shared as usize].key() else { unreachable!() };
            let ty = u.tcx.fn_sig(&u.prog, def).unwrap().ret;
            let glue = u.fn_id(FnKey::Glue(jit::GLUE_DROP, ty));
            let mut work = DesktopCalls::default();
            work.edge(&u, shared, glue, Edge::Call, true, &mut Vec::new());
            // SAFETY: the owner still holds the pinned fixture.
            unsafe { jit::compile_slot(&mut *u, glue); }
            let calls = drain(&mut u, &mut work);
            assert_eq!(calls.len(), 1);
            let dtor = calls[0];
            unsafe { jit::compile_slot(&mut *u, dtor); }
            let delegates = drain(&mut u, &mut work);
            assert_eq!(delegates.len(), 1);
            assert!(u.fns[delegates[0] as usize].name().ends_with("::free"));
            // Baseline code calls the inline helpers this build inlined.
            let before = work.pending();
            work.edge(&u, dtor, last, Edge::Call, false, &mut Vec::new());
            assert_eq!(work.pending(), before + 1, "a drop's inline helper is on its drop path");
            assert!(work.direct(last));
            // Only Relax core's small helpers count as hinted without the attribute.
            u.core_crate = u32::MAX;
            work.edge(&u, dtor, addr, Edge::Call, false, &mut Vec::new());
            assert_eq!(work.pending(), before + 1, "an application's unhinted helper stays lazy");
            u.core_crate = 0;
            work.edge(&u, dtor, addr, Edge::Call, false, &mut Vec::new());
            assert_eq!(work.pending(), before + 2, "a small Relax core helper is on its drop path");

            let FnKey::Inst(def, _) = *u.fns[take as usize].key() else { unreachable!() };
            let ty = u.tcx.fn_sig(&u.prog, def).unwrap().params(&u.tcx.tys)[0];
            let glue = u.fn_id(FnKey::Glue(jit::GLUE_DROP, ty));
            let mut work = DesktopCalls::default();
            work.edge(&u, take, glue, Edge::Call, true, &mut Vec::new());
            assert_eq!(work.pending(), 1, "the drop of a taken value does not depend on the arm that ran");
            assert!(work.direct(u.resolve_alias(glue)));
        });
    }

    /// One file through two spellings (makepad-agents declares the terminal's `term` with
    /// `#[path]`): one identity, one FILE row; two rows of the key failed `makepad precompile` as
    /// conflicting pool dictionary rows.
    #[test]
    fn a_file_has_one_row_whatever_its_spelling() {
        let anchors = crate::dirs::Anchors::of(&[("ws", "/src")], "/std");
        let direct = "/src/apps/terminal/src/term/color.rs";
        let via_path = "/src/tools/agents/src/../../../apps/terminal/src/term/color.rs";
        let id = pool_file_id(&anchors, direct).unwrap();
        assert_eq!(pool_file_id(&anchors, via_path), Some(id), "one file identity");
        assert!(file_row(id, via_path).unwrap() == file_row(id, direct).unwrap(), "one row");
    }

    #[test]
    fn pool_target_coroutine_requires_a_completed_frame() {
        isolated_test!(pool_target_coroutine_requires_a_completed_frame);
        use crate::types::{ClosureArgs, FnHeader, List, RegionArgsId};
        crate::borrowck::lazy::disable_gandalf();
        let target = if cfg!(target_arch = "aarch64") { MakepadOsTarget::Arm64Lse } else { MakepadOsTarget::X86_64 };
        let dir = std::env::temp_dir().join(format!("relax-pool-coro-{}", std::process::id()));
        let mut session = crate::Session::default();
        session.options.tier1 = true;
        session.options.live = false;
        target.configure(&mut session.options);
        let old = codegen_id::set_target_key_override(Some(TargetKeyOverride::for_prewarm(&session, target, 11, 12).unwrap()));
        let mut graph = target.test_graph(&dir, "#![no_std]
            pub fn parent() { let _ = || 42u32; }
            pub fn main() { let _ = async { 2u32 }; }");
        let u = &mut graph.unit;
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        call(Class::Program, || {
            let main = crate::cache::tests::snapshot_def(u, 0, "main");
            let file = u.prog.def(main).file;
            let expr = crate::program::closure_exprs(&u.prog, main)[0];
            let owner = u.new_pool_slots(&["main", "poll"], &NeverCancel).unwrap();
            let slot = owner + 1;
            assert!(u.name_slot_as(owner, FnKey::Inst(main, vec![]), Some("main")));
            assert!(u.name_slot_as(slot, FnKey::Closure(file, expr, owner), Some("poll")));
            u.cache_target_only = true;
            let tys = &u.tcx.tys;
            let ty = tys.intern(TyKind::Closure(file, expr, ClosureArgs {
                parent_args: tys.intern(TyKind::FnDef(main, List::EMPTY, RegionArgsId::EMPTY)),
                closure_kind_ty: tys.prim(crate::program::Prim::I8),
                closure_sig_as_fn_ptr_ty: tys.intern(TyKind::FnPtr(List::EMPTY, tys.u32_, FnHeader::RUST, 0)),
                tupled_upvars_ty: tys.unit,
            }));
            u.tcx.coroutines.insert((file, expr), ());
            u.tcx.coro_slot_ty.insert(slot, ty);
            let cache = Cache::open_in(u, Mode::ReadOnly, dir.join("rows")).unwrap();
            let hook = cache.target_recorder(u, target, target.test_seal(), &BTreeSet::new(), &[]).unwrap();
            let mut names = Names::default();
            let mut enc = TypeEncoder { front: false, names: &mut names, recorder: &hook };
            assert!(enc.slot(u, slot).is_none());
            u.tcx.coro_shapes.insert(ty, [7; 32]);
            u.tcx.coro_frames.insert(ty, (24, 8));
            let key = enc.slot(u, slot).unwrap();
            assert!(matches!(enc.names.arena.node(key), Node::Coroutine(c) if (c.frame.size, c.frame.align) == (24, 8)));
            assert_eq!(enc.names.label(u, slot).as_deref(), Some("main::{closure#0}"));
            // A type's bytes say nothing of the buffer's last one, and the next type reuses it.
            let alone = |ty| TypeEncoder { front: false, names: &mut Names::default(), recorder: &hook }.ty(u, ty).unwrap();
            let long = tys.intern(TyKind::FnPtr(tys.mk_list(&[ty, tys.u32_, ty]), tys.unit, FnHeader::RUST, 0));
            let at = |names: &Names| (names.encoding.bytes.0.as_ptr(), names.encoding.bytes.0.capacity(), names.encoding.crates.as_ptr());
            enc.names.types.clear();
            assert_eq!(*enc.ty(u, long).unwrap().0, *alone(long).0);
            let warm = at(enc.names);
            for next in [tys.u32_, ty, long] {
                enc.names.types.clear();
                assert_eq!(*enc.ty(u, next).unwrap().0, *alone(next).0);
                assert_eq!(at(enc.names), warm);
            }
            let TypeBuffers { mut bytes, crates } = enc.names.encoding.take();
            bytes.0.reserve(TypeBuffers::KEEP_BYTES + 1);
            enc.names.encoding.keep(bytes, crates);
            assert_eq!(enc.names.encoding.bytes.0.capacity(), 0, "a giant type's buffer goes");

            // A restored closure and its plain twin can precede an owner
            // that wasn't a launch binding. Its slot is appended at attach.
            let parent = crate::cache::tests::snapshot_def(u, 0, "parent");
            let file = u.prog.def(parent).file;
            let expr = crate::program::closure_exprs(&u.prog, parent)[0];
            let base = u.new_pool_slots(&["plain", "closure", "parent", "cycle"], &NeverCancel).unwrap();
            assert!(u.name_slot_as(base + 2, FnKey::Inst(parent, vec![]), None));
            assert!(u.name_slot_as(base + 1, FnKey::Closure(file, expr, base + 2), None));
            assert!(u.name_slot_as(base, FnKey::Plain(base + 1), None));
            assert!(u.name_slot_as(base + 3, FnKey::Closure(file, expr, base + 3), None));
            let closure = enc.slot(u, base + 1).expect("a late call can record its restored closure");
            let plain = enc.slot(u, base).expect("a twin can precede its base");
            assert!(matches!(enc.names.arena.node(closure), Node::Closure { owner, .. } if *owner == enc.names.slots[&(base + 2)]));
            assert!(matches!(enc.names.arena.node(plain), Node::Plain { base } if *base == closure));
            assert!(enc.slot(u, base + 3).is_none());
        });
        codegen_id::set_target_key_override(old);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn desktop_precompile_follows_only_reached_initializer_slots() {
        isolated_test!(desktop_precompile_follows_only_reached_initializer_slots);
        let anchors = crate::dirs::Anchors::of(&[("ws", std::env::temp_dir().to_str().unwrap())], &crate::std_dir());
        let old = crate::dirs::set_target_anchors_override(Some(anchors));
        let (mut u, slots) = crate::jit::tests::unit_of("pool_makers",
            "#![no_std] pub fn make() {} pub fn alias() {} pub fn unused() {} pub fn method() {} pub fn tier() {} pub fn guard() {} pub fn late() {} pub fn apart() {}",
            &["make", "alias", "unused", "method", "tier", "guard", "late", "apart"], false);
        u.cache_target_only = true;
        call(Class::Program, || {
            let (maker, alias, unused) = (slots[0], slots[1], slots[2]);
            u.fns[alias as usize].set_alias_of(Some(maker));
            u.aliased_by.insert(maker, vec![alias]);
            let table = |slot, size: u64| {
                let bytes = [0u64, size, 8].map(u64::to_le_bytes).concat();
                let at = u.data(&bytes, 8, DataKind::Relocs(vec![]));
                u.syms.set_data_name(at, format!("vtable:S{size}#00000001:dyn T#00000002"));
                u.note_vtable_maker(at, slot);
                at
            };
            let reached = table(alias, 8);
            let other = table(unused, 16);
            let thunk = u.syms.intern(SymKind::Thunk(slots[3]), 0);
            let tier = u.syms.intern(SymKind::TierRec(slots[4]), 0);
            let bytes = [reached, 0, 0].map(u64::to_le_bytes).concat();
            let parent = u.data(&bytes, 8, DataKind::Relocs(vec![(0, u.data_sym(reached)), (8, thunk), (16, tier)]));
            let mut seal = pool_pack::tests::seal(1);
            seal.abi = codegen_id::pool_abi().0;
            let hook = PoolRecorder::new(&u.prog, None, seal, &BTreeSet::new(), &[], Default::default()).unwrap();
            {
                let mut captured = hook.captured.lock().unwrap();
                let dict = Dictionary { front: false, u: &u, recorder: &hook, names: RefCell::new(&mut captured.names) };
                dict.describe(&u, u.data_sym(other)).unwrap();
                let desc = dict.describe(&u, u.data_sym(parent)).unwrap().0;
                let storage = [(pool_capture::sym_desc_id(&desc).unwrap(), desc)];
                use pool_cert::{Fact, ReadKind, Subject};
                let owner = pool_pack::tests::d(1);
                let pure = dict.slot_sym(unused).unwrap().0;
                let guarded = dict.slot_sym(slots[5]).unwrap().0;
                for _ in 0..2 {
                    let mut reads = pool_cert::CertBuilder::new();
                    reads.read(ReadKind::InlineCopy, Subject::InlineOnly(pure), Id::ZERO, Fact::Digest(owner));
                    reads.read(ReadKind::Nounwind, Subject::InlineOnly(pure), Id::ZERO, Fact::Bool(true));
                    reads.read(ReadKind::GuardedTarget, Subject::Code(guarded), Id::ZERO, Fact::Digest(owner));
                    reads.read(ReadKind::VtableMaker, Subject::Code(owner), Id::ZERO, Fact::Digest(owner));
                    dict.storage_reads(owner, unused, &storage, &mut reads).unwrap();
                    for read in reads.reads() { dict.note_input(owner, read); }
                }
            }
            let mut found = Vec::new();
            hook.follow_initializers(&u, |slot| found.push(slot)).unwrap();
            hook.follow_initializers(&u, |slot| found.push(slot)).unwrap();
            found.sort_unstable();
            assert_eq!(found, [maker, slots[3], slots[4], slots[5]]);
            // a maker lowered after the capture is followed as one lowered before it
            u.note_vtable_maker(reached, slots[6]);
            u.note_vtable_maker(other, slots[7]);
            let mut found = Vec::new();
            hook.follow_initializers(&u, |slot| found.push(slot)).unwrap();
            hook.follow_initializers(&u, |slot| found.push(slot)).unwrap();
            assert_eq!(found, [slots[6]]);
        });
        crate::dirs::set_target_anchors_override(old);
    }

    #[test]
    fn deterministic_rodata_and_tls_ids_under_reversed_capture_order() {
        isolated_test!(deterministic_rodata_and_tls_ids_under_reversed_capture_order);
        use crate::cache::tests::snapshot_def;
        let anchors = crate::dirs::Anchors::of(&[("ws", std::env::temp_dir().to_str().unwrap())], &crate::std_dir());
        let old = crate::dirs::set_target_anchors_override(Some(anchors));
        let (mut u, _) = crate::jit::tests::unit_of("pool_order", r#"#![no_std] #![feature(thread_local)]
            pub static SHARED: u64 = 9;
            #[thread_local] pub static LEFT: u64 = 3;
            #[thread_local] pub static RIGHT: u64 = 0;
        "#, &[], false);
        call(Class::Program, || {
            let tls = ["LEFT", "RIGHT"].map(|name| {
                let def = snapshot_def(&u, 0, name);
                u.thread_local_place(def).unwrap().sym
            });
            let shared = snapshot_def(&u, 0, "SHARED");
            let at = u.static_addr(shared);
            let shared = u.static_sym_at(at).unwrap();
            let links = [1u64, 2].map(|n| u.data(&[n.to_le_bytes(), n.to_le_bytes()].concat(), 8, DataKind::Bytes));
            for i in 0..2 {
                u.syms.set_data_kind(links[i], DataKind::Relocs(vec![(0, u.data_sym(links[1 - i]))]));
            }
            let literal = u.lit_sym(b"constant");
            let mut seal = pool_pack::tests::seal(1);
            seal.abi = codegen_id::pool_abi().0;
            let hook = PoolRecorder::new(&u.prog, None, seal, &BTreeSet::new(), &[], Default::default()).unwrap();
            let mut names = Names::default();
            let mut dict = Dictionary { front: true, u: &u, recorder: &hook, names: RefCell::new(&mut names) };
            let needs_owner = |dict: &Dictionary<'_>, s: Sym| dict.names.borrow().needs_owner(&u, s.id);
            let mut owned = Names::default();
            let owner = Dictionary { front: false, u: &u, recorder: &hook, names: RefCell::new(&mut owned) };
            // Literals and immutable pointer graphs, cycles too, get the owner's names and records.
            let ring = u.data_sym(links[0]);
            for sym in [literal, ring] {
                assert!(!needs_owner(&dict, sym));
                let named = dict.describe(&u, sym).unwrap();
                assert_eq!(owner.describe(&u, sym).unwrap(), named);
                let Desc::Data(id) = named.0 else { unreachable!() };
                assert_eq!(dict.names.borrow().images.bytes(&id).unwrap(), owner.names.borrow().images.bytes(&id).unwrap());
            }
            // Writable storage is the owner's, however deep, and a refusal is remembered.
            let writable = u.data_sym(u.rw_data_obj(8, 8, DataKind::Bytes));
            let table = |target| u.data_sym(u.data(&u.syms.addr(target).to_le_bytes(), 8, DataKind::Relocs(vec![(0, target)])));
            let (private, public) = (table(writable), table(shared));
            for sym in [writable, private, public] {
                assert!(!needs_owner(&dict, sym));
                assert!(dict.describe(&u, sym).is_err());
                assert!(needs_owner(&dict, sym));
            }
            assert!(needs_owner(&dict, shared) && dict.describe(&u, shared).is_err());
            {
                let names = dict.names.borrow();
                assert!(names.pending.is_empty() && names.places.is_empty() && names.statics.is_empty());
            }
            // Once the owner has named a static, every table of it is a front's again.
            dict.front = false;
            let named = [shared, public].map(|s| dict.describe(&u, s).unwrap());
            dict.take_images().unwrap();
            dict.front = true;
            for (sym, named) in [shared, public].into_iter().zip(named) {
                assert!(!needs_owner(&dict, sym));
                assert_eq!(dict.describe(&u, sym).unwrap(), named);
            }
            let capture = |order: [usize; 2], placed| {
                let mut seal = pool_pack::tests::seal(1);
                seal.abi = codegen_id::pool_abi().0;
                let hook = PoolRecorder::new(&u.prog, None, seal, &BTreeSet::new(), &[], placed).unwrap();
                let mut names = Names::default();
                let dict = Dictionary { front: false, u: &u, recorder: &hook, names: RefCell::new(&mut names) };
                let mut rows = BTreeMap::new();
                for i in order {
                    let (Desc::ThreadLocal(t), 0) = dict.describe(&u, tls[i]).unwrap() else { unreachable!() };
                    let (Desc::Data(id), 0) = dict.describe(&u, u.data_sym(links[i])).unwrap() else { unreachable!() };
                    assert_eq!(dict.describe(&u, tls[i]).unwrap().0, Desc::ThreadLocal(t.clone()));
                    rows.insert(i, (t, id));
                }
                dict.take_images().unwrap();
                assert_eq!(names.images.records().count(), 4);
                for i in 0..2 {
                    let record = record::DataRecord::decode(names.images.bytes(&rows[&i].1).unwrap()).unwrap();
                    assert_eq!(&record.init[..8], &[0; 8]);
                    assert_eq!(record.syms.len(), 1);
                    assert_eq!(record.syms.get(0), Some(pool_capture::sym_desc_id(&Desc::Data(rows[&(1 - i)].1)).unwrap()));
                }
                rows
            };
            let first = capture([0, 1], FxHashMap::default());
            assert_eq!(first, capture([1, 0], FxHashMap::default()));
            assert_ne!(first[&0].1, first[&1].1);
            for (t, _) in first.values() {
                assert_eq!(t.order, 1 << 63 | u64::from_le_bytes(t.def.0[..8].try_into().unwrap()));
            }
            let mut placed = FxHashMap::default();
            // A dense order already assigned by a receiver is retained.
            placed.insert(first[&1].0.def, 7);
            let resumed = capture([0, 1], placed.clone());
            assert_eq!(resumed, capture([1, 0], placed));
            assert_eq!(resumed[&1].0.order, 7);
            assert_eq!(resumed[&0], first[&0]);
            assert_ne!(resumed[&0].0.order, resumed[&1].0.order);
        });
        crate::dirs::set_target_anchors_override(old);
    }

    #[test]
    fn writable_initializer_aliases_and_backedges_follow_their_root() {
        isolated_test!(writable_initializer_aliases_and_backedges_follow_their_root);
        use crate::cache::tests::snapshot_def;
        let anchors = crate::dirs::Anchors::of(&[("ws", std::env::temp_dir().to_str().unwrap())], &crate::std_dir());
        let old = crate::dirs::set_target_anchors_override(Some(anchors));
        let (mut u, _) = crate::jit::tests::unit_of("pool_owners", r#"#![no_std] #![feature(thread_local)]
            pub static VALUE: u64 = 3;
            pub static GLOBAL: &'static u64 = &VALUE;
            #[thread_local] pub static LOCAL: &'static u64 = &VALUE;
        "#, &[], false);
        call(Class::Program, || {
            let local = snapshot_def(&u, 0, "LOCAL");
            let tls = u.thread_local_place(local).unwrap().sym;
            let backing = u.static_sym_at(u.statics[&local]).unwrap();
            let global = snapshot_def(&u, 0, "GLOBAL");
            let at = u.static_addr(global);
            let global = u.static_sym_at(at).unwrap();
            // Both children point back to their parent. Only the parent is named by code.
            let start = u.rw_data_obj(16, 8, DataKind::Bytes);
            let parent = u.data_sym(start);
            let children = [0, 1].map(|_| u.data_sym(u.rw_data_obj(8, 8, DataKind::Relocs(vec![(0, parent)]))));
            {
                let mut initial = u.syms.initial_data.lock().unwrap();
                for sym in [global, backing, children[0], children[1]] {
                    initial.insert(sym.id, start.to_le_bytes().to_vec());
                }
                initial.insert(parent.id, children.map(|s| u.syms.addr(s).to_le_bytes()).concat());
            }
            let mut seal = pool_pack::tests::seal(1);
            seal.abi = codegen_id::pool_abi().0;
            let hook = PoolRecorder::new(&u.prog, None, seal, &BTreeSet::new(), &[], Default::default()).unwrap();
            let capture = |order: [usize; 2], reverse: bool| {
                let mut pointers = vec![(0, children[0]), (8, children[1])];
                if reverse { pointers.reverse(); }
                u.syms.set_data_kind(start, DataKind::Relocs(pointers));
                let mut names = Names::default();
                let dict = Dictionary { front: false, u: &u, recorder: &hook, names: RefCell::new(&mut names) };
                let mut ids = [[Id::ZERO; 4]; 2];
                for i in order {
                    let owner = pool_pack::tests::d(i as u32 + 1);
                    for j in if reverse { [0, 1, 3, 2] } else { [0, 1, 2, 3] } {
                        let sym = [parent, global, tls, backing][j];
                        dict.note_fn_sym(owner, crate::jit::tier::O1, j as u64, sym.id);
                        ids[i][j] = dict.describe(&u, sym).unwrap().0.storage().unwrap();
                    }
                    dict.take_images().unwrap();
                }
                let edge = |id: Id, i: usize| {
                    let r = record::DataRecord::decode(names.images.bytes(&id).unwrap()).unwrap();
                    let key = r.syms.get(r.relocs.get(i).unwrap().local as usize).unwrap();
                    names.symbols.get(&key).unwrap().unwrap().storage().unwrap()
                };
                assert_eq!(ids[0][1..], ids[1][1..], "static and TLS identities are shared across callers");
                assert_ne!(ids[0][2], ids[0][3]);
                assert_eq!(edge(ids[0][2], 0), edge(ids[0][3], 0), "the template copies the backing pointer");
                let roots = [ids[0][0], ids[1][0], edge(ids[0][1], 0), edge(ids[0][2], 0)];
                assert_eq!(BTreeSet::from(roots).len(), 4);
                for root in roots {
                    assert_ne!(edge(root, 0), edge(root, 1));
                    for i in 0..2 { assert_eq!(edge(edge(root, i), 0), root); }
                }
                let records = names.images.records().map(|(id, bytes)| (id, bytes.to_vec())).collect::<BTreeMap<_, _>>();
                records
            };
            let first = capture([0, 1], false);
            assert_eq!(first, capture([1, 0], false));
            assert_eq!(first, capture([0, 1], true));
        });
        crate::dirs::set_target_anchors_override(old);
    }

    #[test]
    fn pool_function_storage_sites_survive_aliases_and_relocation_order() {
        isolated_test!(pool_function_storage_sites_survive_aliases_and_relocation_order);
        use crate::cache::tests::snapshot_def;
        use relax_backend::rir::{Cls, Func, Inst, Mem, Term};
        crate::borrowck::lazy::disable_gandalf();
        let target = if cfg!(target_arch = "aarch64") { MakepadOsTarget::Arm64Lse } else { MakepadOsTarget::X86_64 };
        let dir = std::env::temp_dir().join(format!("relax-pool-sites-{}", std::process::id()));
        let mut session = crate::Session::default();
        session.options.tier1 = true;
        session.options.live = false;
        target.configure(&mut session.options);
        let old = codegen_id::set_target_key_override(Some(TargetKeyOverride::for_prewarm(&session, target, 11, 12).unwrap()));
        let mut graph = target.test_graph(&dir, "#![no_std] pub type Pair = [*const u8; 2];
            struct A; struct B;
            impl A { const ID: u8 = 1; }
            impl B { const ID: u8 = 2; }
            pub fn peer() -> usize {1}
            fn twins() {
                let a = || { static VALUE: usize = 1; VALUE };
                let b = || { static VALUE: usize = 2; VALUE };
            }
            pub fn main() -> usize {0}");
        let u = &mut graph.unit;
        u.cache_target_only = false;
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let (pool, resized) = call(Class::Program, || -> Result<_, String> {
            let main = snapshot_def(u, 0, "main");
            let ids: Vec<_> = (0..u.prog.defs.len() as u32).map(DefId)
                .filter(|&d| u.prog.name(d) == "ID").map(|d| crate::jit::const_name(u, d, &[])).collect();
            assert_eq!(ids.len(), 2);
            assert_ne!(ids[0], ids[1]);
            let ty = u.tcx.type_of(&u.prog, snapshot_def(u, 0, "Pair")).unwrap();
            u.new_pool_slots(&["main", "peer"], &NeverCancel)?;
            assert!(u.name_slot_as(0, FnKey::Inst(main, vec![]), Some("main")));
            let peer = snapshot_def(u, 0, "peer");
            assert!(u.name_slot_as(1, FnKey::Inst(peer, vec![]), Some("peer")));
            let a = u.data(b"pool", 1, DataKind::Bytes);
            let b = u.data(b"pool", 1, DataKind::Bytes);
            assert_ne!(a, b);
            let bytes = [a.to_le_bytes(), b.to_le_bytes()].concat();
            let start = u.data(&bytes, 8, DataKind::Typed(ty));
            let alias = u.syms.data_at(start).unwrap();
            // The body still refers to the first registration of the same memory.
            assert_ne!(alias, u.syms.add_data(start, 16, 8, DataKind::Typed(ty), false));
            let rw = u.rw_sym(8, 8, None);
            let mut f = Func::new("main".into(), 0);
            let (src, dst) = (f.vreg(Cls::I), f.vreg(Cls::I));
            let tls = f.vreg(Cls::I);
            f.push_ret(Cls::I);
            f.block();
            f.blocks.at_mut(0).set_insts([Inst::Addr(src, alias.plus(8)), Inst::Addr(dst, rw),
                Inst::Store(Mem::Int(8, false), dst, 0, src), Inst::TlsAddr(tls, u.rs.tls_base)], 0);
            f.blocks[0].term = Term::Ret1(tls);
            let mut c = relax_codegen::native::compile(&u.prog.session.options, &f, &u.env)?;
            let mut cache = Cache::open_in(u, Mode::ReadOnly, dir.join("rows"))?;
            {
                let hook = cache.target_recorder(u, target, target.test_seal(), &BTreeSet::new(), &[])?;
                let mut names = Names::default();
                let dict = Dictionary { front: false, u, recorder: &hook, names: RefCell::new(&mut names) };
                let locals: Vec<_> = (0..u.prog.defs.len() as u32).map(DefId).filter(|&d| u.prog.name(d) == "VALUE").collect();
                assert_eq!(locals.len(), 2);
                let paths = DefPathId::batch(&u.prog, &hook.anchors);
                let mut unique = BTreeSet::new();
                for d in locals {
                    assert_eq!(u.prog.def(u.prog.def(d).parent).kind, DefKind::Closure);
                    let id = dict.definition(d).unwrap();
                    assert!(unique.insert(id));
                    assert_eq!(paths(hook.logical(u, 0).unwrap(), d).unwrap().digest(), id);
                }
                let owner = dict.slot_sym(0).unwrap().0;
                use crate::jit::tier::{O1, O3};
                let reversed = [b.to_le_bytes(), a.to_le_bytes()].concat();
                let original = dict.describe(u, alias).unwrap();
                for kind in [DataKind::Typed(ty), DataKind::Words(vec![Some(u.data_sym(b)), Some(u.data_sym(a))]),
                    DataKind::Relocs(vec![(8, u.data_sym(a)), (0, u.data_sym(b))])] {
                    let other = u.data_sym(u.data(&reversed, 8, kind));
                    assert_eq!(dict.describe(u, other).unwrap(), original);
                }
                assert_eq!(dict.names.borrow().images.records().count(), 2, "one pointer table and one literal");
                let changed = u.data(&bytes, 8, DataKind::Relocs(vec![(0, u.data_sym(a).plus(1)), (8, u.data_sym(b))]));
                assert_ne!(dict.describe(u, u.data_sym(changed)).unwrap(), original);
                let aligned = u.data(&bytes, 16, DataKind::Typed(ty));
                assert_ne!(dict.describe(u, u.data_sym(aligned)).unwrap(), original);
                // Equal layouts and equal offsets in distinct tables do not alias their writable children.
                let indirect = || {
                    let block = u.rw_sym(8, 8, None);
                    u.data_sym(u.data(&u.syms.addr(block).to_le_bytes(), 8, DataKind::Relocs(vec![(0, block)])))
                };
                let (left, right) = (indirect(), indirect());
                let site = |owner, ordinal, table: Sym| {
                    dict.note_fn_sym(owner, O1, ordinal, table.id);
                    dict.describe(u, table).unwrap()
                };
                let first = site(owner, 1, left);
                assert_ne!(first, site(owner, 2, right));
                assert_ne!(first, site(dict.slot_sym(1).unwrap().0, 1, left));
                assert_eq!(first, site(owner, 1, left));
                let ring = [0, 1].map(|_| u.data(&[0; 16], 8, DataKind::Bytes));
                for i in 0..2 {
                    u.syms.set_data_kind(ring[i], DataKind::Relocs(vec![
                        (0, u.data_sym(ring[1 - i])), (8, u.rw_sym(8, 8, None)),
                    ]));
                }
                assert_ne!(site(owner, 3, u.data_sym(ring[0])), site(owner, 4, u.data_sym(ring[1])));
                dict.take_images()?;
                // A rejected promotion can name the same conflicting writable storage on retry.
                let writable = || u.data_sym(u.rw_data_obj(8, 8, DataKind::Bytes));
                for (first, next) in [(writable(), writable()), (rw, u.rw_sym(8, 8, None))] {
                    dict.note_fn_sym(owner, O1, 0, first.id);
                    let original = dict.describe(u, first).unwrap();
                    dict.note_fn_sym(owner, O1, 0, next.id);
                    for _ in 0..2 {
                        assert_eq!(dict.describe(u, next), Err(invalid("conflicting storage")));
                        assert_eq!(dict.describe(u, first).unwrap(), original);
                    }
                }
                // A re-lowering's fresh block is new storage. A block the
                // function already placed keeps its identity in every tier.
                let promoted = u.rw_sym(8, 8, None);
                let before = dict.describe(u, rw).unwrap();
                dict.note_fn_sym(owner, O3, 0, promoted.id);
                assert_ne!(before, dict.describe(u, promoted).unwrap());
                dict.note_fn_sym(owner, O3, 1, rw.id);
                assert_eq!(before, dict.describe(u, rw).unwrap());
                // A memoized path cannot override a later name collision.
                let path = DefPathId::of(&u.prog, hook.logical(u, u.prog.def(main).krate).unwrap(), main, &hook.anchors).unwrap();
                assert_eq!(dict.definition(main).unwrap(), path.digest());
                assert!(dict.names.borrow_mut().paths.bind(path, snapshot_def(u, 0, "Pair")).is_err());
                assert_eq!(dict.definition(main), Err(invalid("pool definition")));
            }
            let mut capture = |relocs: &[RelocAt], order: [u32; 2]| {
                let hook = cache.target_recorder(u, target, target.test_seal(), &BTreeSet::new(), &[])?;
                let facts = pool_capture::BuildFacts::lowered(&f);
                let tier = RecordTier { level: TIER_O1, unverified: false, pending: false, stand_in: false, full: false };
                let mut build = UnlinkedBuild { slot: 0, stage: pool_capture::BuildStage::Normal, tier, code: &c.code,
                    relocs, pc_map: &[], used_features: c.used_features, kept: &[], facts: Some(&facts), nounwind: &[],
                    nocapture: Some(&[]), inlined: &[], deps: &[], built_unverified: false, digest: Some(crate::gate::of_func(&f)) };
                for slot in order {
                    build.slot = slot;
                    hook.record(&mut cache, u, &build)?;
                }
                hook.finish(u, 0, None, &[], &[])
            };
            let first = capture(&c.relocs, [0, 1])?;
            let mut bad = c.relocs.clone();
            let base = bad.iter_mut().find(|r| r.target == Reloc::Sym(u.rs.tls_base)).unwrap();
            base.target = Reloc::Sym(u.syms.find_rt("null").unwrap());
            assert!(capture(&bad, [0, 1]).err().unwrap().contains("runtime symbol without an address"));
            c.relocs.reverse();
            let second = capture(&c.relocs, [1, 0])?;
            assert_eq!(first.functions, second.functions);
            assert_eq!(first.data, second.data);
            // Same source and ordinal, different allocation after an inlining/layout change.
            let larger = u.rw_sym(32, 16, None);
            for r in &mut c.relocs {
                if r.target == Reloc::Sym(rw) { r.target = Reloc::Sym(larger); }
            }
            let resized = capture(&c.relocs, [1, 0])?;
            assert_ne!(first.data, resized.data);
            Ok((first, resized))
        }).unwrap();
        let symbols = &pool.functions[0].symbols;
        assert!(symbols.iter().any(|(_, d)| matches!(d, Desc::Rt { entry, .. } if entry == "tls_base")));
        assert!(symbols.iter().any(|(_, d)| matches!(d, Desc::Rw(_))));
        assert!(symbols.iter().any(|(_, d)| matches!(d, Desc::Data(_))));
        let images = pool.data.iter().map(|(bytes, _)| record::DataRecord::decode(bytes).unwrap()).collect::<Vec<_>>();
        assert_eq!(images.iter().filter(|r| r.init == b"pool").count(), 1);
        assert!(images.iter().any(|r| r.kind == record::DataKind::Rodata && r.relocs.len() == 2 && r.init == [0; 16]));
        assert!(images.iter().any(|r| r.kind == record::DataKind::Bss && r.size == 8));
        assert_eq!(images.iter().filter(|r| r.kind == record::DataKind::Bss).count(), 2, "one temporary per body");
        for (bytes, _) in &resized.data {
            let r = record::DataRecord::decode(bytes).unwrap();
            if r.kind == record::DataKind::Bss {
                assert_eq!((r.size, r.align), (32, 16));
                assert!(images.iter().all(|old| old.data_id != r.data_id));
            }
        }
        pool.check_link(&dir, target);
        resized.check_link(&dir, target);
        PoolBackendMode::select_for_tests(PoolBackendMode::LegacyV1);
        codegen_id::set_target_key_override(old);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn native_capture_preserves_inline_sources_aliases_and_launch_multiplicity() {
        isolated_test!(native_capture_preserves_inline_sources_aliases_and_launch_multiplicity);
        use crate::gate::{CodeDigest, Dg};
        use crate::jit::Callee;
        use record::{DiagKind, ReloadKind, StampedFnRecord};
        let source = "#![no_std]\npub fn leaf(x:u64)->u64{(x^7)/x}\npub fn same(x:u64)->u64{(x^7)/x}\npub fn main(){let _x=leaf(9);}";
        crate::borrowck::lazy::disable_gandalf();
        let anchors = crate::dirs::Anchors::of(&[("ws", std::env::temp_dir().to_str().unwrap())], &crate::std_dir());
        let old = crate::dirs::set_target_anchors_override(Some(anchors.clone()));
        let (mut u, _) = crate::jit::tests::unit_of("native_pool_diag", source, &[], false);
        let dir = std::env::temp_dir().join(format!("relax-pool-diag-{}", std::process::id()));
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let (initial, pool, captured, hook) = call(Class::Program, || -> Result<_, String> {
            let roots = ["main", "leaf", "same"];
            u.new_pool_slots(&roots, &NeverCancel)?;
            for (slot, name) in roots.into_iter().enumerate() {
                let d = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == name).unwrap();
                assert!(u.name_slot_as(slot as u32, FnKey::Inst(d, vec![]), Some(name)));
            }
            let mut cache = Cache::open_in(&u, Mode::ReadOnly, dir.clone())?;
            cache.mode = Mode::On;
            let mut seal = pool_pack::tests::seal(1);
            seal.abi = codegen_id::pool_abi().0;
            seal.feature_flags = u64::from(pool_runtime::host_abi_flags(&u.prog.session.options));
            let hook = cache.native_recorder(&u, seal, &BTreeSet::new(), &[])?;
            // SAFETY: this fresh unit remains on its owner and no code is entered.
            let (code, _, relocs, used) = unsafe { crate::jit::compile_fn_with_features(&mut *u, 0) }?;
            let file = u.fns[0].file;
            let pos = |text: &str| u64::from(file) << 32 | source.find(text).unwrap() as u64;
            let pc = [(0, relax_backend::rir::pos_with_ctx(pos("x^7"), 1)),
                (u32::MAX, pos("leaf(9)")), (u32::MAX, pos("fn leaf"))];
            let digest = CodeDigest { own: Dg::Resolved(1), ctx: Box::new([(Callee::from_slot(1), Dg::Resolved(2))]) };
            let summary = crate::jit::DepGraph::file_path_hash(&u.prog.file_paths[file as usize]);
            u.fact_deps.record_summary_files(0, [summary]);
            let facts = pool_capture::BuildFacts::installed(&u, 0, false);
            let tier = RecordTier { level: TIER_O1, unverified: false, pending: false, stand_in: false, full: false };
            let mut b = UnlinkedBuild { slot: 0, pc_map: &pc, used_features: used, kept: &[1], facts: Some(&facts),
                stage: pool_capture::BuildStage::Normal, tier, code: &code, relocs: &relocs,
                nounwind: &[(1, true)], nocapture: Some(&[1]), inlined: &[1], deps: &[1], built_unverified: false,
                digest: Some(Arc::new(digest)) };
            hook.record(&mut cache, &u, &b)?;
            let captured = hook.captured.lock().unwrap().bodies[&0].clone();
            assert_eq!(captured.stamped().unwrap().stamp.ir_feature_mask, used | crate::cache_epoch::IrFeature::CoreAbi.bit());
            // Lines are no part of a body's identity. The last build's stay.
            let mut alternate_pc = pc;
            alternate_pc[0].1 = relax_backend::rir::pos_with_ctx(pos("x:u64"), 1);
            b.pc_map = &alternate_pc;
            hook.captured.lock().unwrap().bodies.clear();
            hook.record(&mut cache, &u, &b)?;
            let other = hook.captured.lock().unwrap().bodies[&0].clone();
            assert_eq!(other.object_id, captured.object_id);
            let lines = |body: &CapturedFn| body.record().unwrap().diag.lines().to_vec();
            assert_ne!(lines(&other), lines(&captured));
            b.pc_map = &pc;
            hook.record(&mut cache, &u, &b)?;
            assert_eq!(lines(&hook.captured.lock().unwrap().bodies[&0]), lines(&captured));
            b.pc_map = &pc;
            hook.captured.lock().unwrap().bodies.insert(0, captured.clone());
            b.nocapture = None;
            assert!(hook.record(&mut cache, &u, &b).is_err());
            b.nocapture = Some(&[]);
            b.used_features = 1 << 63;
            assert!(hook.record(&mut cache, &u, &b).is_err());
            b.tier.level = TIER_O3;
            b.stage = pool_capture::BuildStage::O3Baseline;
            b.used_features = 0;
            assert!(hook.record(&mut cache, &u, &b).unwrap_err().contains("optimized body features"));
            assert!(hook.finish(&u, 0, None, &[1], &[]).is_err(), "a cold binding cannot run a constructor");
            let incomplete = hook.finish(&u, 0, None, &[], &[])?;
            assert_eq!(hook.unbuilt_targets(&incomplete)?, [1]);
            u.cache_target_only = true;
            assert_eq!(hook.freeze_resident(&u, 0, None, &[], &[])?.unbuilt, [1]);
            u.cache_target_only = false;
            // SAFETY: the owner still holds the same unpublished unit exclusively.
            let (code, pc, relocs, used) = unsafe { crate::jit::compile_fn_with_features(&mut *u, 1) }?;
            cache.record(&u, 1, &code, &relocs, &pc, used);
            u.fns[2].set_alias_of(Some(1));
            u.aliased_by.insert(1, vec![2]);
            let initial = hook.finish(&u, 0, None, &[2, 1, 2], &[])?;
            assert!(hook.unbuilt_targets(&initial)?.is_empty(), "aliases share a physical body");
            let delta = {
                let mut recorder = hook.captured.lock().unwrap();
                let alias = recorder.names.arena.sym(recorder.names.slots[&2]);
                assert_eq!(recorder.names.slot_for(&alias), Some(2));
                assert_eq!(recorder.names.call_target(&alias), Some(1));
                let leaf = BTreeMap::from([(1, recorder.bodies[&1].clone())]);
                hook.image(ImageSource::Borrowed(&u, &mut recorder.names, None), &leaf, None)?
            }.finish()?;
            assert_eq!(delta.recipe.order, [0, 1], "the leaf and its alias have local ordinals");
            assert_eq!(delta.bindings[..2], initial.bindings[1..3], "preserve physical identity and alias order");
            u.start_order = vec![2, 1, 0, 1];
            u.fns[1].set_first_by_call(true, Ordering::Release);
            u.fns[0].set_first_by_call(true, Ordering::Release);
            crate::jit::ORDER_PRESENT_LEN.store(4, Ordering::Release);
            let pool = hook.finish_resident(&u, 0, None, &[2, 1, 2])?;
            let prev = crate::preload::SINGLE.with(|s| s.replace(true));
            let serial = hook.finish_resident(&u, 0, None, &[2, 1, 2]);
            crate::preload::SINGLE.with(|s| s.set(prev));
            assert_eq!(serial?.bindings, pool.bindings, "one canonical order for all identity workers");
            crate::jit::ORDER_PRESENT_LEN.store(2, Ordering::Release);
            assert_eq!(hook.finish_resident(&u, 0, None, &[2, 1, 2])?.recipe.startup, [1]);
            u.cache_target_only = true;
            u.fns[0].meta_mut().calls = Box::new([2, 2]);
            u.fns[1].meta_mut().calls = Box::new([0]);
            let offline = hook.freeze_resident(&u, 0, None, &[], &[])?;
            assert!(offline.unbuilt.is_empty());
            let offline = offline.finish()?.recipe;
            assert_eq!(offline.order, [0, 2, 1], "prioritize a call through an alias exactly once");
            assert!(offline.startup.is_empty(), "placement cannot invent observations");
            assert_eq!(offline.cold, [1, 2]);
            u.fns[0].meta_mut().calls = Box::new([]);
            let indirect = hook.finish_resident(&u, 0, None, &[])?.recipe;
            assert_eq!(indirect.order, [0]);
            assert_eq!(indirect.cold, [1, 2], "address-taken slots still bind on demand");
            Ok((initial, pool, captured, hook))
        }).unwrap();
        assert_eq!(pool.recipe.ctors, [2, 1, 2]);
        assert_eq!(pool.recipe.startup, [1, 0]);
        assert_eq!(pool.functions.len(), 2);
        assert_eq!(pool.bindings[2].fn_code_key, pool.bindings[1].fn_code_key);
        assert!(initial.recipe.startup.is_empty());
        let mut arena = SymArena::new();
        let mut rows = pool.bindings[..3].iter().map(|b| arena.intern_identity(
            &relax_pool_wire::index::Identity::decode(&b.identity).unwrap()).unwrap());
        let refs = rows.by_ref().collect::<Vec<_>>();
        assert!(matches!(arena.node(refs[2]), Node::Alias { target, .. } if *target == refs[1]));
        let body = captured.record().unwrap();
        let entries = body.diag_entries().unwrap().collect::<Vec<_>>();
        assert_eq!(entries.iter().map(|e| e.kind).collect::<Vec<_>>(),
            [DiagKind::Lines], "the page has the name, the certificate the edges");
        let lines = relax_pool_wire::lines::FunctionLines::decode(body.diag.lines(), body.target_arch, body.text_len).unwrap();
        let rows: Vec<_> = lines.resolve(0).collect();
        assert_eq!(rows.iter().map(|r| (r.function, r.line)).collect::<Vec<_>>(), [(Some("leaf"), 2), (None, 4)]);
        assert!(rows[0].file.ends_with(".rs"));
        assert_eq!(rows[0].file, rows[1].file);
        let file = pool_file_id(&anchors, rows[0].file).unwrap();
        assert!(pool.functions.iter().flat_map(|f| &f.symbols).any(|(_, desc)|
            matches!(desc, Desc::Site { file: id, .. } if *id == file)));
        let paths: Vec<_> = pool.bindings.iter().map(|b| relax_pool_wire::index::Identity::decode(&b.identity).unwrap())
            .filter(|row| row.tag == dictionary::FILE).map(|row| (row.namespace, row.payload)).collect();
        assert_eq!(paths, [(file, crate::vfs::normalize_path(rows[0].file).as_bytes())]);
        let deps = captured.certificate().unwrap().reload_deps(captured.sym);
        for kind in [ReloadKind::Inlined, ReloadKind::RetainedCopy, ReloadKind::Nounwind, ReloadKind::Nocapture, ReloadKind::SummaryFile, ReloadKind::IpSummary] {
            assert!(deps.iter().any(|d| d.kind == kind), "{kind:?}");
        }
        let mut corrupt = captured.bytes.to_vec();
        *corrupt.last_mut().unwrap() ^= 1;
        assert!(StampedFnRecord::decode_hot(&corrupt).unwrap().body.diag_entries().is_err());
        assert!(StampedFnRecord::decode_verified(&corrupt, captured.object_id, &pool_pack::WireSha).is_ok(), "lines are no part of a body");
        let code = body.code.as_ptr() as usize - captured.bytes.as_ptr() as usize;
        corrupt[code] ^= 1;
        assert!(StampedFnRecord::decode_verified(&corrupt, captured.object_id, &pool_pack::WireSha).is_err());
        let publisher = crate::store::desktop_pool(&dir.join("published")).unwrap();
        let source = relax_pool_wire::SourceFence { sequence: publisher.source_sequence(), seal: pool.recipe.seal.source_seal };
        let request = || pool_publish::PublishRequest { source, overlay_gen: 0, attempts: 1, cancel: &NeverCancel };
        initial.publish(&publisher, request()).unwrap();
        let published = pool.publish_upgrade(&publisher, request()).unwrap();
        assert_eq!(published.report.apps_upgraded, 1);
        let id = captured.object_id;
        let mut outputs = vec![UnlinkedOutput::default(), UnlinkedOutput::default()];
        let next = hook.captured.lock().unwrap().bodies[&1].clone();
        let next_len = next.bytes.len();
        let next_verdict = next.record().unwrap().verdict;
        outputs[1].0.set((1, false, Mutex::new(Receipt::Ready((next, next_verdict))))).ok().unwrap();
        let stream = pool_stream::Stream::new(&publisher, &[]).unwrap();
        hook.captured.lock().unwrap().stream = Some(Box::new(stream));
        hook.stage_ready(&outputs).unwrap();
        assert_eq!(hook.captured.lock().unwrap().stream.as_ref().unwrap().staged_prefix, 0);
        let len = captured.bytes.len();
        let verdict = captured.record().unwrap().verdict;
        {
            let locator = relax_pool_wire::FrameLocator {
                pack_id: relax_pool_wire::FileId16([1; 16]), frame_id: 0, raw_offset: 0, raw_len: len as u64,
            };
            let stamped = captured.stamped().unwrap();
            let proof = captured.certificate().unwrap();
            let packed = || pool_stream::Packed::new(captured.sym, &stamped.body, &proof, locator).unwrap();
            let mut rows = vec![(1, packed())];
            let bytes = rows[0].1.shape.certificate.to_vec();
            spill_certificates(&mut rows).unwrap();
            let middle = rows[0].1.shape.certificate.as_ptr();
            rows.insert(0, (0, packed()));
            rows.push((2, packed()));
            spill_certificates(&mut rows).unwrap();
            assert_eq!(rows[1].1.shape.certificate.as_ptr(), middle);
            crate::pack::release_scratch();
            for (_, row) in rows {
                assert!(matches!(row.shape.certificate, pool_pack::BindingBytes::Mapped(..)));
                assert_eq!(&*row.shape.certificate, bytes.as_slice());
            }
        }
        outputs[0].0.set((0, false, Mutex::new(Receipt::Ready((captured, verdict))))).ok().unwrap();
        hook.stage_ready(&outputs).unwrap();
        assert_eq!(hook.captured.lock().unwrap().stream.as_ref().unwrap().staged_prefix, 2);
        hook.stage_ready(&outputs).unwrap();
        assert!(matches!(hook.pack_wave(&u, &[0, 1], &mut outputs, false).unwrap(), WaveBytes::Streamed(n) if n == len + next_len));
        assert!(outputs.is_empty());
        // A freeze that fails still takes back the save beside it.
        {
            let mut state = hook.captured.lock().unwrap();
            let Captures { stream: Some(stream), names, journal, .. } = &mut *state else { panic!("no stream") };
            stream.finish_wave(&u, true).unwrap();
            let mut queued = checkpoint::Journal::default();
            queued.save(names, stream, &hook.seal, Id([7; 32]), true, false, None, |_, base| {
                base.checkpoint = Some(41);
                Ok(true)
            }).unwrap();
            assert_eq!(stream.placed.base.checkpoint, None);
            *journal = Some(Box::new(Checkpoints { session: Default::default(), saved: 0, attempted: 0, resume_count: None, journal: queued }));
        }
        assert!(hook.finish(&u, u32::MAX, None, &[], &[]).is_err());
        {
            let mut state = hook.captured.lock().unwrap();
            let Captures { stream: Some(stream), journal: Some(checkpoints), .. } = &mut *state else { panic!("no stream") };
            assert_eq!(stream.placed.base.checkpoint, Some(41));
            assert!(!checkpoints.journal.join(stream).unwrap(), "the save is still pending");
        }
        hook.end_stream();
        {
            let mut state = hook.captured.lock().unwrap();
            for (&slot, body) in &mut state.bodies {
                Arc::get_mut(body).unwrap().symbols.push((Id([9; 32]), Desc::Note(slot.to_string())));
            }
        }
        assert_eq!(hook.spill(&[0, 1]).unwrap_err(), "conflicting pool symbols");
        {
            let mut state = hook.captured.lock().unwrap();
            assert!(state.names.symbols.get(&Id([9; 32])).unwrap().is_none());
            for (&slot, body) in &mut state.bodies {
                let body = Arc::get_mut(body).unwrap();
                assert!(matches!(body.bytes, CapturedBytes::Owned(..)));
                assert_eq!(body.symbols.pop(), Some((Id([9; 32]), Desc::Note(slot.to_string()))));
            }
        }
        assert!(hook.spill(&[0]).unwrap() > 0);
        assert_eq!(hook.spill(&[0]).unwrap(), 0, "a completed wave must not be copied again");
        assert!(hook.spill(&[1]).unwrap() > 0);
        crate::pack::release_scratch();
        {
            let state = hook.captured.lock().unwrap();
            assert_eq!(state.bodies[&0].object_id, id);
            for body in state.bodies.values() {
                assert!(matches!(body.bytes, CapturedBytes::Mapped(..)));
                assert!(body.symbols.is_empty());
                body.verified().unwrap();
            }
        }
        PoolBackendMode::select_for_tests(PoolBackendMode::LegacyV1);
        crate::dirs::set_target_anchors_override(old);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn embedded_resident(source: &str, callbacks: &[&str], test: impl FnOnce(&mut Unit, &pool_runtime::ResidentRecording)) {
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let target = if cfg!(target_arch = "aarch64") { MakepadOsTarget::Arm64Lse } else { MakepadOsTarget::X86_64 };
        let mut session = crate::Session::default();
        session.options.live = false;
        session.options.tier1 = true;
        target.configure(&mut session.options);
        let keys = TargetKeyOverride::for_prewarm(&session, target, 11, 12).unwrap();
        let old = codegen_id::set_target_key_override(Some(keys));
        let dir = std::env::temp_dir().join(format!("relax-resident-startup-{}", std::process::id()));
        let mut graph = target.test_graph(&dir, source);
        let u = &mut *graph.unit;
        u.cache_target_only = false;
        let recording = call(Class::Program, || {
            let main = crate::cache::tests::snapshot_def(u, 0, "main");
            let callbacks: Vec<_> = callbacks.iter().map(|name| crate::cache::tests::snapshot_def(u, 0, name)).collect();
            let mut cache = Cache::open_pool_for_unit(u).unwrap();
            let recording = pool_runtime::ResidentRecording::start(&mut cache, u, target.test_seal(), 0, main,
                Some((target, &[])), &callbacks).unwrap();
            u.set_cache(cache);
            recording
        });
        test(u, &recording);
        codegen_id::set_target_key_override(old);
        PoolBackendMode::select_for_tests(PoolBackendMode::LegacyV1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn recipe_startup_excludes_replayed_and_predicted_slots_even_if_called_later() {
        isolated_test!(recipe_startup_excludes_replayed_and_predicted_slots_even_if_called_later);
        use crate::jit;
        let (mut u, ids) = jit::tests::unit_of("recipe_order",
            "#![no_std] fn a() {} fn b() {} fn c() {} fn d() {}", &["a", "b", "c", "d"], false);
        let [a, b, c, d] = ids[..] else { unreachable!() };
        u.start_order = vec![a, b, c, d, b, a];
        u.observed_startup_len = 1;
        u.pool_order_len = 3;
        for id in [a, b, d] { u.fns[id as usize].set_first_by_call(true, Ordering::Release); }
        jit::ORDER_PRESENT_LEN.store(2, Ordering::Release);
        assert!(PoolRecorder::observed(&u, &[]).unwrap().is_empty());
        jit::ORDER_PRESENT_LEN.store(5, Ordering::Release);
        assert_eq!(PoolRecorder::observed(&u, &[c]).unwrap(), [d, b, c]);
    }

    #[test]
    fn embedded_pool_snapshot_recovers_a_refused_call_and_an_ahead_continuation() {
        isolated_test!(embedded_pool_snapshot_recovers_a_refused_call_and_an_ahead_continuation);
        use crate::jit;
        embedded_resident(r#"#![no_std]
            #[inline(never)] fn inner(x: u64) -> u64 { x * 3 }
            #[inline(never)] fn outer(x: u64) -> u64 { inner(x) + 1 }
            #[inline(never)] fn route(flag: bool) -> u64 { if flag { outer(5) } else { 42 } }
            pub extern "C" fn notify() -> u64 { 73 }
            pub fn main() { let _x = route(false); }
        "#, &["notify"], |u, recording| {
            let (ids, installed) = call(Class::Program, || {
                let defs = ["main", "route", "notify", "outer", "inner"].map(|name| crate::cache::tests::snapshot_def(u, 0, name));
                let ids = defs.map(|d| u.fn_id(FnKey::Inst(d, vec![])));
                let [main, route, _, outer, inner] = ids;
                // SAFETY: this test pins the unit on the owner and runs no JIT code.
                unsafe {
                    jit::compile_slot(u, main);
                    // Both a first call and an uncalled direct alternative
                    // installed provisional builds. Each needs its own proof.
                    for (id, callee) in [(outer, inner), (route, outer)] {
                        let (code, pc, relocs, features) = jit::compile_fn_with_features(u, id).unwrap();
                        let mut record = u.cache.as_ref().unwrap().defer_record(u, id, &code[..], &relocs[..], &pc[..], features, None).unwrap();
                        record.pending.push(callee);
                        u.defer_cache_record(record);
                        u.install(id, &code, &relocs, pc, 0).unwrap();
                    }
                }
                u.start_order = vec![main, route, outer];
                for id in [main, route] { u.fns[id as usize].set_first_by_call(true, Ordering::Release); }
                jit::ORDER_PRESENT_LEN.store(2, Ordering::Release);
                u.flush_cache_records();
                assert!(recording.recorder().missing(route));
                assert!(recording.recorder().missing(outer));
                assert!(!u.fns[inner as usize].is_compiled());
                (ids, [route, outer].map(|id| jit::slot_word(u, id)))
            });
            // A refused pass must leave the recorder ready for a complete retry.
            jit::set_upgrade_probes(|| false, || 0);
            // SAFETY: this isolated worker keeps the resident alive through every turn.
            let refusal = unsafe { recording.snapshot(u) };
            assert_eq!(refusal.err().as_deref(), Some("insufficient free RAM for cold pool capture"));
            assert!(recording.recorder().missing(ids[1]));
            jit::set_upgrade_probes(|| false, || u64::MAX);
            // SAFETY: the same resident is still pinned.
            let image = unsafe { recording.snapshot(u) }.unwrap();
            let [_, route, _, outer, inner] = ids;
            assert_eq!([route, outer].map(|id| jit::slot_word(u, id)), installed, "recovery cannot change live dispatch");
            for id in ids { assert!(!recording.recorder().missing(id), "missing slot {id}"); }
            assert!(!u.fns[outer as usize].is_first_by_call(Ordering::Acquire));
            assert!(!u.fns[inner as usize].is_first_by_call(Ordering::Acquire));
            assert_eq!(image.recipe.startup.len(), 3, "the two observed calls and the native callback");
            assert!(image.functions.iter().all(|body| !body.record().unwrap().verdict.provisional));

            // A one-body proposal must not recopy unrelated canonical paths.
            let recorder = recording.recorder();
            let (family, unrelated) = {
                let captured = recorder.captured.lock().unwrap();
                let def = crate::cache::tests::snapshot_def(u, 0, "route");
                (captured.bodies[&inner].family, captured.names.by_def[&def])
            };
            // SAFETY: the same private unit remains pinned through the delta.
            let delta = unsafe { recorder.prewarm_snapshot(u, 1, &|key, _| key == family) }.unwrap().unwrap();
            let includes_route = |pool: &TargetPool| pool.bindings.iter().any(|b| {
                let row = relax_pool_wire::index::Identity::decode(&b.identity).unwrap();
                row.tag == dictionary::DEF && row.namespace == unrelated
            });
            assert!(includes_route(&image));
            assert_eq!(delta.functions.len(), 1);
            assert!(!includes_route(&delta));
        });
    }

    #[test]
    fn embedded_pool_recording_needs_code_for_its_partitions_cpu_class() {
        isolated_test!(embedded_pool_recording_needs_code_for_its_partitions_cpu_class);
        use relax_session::options::CpuFeatures;
        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let target = if cfg!(target_arch = "aarch64") { MakepadOsTarget::Arm64Lse } else { MakepadOsTarget::X86_64 };
        let mut session = crate::Session::default();
        session.options.live = false;
        session.options.tier1 = true;
        target.configure(&mut session.options);
        let old = codegen_id::set_target_key_override(Some(TargetKeyOverride::for_prewarm(&session, target, 11, 12).unwrap()));
        assert_eq!(MakepadOsTarget::resident(), Some(target));
        assert_eq!(crate::jit::cache_target::resident_options().cpu, target.cpu(), "a resident builds for its partition");
        // A resident built for its host's probes (an M4's dot products, an x86 host's AVX)
        // declares them for every body of inline assembly, beyond its partition's.
        let probed = CpuFeatures { avx: !cfg!(target_arch = "aarch64"), ..CpuFeatures::default() };
        let options = relax_session::Options { cpu: probed, ..session.options.clone() };
        let dir = std::env::temp_dir().join(format!("relax-resident-cpu-{}", std::process::id()));
        let mut graph = target.test_graph(&dir, "#![no_std] pub fn main() {}");
        let u = &mut *graph.unit;
        u.cache_target_only = false;
        u.prog.session = std::sync::Arc::new(crate::Session { options, ..Default::default() });
        let refused = call(Class::Program, || {
            let main = crate::cache::tests::snapshot_def(u, 0, "main");
            let mut cache = Cache::open_pool_for_unit(u).unwrap();
            pool_runtime::ResidentRecording::start(&mut cache, u, target.test_seal(), 0, main, Some((target, &[])), &[]).err()
        });
        assert_eq!(refused.as_deref(), Some(&*format!("{} pool capture needs code built for its CPU class", target.tag())));
        codegen_id::set_target_key_override(old);
        PoolBackendMode::select_for_tests(PoolBackendMode::LegacyV1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn embedded_pool_upgrade_recovers_the_observed_parents_new_calls() {
        isolated_test!(embedded_pool_upgrade_recovers_the_observed_parents_new_calls);
        use crate::jit;
        embedded_resident(r#"#![no_std]
            #[inline(never)] fn helper(x: u64) -> u64 { x ^ 42 }
            pub fn parent(x: u64) -> u64 { helper(x) ^ x }
            pub fn main() {}
        "#, &[], |u, recording| {
            let [parent, helper] = call(Class::Program, || {
                ["parent", "helper"].map(|name| {
                    let d = crate::cache::tests::snapshot_def(u, 0, name);
                    u.fn_id(FnKey::Inst(d, vec![]))
                })
            });
            let recorder = recording.recorder();
            // SAFETY: this test pins the running unit through every owner turn.
            let initial = unsafe { recording.snapshot(u) }.unwrap();
            let receipt = |image: &TargetPool| recorder.committed_objects(&image.functions, &[],
                |key, id| image.functions.iter().any(|f| f.family == key && f.object_id == id).then_some(id));
            assert_eq!(receipt(&initial), initial.functions.len());
            assert!(recorder.missing(helper));
            jit::set_upgrade_limits(jit::UpgradeLimits { min_free_ram_bytes: 0, ..Default::default() });
            // SAFETY: no other program runs in this process. All workers join.
            unsafe {
                jit::set_runtime_unit(u);
                jit::relax_first_present();
                let report = jit::prewarm_selected_o3(u, vec![parent], 1, &|| Ok(false)).unwrap();
                assert_eq!(report.compiled_o3, 1, "{report:?}");
                u.fns[parent as usize].set_ran_before(true, Ordering::Release);
                let word = jit::slot_word(u, helper);
                assert!(recorder.post_miss_snapshot(u, 2, &|_, _| true).unwrap().is_none());
                let both = recorder.prewarm_snapshot(u, 2, &|_, _| true).unwrap().unwrap();
                assert_eq!(both.functions.len(), 2);
                assert_eq!(jit::slot_word(u, helper), word, "a proposal must preserve live dispatch");
                let one = recorder.prewarm_snapshot(u, 1, &|_, _| true).unwrap().unwrap();
                assert_eq!(one.functions.len(), 1);
                assert_eq!(one.functions[0].family, recorder.captured.lock().unwrap().bodies[&helper].family);
                assert_eq!(receipt(&one), 1);
                let next = recorder.prewarm_snapshot(u, 1, &|_, _| true).unwrap().unwrap();
                assert_eq!(next.functions[0].record().unwrap().verdict.rank, relax_pool_wire::TierRank::O3Baseline);
                assert_eq!(receipt(&next), 1);
                assert!(!recorder.has_pending());
                jit::clear_runtime_unit_for_test(u);
            }
        });
    }

    #[test]
    fn embedded_pool_snapshot_recovers_a_predicate_after_its_parent() {
        isolated_test!(embedded_pool_snapshot_recovers_a_predicate_after_its_parent);
        use crate::jit;
        embedded_resident(pool_runtime::NAMED_PREDICATE_SOURCE, &[], |u, recording| {
            let (main, predicate) = call(Class::Program, || {
                let main = crate::cache::tests::snapshot_def(u, 0, "main");
                let choose = crate::cache::tests::snapshot_def(u, 0, "choose");
                let main = u.fn_id(FnKey::Inst(main, vec![]));
                // SAFETY: the owner holds a private unit and executes no JIT code.
                unsafe {
                    // The parent's first build is installed but has no record.
                    let (code, pc, relocs, _) = jit::compile_fn_with_features(u, main).unwrap();
                    u.install(main, &code, &relocs, pc, 0).unwrap();
                    let choose = u.fns.iter().position(|f| matches!(*f.key(), FnKey::Inst(d, _) if d == choose)).unwrap();
                    jit::compile_slot(u, choose as u32);
                }
                jit::ORDER_PRESENT_LEN.store(0, Ordering::Release);
                u.flush_cache_records();
                let predicate = u.fns.iter().position(|f| matches!(*f.key(), FnKey::Closure(_, _, parent) if parent == main)).unwrap() as u32;
                let recorder = recording.recorder();
                let captured = recorder.captured.lock().unwrap();
                assert!(captured.names.slots.contains_key(&predicate));
                assert!(!captured.has(main) && !captured.has(predicate));
                assert!(!u.fns[predicate as usize].is_compiled());
                (main, predicate)
            });
            // SAFETY: the test pins the running unit throughout the snapshot.
            let image = unsafe { recording.snapshot(u) }.unwrap();
            assert!(image.recipe.startup.is_empty());
            assert!(!recording.recorder().missing(main));
            assert!(!recording.recorder().missing(predicate), "only a second pass sees the saved parent");
            assert!(!u.fns[predicate as usize].is_compiled(), "recovery must preserve live dispatch");
            let helper = crate::cache::tests::snapshot_def(u, 0, "advance");
            let id = u.fns.iter().position(|f| matches!(*f.key(), FnKey::Inst(d, _) if d == helper)).unwrap();
            assert!(!recording.recorder().missing(id as u32), "a recovered predicate calls its own helper");
            assert!(!u.fns[id].is_first_by_call(Ordering::Acquire));
            let value = crate::cache::tests::snapshot_def(u, 0, "value");
            let id = u.fns.iter().position(|f| matches!(*f.key(), FnKey::Inst(d, _) if d == value)).unwrap();
            assert!(!recording.recorder().missing(id as u32), "a recovered forwarding helper delegates to its sole callee");
            assert!(!u.fns[id].is_first_by_call(Ordering::Acquire));
            let adapter = crate::cache::tests::snapshot_def(u, 0, "transform");
            let id = u.fns.iter().position(|f| matches!(*f.key(), FnKey::Inst(d, _) if d == adapter)).unwrap();
            assert!(!recording.recorder().missing(id as u32), "a helper can itself invoke a generic callback");
            assert!(!u.fns[id].is_first_by_call(Ordering::Acquire));
        });
    }

    #[test]
    fn resident_hook_and_prewarm_share_the_graph_and_dictionary() {
        isolated_test!(resident_hook_and_prewarm_share_the_graph_and_dictionary);
        crate::borrowck::lazy::disable_gandalf();
        let target = if cfg!(target_arch = "aarch64") { MakepadOsTarget::Arm64Lse } else { MakepadOsTarget::X86_64 };
        let dir = std::env::temp_dir().join(format!("relax-pool-parity-{}", std::process::id()));
        crate::dirs::set_relax_dir(dir.join("run"));
        let session = || {
            let mut s = crate::Session::default();
            s.options.tier1 = true;
            s.options.live = false;
            target.configure(&mut s.options);
            s
        };
        let keys = TargetKeyOverride::for_prewarm(&session(), target, 11, 12).unwrap();
        let old = codegen_id::set_target_key_override(Some(keys));
        let source = "#![no_std] #[inline(never)] fn leaf(x:u64)->u64{x^7} pub fn main(){let _x=leaf(9);}";
        let seal = target.test_seal();
        let mut loaded = target.test_graph(&dir, source);
        let prewarm = target.prepare_target_pool(&mut loaded, &Default::default(), dir.join("cross"), seal, &BTreeSet::new(), &[]).unwrap();
        let mut resident_graph = target.test_graph(&dir, source);
        let u = &mut resident_graph.unit;
        u.cache_target_only = false;
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let mut installs = Vec::new();
        let resident = call(Class::Program, || -> Result<TargetPool, String> {
            let roots = ["main", "leaf"];
            u.new_pool_slots(&roots, &NeverCancel)?;
            for (slot, name) in roots.into_iter().enumerate() {
                let d = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == name).unwrap();
                assert!(u.name_slot_as(slot as u32, FnKey::Inst(d, vec![]), Some(name)));
            }
            let recipe = crate::codedb::AppRecipe::of_program(&u.prog, &Default::default()).unwrap();
            let mut cache = Cache::open_in(&u, Mode::ReadOnly, dir.join("resident"))?;
            cache.mode = Mode::On;
            let hook = cache.target_capture(&u, target, seal, &BTreeSet::new(), &[], Some(&recipe))?;
            cache.set_pool_capture(hook.clone())?;
            for id in 0..2 {
                // SAFETY: the owner has exclusive access to this fresh unit. No entry is invoked.
                let (code, pc, relocs, features) = unsafe { crate::jit::compile_fn_with_features(&mut **u, id) }?;
                cache.record(&u, id, &code, &relocs, &pc, features);
                installs.push(Arc::new(cache.defer_record(u, id, code, relocs, pc, features, None).unwrap()));
            }
            let got = hook.finish(&u, 0, None, &[], &[])?;
            let tier = RecordTier { level: TIER_O1, unverified: false, pending: true, stand_in: false, full: false };
            let b = UnlinkedBuild { slot: 0, pc_map: &[], used_features: 0, kept: &[], facts: None, stage: pool_capture::BuildStage::Normal, tier, code: &[], relocs: &[],
                nounwind: &[], nocapture: Some(&[]), inlined: &[], deps: &[], built_unverified: false, digest: None };
            assert!(hook.record(&mut cache, &u, &b).unwrap_err().contains("provisional"));
            Ok(got)
        }).unwrap();
        let keys = |pool: &TargetPool| pool.functions.iter().map(|f|
            (f.sym, f.family, f.certificate().unwrap().digest(), f.record().unwrap().abi_flags)).collect::<BTreeSet<_>>();
        assert_eq!(keys(&resident), keys(&prewarm));
        assert_eq!(resident.functions.len(), 2);
        assert_eq!(resident.recipe.seal, prewarm.recipe.seal);
        // Repeat the same builds through the bounded queue. No worker has
        // access to the resident unit or its cache.
        let hook = call(Class::Program, || {
            let mut cache = Cache::open_in(u, Mode::ReadOnly, dir.join("deferred")).unwrap();
            cache.mode = Mode::On;
            let recipe = crate::codedb::AppRecipe::of_program(&u.prog, &Default::default()).unwrap();
            let hook = cache.target_capture(u, target, seal, &BTreeSet::new(), &[], Some(&recipe)).unwrap();
            cache.set_pool_capture(hook.clone()).unwrap();
            u.cache = Some(Box::new(CacheCell::new(cache)));
            hook
        });
        let during_ack = |u: &mut Unit| {
            let _ack = hook.captured.lock().unwrap();
            let mut stalled = Batch::new(1);
            assert!(u.record_cache_batch(u64::MAX, true, Some(&mut stalled)));
            assert!(matches!(stalled.waiting, Some(Wait::Recorder(_))));
            assert_eq!(stalled.len(), 0);
            stalled
        };
        let queue = |u: &mut Unit| call(Class::Program, || {
            for input in &installs { u.defer_shared_cache_record(input.clone()); }
            drop(during_ack(u));
            let mut batch = Batch::new(2);
            assert!(u.record_cache_batch(u64::MAX, true, Some(&mut batch)));
            assert_eq!(batch.jobs.len(), 2);
            batch
        });

        let mut interrupted = queue(u);
        drop(interrupted.jobs.pop());
        assert!(interrupted.run());
        call(Class::Program, || {
            u.fns[0].meta_mut().patch_gen = 1;
            u.flush_cache_records();
            u.fns[0].meta_mut().patch_gen = 0;
            assert!(hook.missing(0) && hook.missing(1), "stale and cancelled builds cannot win");
            assert_eq!(u.cache.as_ref().unwrap().stats.unencodable, 1);
        });

        let mut ordered = queue(u);
        ordered.jobs.pop().unwrap().run();
        let mut concurrent = Batch::new(1);
        call(Class::Program, || {
            assert!(u.record_cache_batch(u64::MAX, true, Some(&mut concurrent)));
            assert!(concurrent.waiting.is_some());
            assert!(hook.missing(0) && hook.missing(1), "the second result must wait for the first");
        });
        assert!(ordered.run());
        assert!(concurrent.run());
        assert!(call(Class::Program, || during_ack(u)).run());
        call(Class::Program, || {
            u.flush_cache_records();
            assert_eq!(hook.finish(u, 0, None, &[], &[]).unwrap().functions, resident.functions);
        });

        let shared = hook.captured.lock().unwrap().bodies[&1].clone();
        assert!(hook.spill(&[0, 1]).is_err());
        drop(shared);
        let bytes = resident.functions.iter().map(|f| f.bytes.len() + f.bytes.proof().len()).sum::<usize>();
        assert_eq!(hook.spill(&[1, 0, 1]).unwrap(), bytes);
        assert_eq!(hook.spill(&[0, 1]).unwrap(), 0);

        // A newly called slot can have a higher id than all the pending
        // upgrades. A full batch and a lost compare must not starve it.
        {
            let mut pending = hook.captured.lock().unwrap();
            let called = pending.bodies.remove(&1).unwrap();
            let verdict = called.stamped().unwrap().body.verdict;
            u.fns[1].set_first_by_call(true, Ordering::Release);
            pending.frozen = true;
            pending.admit(u.aux, 1, &(called, verdict)).unwrap();
            pending.note_demand(u, 1);
            for _ in 0..2 {
                for (burst, limit) in [(Burst::Pending, 1), (Burst::FirstCalls(None), 2048)] {
                    let batch = PoolRecorder::promotable(&mut pending, burst, limit, &|_, _| true).unwrap();
                    assert_eq!(batch.keys().copied().collect::<Vec<_>>(), [1]);
                }
            }
            // The first use of a prebuilt body can also follow admission.
            // There is no new compilation or encoding to re-run admit.
            pending.demand.clear();
            u.fns[1].set_first_by_call(false, Ordering::Release);
            pending.notice_calls(1, &u.fns);
            assert!(pending.demand.is_empty());
            u.fns[1].set_first_by_call(true, Ordering::Release);
            pending.notice_calls(2, &u.fns);
            let batch = PoolRecorder::promotable(&mut pending, Burst::FirstCalls(None), 1, &|_, _| true).unwrap();
            assert_eq!(batch.keys().copied().collect::<Vec<_>>(), [1]);
            pending.demand.insert(0);
            let batch = PoolRecorder::promotable(&mut pending, Burst::FirstCalls(Some(1)), 1, &|_, _| true).unwrap();
            assert_eq!(batch.keys().copied().collect::<Vec<_>>(), [1], "the triggering call goes before other first calls");
            pending.demand.remove(&0);
            pending.frozen = false;
        }
        let overtaken = queue(u);
        call(Class::Program, || u.flush_cache_records());
        assert!(overtaken.run(), "the old worker can finish after a synchronous flush");
        let spilled = call(Class::Program, || hook.finish(u, 0, None, &[], &[])).unwrap();
        hook.captured.lock().unwrap().bodies.clear();
        assert_eq!(spilled.functions, resident.functions);
        // Packing can fault in both records without reading their proof tails.
        let [first, second] = &spilled.functions[..] else { panic!("missing spill records") };
        let (CapturedBytes::Mapped(a, left, p), CapturedBytes::Mapped(b, right, q)) =
            (&first.bytes, &second.bytes) else { panic!("expected a shared wave") };
        assert!(Arc::ptr_eq(a, b));
        assert_eq!((left.end, right.end, p.end, q.end), (right.start, p.start, q.start, a.len()));
        crate::pack::release_scratch();
        for f in &spilled.functions {
            assert!(matches!(f.bytes, CapturedBytes::Mapped(..)));
            assert!(matches!(f.bytes.proof(), std::borrow::Cow::Borrowed(_)));
            f.stamped().unwrap();
        }
        drop(spilled);
        resident.check_link(&dir.join("native"), target);
        prewarm.check_link(&dir.join("prewarm"), target);
        PoolBackendMode::select_for_tests(PoolBackendMode::LegacyV1);
        codegen_id::set_target_key_override(old);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
