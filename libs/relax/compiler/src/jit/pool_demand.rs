//! Cold linking for a frozen v2 namespace. One lease per Unit owns the
//! directory and flights; bodies go into the Unit's own code window. No process
//! address goes on disk. Each pack a demand can read is opened once: at enable,
//! on the loader, or for a fast page on its first read. A cold demand never
//! reopens or re-stats a pack.
use super::*;
use crate::cache::{PoolBackendMode, pool_bind::{Boot, Bridge, LinkCause, Object}, pool_cert as cert,
    pool_data::{PoolSymDesc as Desc, TierField}, pool_index::{open_app, IndexBytes, MappedImage},
    pool_pack::{self as pack, DetachedPack, PoolOpError}, pool_reloc::{Key, Local}};
use crate::syms::SymKind;
use pool_layout::Bind;
use pool_link::{admit_body, diag_name, dictionary, PoolLinkError as Error, Refusal};
use relax_backend::rir::{self, SlotTable, Sym};
use relax_pool_wire::{Cancel, Digest32 as Id, FileId16, FrameLocator, LoweringMode, NeverCancel,
    PoolFile, PoolFileKind, PoolLease, PoolReader, SelectorV2, WireError,
    frame::PackLayout, image::{FastDataMap, FastDataReloc}, index::{self, FunctionEntry, Section}, page::BlockPack,
    record::{self, RecordKind, SELF_SYM}};
use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};

type Result<T> = std::result::Result<T, Error>;
fn bad(field: &'static str) -> Error { WireError::Invalid { field }.into() }

/// Build a cold namespace on a private code-only Unit. The host chooses the
/// prepared frontier in binding order. Discard the private Unit on failure.
pub fn freeze(u: &mut Unit, boot: Boot, cancel: &dyn Cancel) -> Result<()> {
    let n = boot.bindings.iter().filter(|r| r.prepared).count();
    let last = u32::try_from(n.checked_sub(1).ok_or(bad("empty frontier"))?).map_err(|_| Error::RelayoutRequired)?;
    if u.fns.len() != 0 || u.slots.has_seg(0) || u.slots.has_callable_hook() || u.prog.ptr_bytes != 8
        || u.session.options.no_codegen || u.cache.is_some() && u.pool_backend() != PoolBackendMode::PoolV2 {
        return Err(bad("not a private pool unit"));
    }
    check_pool_caps(os::mem::code_mem_caps()).map_err(|_| Error::SyncUnsupported)?;
    let mut end = u.code_next.load(Ordering::Relaxed);
    for seg in 0..=SlotTable::locate(last).0 {
        end = end.checked_next_multiple_of(1 << 16)
            .and_then(|at| at.checked_add((SlotTable::seg_slots(seg) * THUNK_SIZE) as u64))
            .filter(|&v| v <= u.code_end).ok_or(Error::RelayoutRequired)?;
    }
    owner::call(owner::Class::Program, || {
        *u.slots = SlotTable::new(THUNK_SIZE as u64, STUB_SIZE as u64, POOL_STRIDE, TIER_REC as u64);
        Bridge::freeze_with(u, boot, cancel).map_err(Error::Bridge)?;
        Ok(())
    })
}

/// Opens the pack directory once and keeps it: later reads take only the frames of one record.
/// The file's length is checked against the pinned index here, once.
fn detach<R: PoolReader + Send + Sync + 'static>(reader: &Arc<R>, lease: &Arc<R::Lease>, entry: index::PackEntry,
    cancel: &dyn Cancel) -> Result<DetachedPack>
where R::Lease: Send + Sync + 'static {
    let file = PoolFile { kind: PoolFileKind::Pack, id: entry.pack_id };
    if reader.file_len(lease, file)? != entry.file_len { return Err(Error::CorruptFrame); }
    let mut head = [0; PackLayout::HEAD_LEN];
    reader.read_at(lease, file, 0, &mut head)?;
    let (reader, lease) = (reader.clone(), lease.clone());
    let read = Box::new(move |file, off, out: &mut [u8]| reader.read_at(&lease, file, off, out));
    jit_obs().inc_dir_reads(1);
    DetachedPack::open(BlockPack { entry, head_sha256: pack::digest(&head) }, read, cancel).map_err(Error::from)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InitialVersion {
    expected: DispatchVersion,
    version: u32,
}

/// Fresh lazy slots normally have one publication sequence and function
/// version. Capture both at enable and keep exact snapshots of any exceptions.
#[derive(Default)]
pub(super) struct RuntimeSlots {
    common: Option<InitialVersion>,
    exceptions: HashMap<u32, InitialVersion>,
}

impl RuntimeSlots {
    // All fresh words were initialized by the same publish_pool_slots pass.
    // Sample before any compulsory body can replace its stub.
    pub(super) fn fresh(u: &Unit) -> Result<Self> {
        let w = SlotWord::of(&u.slots, 0);
        if !w.initialized() || w.load(Ordering::Acquire) != u.slots.stub(0) { return Err(bad("initial dispatch")); }
        let common = InitialVersion { expected: w.version(), version: u.fns[0].version };
        Ok(Self { common: Some(common), exceptions: HashMap::new() })
    }

    pub(super) fn installed(&mut self, u: &Unit, ids: impl Iterator<Item = u32>) {
        for id in ids {
            let w = SlotWord::of(&u.slots, id);
            self.exceptions.insert(id, InitialVersion { expected: w.version(), version: u.fns[id as usize].version });
        }
    }

    fn get(&self, table: &SlotTable, id: u32) -> Option<InitialVersion> {
        if let Some(&v) = self.exceptions.get(&id) { return Some(v); }
        let v = self.common?;
        Some(InitialVersion { expected: v.expected.for_stub(table, id), ..v })
    }
}

#[derive(Default)]
struct Flight {
    done: Mutex<bool>,
    wake: Condvar,
}

// Once provisioned, the descriptor's strings and ABI fields have served their
// purpose. Initializer reach still needs the target even for an unbound local.
#[derive(Clone, Copy)]
enum Target {
    Thunk(Id), TierRec(Id), Made(Id), Data(Id), Tls(Id), Foreign(Id), Missing(Id), Site, Other,
}

struct Symbol {
    target: Target,
    local: Option<(Local, Sym)>,
}

/// Each lease belongs to exactly one frozen Unit and binding generation. Its
/// typed reads hold the boot's own generation: enable refuses any other.
struct Demand {
    boot: Arc<dyn PoolLease + Send + Sync>,
    facts: Arc<dyn cert::FactEnv + Send + Sync>,
    cancel: Arc<AtomicBool>,
    fast: Option<pool_link::FastPage>,
    packs: HashMap<FileId16, DetachedPack>,
    // Filtering preserves the index's authenticated (family, certificate) order.
    candidates: Box<[FunctionEntry]>,
    proofs: HashMap<Id, cert::Cert>,
    symbols: crate::fxhash::HashMap<Id, Symbol>,
    absolute: HashSet<Id>,
    site_files: HashMap<Id, u32>,
    writable: Mutex<HashMap<u64, Sym>>,
    data: OnceLock<HashMap<Id, Data>>,
    image_edges: OnceLock<ImageReach>,
    makers: HashMap<Id, Vec<Id>>,
    tls_init: HashMap<Id, Id>,
    reach: ClosedReach,
    slots: RuntimeSlots,
    /// Only legacy records carry a name this bridge does not already have.
    names: Box<[OnceLock<Arc<str>>]>,
    /// Only a receiver hook can choose something other than the permanent thunk.
    callable: Box<[u64]>,
    flights: Mutex<HashMap<(u32, u32), Option<Arc<Flight>>>>,
    abi_flags: u32,
    patch: u32,
    tls_key: Key,
    tls_slow: u64,
    resume: u64,
    counts: Counters,
    /// End of device demand before the first call after five presents.
    settled: OnceLock<usize>,
    #[cfg(test)]
    hook: Mutex<Option<Arc<dyn Fn(&str) + Send + Sync>>>,
}

impl PoolLease for Demand {
    fn selector(&self) -> &SelectorV2 { self.boot.selector() }
}

// Bridge owns an erased PoolLease. This weak directory does not extend a
// Unit's lifetime. Removing the entry precedes releasing its address.
static UNITS: OnceLock<Mutex<HashMap<usize, Weak<Demand>>>> = OnceLock::new();

pub(super) fn reset_statics() {
    if let Some(units) = UNITS.get() {
        units.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

fn directory() -> &'static Mutex<HashMap<usize, Weak<Demand>>> {
    UNITS.get_or_init(Default::default)
}

impl Drop for Demand {
    fn drop(&mut self) {
        directory().lock().unwrap_or_else(|e| e.into_inner()).remove(&(self as *const _ as usize));
    }
}

fn lease_key(b: &Bridge) -> usize { Arc::as_ptr(&b.boot.lease) as *const () as usize }

fn lookup(b: &Bridge) -> Option<Arc<Demand>> {
    directory().lock().unwrap_or_else(|e| e.into_inner()).get(&lease_key(b))?.upgrade()
}

pub(crate) fn prelink_candidates(b: &Bridge) -> impl Fn(u32) -> Option<(Id, FunctionEntry)> + '_ {
    let demand = lookup(b);
    move |slot| demand.as_ref()?.elect_slot(b, slot)
}

/// Enable before sharing the gate or starting hydration, on the loader. The fact
/// provider must answer from resident launch inputs and participate in the source
/// fence. Reads hold the generation the link pinned: pass the link's own
/// `PoolGenerationLease` (one hold for the whole launch). Any reader whose pin
/// is not that generation's selector is refused, never read across generations.
pub fn enable<R: PoolReader + Send + Sync + 'static>(u: &mut Unit, reader: Arc<R>,
    facts: Arc<dyn cert::FactEnv + Send + Sync>, abi_flags: u32, reach: ClosedReach, cancel: Arc<AtomicBool>) -> Result<()>
where R::Lease: Send + Sync + 'static {
    let _kept = crate::zone_alloc::kept();
    let mut lap = std::time::Instant::now();
    let b = u.hydrate.pool_bridge().ok_or(bad("missing bridge"))?;
    if !u.immutable_dispatch() || u.hydrate.state() != HydrateState::Deferred || lookup(b).is_some()
        || u.cache.is_some() && u.pool_backend() != PoolBackendMode::PoolV2 { return Err(bad("pool selection")); }
    let lease = Arc::new(reader.pin_generation()?.ok_or(Error::AppSealMismatch)?);
    let tuple = b.boot.launch.index;
    let selector = lease.selector();
    selector.validate()?;
    if selector != b.boot.lease.selector() || selector.current != tuple && selector.previous != Some(tuple) {
        return Err(Error::AppSealMismatch);
    }
    let mut bytes = IndexBytes::default();
    let idx = open_app(&*reader, &lease, tuple, &b.boot.launch.seal, &mut bytes, &*cancel).map_err(|_| Error::AppSealMismatch)?.ok_or(Error::AppSealMismatch)?;
    let app = idx.app(b.boot.launch.seal.key)?;
    if idx.recipe(&app)?.seal != b.boot.launch.seal { return Err(Error::AppSealMismatch); }
    let slots = runtime_slots(u, b, 1)?;
    let mut cold = HashSet::new();
    for id in 0..b.slot_count() as u32 {
        if b.installed(id).is_none() { cold.insert(b.slot_row(id).ok_or(bad("cold binding"))?.family); }
    }
    let mut candidates = Vec::new();
    for i in 0..idx.count(Section::Functions) {
        let f = idx.function(i)?;
        if cold.contains(&f.fn_code_key) { candidates.push(f); }
    }
    drop(cold);
    let candidates = candidates.into_boxed_slice();
    let mut addresses = HashMap::new();
    for (i, kind) in u.syms.kinds_from(0) {
        if matches!(kind, SymKind::Site(_) | SymKind::Provided(_)) {
            let s = Sym::new(i as u32);
            addresses.insert((matches!(kind, SymKind::Site(_)), u.syms.value(s)), s);
        }
    }
    let mut tls_init = HashMap::new();
    // Installed objects own their proofs. Authenticate the whole dictionary, retaining
    // a proof here only if a cold candidate can still use it.
    let needed: HashSet<_> = candidates.iter().map(|f| f.cert_digest).collect();
    let mut seen = HashSet::new();
    let mut proofs = HashMap::new();
    let mut symbols = crate::fxhash::HashMap::default();
    let mut data = HashMap::new();
    let mut vtables = Vec::new();
    let mut arena = crate::cache::pool_symbols::SymArena::new();
    let mut rows = b.boot.bindings.iter();
    for i in 0..app.binding_count {
        if cancel.cancelled() { return Err(Error::Cancelled); }
        let row = idx.binding(&app, i)?;
        let identity = idx.identity(&row)?;
        let (key, bytes) = (identity.namespace, identity.payload);
        if key.is_zero() || identity.tag >= dictionary::CERT && (row.selected.is_some() || !row.fn_code_key.is_zero()) {
            return Err(bad("dictionary binding"));
        }
        let duplicate = match identity.tag {
            dictionary::CERT => {
                let proof = cert::CertRecord::open(bytes, &key).map_err(|_| bad("certificate"))?;
                if needed.contains(&key) { proofs.insert(key, proof); }
                !seen.insert(key)
            }
            dictionary::SYMBOL => {
                let desc = Desc::decode(bytes)?;
                let local = provisioned(u, b, &addresses, key, &desc);
                let target = target_of(desc, &mut tls_init)?;
                symbols.insert(key, Symbol { target, local }).is_some()
            }
            dictionary::DATA => {
                let digest = Id(bytes.get(..32).ok_or(bad("data digest"))?.try_into().unwrap());
                let entry = idx.data(idx.data_number(key)?)?;
                if entry.kind == index::DataKind::Vtable { vtables.push((key, &bytes[32..])); }
                data.insert(key, Data { entry, digest, edges: OnceLock::new() }).is_some()
            }
            dictionary::NAME | dictionary::DEF | dictionary::FILE => false,
            tag if tag < dictionary::CERT => {
                let r = arena.intern_identity(&identity).map_err(|_| bad("binding identity"))?;
                let binding = rows.next().ok_or(bad("extra binding"))?;
                if arena.sym(r) != binding.sym || arena.mode(r) != row.mode || row.fn_code_key != binding.family {
                    return Err(bad("binding order"));
                }
                false
            }
            _ => return Err(bad("dictionary tag")),
        };
        if duplicate { return Err(bad("duplicate dictionary row")); }
    }
    if rows.next().is_some() { return Err(bad("missing binding")); }
    drop((rows, arena, seen, needed, addresses));
    // Only the packs a demand can read: those holding a cold candidate or a data record.
    let wanted: HashSet<FileId16> = candidates.iter().map(|f| f.locator.pack_id)
        .chain(data.values().map(|d| d.entry.locator.pack_id)).collect();
    let mut packs = HashMap::new();
    for i in 0..idx.count(Section::Packs) {
        if cancel.cancelled() { return Err(Error::Cancelled); }
        let p = idx.pack(i)?;
        if wanted.contains(&p.pack_id) { packs.insert(p.pack_id, detach(&reader, &lease, p, &*cancel)?); }
    }
    if packs.len() != wanted.len() { return Err(Error::CorruptFrame); }
    let v = u.env.reloc_value(rir::Reloc::TlsKey);
    #[cfg(target_arch = "aarch64")]
    let key = if x64::TLS_BYTE_OFFSET { Key::Pooled(v) } else { Key::Arm64ByteOffset(v) };
    #[cfg(not(target_arch = "aarch64"))]
    let key = Key::X64Disp(v as i32);
    let mut demand = Demand {
        fast: None, makers: HashMap::new(), tls_init, absolute: HashSet::new(), site_files: HashMap::new(), writable: Mutex::default(),
        boot: b.boot.lease.clone(), facts, cancel, abi_flags, symbols, proofs, packs, candidates, data: OnceLock::from(data), image_edges: OnceLock::new(), reach,
        names: (0..b.slot_count()).map(|_| OnceLock::new()).collect(), callable: callables(u),
        slots, patch: u.patch_gen, flights: Mutex::default(), counts: Counters::default(), settled: OnceLock::new(),
        tls_key: if x64::TLS_TWO_LOAD { Key::Pooled(v) } else { key }, tls_slow: u.env.tls_slow, resume: u.env.resume,
        #[cfg(test)]
        hook: Mutex::default(),
    };
    // A maker need not carry an explicit Made relocation in this tier.
    // Index its reverse edges once, off the owner and outside any flight.
    for (id, meta) in vtables {
        let data = demand.initializer(id)?;
        let bytes = demand.record(data.entry.locator, id, RecordKind::Data)?;
        let r = data.decode(&bytes)?;
        let vt = crate::cache::pool_data::DataMeta::decode(meta, &r)?.vtable.ok_or(bad("vtable"))?;
        for maker in vt.makers {
            let row = b.binding_row(maker).ok_or(bad("vtable maker"))?;
            demand.makers.entry(row.forward.unwrap_or(maker)).or_default().push(id);
        }
    }
    register(u, demand)?;
    pool_link::checkpoint(&mut lap, ObsTiming::Activate);
    Ok(())
}

fn register(u: &mut Unit, demand: Demand) -> Result<()> {
    let demand = Arc::new(demand);
    let b = Arc::get_mut(&mut u.hydrate).and_then(|g| g.pool.get_mut()).and_then(Arc::get_mut)
        .ok_or(bad("pool already shared"))?;
    if demand.fast.is_some() {
        b.boot.storage.images.as_mut().ok_or(bad("missing fast storage"))?.release_bindings();
    }
    directory().lock().unwrap_or_else(|e| e.into_inner()).insert(Arc::as_ptr(&demand) as usize, Arc::downgrade(&demand));
    b.boot.lease = demand;
    Ok(())
}

fn callables(u: &Unit) -> Box<[u64]> {
    if !u.slots.has_callable_hook() { return Box::default(); }
    (0..u.fns.len()).map(|i| u.slots.callable(i as u32)).collect()
}

/// Snapshot each fresh slot's publication sequence and function version,
/// read on `workers` threads. Only the table, the entries and the bridge are shared.
fn runtime_slots(u: &Unit, b: &Bridge, workers: usize) -> Result<RuntimeSlots> {
    const CHUNK: usize = 4096;
    let (table, fns, n) = (&*u.slots, &u.fns, b.slot_count());
    let read = |id: u32| -> Result<Option<InitialVersion>> {
        let word = SlotWord::of(table, id);
        if !word.initialized() { return Err(bad("uninitialized dispatch")); }
        // A published cell (including its aliases) cannot be installed again.
        if b.installed(id).is_some() { return Ok(None); }
        Ok(Some(InitialVersion { version: fns[id as usize].version, expected: word.version() }))
    };
    let mut first = 0;
    let common = loop {
        if first == n { return Ok(RuntimeSlots::default()); }
        if let Some(v) = read(first as u32)? { break v; }
        first += 1;
    };
    let starts: Vec<_> = (first..n).step_by(CHUNK).collect();
    let parts = pool_link::parallel_map(&starts, workers, |_, &start| {
        let mut exceptions = Vec::new();
        for id in start as u32..(start + CHUNK).min(n) as u32 {
            let Some(v) = read(id)? else { continue };
            if common.version != v.version || common.expected.for_stub(table, id) != v.expected { exceptions.push((id, v)); }
        }
        Ok(exceptions)
    })?;
    Ok(RuntimeSlots { common: Some(common), exceptions: parts.into_iter().flatten().collect() })
}

fn target_of(desc: Desc, tls_init: &mut HashMap<Id, Id>) -> Result<Target> {
    Ok(match desc {
        Desc::Thunk(t) => Target::Thunk(t),
        Desc::TierRec { slot, .. } => Target::TierRec(slot),
        Desc::Made(d) => Target::Made(d),
        Desc::Static(d) | Desc::StaticAddr(d) | Desc::Rw(d) | Desc::Data(d) => Target::Data(d),
        Desc::ThreadLocal(t) => {
            if tls_init.insert(t.def, t.initializer).is_some_and(|old| old != t.initializer) {
                return Err(bad("ambiguous TLS initializer"));
            }
            Target::Tls(t.def)
        }
        Desc::Foreign(i) => Target::Foreign(i.def),
        Desc::Missing(i) => Target::Missing(i.def),
        Desc::Site { .. } => Target::Site,
        Desc::Rt { .. } | Desc::Provided { .. } | Desc::Note(_) | Desc::Sandbox { .. } => Target::Other,
    })
}

/// The startup pass has already authenticated the storage closure and pinned
/// the mapped page. Retain the actual placed locals and look up cold winners
/// by slot on demand, without opening the canonical index a second time.
pub(super) fn enable_fast(u: &mut Unit, fast: pool_link::FastPage, request: PoolDemandRequest,
    descriptors: std::collections::BTreeMap<Id, Desc>,
    locals: pool_link::Locals, makers: HashMap<Id, Vec<Id>>, workers: usize, slots: RuntimeSlots, absolute: HashSet<Id>) -> Result<()> {
    let mut lap = std::time::Instant::now();
    let b = u.hydrate.pool_bridge().ok_or(bad("missing bridge"))?;
    if !u.immutable_dispatch() || u.hydrate.state() != HydrateState::Deferred || !request.facts.attests_seal(&b.boot.launch.seal)
        || u.cache.is_some() && u.pool_backend() != PoolBackendMode::PoolV2 { return Err(bad("fast pool selection")); }
    let images = b.boot.storage.images.as_ref().ok_or(bad("missing fast storage"))?;
    let count = (fast.page.count as usize).checked_sub(b.slot_count()).ok_or(bad("fast symbol count"))?;
    let descriptors: Vec<_> = descriptors.into_iter().filter(|(key, desc)| !matches!(desc, Desc::Thunk(id) if id == key)).collect();
    if descriptors.len() > count || fast.page.image().is_none() && descriptors.len() != count {
        return Err(bad("fast symbol count"));
    }
    let cancel = &request.cancel;
    let resolved = pool_link::parallel_map(&descriptors, workers, |_, (key, desc)| {
        if cancel.cancelled() { return Err(Error::Cancelled); }
        let sym = *locals.get(key).ok_or(bad("unplaced fast local"))?;
        Ok(images.demand_local(*key, desc)?.map(|value| (value, sym)))
    })?;
    let mut symbols = crate::fxhash::HashMap::with_capacity_and_hasher(descriptors.len(), Default::default());
    let mut tls_init = HashMap::new();
    for ((key, desc), local) in descriptors.into_iter().zip(resolved) {
        let target = target_of(desc, &mut tls_init)?;
        symbols.insert(key, Symbol { target, local });
    }
    let site_files = b.boot.storage.site_files.iter().map(|(&id, &key)| (key, id)).collect();
    let writable = Mutex::new(b.boot.storage.statics.iter().map(|s| (s.address, Sym::new(s.unbound))).collect());
    if let Some(image) = fast.page.image() { image.linking_roots(false); }
    let PoolDemandRequest { facts, cancel, abi_flags, reach } = request;
    let d = Demand {
        fast: Some(fast), makers, tls_init, absolute, site_files, writable, boot: b.boot.lease.clone(), facts, cancel, abi_flags, symbols, data: OnceLock::new(), image_edges: OnceLock::new(), reach,
        proofs: HashMap::new(), packs: HashMap::new(), candidates: Box::default(),
        names: Box::default(), callable: callables(u),
        slots, patch: u.patch_gen, flights: Mutex::default(), counts: Counters::default(), settled: OnceLock::new(),
        tls_key: pool_link::tls_key_of(u).1, tls_slow: u.env.tls_slow, resume: u.env.resume,
        #[cfg(test)]
        hook: Mutex::default(),
    };
    register(u, d)?;
    pool_link::checkpoint(&mut lap, ObsTiming::Activate);
    Ok(())
}

// Resolve only receiver-owned storage. Never allocate a static, import or
// thread-local place when a lazy body first names it.
fn provisioned(u: &Unit, b: &Bridge, addresses: &HashMap<(bool, u64), Sym>, key: Id, desc: &Desc) -> Option<(Local, Sym)> {
    let storage = &b.boot.storage;
    let images = storage.images.as_ref();
    let symbol = match desc {
        Desc::Thunk(_) => return None,
        Desc::Note(n) => return Some((Local::ReachNote, u.syms.note_str(n))),
        Desc::TierRec { slot, field } => {
            let s = loop_counter_sym(u, b.slot(*slot)?).plus(match field {
                TierField::Loop => 0, TierField::Patch => PATCH_FLAG_OFF, TierField::CopyVersion => COPY_VER_OFF,
            });
            return Some((Local::Symbol(u.syms.value(s)), s));
        }
        Desc::Data(d) | Desc::Made(d) => {
            let s = u.syms.data_at(images?.image(0, *d)?.address)?;
            if matches!(desc, Desc::Made(_)) { u.syms.made_sym(s) } else { s }
        }
        Desc::Static(d) | Desc::StaticAddr(d) | Desc::Rw(d) => {
            let at = images?.image(0, *d)?.address;
            u.syms.rw_sym_at(at).or_else(|| storage.statics.iter().find(|s| s.address == at).map(|s| Sym::new(s.unbound)))?
        }
        Desc::ThreadLocal(t) => Sym::new(storage.tls.get(&t.def)?.unbound),
        Desc::Foreign(i) | Desc::Missing(i) => Sym::new(storage.imports.get(&i.def)?.sym_id),
        Desc::Rt { entry, .. } => u.syms.find_rt(entry)?,
        Desc::Site { .. } | Desc::Provided { .. } => {
            let Local::Symbol(value) = images?.code_local(key).ok()? else { return None };
            *addresses.get(&(matches!(desc, Desc::Site { .. }), value))?
        }
        Desc::Sandbox { .. } => return None,
    };
    Some((images?.code_local(key).ok()?, symbol))
}

#[derive(Default)]
struct Counters {
    startup_prepared: AtomicU32,
    startup_total: AtomicU32,
    links: AtomicU64,
    waits: AtomicU64,
    misses: AtomicU64,
    stalls: AtomicU64,
    installs: AtomicU64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub links: u64,
    pub waits: u64,
    pub misses: u64,
    pub stalls: u64,
    pub installs: u64,
}

#[cfg(test)]
pub(super) fn with_image<R>(b: &Bridge, f: impl FnOnce(&crate::cache::pool_index::MappedImage) -> R) -> R {
    f(lookup(b).unwrap().fast.as_ref().unwrap().page.image().unwrap())
}

#[cfg(test)]
pub(super) fn check_startup_operands(u: &Unit, b: &Bridge, bytes: &[u8]) {
    use record::startup::{Body, Target};
    let d = lookup(b).unwrap();
    let fast = d.fast.as_ref().unwrap();
    let image = fast.page.image().unwrap();
    let rows = image.startup_rows(image.startup.len() as u32).unwrap();
    let item = rows.get(0).unwrap();
    let open = || Body::decode(bytes, 0, item.object_id, fast.page.inputs, pool_link::ARCH, image.head.total_syms()).unwrap();
    let reject = |body: Body, inputs| {
        let mut wire = body.encode(0, inputs, pool_link::ARCH).unwrap();
        let mut row = item;
        row.raw_len = wire.len() as u64;
        assert!(d.sealed_piece(b, &u.slots, row, &mut wire, &[], image.launch().unwrap().profile_gen(0).unwrap(), &mut StartupScratch::default()).is_err());
        assert!(b.installed(0).is_none());
    };
    reject(open(), Id::ZERO);
    let mut stale = open();
    stale.stamp = fast.page.stamps.len() as u32;
    reject(stale, fast.page.inputs);
    let mut bad = open();
    bad.targets.push(Target::Slot(image.head.total_syms()));
    reject(bad, fast.page.inputs);
    let mut bad = open();
    bad.targets.push(Target::DataRo(u32::MAX));
    reject(bad, fast.page.inputs);
}

#[cfg(test)]
pub(super) fn check_startup_rollback(u: &mut Unit, n: usize, root: &std::path::Path) {
    use os::mem::inject::{self, Op};
    let gate = u.hydrate.clone();
    let b = gate.pool_bridge().unwrap();
    let d = lookup(b).unwrap();
    let unpublished = |u: &Unit| {
        for id in 0..n as u32 {
            assert!(b.installed(id).is_none());
            assert!(!u.fns[id as usize].is_compiled());
            assert_eq!(SlotWord::of(&u.slots, id).load(Ordering::Acquire), u.slots.stub(id));
        }
    };
    // SAFETY: the isolated test pins the private Unit through each
    // synchronous run and through the explicit background join below.
    let prepare = |u: &mut Unit| unsafe { prepare_prelink_with_cohort(u, PrelinkOrder::Observed, Some(root)) }.unwrap();
    let fault = inject::fail(Op::Sync, None, os::mem::CodeMemError::SyncFailed);
    prepare(u).task.unwrap()();
    assert_eq!(fault.hits(), 1);
    drop(fault);
    unpublished(u);

    let cancel = d.cancel.clone();
    *d.hook.lock().unwrap() = Some(Arc::new(move |phase| {
        if phase == "sync" { cancel.store(true, Ordering::Release); }
    }));
    prepare(u).task.unwrap()();
    assert!(d.cancel.swap(false, Ordering::AcqRel));
    *d.hook.lock().unwrap() = None;
    unpublished(u);

    // Neither presentation alone nor a complete prefix alone opens the
    // cold stream. Test both orders with the same sealed image.
    let previous = FIRST_PRESENT.swap(true, Ordering::AcqRel);
    let tail: Vec<_> = (n as u32..b.slot_count() as u32).filter(|&id| b.mapped_o3(id) && b.installed(id).is_none()).collect();
    assert!(!tail.is_empty());
    let cold = cold_blocks(b);
    prepare(u).after_present.unwrap()();
    assert_eq!(cold_blocks(b), cold);
    FIRST_PRESENT.store(false, Ordering::Release);
    let launch = prepare(u);
    launch.task.unwrap()();
    assert_eq!(startup_progress(&gate), Some((n as u32, n as u32)));
    launch.after_present.unwrap()();
    assert_eq!(cold_blocks(b), cold);
    assert!(tail.iter().all(|&id| b.installed(id).is_none()));

    // Hold the owner until the prelink observes a queued main request.
    // Its next turn must resume the same batch, without claiming demand.
    FIRST_PRESENT.store(true, Ordering::Release);
    let task = prepare(u).after_present.unwrap();
    let (send, received) = std::sync::mpsc::channel();
    *d.hook.lock().unwrap() = Some(Arc::new(move |phase| {
        if phase == "yield" { let _ = send.send(()); }
    }));
    let from = u.start_order.len();
    let (worker, yielded) = owner::call(owner::Class::Program, || {
        let worker = std::thread::spawn(move || {
            let main = MAIN_TID.swap(owner::current_thread(), Ordering::AcqRel);
            owner::post_queued(owner::Class::Program, || ());
            MAIN_TID.store(main, Ordering::Release);
            assert!(owner::main_waiting());
            task();
        });
        (worker, received.recv_timeout(std::time::Duration::from_secs(1)).is_ok())
    });
    worker.join().unwrap();
    FIRST_PRESENT.store(previous, Ordering::Release);
    *d.hook.lock().unwrap() = None;
    assert!(yielded);
    assert_eq!(u.start_order.len(), from);
    for id in tail {
        let hit = b.installed(id).expect("background O3 winner").code;
        assert_eq!(installed(u, b, id), Some(hit), "the first call bypasses the demand probe");
        assert_eq!(slot_word(u, id), hit);
    }
    assert_eq!(stats(&gate), Some(Stats::default()));
}

#[cfg(test)]
pub(super) fn generic_startup_size(b: &Bridge, n: u32) -> u64 {
    let d = lookup(b).unwrap();
    let page = &d.fast.as_ref().unwrap().page;
    let pack_id = page.image().unwrap().packs[0].entry.pack_id;
    pack::generic_startup_size(pack_id, n, &mut |id| {
        let row = page.row(id)?;
        let loc = page.locator(row.pack_idx, row.frame_id, row.raw_off, row.raw_len)?;
        let bytes = d.record(loc, row.object_id, RecordKind::Fn).unwrap();
        Ok((row.object_id, bytes.to_vec()))
    })
}

#[cfg(test)]
pub(super) fn cold_blocks(b: &Bridge) -> [usize; 6] {
    lookup(b).unwrap().fast.as_ref().unwrap().page.image().unwrap().cold_blocks()
}

pub fn stats(gate: &HydrateGate) -> Option<Stats> {
    let d = lookup(gate.pool_bridge()?)?;
    let c = &d.counts;
    Some(Stats { links: c.links.load(Ordering::Relaxed), waits: c.waits.load(Ordering::Relaxed),
        misses: c.misses.load(Ordering::Relaxed), stalls: c.stalls.load(Ordering::Relaxed),
        installs: c.installs.load(Ordering::Relaxed) })
}

/// Completed bodies in the startup stream. Publication still happens as one
/// group after mapping. A splash tick can skip a contended sample.
pub fn startup_progress(gate: &HydrateGate) -> Option<(u32, u32)> {
    let key = lease_key(gate.pool_bridge()?);
    let d = directory().try_lock().ok()?.get(&key)?.upgrade()?;
    let total = d.counts.startup_total.load(Ordering::Acquire);
    (total != 0).then(|| (d.counts.startup_prepared.load(Ordering::Relaxed), total))
}

/// Device handoff between pack streams. A concurrent reader keeps its own
/// Arc to verified bytes until it has finished assembling the record.
pub fn release_resident(gate: &HydrateGate) {
    if let Some(d) = gate.pool_bridge().and_then(|b| lookup(b)) {
        if let Some(fast) = &d.fast { fast.release_frames(); }
    }
    crate::pack::release_resident();
}

/// The slot's immutable name or a cold-demanded body's diagnostic name.
pub fn slot_diag_name(gate: &HydrateGate, id: u32) -> Option<Arc<str>> {
    let b = gate.pool_bridge()?;
    let demand = lookup(b)?;
    if demand.fast.is_some() {
        return b.slot_name(id).filter(|n| !n.is_empty()).map(Arc::from);
    }
    demand.names.get(id as usize)?.get().cloned()
}

thread_local! {
    static PROBING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether this is the program's main (UI) thread: a read or a wait here is a stall a frame sees.
pub(super) fn on_ui_thread() -> bool {
    let tid = MAIN_TID.load(Ordering::Relaxed);
    tid != 0 && current_thread_id() == tid
}

fn can_probe() -> bool {
    !owner::is_owner() && front_reads_held() == 0 && FRONT_RW.try_read().is_ok()
        && !PROBING.try_with(|p| p.get()).unwrap_or(true)
}

pub(super) fn may_wait() -> bool {
    !in_thread_exit() && can_probe()
}

// Urgency hooks can synchronously re-enter the lazy stub. Keep the
// outer probe marked until the hook has returned to its caller.
pub(super) fn urgent(gate: &HydrateGate, reason: HydrateDemand) {
    let _probe = PROBING.try_with(|p| !p.replace(true)).unwrap_or(false).then(|| Probe);
    gate.request(reason);
}

pub(super) fn cancellation(gate: &HydrateGate) -> Option<Arc<AtomicBool>> {
    Some(lookup(gate.pool_bridge()?)?.cancel.clone())
}

struct Probe;
impl Drop for Probe {
    fn drop(&mut self) { PROBING.with(|p| p.set(false)); }
}

struct Claim<'a> {
    demand: &'a Demand,
    key: (u32, u32),
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        let flight = self.demand.flights.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.key).unwrap();
        if let Some(flight) = flight {
            *flight.done.lock().unwrap_or_else(|e| e.into_inner()) = true;
            flight.wake.notify_all();
        }
    }
}

enum ImageLocal {
    Tier(u32, TierField),
    Object { at: u64, size: u64, align: u64, desc: Desc },
    Note(String),
    Site { file: Id, path: String, pos: u32, line: u32, col: u32, msg: String },
}

struct Piece<'a> {
    pending: Vec<(usize, ImageLocal)>,
    id: u32,
    sym: Id,
    kind: CodeKind,
    len: u32,
    code: Cow<'a, [u8]>,
    relocs: Vec<relax_pool_wire::WireReloc>,
    binds: Vec<Bind>,
    align: u64,
    unwind: UnwindInfo,
    part: Option<(u32, UnwindInfo)>,
    object: Object,
    name: Option<String>,
}

impl Piece<'_> {
    fn code(&self) -> PoolCode<'_> {
        assert!(self.pending.is_empty(), "unplaced local");
        let twin = self.object.verdict().mode == LoweringMode::Plain;
        PoolCode { kind: PoolCodeKind::Body { id: self.id, kind: self.kind, twin }, code: &self.code,
            relocs: &self.relocs, binds: &self.binds, align: self.align, group: None }
    }

    fn resident(mut self, batch: &PublishedPoolBatch, i: usize) -> Linked {
        let at = batch.at[i];
        // SAFETY: link_pool_batch synchronized this complete extent in
        // the pinned Unit's window. Its code remains immutable.
        unsafe { self.object.linked_at(batch, at, self.len); }
        Linked { at, len: self.len, kind: self.kind, unwind: Some(self.unwind),
            part: self.part, object: Arc::new(self.object), name: self.name }
    }
}

struct Linked {
    at: u64,
    len: u32,
    kind: CodeKind,
    unwind: Option<UnwindInfo>,
    part: Option<(u32, UnwindInfo)>,
    object: Arc<Object>,
    name: Option<String>,
}

/// Why a cold link stopped. A body that does not exist or is not this receiver's is a genuine
/// miss; anything else leaves the candidate for the frontend's own attempt.
#[derive(Debug)]
enum Miss {
    NoCandidate,
    Stale,
    Failed(&'static str, Error),
}

impl From<Error> for Miss {
    fn from(error: Error) -> Self { Miss::Failed("prepare", error) }
}

impl From<WireError> for Miss {
    fn from(error: WireError) -> Self { Miss::Failed("image", error.into()) }
}

impl From<PoolPublishError> for Miss {
    fn from(error: PoolPublishError) -> Self { Miss::Failed("map", Error::Publish(error)) }
}

impl Miss {
    fn decision(self) -> RejectionReason {
        match self {
            Miss::NoCandidate => RejectionReason::NoEntry,
            Miss::Stale => RejectionReason::StaleEpoch,
            Miss::Failed(..) => RejectionReason::LinkFailed,
        }
    }
}

impl Demand {
    #[cfg(test)]
    fn checkpoint(&self, phase: &str) {
        let hook = self.hook.lock().unwrap().clone();
        if let Some(h) = hook { h(phase); }
    }

    /// Only callback preparation needs reverse lookup by data identity.
    /// Keep a cancelled attempt retryable, even across concurrent schedules.
    fn initializer(&self, id: Id) -> Result<&Data> {
        if self.data.get().is_none() {
            let _kept = crate::zone_alloc::kept();
            let items = self.fast.as_ref().ok_or(bad("missing initializer plan"))?.initializers()?;
            let mut data = HashMap::with_capacity(items.len());
            for item in items {
                if self.cancel.cancelled() { return Err(Error::Cancelled); }
                let (entry, digest, _) = item?;
                if data.insert(entry.data_id, Data { entry, digest, edges: OnceLock::new() }).is_some() {
                    return Err(bad("duplicate initializer"));
                }
            }
            let _ = self.data.set(data);
        }
        self.data.get().and_then(|data| data.get(&id)).ok_or(bad("unproven initializer"))
    }

    /// The observed order already names a physical slot. Its frozen
    /// binding and the winner must belong to this exact generation.
    fn elect_slot(&self, b: &Bridge, slot: u32) -> Option<(Id, FunctionEntry)> {
        let fast = self.fast.as_ref()?;
        let row = fast.page.row(slot).ok()?;
        if row.alias_target != u32::MAX || row.raw_len == 0 || !b.boot.bindings.matches(&fast.page, slot, &row) { return None; }
        let entry = fast.page.function(&row).ok()?;
        cert::admit(b.mode(slot), &entry.verdict).ok()?;
        Some((row.sym, entry))
    }

    fn elect(&self, b: &Bridge, slot: u32, sym: Id) -> Option<FunctionEntry> {
        if self.fast.is_some() {
            let (key, entry) = self.elect_slot(b, slot)?;
            return (key == sym).then_some(entry);
        }
        let row = b.slot_row(slot)?;
        if row.sym != sym { return None; }
        let mode = b.mode(slot);
        let family = row.family;
        let first = self.candidates.partition_point(|f| f.fn_code_key < family);
        let choices = self.candidates[first..].iter().take_while(|f| f.fn_code_key == family);
        index::select_candidate(family, mode, choices, |f| {
            Ok(cert::admit(mode, &f.verdict).is_ok() && self.proofs.get(&f.cert_digest).is_some_and(|p|
                p.summary_digest() == f.dep_summary_digest && p.validate(&sym, &*self.facts).is_hit()))
        }, &*self.cancel).ok()?.copied()
    }

    /// A record through the pack's resident directory. A function record of either schema: the
    /// stamped one is authenticated whole, a schema 1 fixture by `admit_body`.
    fn record(&self, loc: FrameLocator, id: Id, kind: RecordKind) -> Result<pool_link::RecordBytes> {
        if let Some(fast) = &self.fast { return fast.record(loc, id, kind, &*self.cancel); }
        let p = self.packs.get(&loc.pack_id).ok_or(Error::CorruptFrame)?;
        if on_ui_thread() { jit_obs().inc_ui_sync_io(1); }
        jit_obs().inc_pool_bytes(loc.raw_len);
        if kind == RecordKind::Fn {
            match p.stamped(&loc, id, &*self.cancel) {
                Err(PoolOpError::Wire(WireError::BadVersion { found: 1 })) => {}
                done => return done.map(pool_link::RecordBytes::Owned).map_err(Error::from),
            }
        }
        Ok(pool_link::RecordBytes::Owned(p.record(&loc, id, kind, &*self.cancel)?))
    }

    fn prepare(&self, b: &Bridge, table: &SlotTable, id: u32, sym: Id, item: u32) -> std::result::Result<Piece<'static>, Miss> {
        let entry = self.elect(b, id, sym).ok_or(Miss::NoCandidate)?;
        let bytes = self.record(entry.locator, entry.object_id, RecordKind::Fn).map_err(|e| Miss::Failed("record", e))?;
        self.prepare_record(b, table, id, sym, item, entry, &bytes)
    }

    // Workers authenticate descriptors and resolve slab addresses. Only the
    // owner can intern receiver symbols and allocate diagnostic site numbers.
    fn image_local(&self, image: &crate::cache::pool_index::MappedImage, b: &Bridge, object: &mut Object,
        key: Id, desc: Desc, placed: Option<&FastDataMap>) -> Result<ImageLocal> {
        let images = b.boot.storage.images.as_ref();
        Ok(match desc {
            Desc::TierRec { slot, field } => {
                let id = b.slot(slot).ok_or(Error::MissingCompulsoryObject(slot))?;
                object.references.push(id);
                ImageLocal::Tier(id, field)
            }
            Desc::Made(id) | Desc::Data(id) | Desc::Static(id) | Desc::StaticAddr(id) | Desc::Rw(id) => {
                let at = object.data.bind(images, object.domain, id)?;
                // bind checked this identity, domain and slab. An ordinal
                // already supplies the exact row of the same pinned table.
                let (size, align) = if let Some(item) = placed {
                    if item.data_id != id { return Err(bad("image ordinal")); }
                    (item.size, item.align)
                } else {
                    let item = images.and_then(|m| m.image(object.domain, id)).ok_or(bad("image object"))?;
                    (item.size, item.align)
                };
                if matches!(desc, Desc::Made(_)) { object.links.makes.push(at); }
                if matches!(desc, Desc::StaticAddr(_)) && !self.absolute.contains(&id) { return Err(bad("absolute static")); }
                ImageLocal::Object { at, size, align: u64::from(align), desc }
            }
            Desc::Note(note) => ImageLocal::Note(note),
            Desc::Site { file, pos, line, col, msg } => {
                let path = pool_link::image_path(image, file, false)?;
                ImageLocal::Site { file, path, pos, line, col, msg }
            }
            // Runtime entries, TLS and imports must have been admitted at launch.
            _ => return Err(Error::MissingCompulsoryObject(key)),
        })
    }

    fn place_locals<'a, 'p: 'a>(&self, u: &mut Unit, pieces: impl IntoIterator<Item = &'a mut Piece<'p>>) -> std::result::Result<(), Miss> {
        let mut writable = None;
        for p in pieces {
            if p.pending.is_empty() { continue; }
            p.object.links.symbols.reserve(p.pending.len());
            for (index, pending) in p.pending.drain(..) {
                if u.syms.len() >= crate::syms::SYM_CAP { return Err(Error::RelayoutRequired.into()); }
                let (local, sym) = match pending {
                    ImageLocal::Tier(id, field) => {
                        let sym = loop_counter_sym(u, id).plus(match field {
                            TierField::Loop => 0, TierField::Patch => PATCH_FLAG_OFF, TierField::CopyVersion => COPY_VER_OFF,
                        });
                        if sym.off != 0 { p.object.links.guards.push(sym); }
                        (Local::Symbol(u.syms.value(sym)), sym)
                    }
                    ImageLocal::Object { at, size, align, desc } => match desc {
                        Desc::Made(_) => {
                            let s = u.syms.data_at(at).filter(|&s| u.syms.is_vtable_sym(s)).ok_or(bad("image vtable"))?;
                            let sym = u.syms.made_sym(s);
                            (Local::Symbol(u.syms.value(sym)), sym)
                        }
                        Desc::Data(_) if at < u.data_end => {
                            let s = u.syms.data_at(at).unwrap_or_else(||
                                u.syms.add_data(at, size, align, crate::syms::DataKind::Relocs(Vec::new()), false));
                            (Local::Symbol(at), s)
                        }
                        Desc::Static(_) | Desc::StaticAddr(_) | Desc::Rw(_) if at >= u.data_end => {
                            let table = writable.get_or_insert_with(|| self.writable.lock().unwrap_or_else(|e| e.into_inner()));
                            let sym = *table.entry(at).or_insert_with(|| u.syms.snapshot_static(at, size, align));
                            let off = at.checked_sub(u.syms.dom0()).and_then(|v| u32::try_from(v).ok()).ok_or(bad("image domain"))?;
                            let local = if matches!(desc, Desc::StaticAddr(_)) { Local::Symbol(at) } else { Local::Domain(off) };
                            (local, sym)
                        }
                        _ => return Err(bad("image slab binding").into()),
                    },
                    ImageLocal::Note(note) => (Local::ReachNote, u.syms.note_str(&note)),
                    ImageLocal::Site { file, path, pos, line, col, msg } => {
                        let id = if u.hydrate.is_ready() {
                            let anchors = crate::dirs::Anchors::current(&crate::std_dir());
                            u.prog.file_paths.iter().position(|p| crate::cache::pool_runtime::pool_file_id(&anchors, p) == Some(file))
                                .and_then(|i| u32::try_from(i).ok()).ok_or(bad("unbound source file"))?
                        } else { *self.site_files.get(&file).ok_or(bad("missing site file"))? };
                        let sym = u.site_syms_raw(id, &path, pos, line, col, &msg);
                        (Local::Symbol(u.syms.value(sym)), sym)
                    }
                };
                p.object.links.symbols.push(sym.id);
                p.binds[index] = Bind::Fixed(local);
            }
        }
        Ok(())
    }

    fn prepare_record(&self, b: &Bridge, table: &SlotTable, id: u32, sym: Id, item: u32, entry: FunctionEntry, bytes: &[u8])
        -> std::result::Result<Piece<'static>, Miss> {
        let links = |reads: &[cert::CertRead]| pool_link::proof_links(b, reads).map_err(|e| Miss::Failed("dependencies", e));
        let (proof, links) = if let Some(fast) = &self.fast {
            let (proof, reads) = fast.page.verify(id, sym, self.facts.as_ref()).map_err(|e| Miss::Failed("certificate", e.into()))?;
            (proof, links(&reads)?)
        } else {
            let proof = &self.proofs[&entry.cert_digest];
            (proof.clone(), links(proof.reads())?)
        };
        let body = match &self.fast {
            Some(fast) => fast.body(bytes, &entry, &proof, self.abi_flags),
            None => admit_body(bytes, &entry, self.abi_flags),
        };
        let r = match body {
            Ok(r) => r,
            Err(Refusal::Stale) => return Err(Miss::Stale),
            Err(Refusal::Corrupt) => return Err(Miss::Failed("body", Error::CorruptFrame)),
        };
        #[cfg(test)]
        self.checkpoint("decode");
        let mut object = Object::new(entry, proof, u64::from(r.abi_flags), links).map_err(|e| Miss::Failed("entry", e.into()))?;
        let (relocs, uses) = pool_link::FunctionUse::collect(&r)?;
        let images = b.boot.storage.images.as_ref();
        let mut pending = Vec::new();
        let image = self.fast.as_ref().and_then(|f| f.page.image());
        let mut binds = Vec::with_capacity(r.syms.len());
        for (i, key) in r.syms.iter().enumerate() {
            if key == SELF_SYM { binds.push(Bind::Item(item)); continue; }
            let symbol = self.symbols.get(&key);
            let target = if let Some(s) = symbol {
                s.target
            } else if let Some(image) = image {
                if image.slot(&key)?.is_some() { Target::Thunk(key) }
                else {
                    let desc = pool_link::image_desc(image, key, false)?.ok_or(Error::MissingCompulsoryObject(key))?;
                    if let Desc::Thunk(t) = desc { Target::Thunk(t) }
                    else {
                        pending.push((i, self.image_local(image, b, &mut object, key, desc, None)?));
                        binds.push(Bind::Fixed(Local::ReachNote));
                        continue;
                    }
                }
            } else { Target::Thunk(key) };
            if let Target::Thunk(target) = target {
                let slot = b.slot(target).ok_or_else(|| Miss::Failed("thunk", Error::MissingCompulsoryObject(target)))?;
                let callable = self.callable.get(slot as usize).copied().unwrap_or_else(|| table.thunk(slot));
                binds.push(uses[i].bind(&mut object, key, target, slot, table, callable)?);
                continue;
            }
            let (local, s) = symbol.and_then(|s| s.local).ok_or_else(|| Miss::Failed("local", Error::MissingCompulsoryObject(key)))?;
            match target {
                Target::TierRec(slot) => {
                    object.references.push(b.slot(slot).ok_or_else(|| Miss::Failed("tier record", Error::MissingCompulsoryObject(slot)))?);
                    if s.off != 0 { object.links.guards.push(s); }
                }
                Target::Made(d) | Target::Data(d) => {
                    let address = object.data.bind(images, object.domain, d)?;
                    if matches!(target, Target::Made(_)) { object.links.makes.push(address); }
                }
                Target::Tls(def) => object.tls.push(def),
                Target::Foreign(def) | Target::Missing(def) => object.imports.push(def),
                _ => {}
            }
            object.links.symbols.push(s.id);
            binds.push(Bind::Fixed(local));
        }
        object.links.body_calls.sort_unstable();
        object.links.body_calls.dedup();
        if let Some(vtables) = self.makers.get(&sym).or_else(|| self.fast.as_ref()?.image_makers.get(&id)) {
            for &vt in vtables {
                object.links.makes.push(object.data.bind(images, object.domain, vt)?);
            }
            object.links.makes.sort_unstable();
            object.links.makes.dedup();
        }
        let code = pool_link::body_bytes(&r)?;
        let split = rir::split_unwind_info(&code);
        if code.len() % 4 != 0 || split.code_len != r.code.len() || split.host.as_ref().map(|h| h.sp_off) != Some(r.frame_size)
            || split.part.as_ref().map(|p| u64::from(p.0)) != r.part.map(|p| p.offset) {
            return Err(bad("unwind boundaries").into());
        }
        let kind = CodeKind::from_pool_tier(entry.verdict, origin::IMAGE).ok_or(bad("tier"))?;
        let name = if self.fast.is_none() { diag_name(&r) } else { None };
        Ok(Piece { pending, id, sym, kind, len: split.code_len as u32, code: Cow::Owned(code), relocs, binds, align: u64::from(r.code_align),
            unwind: split.host.unwrap(), part: split.part, object, name })
    }

    /// Maps `code` into `sealed` when that has room for it (`code_mem::link_sealed_first`), else
    /// into `target`.
    fn map(&self, sealed: Option<PoolTarget<'_>>, target: PoolTarget<'_>, code: &[PoolCode<'_>], workers: usize, cancel: &dyn Cancel)
        -> std::result::Result<PublishedPoolBatch, Miss> {
        let batch = PoolBatch { code, target, tls_key: Some(self.tls_key), tls_slow: Some(self.tls_slow),
            resume: Some(self.resume), separate_groups: None, strict_wx: true, workers };
        // Synchronize without registering a PC range. A losing reservation
        // never publishes its unwind records or dispatch word.
        let published = code_mem::link_sealed_first(None, sealed, &batch, cancel)?;
        #[cfg(test)]
        self.checkpoint("sync");
        Ok(published)
    }

    fn commit(&self, up: *mut Unit, b: &Arc<Bridge>, id: u32, sym: Id, epoch: u64, linked: Linked, cause: LinkCause,
        refs: &mut RefList) -> bool {
        let object = &linked.object;
        // Re-election can call host code. Do it before borrowing any owner
        // state, and replay the validated answers inside the gate.
        let captured;
        let answers: &dyn cert::FactEnv = if self.fast.is_some() {
            &*self.facts
        } else {
            let Some(entry) = object.entry() else { return false };
            if self.elect(b, id, sym) != Some(entry) { return false; }
            let Some(snapshot) = Answers::capture(sym, &object.proof, &*self.facts) else { return false };
            captured = snapshot;
            &captured
        };
        // SAFETY: the requesting call pins this Unit through the owner turn.
        let u = unsafe { &mut *up };
        let Some(slot) = self.available(u, b, id, epoch, object) else { return false };
        let published = Bridge::publish_at(u, id, sym, slot.version, object.clone(), answers, cause, |u, id| {
            let mut bodies = [(id, slot, linked)];
            let stamp = Self::register(u, &mut bodies, refs);
            let [(_, slot, linked)] = bodies;
            self.release(u, id, slot, linked, cause, stamp);
        });
        if published { Self::after_install(u, b, id); }
        published
    }

    fn available(&self, u: &Unit, b: &Arc<Bridge>, id: u32, epoch: u64, object: &Object) -> Option<InitialVersion> {
        let slot = self.slots.get(&u.slots, id)?;
        let unchanged = |i: u32, s: InitialVersion| {
            let f = &u.fns[i as usize];
            let w = SlotWord::of(&u.slots, i);
            !f.is_compiled() && !f.is_borrowed() && f.version == s.version && f.patch_gen() == 0 && f.alias_of().is_none()
                && w.version() == s.expected && w.load(Ordering::Acquire) == u.slots.stub(i)
        };
        if !u.hydrate.pool_bridge().is_some_and(|live| Arc::ptr_eq(live, b)) || u.hydrate.is_ready() && u.hydrate.runtime_missing()
            || u.pool_call_stopped() || self.cancel.cancelled() || patch_epoch() != epoch || u.patch_gen != self.patch
            || PATCH_OPEN.load(Ordering::Acquire) || RELOADING.load(Ordering::Acquire) != 0
            || b.installed(id).is_some() || !unchanged(id, slot)
            || b.aliases(id).iter().any(|&a| !self.slots.get(&u.slots, a).is_some_and(|s| unchanged(a, s)))
            || !pool_promotes(object.verdict(), u.pool_incumbent(id)) { return None; }
        Some(slot)
    }

    fn register(u: &Unit, bodies: &mut [(u32, InitialVersion, Linked)], refs: &mut RefList) -> u64 {
        let _kept = crate::zone_alloc::kept();
        let stamp = Unit::first_code_timestamp();
        let ms = crate::clock::ms_since_start() as u32;
        // Keep the table locks disjoint. Release both before changing
        // dispatch words or attaching aliases.
        let mut code = u.code.write().unwrap_or_else(|e| e.into_inner());
        if bodies.len() > 1 { code.reserve_prelinked(bodies.len(), 0); }
        for (id, _, body) in bodies.iter_mut() {
            let object = &body.object;
            refs.clear();
            refs.slots.extend_from_slice(&object.references);
            for &taken in &object.links.taken { refs.slot(taken, true); }
            for &s in &object.links.symbols { refs.sym_ref(s, &u.syms); }
            let verdict = object.verdict();
            code.install_body(body.at, body.len, *id, body.unwind.take(), body.part.take(),
                body.kind, verdict.mode == LoweringMode::Plain, Some(&object.links.inlined), None, None, ms);
            code.note_pool_refs(body.at, refs);
        }
        drop(code);
        let mut groups = u.code_groups.lock().unwrap_or_else(|e| e.into_inner());
        if bodies.len() > 1 { groups.pool_tiers.reserve(bodies.len()); }
        for (_, _, body) in bodies { groups.pool_tiers.insert(body.at, body.object.verdict()); }
        stamp
    }

    fn release(&self, u: &mut Unit, id: u32, slot: InitialVersion, linked: Linked, cause: LinkCause, stamp: u64) {
        let Linked { at, len, object, name, .. } = linked;
        let _kept = crate::zone_alloc::kept();
        let verdict = object.verdict();
        // Pre-front lazy words have no counter or off-owner writer. The
        // source fence, gate exclusion and final version check in publish
        // cover attach/shutdown through this infallible release.
        if let Some(name) = name { let _ = self.names[id as usize].set(name.into()); }
        let f = &mut u.fns[id as usize];
        f.code = at;
        f.code_len = len;
        f.version += 1;
        f.set_compiled(true);
        if cause == LinkCause::Observed { f.set_ran_before(true, Ordering::Relaxed); }
        // A private domain may still be rolled back at its source fence.
        if cause != LinkCause::Pending { pool_link::linked_tier(f, verdict.rank); }
        u.note_first_code_at(id, stamp);
        if !u.aux && cause == LinkCause::Demand {
            // Snapshot before the next install so a busy UI cannot
            // turn an idle-delayed cohort save into a whole session.
            if self.settled.get().is_none() && crate::postframe::FRAMES.load(Ordering::Relaxed) >= 5 {
                let _ = self.settled.set(u.start_order.len());
            }
            order_install(u, id);
            if !object.links.body_calls.is_empty() { crate::harness::reach::note(id, object.links.body_calls.iter().copied()); }
        }
        // SAFETY: link_pool_batch synchronized the entire mapping,
        // pinned above through Unit teardown. Metadata precedes dispatch.
        unsafe { SlotWord::of(&u.slots, id).commit_install(slot.expected, at, &[], &NeverCancel, || {}) }
            .expect("exclusive pre-front lazy word");
        u.first_code.fetch_add(u64::from(len), Ordering::Relaxed);
        if cause == LinkCause::Demand {
            self.counts.installs.fetch_add(1, Ordering::Relaxed);
            jit_obs().inc_direct_installs(1);
            if !u.aux { jit_obs().record_decision(id, ObsDecision::Selected(SelectionReason::DemandLinked)); }
        }
    }

    fn after_install(u: &mut Unit, b: &Bridge, id: u32) {
        let ready = u.hydrate.is_ready();
        if !ready && !u.hydrate.counts_restored() { return; }
        if let Some(hit) = b.installed(id) {
            if ready { u.restore_pool_bodies(b, std::iter::once((id, hit))); }
            u.arm_pool_counters([(id, hit.code)]);
        }
    }

}

struct Answers {
    reads: HashMap<(cert::ReadKind, cert::Subject, Id), cert::Fact>,
    graph: Option<Id>,
    attested: bool,
}

impl Answers {
    fn capture(sym: Id, proof: &cert::Cert, env: &dyn cert::FactEnv) -> Option<Self> {
        let graph = match proof.coverage() { cert::Coverage::GraphEnv(_) => Some(env.graph_env()?), _ => None };
        // (an attested graph leaves single reads open: Cert::validate waives those alone)
        let attested = graph.is_some() && env.attests_graph_reads();
        let mut reads = HashMap::new();
        for r in proof.reads() {
            let subject = if r.subject == cert::Subject::SelfRef { cert::Subject::Code(sym) } else { r.subject };
            match env.answer(r.kind, &subject, &r.context) {
                Some(fact) => { reads.insert((r.kind, subject, r.context), fact); }
                None if attested => {}
                None => return None,
            }
        }
        Some(Self { reads, graph, attested })
    }
}

impl cert::FactEnv for Answers {
    fn answer(&self, kind: cert::ReadKind, subject: &cert::Subject, context: &Id) -> Option<cert::Fact> {
        self.reads.get(&(kind, *subject, *context)).copied()
    }
    fn graph_env(&self) -> Option<Id> { self.graph }
    fn attests_graph_reads(&self) -> bool { self.attested }
}

fn installed(u: &Unit, b: &Bridge, id: u32) -> Option<u64> {
    let hit = b.installed(id)?;
    let target = SlotWord::of(&u.slots, id).load(Ordering::Acquire);
    let counting = u.tier1.is_some() && {
        let rec = tier_rec(&u.slots, id);
        // SAFETY: this is a prepared slot. Its counter record remains in
        // the pinned table even if the body is concurrently promoted.
        unsafe { (*rec.add(2)).load(Ordering::Acquire) == target && (*rec.add(1)).load(Ordering::Acquire) == hit.code }
    };
    ((target == hit.code || counting) && !u.pool_call_stopped() && u.hydrate.state() != HydrateState::Failed).then_some(target)
}

impl Demand {
    /// The window borrows inline Unit counters. Finish mapping on the
    /// owner before the exclusive dispatch update.
    unsafe fn map_one(&self, up: *mut Unit, b: &Arc<Bridge>, epoch: u64, mut piece: Piece, cause: LinkCause)
        -> std::result::Result<bool, Miss> {
        let _kept = crate::zone_alloc::kept();
        if self.cancel.cancelled() || (*up).pool_call_stopped() || b.installed(piece.id).is_some() { return Ok(false); }
        self.place_locals(&mut *up, std::slice::from_mut(&mut piece))?;
        // One cold body seals only where that takes no page of its own.
        let sealed = (*up).sealed_window().filter(|_| (*up).seal_granule() == 1);
        let mapped = self.map(sealed, (*up).pool_window(), &[piece.code()], 1, &*self.cancel)?;
        Ok(self.commit(up, b, piece.id, piece.sym, epoch, piece.resident(&mapped, 0), cause, &mut RefList::default()))
    }

    /// `map_one` for a wave of pieces (prepared with their ordinals in `pieces`' order): one
    /// batch, sealed where the band has room, then each committed on its own. Whether any was.
    unsafe fn map_wave(&self, up: *mut Unit, b: &Arc<Bridge>, epoch: u64, mut pieces: Vec<Piece>, cause: LinkCause)
        -> std::result::Result<bool, Miss> {
        let _kept = crate::zone_alloc::kept();
        if self.cancel.cancelled() || (*up).pool_call_stopped() || pieces.iter().all(|p| b.installed(p.id).is_some()) { return Ok(false); }
        self.place_locals(&mut *up, &mut pieces)?;
        // Every piece keeps its ordinal for self relocations, even one a caller has won since.
        let code: Vec<_> = pieces.iter().map(Piece::code).collect();
        let mapped = self.map((*up).sealed_window(), (*up).pool_window(), &code, 1, &*self.cancel)?;
        let mut refs = RefList::default();
        let mut any = false;
        for (i, p) in pieces.into_iter().enumerate() {
            let (id, sym) = (p.id, p.sym);
            if b.installed(id).is_none() {
                any |= self.commit(up, b, id, sym, epoch, p.resident(&mapped, i), cause, &mut refs);
            }
        }
        Ok(any)
    }

    unsafe fn probe(&self, up: *mut Unit, b: &Arc<Bridge>, requested: u32) -> Option<u64> {
        if requested as usize >= b.slot_count() { return None; }
        let id = b.physical(requested);
        let sym = b.symbol(id)?;
        let epoch = patch_epoch();
        if self.cancel.cancelled() || !can_probe() || (*up).pool_call_stopped()
            || (&*up).hydrate.state() == HydrateState::Failed || (&*up).hydrate.is_ready() && (&*up).hydrate.runtime_missing()
            || !b.boot.current.try_read().is_ok_and(|s| *s == b.boot.launch.source) { return None; }
        PROBING.with(|p| p.set(true));
        let _probe = Probe;
        let _kept = crate::zone_alloc::kept();
        let obs = jit_obs();
        obs.inc_direct_probes(1);
        let since = std::time::Instant::now();
        let _time = DemandTime(since);
        let ui = on_ui_thread();
        let mut flights = self.flights.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = installed(&*up, b, requested) { return Some(at); }
        let key = (id, self.slots.get(&(*up).slots, id)?.version);
        if let Some(waiters) = flights.get_mut(&key) {
            // The common case has no waiter and needs no wakeup state.
            let f = waiters.get_or_insert_with(Arc::default).clone();
            drop(flights);
            self.counts.waits.fetch_add(1, Ordering::Relaxed);
            obs.inc_pub_waits(1);
            if ui { obs.inc_ui_blocking_waits(1); }
            #[cfg(test)]
            self.checkpoint("join");
            let mut done = f.done.lock().unwrap_or_else(|e| e.into_inner());
            while !*done { done = f.wake.wait(done).unwrap_or_else(|e| e.into_inner()); }
            return installed(&*up, b, requested);
        }
        flights.insert(key, None);
        drop(flights);
        let _claim = Claim { demand: self, key };
        #[cfg(test)]
        self.checkpoint("claim");
        self.counts.links.fetch_add(1, Ordering::Relaxed);
        // Host TLS may already be gone during a program destructor. As
        // for compile_slot, do compiler work on the owner. Join flights
        // only on the caller, since their commit needs the owner too.
        let prepare = || {
            let _kept = crate::zone_alloc::kept();
            self.prepare(b, &(*up).slots, id, sym, 0)
        };
        let piece = if in_thread_exit() { owner::call(owner::Class::Program, prepare) } else { prepare() };
        let committed = piece.and_then(|piece| {
            if self.cancel.cancelled() || (*up).pool_call_stopped() { return Ok(false); }
            // An observed body may have won while its caller read the frame.
            if installed(&*up, b, requested).is_some() { return Ok(false); }
            if ui { obs.inc_ui_owner_waits(1); }
            owner::call(owner::Class::Program, || self.map_one(up, b, epoch, piece, LinkCause::Demand))
        });
        let published = match committed {
            Ok(published) => published,
            Err(miss) => {
                if (&*up).session.options.verbose {
                    let name = b.binding(sym).map(|row| row.name.into_owned()).unwrap_or_default();
                    match &miss {
                        Miss::Failed(phase, cause) => eprintln!("relax pool: demand slot {id} {name} refused: Failed ({phase}, {cause:?})"),
                        _ => eprintln!("relax pool: demand slot {id} {name} refused: {miss:?}"),
                    }
                }
                if matches!(miss, Miss::NoCandidate | Miss::Stale) { obs.inc_genuine_misses(1); }
                if !(*up).aux { obs.record_decision(id, ObsDecision::Rejected(miss.decision())); }
                return None;
            }
        };
        if self.cancel.cancelled() || (*up).pool_call_stopped() { return None; }
        if !published && b.installed(id).is_none() && !(*up).aux {
            obs.record_decision(id, ObsDecision::Rejected(RejectionReason::CertificateStale));
        }
        installed(&*up, b, requested)
    }
}

/// Use the soft wait to link callback entries and direct callees, breadth
/// first. Speculation never claims a demand flight or certifies admission.
/// A real caller can win at any time. Strict closure uses `prepare_closure`.
///
/// SAFETY: the run keeps the program's unit pinned until this worker exits.
pub(super) unsafe fn prefetch_realtime(up: *mut Unit) -> bool {
    // A wave: at most as many bodies as a prelink batch, and about this many code bytes.
    const WAVE: usize = 64;
    const WAVE_BYTES: usize = 64 << 10;
    let u = &*up;
    if u.pool_stopped() || crate::run_threads::run_ending() { return false; }
    let gate = u.hydrate.clone();
    let ended = u.code_ended.clone();
    let table = &*u.slots as *const SlotTable as usize;
    let addr = up as usize;
    let epoch = patch_epoch();
    crate::run_threads::spawn("run-rt-link", move || {
        let _kept = crate::zone_alloc::kept();
        let Some(b) = gate.pool_bridge() else { return };
        let Some(d) = lookup(b) else { return };
        let live = || gate.state() == HydrateState::Deferred && !gate.is_urgent() && !b.staged()
            && !d.cancel.cancelled() && epoch == patch_epoch() && !ended.load(Ordering::Acquire)
            && !QUIT_SEEN.load(Ordering::Acquire) && !owner::exit_active() && !crate::run_threads::run_ending()
            && !crate::run_threads::ending();
        while live() {
            let Some((roots, due)) = realtime_prefetch_batch() else {
                // Registration and teardown both unpark this worker. Recheck
                // after publishing our thread handle to avoid a lost shutdown.
                if live() { std::thread::park(); }
                continue;
            };
            let running = || live() && wall_ns() < due;
            let mut pending = std::collections::VecDeque::from_iter(roots);
            let mut seen = crate::fxhash::HashSet::default();
            // The closure's bodies without code link in waves, each one batch: sealed where the
            // band has room, so their thunks branch straight to them.
            let (mut wave, mut linked) = (Vec::new(), Vec::new());
            while running() {
                let mut bytes = 0;
                while let Some(id) = pending.pop_front() {
                    if !running() { break; }
                    if id as usize >= b.slot_count() { continue; }
                    let id = b.physical(id);
                    if !seen.insert(id) { continue; }
                    if let Some(hit) = b.installed(id) {
                        pending.extend(hit.object.references.iter().chain(&hit.object.links.taken).copied());
                        continue;
                    }
                    let Some(sym) = b.symbol(id) else { continue };
                    // SAFETY: the slot table is a separate pinned allocation.
                    // Only the owner accesses the live Unit and its code window.
                    let slots = unsafe { &*(table as *const SlotTable) };
                    let Ok(piece) = d.prepare(b, slots, id, sym, wave.len() as u32) else { continue };
                    bytes += piece.code.len();
                    linked.push(id);
                    wave.push(piece);
                    if wave.len() == WAVE || bytes >= WAVE_BYTES { break; }
                }
                if wave.is_empty() { break; }
                // Withdraw parked owner requests to observe run teardown.
                let mut pieces = Some(std::mem::take(&mut wave));
                while pieces.is_some() && running() {
                    let _ = owner::call_within(owner::Class::Background, 2, || {
                        if running() {
                            // SAFETY: the tracked worker pins the unit through this owner turn.
                            let _ = unsafe { d.map_wave(addr as *mut Unit, b, epoch, pieces.take().unwrap(), LinkCause::Predicted) };
                        }
                    });
                }
                for id in linked.drain(..) {
                    if let Some(hit) = b.installed(id) {
                        pending.extend(hit.object.references.iter().chain(&hit.object.links.taken).copied());
                    }
                }
            }
        }
    }).is_ok()
}

/// Allow for worst-case batch and per-item alignment and one island per
/// relocation. The receiver's checked layout still determines actual sites.
pub(crate) fn prelink_size(row: &relax_pool_wire::fast::FastColdRow) -> u64 {
    prelink_extent(u64::from(row.code_align), u64::from(row.code_len) + u64::from(row.unwind_len), row.reloc_count)
}

fn prelink_extent(align: u64, bytes: u64, relocs: u32) -> u64 {
    use pool_layout::{ISLAND_ALIGN, ISLAND_SIZE};
    let padding = (align.max(ISLAND_ALIGN) - 1) * 2 + 2 * (ISLAND_ALIGN - 1);
    bytes + padding + u64::from(relocs) * ISLAND_SIZE
}

/// An owned slice of the Unit's append-only code window. Assign workers
/// consecutive ranges in release order, regardless of which maps first.
/// An out-of-order PC otherwise shifts every parallel unwind/index array.
struct PrelinkWindow {
    base: u64,
    end: u64,
    used: AtomicU64,
    /// In the sealed band (`Unit::sealed_window`): its batches publish sealed.
    seal: bool,
}

impl PrelinkWindow {
    fn reserve(u: &Unit, size: u64) -> Option<Self> {
        if size == 0 || u.lean_now() || u.pool_stopped() { return None; }
        // The sealed band first, from a whole page where pages seal: `prelink` rounds each
        // batch's share up to them.
        if let Some(PoolTarget::Window { next, end, used, seal }) = u.sealed_window() {
            if let Some(base) = code_mem::try_bump(next, size, u.seal_granule(), end) {
                used.fetch_add(size, Ordering::Relaxed);
                return Some(Self { base, end: base + size, used: AtomicU64::new(0), seal });
            }
        }
        let PoolTarget::Window { next, end, used, .. } = u.pool_window() else { return None };
        // Leave the code window's normal first-code margin in place, even
        // if every byte reserved here goes to a new slot. Claim addresses
        // only. publish_pool_batch commits memory as each batch needs it.
        let limit = end.checked_sub(u.first_room())?.checked_sub(size)?;
        let base = next.try_update(Ordering::AcqRel, Ordering::Relaxed, |base| {
            base.checked_add(size).filter(|&end| end <= limit)
        }).ok()?;
        used.fetch_add(size, Ordering::Relaxed);
        Some(Self { base, end: base + size, used: AtomicU64::new(0), seal: false })
    }

    fn target<'a>(&'a self, next: &'a AtomicU64, end: u64) -> PoolTarget<'a> {
        let start = next.load(Ordering::Relaxed);
        assert!(self.base <= start && start < end && end <= self.end);
        PoolTarget::Window { next, end, used: &self.used, seal: self.seal }
    }
}

impl Drop for PrelinkWindow {
    fn drop(&mut self) {
        // The last worker has finished synchronizing. A demand allocation
        // may share either edge page, so release only the interior.
        os::mem::release_rw_alias(self.base, (self.end - self.base) as usize);
    }
}

/// The prelink's order: the page's startup cohort and the start order,
/// each in call order, taken in step by their lengths. Past the first
/// present a predicted order has nothing left to win: only the cohort goes on.
struct StartupOrder {
    cohort: Vec<u32>,
    start: Vec<u32>,
    taken: (usize, usize),
}

impl StartupOrder {
    /// The next slot, and whether it came from the cohort.
    fn next(&mut self, speculate: bool) -> Option<(u32, bool)> {
        let (c, s) = self.taken;
        let start_left = speculate && s < self.start.len();
        if c < self.cohort.len() && (!start_left || c * self.start.len() <= s * self.cohort.len()) {
            self.taken.0 += 1;
            return Some((self.cohort[c], true));
        }
        if !start_left { return None; }
        self.taken.1 += 1;
        Some((self.start[s], false))
    }
}

/// A target-only image knows the reachable order but has never run.
/// Spend spare workers on that order only until the first frame.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PrelinkOrder { Observed, ObservedOrReachable }

/// Where an embedded host runs its prelink.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PrelinkStart {
    /// On the program thread before entry. One core replays the order
    /// instead of switching to the owner on each lazy call.
    BeforeEntry,
    /// On spare cores beside startup. A device leaves startup's calls to link
    /// on demand instead, with the storage to themselves, and keeps them as the
    /// page's startup cohort for its next launch (prepare_prelink_with_cohort).
    Background,
}

impl PrelinkOrder {
    /// A device launch's prelink. A closed offline image has no observed
    /// calls, so it predicts from its complete static order. Spare cores
    /// never hold entry for it, closed or not.
    pub fn for_launch(cpus: u32, closed: bool) -> (Self, PrelinkStart) {
        match (cpus > 1, closed) {
            (true, _) => (Self::ObservedOrReachable, PrelinkStart::Background),
            (false, true) => (Self::ObservedOrReachable, PrelinkStart::BeforeEntry),
            (false, false) => (Self::Observed, PrelinkStart::BeforeEntry),
        }
    }
}

/// One prelink: its slots in call order, why they link, and the page's
/// startup cohort beside them.
struct PrelinkPlan {
    b: Arc<Bridge>,
    d: Arc<Demand>,
    start: Vec<u32>,
    cause: LinkCause,
    cohort: Cohort,
}

/// The page's startup cohort in a prelink.
enum Cohort {
    None,
    Prefix(u32),
    /// Once the prefix is installed and the first frame is visible, the
    /// remaining O3 winners can link without becoming startup evidence.
    AfterPresent(u32),
    /// A desktop run's file, read off the launch and taken in call order beside the start order.
    File(std::path::PathBuf),
    /// A device's loaded cohort, the whole prelink: frame-sorted, so each
    /// pack frame it reads is decoded once.
    Sorted(Vec<u32>),
}

/// A frame-sorted cohort's slots, and where each one's record lies.
struct FrameSorted {
    order: Vec<u32>,
    /// Slot -> (pack index, first frame, last frame).
    spans: HashMap<u32, (u32, u64, u64)>,
}

impl FrameSorted {
    /// The cohort's linkable slots by pack, frame and offset. The packs it
    /// reads open together first, each on its own worker.
    fn new(b: &Bridge, fast: &pool_link::FastPage, cohort: Vec<u32>, workers: usize) -> Self {
        let mut seen = HashSet::new();
        let mut found = Vec::with_capacity(cohort.len());
        for id in cohort {
            let id = b.physical(id);
            if !seen.insert(id) || b.installed(id).is_some() { continue; }
            let Ok(row) = fast.page.row(id) else { continue };
            let Ok(f) = fast.page.function(&row) else { continue };
            found.push((id, row.pack_idx, f));
        }
        let _ = fast.open_packs(found.iter().map(|(.., f)| f.locator.pack_id), workers, &NeverCancel);
        let mut sorted: Vec<_> = found.into_iter().filter_map(|(id, pack, f)| {
            let last = fast.last_frame(f.object_id, &f.locator, RecordKind::Fn).ok()?;
            Some((pack, f.locator.frame_id, f.locator.raw_offset, id, last))
        }).collect();
        sorted.sort_unstable();
        let order = sorted.iter().map(|&(.., id, _)| id).collect();
        let spans = sorted.into_iter().map(|(pack, first, _, id, last)| (id, (pack, first, last))).collect();
        Self { order, spans }
    }
}

/// The bridge and its demand, for a launch mapped from a fast page.
fn fast_demand(u: &Unit) -> Option<(Arc<Bridge>, Arc<Demand>)> {
    let b = u.hydrate.pool_bridge()?.clone();
    let d = lookup(&b)?;
    d.fast.is_some().then_some((b, d))
}

/// An embedded host's prelink in an explicit order. It reads only the
/// Unit's start order and leaves it whole.
///
/// SAFETY: the caller keeps the Unit pinned until all run threads exit.
pub unsafe fn prepare_prelink(up: *mut Unit, order: PrelinkOrder) -> Option<impl FnOnce() + Send + 'static> {
    // SAFETY: the caller keeps the running Unit pinned through this task.
    unsafe { prepare_prelink_with_cohort(up, order, None) }?.task
}

/// A device launch's prelink beside the page's startup cohort.
pub struct CohortPrelink<F> {
    /// The cohort alone when one is kept, else the launch order. None: nothing to link.
    pub task: Option<F>,
    /// Device-only speculation. Run off the owner on a background worker.
    pub after_present: Option<F>,
    /// The kept cohort's slots this prelink links. 0: none kept yet.
    pub cohort: usize,
    /// Keeps this run's startup demand for the next launch: StartupCohort::record.
    pub record: Option<StartupCohort>,
}

/// An embedded host's prelink with the page's startup cohort under
/// `cohort_root` (`<root>/startup/<app>.order`). A kept cohort is the whole
/// startup task, frame-sorted on all image workers. Without one this uses
/// `prepare_prelink`'s order. A separate task can link the remaining O3
/// bodies after presentation without extending the Unit's start order.
///
/// SAFETY: the caller keeps the Unit pinned until all run threads exit.
pub unsafe fn prepare_prelink_with_cohort(up: *mut Unit, order: PrelinkOrder, cohort_root: Option<&std::path::Path>)
    -> Option<CohortPrelink<impl FnOnce() + Send + 'static>> {
    let u = &*up;
    let (b, d) = fast_demand(u)?;
    let fast = d.fast.as_ref()?;
    // The run's own demand installs follow the launch's order in the Unit's.
    let record = cohort_root.map(|root| StartupCohort {
        path: cohort::path(root, &b.boot.launch.seal.key), from: u.start_order.len() });
    let prefix = fast.page.image().and_then(|i| i.launch().ok()).map_or(0, |l| l.head.startup_slot_count);
    let kept = record.as_ref().filter(|_| prefix == 0).map(|r| cohort::load(&r.path, &fast.identity, b.slot_count() as u32)).unwrap_or_default();
    let cohort = kept.len().max(prefix as usize);
    // Capture only pinned handles here. Even the scan for eligible rows
    // must wait for presentation: it faults the cold index into memory.
    let tail = record.as_ref().map(|_| PrelinkPlan { b: b.clone(), d: d.clone(), start: Vec::new(),
        cause: LinkCause::Predicted, cohort: Cohort::AfterPresent(prefix) });
    let plan = if prefix != 0 {
        Some(PrelinkPlan { b, d, start: Vec::new(), cause: LinkCause::Observed, cohort: Cohort::Prefix(prefix) })
    } else if kept.is_empty() {
        launch_plan(u, b, d, order, false)
    } else {
        Some(PrelinkPlan { b, d, start: Vec::new(), cause: LinkCause::Observed, cohort: Cohort::Sorted(kept) })
    };
    // SAFETY: both tasks are covered by the caller's launch pin.
    let prepare = |plan| unsafe { prelink(up, plan, None, &NeverCancel) };
    Some(CohortPrelink { task: plan.and_then(prepare), after_present: tail.and_then(prepare), cohort, record })
}

/// A launch's own order: a pending domain's or the observed calls, else a
/// prediction from the static order when `order` allows one.
fn launch_plan(u: &Unit, b: Arc<Bridge>, d: Arc<Demand>, order: PrelinkOrder, pending: bool) -> Option<PrelinkPlan> {
    if let Some(n) = d.fast.as_ref()?.page.image().and_then(|i| i.launch().ok()).map(|l| l.head.startup_slot_count).filter(|n| *n != 0) {
        let cause = if pending { LinkCause::Pending } else { LinkCause::Observed };
        return Some(PrelinkPlan { b, d, start: Vec::new(), cause, cohort: Cohort::Prefix(n) });
    }
    let observed = u.observed_startup();
    let (cause, start) = if pending {
        (LinkCause::Pending, observed)
    } else if !observed.is_empty() {
        (LinkCause::Observed, observed)
    } else if order == PrelinkOrder::ObservedOrReachable {
        (LinkCause::Predicted, &u.start_order[..])
    } else { return None };
    if start.is_empty() { return None; }
    Some(PrelinkPlan { b, d, start: start.to_vec(), cause, cohort: Cohort::None })
}

/// SAFETY: keep the Unit pinned until the task returns. A pending launch
/// owns its private selection list until the host commits or rolls it back.
pub(super) unsafe fn stage_prelink<'a>(up: *mut Unit, order: PrelinkOrder,
    pending: Option<&'a mut Vec<(u32, relax_pool_wire::TierRank)>>, stop: &'a (dyn Cancel + Sync))
    -> Option<impl FnOnce() + Send + 'a> {
    let u = &*up;
    let (b, d) = fast_demand(u)?;
    let plan = launch_plan(u, b, d, order, pending.is_some())?;
    // SAFETY: as for this function.
    unsafe { prelink(up, plan, pending, stop) }
}

/// The desktop run's prelink: the page's startup cohort beside the
/// observed calls, or a prediction from static discovery.
///
/// SAFETY: the caller still owns the private Unit and keeps it pinned until
/// all run threads exit.
pub(crate) unsafe fn prepare_startup_prelink(u: &mut Unit, callbacks: &[u32]) -> Option<impl FnOnce() + Send + 'static> {
    let (b, d) = fast_demand(u)?;
    let cohort_file = cohort::path(&crate::dirs::relax_dir(), &b.boot.launch.seal.key);
    // Only the observed prefix belongs in the runtime history. A first
    // demand must append at its real position, not behind all static slots.
    let remaining = u.start_order.split_off(u.observed_startup_len);
    u.pool_order_len = u.start_order.len();
    if d.fast.as_ref()?.page.image().is_some_and(|i| i.launch().is_ok_and(|l| l.head.startup_slot_count != 0)) {
        let plan = launch_plan(u, b, d, PrelinkOrder::Observed, false)?;
        // SAFETY: the desktop run pins the Unit for the worker lifetime.
        return unsafe { prelink(u, plan, None, &NeverCancel) };
    }
    let observed = &u.start_order;
    // An offline install has no execution history beyond compulsory roots.
    // The remaining slot order follows static discovery from those roots.
    // Speculate in that order only while a window waits for its first frame.
    let mut unique = crate::fxhash::HashSet::default();
    let predict = b.boot.launch.seal.profile_flags & crate::cache::pool_runtime::desktop::PRESENTS != 0
        && observed.len() <= callbacks.len()
        && observed.iter().eq(callbacks.iter().filter(|&&id| unique.insert(id)))
        && observed.iter().all(|&id| b.installed(b.physical(id)).is_some());
    let cause = if predict { LinkCause::Predicted } else { LinkCause::Observed };
    let start = if predict { remaining } else { observed.clone() };
    if start.is_empty() && !cohort_file.is_file() { return None; }
    let plan = PrelinkPlan { b, d, start, cause, cohort: Cohort::File(cohort_file) };
    // SAFETY: as for this function.
    unsafe { prelink(u, plan, None, &NeverCancel) }
}

/// For a record crossing frame boundaries the last worker to arrive
/// joins the fragments in wire order without waiting on a peer.
struct SplitRecord {
    parts: Vec<OnceLock<Box<[u8]>>>,
    left: std::sync::atomic::AtomicUsize,
}

#[derive(Default)]
struct StartupScratch {
    targets: Vec<record::startup::Target>,
    uses: Vec<pool_link::FunctionUse>,
}

struct StartupFrame {
    records: Vec<(u32, FrameLocator, Option<(Arc<SplitRecord>, usize)>)>,
}

/// A queued background request may be parked during shutdown. Withdraw
/// it to observe cancellation until the owner actually starts the turn.
fn startup_owner<T>(cancel: &dyn Cancel, mut turn: impl FnMut() -> std::result::Result<T, Miss>)
    -> std::result::Result<T, Miss> {
    loop {
        if cancel.cancelled() { return Err(Error::Cancelled.into()); }
        if let Some(result) = owner::call_within(owner::Class::Background, 2, &mut turn) { return result; }
    }
}

impl Demand {
    fn sealed_piece<'a>(&self, b: &Bridge, table: &SlotTable, item: relax_pool_wire::fast::FastStartupFn,
        bytes: &'a mut [u8], symbols: &[Id], generation: u64, scratch: &mut StartupScratch) -> std::result::Result<Piece<'a>, Miss> {
        use record::startup::{Body, Target as Operand};
        let fast = self.fast.as_ref().ok_or(Miss::NoCandidate)?;
        let image = fast.page.image().ok_or(Miss::NoCandidate)?;
        let id = item.slot_id;
        let raw_len = bytes.len() as u64;
        let Body { row, name, stamp, abi, frame, part, code, targets, relocs, edges, .. } =
            Body::decode_in_place(bytes, id, item.object_id, fast.page.inputs, pool_link::ARCH, image.head.total_syms(),
                std::mem::take(&mut scratch.targets), |s| crate::zone_alloc::slots_with(|| Arc::<str>::from(s)))?;
        if (row.verdict_packed, row.code_len, row.unwind_len) != (item.verdict_packed, item.code_len, item.unwind_len)
            || item.exec_off % u64::from(row.code_align) != 0 || raw_len != item.raw_len
            || abi & !self.abi_flags != 0 || b.physical(id) != id {
            return Err(Error::CorruptFrame.into());
        }
        // FastPage::open checked each distinct target and epoch once.
        if stamp as usize >= fast.page.stamps.len() { return Err(Miss::Stale); }
        let entry = fast.page.function(&row)?;
        cert::admit(b.mode(id), &entry.verdict).map_err(|_| Miss::Stale)?;
        let split = rir::split_unwind_info(&code);
        if code.len() % 4 != 0 || split.code_len != row.code_len as usize || split.host.as_ref().map(|h| h.sp_off) != Some(frame)
            || split.part.as_ref().map(|p| p.0) != (part != 0).then_some(part) {
            return Err(bad("startup unwind").into());
        }
        let kind = CodeKind::from_pool_tier(entry.verdict, origin::IMAGE).ok_or(bad("startup tier"))?;
        let proof = fast.page.pin_startup(id, row, name, stamp as usize, generation)?;
        let [inlined, kept, nounwind, nocapture, taken] = edges;
        let mut links = crate::cache::pool_bind::Links { taken, ..Default::default() };
        links.inlined.extend(inlined);
        links.kept.extend(kept);
        links.nounwind.extend(nounwind);
        links.nocapture.extend(nocapture);
        let mut object = Object::new(entry, proof, u64::from(abi), links)?;
        scratch.targets = targets;
        pool_link::FunctionUse::roles_into(&relocs, scratch.targets.len(), &mut scratch.uses)?;
        let mut binds = Vec::with_capacity(scratch.targets.len());
        let mut pending = Vec::new();
        for (i, target) in scratch.targets.drain(..).enumerate() {
            let local = match target {
                Operand::SelfOff => { binds.push(Bind::Item(id)); continue; }
                Operand::Slot(slot) | Operand::Callable(slot) => {
                    let callable = self.callable.get(slot as usize).copied().unwrap_or_else(|| table.thunk(slot));
                    let proven = matches!(target, Operand::Callable(_)) && object.links.taken.contains(&slot);
                    binds.push(scratch.uses[i].resolved(&mut object, slot, table, callable, proven)?);
                    continue;
                }
                Operand::TierRec(slot, field) => {
                    object.references.push(slot);
                    ImageLocal::Tier(slot, match field {
                        1 => TierField::Loop, 2 => TierField::Patch, 3 => TierField::CopyVersion,
                        _ => return Err(bad("tier field").into()),
                    })
                }
                Operand::Import(_) | Operand::Runtime(_) | Operand::Tls(_) => {
                    let key = match target {
                        Operand::Import(n) => image.boot.imports.get(n as usize).map(|p| &p.0),
                        Operand::Runtime(n) => symbols.get(n as usize),
                        Operand::Tls(n) => symbols.get(n as usize),
                        _ => None,
                    }.ok_or(Error::CorruptFrame)?;
                    let symbol = self.symbols.get(key).ok_or(Error::CorruptFrame)?;
                    match (&target, symbol.target) {
                        (Operand::Tls(_), Target::Tls(def)) => object.tls.push(def),
                        (Operand::Import(_), Target::Foreign(def) | Target::Missing(def)) => object.imports.push(def),
                        (Operand::Runtime(_), Target::Other) => {}
                        _ => return Err(bad("startup external").into()),
                    }
                    let (value, sym) = symbol.local.ok_or(Error::CorruptFrame)?;
                    object.links.symbols.push(sym.id);
                    binds.push(Bind::Fixed(value));
                    continue;
                }
                Operand::DataRo(n) | Operand::DataRw(n) | Operand::StaticAddr(n) | Operand::Made(n) => {
                    let data = image.data_rows.get().and_then(|rows| rows.get(n as usize)).ok_or(Error::CorruptFrame)?;
                    let key = data.data_id;
                    let desc = match target {
                        Operand::DataRo(_) if data.slab == FastDataReloc::RO => Desc::Data(key),
                        Operand::Made(_) if data.slab == FastDataReloc::RO => Desc::Made(key),
                        Operand::DataRw(_) if data.slab == FastDataReloc::RW => Desc::Rw(key),
                        Operand::StaticAddr(_) if data.slab == FastDataReloc::RW => Desc::StaticAddr(key),
                        _ => return Err(bad("startup slab").into()),
                    };
                    self.image_local(image, b, &mut object, key, desc, Some(data))?
                }
                Operand::Note(note) => ImageLocal::Note(note),
                Operand::Site { file, path, pos, line, col, msg } => {
                    let file = *b.boot.storage.site_files.get(&file).ok_or(Error::CorruptFrame)?;
                    if path.contains('\0') { return Err(bad("startup site").into()); }
                    ImageLocal::Site { file, path, pos, line, col, msg }
                }
            };
            pending.push((i, local));
            binds.push(Bind::Fixed(Local::ReachNote));
        }
        object.links.body_calls.sort_unstable();
        object.links.body_calls.dedup();
        if let Some(vtables) = self.makers.get(&row.sym).or_else(|| fast.image_makers.get(&id)) {
            for &vt in vtables {
                object.links.makes.push(object.data.bind(b.boot.storage.images.as_ref(), object.domain, vt)?);
            }
            object.links.makes.sort_unstable();
            object.links.makes.dedup();
        }
        Ok(Piece { pending, id, sym: row.sym, kind, len: row.code_len, code: Cow::Borrowed(code), relocs, binds, align: u64::from(row.code_align),
            unwind: split.host.ok_or(bad("startup frame"))?, part: split.part, object, name: None })
    }

    /// Stream one authenticated native pack. Keep final layout, branch
    /// islands, W^X and checked instruction synchronization in code_mem.
    fn startup_pack(&self, addr: usize, b: &Arc<Bridge>, table: &SlotTable, epoch: u64,
        workers: usize, cause: LinkCause, cancel: &(dyn Cancel + Sync))
        -> std::result::Result<Vec<(u32, relax_pool_wire::TierRank)>, Miss> {
        let t0 = std::time::Instant::now();
        let fast = self.fast.as_ref().ok_or(Miss::NoCandidate)?;
        let image = fast.page.image().ok_or(Miss::NoCandidate)?;
        let launch = image.launch()?;
        let n = launch.head.startup_slot_count;
        let rows = image.startup_rows(n)?;
        self.counts.startup_prepared.store(0, Ordering::Relaxed);
        self.counts.startup_total.store(n, Ordering::Release);
        let sealed = !image.startup.is_empty();
        if launch.head.seal != b.boot.launch.seal || !self.facts.attests_seal(&launch.head.seal)
            || self.facts.sealed_inputs() != Some(launch.head.sealed_inputs) || launch.head.sealed_inputs != fast.page.inputs {
            return Err(Error::AppSealMismatch.into());
        }
        if !sealed { image.startup_prefix(rows)?; }
        let symbols: Vec<_> = image.boot.declarations.iter().filter(|(tag, ..)| *tag == dictionary::SYMBOL)
            .map(|(_, key, _)| *key).collect();
        let first = image.packs.first().ok_or(Error::CorruptFrame)?.entry.pack_id;
        let pack = fast.pack(&first)?;
        let tables = pack.directory.tables();
        if tables.record_count() != u64::from(n) { return Err(Error::CorruptFrame.into()); }
        let mut frames: Vec<_> = (0..tables.frame_count()).map(|_| StartupFrame { records: Vec::new() }).collect();
        let mut size = 0u64;
        for id in 0..n {
            if cancel.cancelled() { return Err(Error::Cancelled.into()); }
            let row = rows.get(id as usize)?;
            if row.slot_id != id || row.pack_idx != 0 || row.code_len == 0 {
                return Err(Error::CorruptFrame.into());
            }
            let loc = fast.page.locator(0, row.frame_id, row.raw_off, row.raw_len)?;
            let spans = pack.directory.record_spans_at(u64::from(id), row.object_id, RecordKind::Fn, &loc)?;
            if sealed {
                if row.exec_off < size { return Err(bad("startup overlap").into()); }
                size = row.exec_off.checked_add(u64::from(row.code_len) + u64::from(row.unwind_len))
                    .filter(|&end| end <= launch.head.exec_len).ok_or(bad("startup bounds"))?;
            } else {
                size = size.max(row.exec_off).checked_add(prelink_size(&fast.page.row(id)?)).ok_or(Error::RelayoutRequired)?;
            }
            let first = spans.clone().next().ok_or(Error::CorruptFrame)?;
            if first.raw_len == row.raw_len {
                frames[first.frame_id as usize].records.push((id, first, None));
                continue;
            }
            let parts = spans.clone().count();
            let join = Arc::new(SplitRecord {
                parts: (0..parts).map(|_| OnceLock::new()).collect(), left: parts.into(),
            });
            for (i, span) in spans.enumerate() {
                frames[span.frame_id as usize].records.push((id, span, Some((join.clone(), i))));
            }
        }
        if sealed { size = launch.head.exec_len; }
        let window = startup_owner(cancel, || {
            // SAFETY: this is the owner, and the task pins the Unit.
            let u = unsafe { &*(addr as *const Unit) };
            if cancel.cancelled() { return Err(Miss::Stale); }
            let size = size.checked_next_multiple_of(u.seal_granule()).ok_or(Error::RelayoutRequired)?;
            PrelinkWindow::reserve(u, size).ok_or_else(|| Error::RelayoutRequired.into())
        })?;
        // A frame owns its decompressed records until the checked linker
        // writes the final PCs. Only split records need separate storage.
        let mut buffers: Vec<_> = frames.iter().map(|frame| {
            let joins = frame.records.iter().filter(|(_, _, split)| split.is_some()).map(|_| Vec::new()).collect::<Vec<_>>();
            (Vec::new(), joins)
        }).collect();
        let scan = t0.elapsed();
        // A split record finishes on whichever worker receives its last
        // part. Write directly to its slot instead of copying whole decoded
        // objects through a producer-side reorder buffer.
        let mut pieces: Vec<_> = (0..n).map(|_| OnceLock::new()).collect();
        let prepare = |frame: StartupFrame, index: u64, stored: &[u8], buffer| {
            let _kept = crate::zone_alloc::kept();
            let (raw, joins): &mut (Vec<u8>, Vec<Vec<u8>>) = buffer;
            let f = tables.frame(index).ok_or(Error::CorruptFrame)?;
            raw.resize(f.raw_len as usize, 0);
            tables.decode_frame(index, stored, &pack::WireSha, raw)?;
            jit_obs().inc_frame_reads(1);
            jit_obs().inc_decompressed_bytes(f.raw_len);
            let mut scratch = StartupScratch::default();
            let mut joins = joins.iter_mut();
            let mut rest = raw.as_mut_slice();
            let mut prepared = 0;
            for (id, span, split) in frame.records {
                if cancel.cancelled() { return Err(Miss::from(Error::Cancelled)); }
                span.raw_end(f.raw_len)?;
                if span.raw_offset != f.raw_len - rest.len() as u64 { return Err(Error::CorruptFrame.into()); }
                let (part, tail) = rest.split_at_mut(span.raw_len as usize);
                rest = tail;
                let bytes = if let Some((join, i)) = split {
                    join.parts[i].set(Box::from(&*part)).map_err(|_| Error::CorruptFrame)?;
                    if join.left.fetch_sub(1, Ordering::AcqRel) != 1 { continue; }
                    let joined = joins.next().ok_or(Error::CorruptFrame)?;
                    for part in &join.parts { joined.extend_from_slice(part.get().ok_or(Error::CorruptFrame)?); }
                    joined.as_mut_slice()
                } else { part };
                let piece = if sealed {
                    self.sealed_piece(b, table, rows.get(id as usize)?, bytes, &symbols, launch.profile_gen(id)?, &mut scratch)?
                } else {
                    let (sym, entry) = self.elect_slot(b, id).ok_or(Miss::NoCandidate)?;
                    if entry.locator.raw_len != bytes.len() as u64 { return Err(Error::CorruptFrame.into()); }
                    let piece = self.prepare_record(b, table, id, sym, id, entry, bytes)?;
                    let row = image.row(id)?;
                    if piece.len != row.code_len || piece.code.len() as u64 != u64::from(row.code_len) + u64::from(row.unwind_len)
                        || piece.align != u64::from(row.code_align) || piece.relocs.len() != row.reloc_count as usize {
                        return Err(bad("startup body shape").into());
                    }
                    piece
                };
                if piece.id != id || pieces[id as usize].set(piece).is_err() { return Err(Error::CorruptFrame.into()); }
                prepared += 1;
            }
            self.counts.startup_prepared.fetch_add(prepared, Ordering::Relaxed);
            Ok::<_, Miss>(())
        };
        crate::pool::scope(|scope| -> std::result::Result<(), Miss> {
            let source = pack.map.as_ref().as_ref();
            let prepare = &prepare;
            let mut jobs = Vec::with_capacity(frames.len());
            for ((frame, f), buffer) in frames.into_iter().zip(tables.frames()).zip(&mut buffers) {
                if cancel.cancelled() { return Err(Error::Cancelled.into()); }
                if f.raw_len > 64 << 10 { return Err(Error::CorruptFrame.into()); }
                let bytes = source.get(f.stored_off as usize..f.stored_end()? as usize).ok_or(Error::CorruptFrame)?;
                // MappedBytes pins immutable input through the scope. Fault the
                // device mapping in file order, then lend frames to the pool.
                // No chunk copies or waits for earlier, slower decoders.
                if cfg!(feature = "makepados") {
                    for page in bytes.chunks(os::mem::page_size() as usize) { std::hint::black_box(page[0]); }
                    std::hint::black_box(bytes.last().copied());
                }
                jobs.push(scope.spawn(move || prepare(frame, f.frame_id, bytes, buffer)));
            }
            for job in jobs { job.join().map_err(|_| Error::CorruptFrame)??; }
            Ok(())
        })?;
        let stream = t0.elapsed();
        let mut data = Vec::new();
        if sealed {
            let mut end = 0u64;
            for (cell, row) in pieces.iter().zip(rows.iter()) {
                let piece = cell.get().ok_or(Error::CorruptFrame)?;
                let pos = row?.exec_off;
                if end.checked_next_multiple_of(piece.align) != Some(pos) { return Err(bad("startup layout").into()); }
                let extent = prelink_extent(piece.align, piece.code.len() as u64, piece.relocs.len() as u32);
                end = pos.checked_add(extent).ok_or(Error::RelayoutRequired)?;
                for (_, local) in &piece.pending {
                    if let ImageLocal::Object { at, size, align, desc: Desc::Data(_) } = local {
                        data.push((*at, *size, *align, None));
                    }
                }
            }
            if end != size { return Err(bad("startup extent").into()); }
            image.check_startup()?;
            // Syms keeps a sorted address vector. Prepare one entry per
            // address off-owner, retaining the first binding in slot order.
            data.sort_by_key(|r| r.0);
            data.dedup_by_key(|r| r.0);
        } else if pieces.iter().any(|p| p.get().is_none()) {
            return Err(Error::CorruptFrame.into());
        }
        // A relocation can introduce an owner-local site or data symbol.
        // Register those together before the parallel linker derives PCs.
        startup_owner(cancel, || {
            if cancel.cancelled() { return Err(Miss::Stale); }
            if !self.facts.attests_seal(&launch.head.seal) || self.facts.sealed_inputs() != Some(fast.page.inputs) {
                return Err(Error::AppSealMismatch.into());
            }
            // SAFETY: only this owner turn mutates the pinned Unit.
            let u = unsafe { &mut *(addr as *mut Unit) };
            if data.last().is_some_and(|r| r.0 >= u.data_end) { return Err(bad("image slab binding").into()); }
            data.retain(|r| u.syms.data_at(r.0).is_none());
            // Near the symbol limit leave the original per-binding capacity
            // checks in place, including the last usable slot.
            if !data.is_empty() && u.syms.len().saturating_add(data.len()) < crate::syms::SYM_CAP {
                u.syms.add_data_batch(std::mem::take(&mut data), |_, _| Vec::new());
            }
            self.place_locals(u, pieces.iter_mut().filter_map(OnceLock::get_mut))
        })?;
        let mut code = Vec::with_capacity(pieces.len());
        code.extend(pieces.iter().filter_map(OnceLock::get).map(Piece::code));
        let next = AtomicU64::new(window.base);
        let locals = t0.elapsed();
        let batch = self.map(None, window.target(&next, window.end), &code, workers, cancel)?;
        let mapped = t0.elapsed();
        drop(code);
        // Hash each synchronized body on a worker and move its private
        // object into the resident Arc. Nothing is visible before the join.
        let mut linked = Vec::new();
        crate::pool::scope(|scope| -> std::result::Result<(), Miss> {
            // Frame-sized jobs let faster cores take more of the hash work.
            let chunks = if workers > 1 { (tables.frame_count() as usize).max(workers) } else { 1 };
            let per = pieces.len().div_ceil(chunks);
            let batch = &batch;
            let mut jobs = Vec::new();
            for part in pieces.chunks_mut(per) {
                jobs.push(scope.spawn(move || -> std::result::Result<_, Miss> {
                    let _kept = crate::zone_alloc::kept();
                    let mut out = Vec::with_capacity(part.len());
                    for slot in part {
                        if cancel.cancelled() { return Err(Error::Cancelled.into()); }
                        let p = slot.take().ok_or(Error::CorruptFrame)?;
                        let i = p.id as usize;
                        out.push((p.sym, p.resident(batch, i)));
                    }
                    Ok(out)
                }));
            }
            for job in jobs { linked.push(job.join().map_err(|_| Error::CorruptFrame)??); }
            Ok(())
        })?;
        drop(pieces);
        drop(buffers);
        let resident = t0.elapsed();
        let result = startup_owner(cancel, || {
            let _kept = crate::zone_alloc::kept();
            // SAFETY: the owner has exclusive access through this turn.
            let u = unsafe { &mut *(addr as *mut Unit) };
            let mut rows = Vec::with_capacity(n as usize);
            let mut bodies = Vec::with_capacity(n as usize);
            for (id, (sym, body)) in (0..n).zip(linked.drain(..).flatten()) {
                if b.installed(id).is_some() { continue; }
                let slot = self.available(u, b, id, epoch, &body.object).ok_or(Miss::Stale)?;
                rows.push((id, sym, slot.version, body.object.clone()));
                bodies.push((id, slot, body));
            }
            if cancel.cancelled() { return Err(Error::Cancelled.into()); }
            // The producer can spend many frames away from the owner.
            // Recheck authority once at the publication boundary.
            if !self.facts.attests_seal(&b.boot.launch.seal) || self.facts.sealed_inputs() != Some(fast.page.inputs) {
                return Err(Error::AppSealMismatch.into());
            }
            if sealed {
                // Publication requires resident fault-handler names. Use the
                // pinned winner directly instead of looking it up by digest.
                for &(id, sym, ..) in &rows {
                    let winner = image.startup[id as usize].get().ok_or(Error::CorruptFrame)?;
                    if winner.row.sym != sym { return Err(Error::CorruptFrame.into()); }
                    let f = &mut u.fns[id as usize];
                    if f.is_name_pending(Ordering::Acquire) {
                        f.name = (!winner.name.is_empty()).then(|| winner.name.clone());
                        f.set_name_pending(false, Ordering::Release);
                    }
                }
            }
            if cancel.cancelled() { return Err(Error::Cancelled.into()); }
            if !Bridge::publish_group(u, &rows, &*self.facts, cause, cancel, |u| {
                let stamp = Self::register(u, &mut bodies, &mut RefList::default());
                let mut bodies = bodies.into_iter();
                move |u: &mut Unit, id| {
                    let (_, slot, body) = bodies.next().unwrap();
                    self.release(u, id, slot, body, cause, stamp);
                }
            }) { return Err(Miss::Stale); }
            Ok(rows.into_iter().map(|(id, _, _, object)| {
                Self::after_install(u, b, id);
                (id, object.verdict().rank)
            }).collect())
        });
        if cfg!(feature = "makepados") || cfg!(test) || crate::preload::trace() {
            let total = t0.elapsed();
            eprintln!("[boot-prof] startup_pack-us: slots={n} frames={} workers={workers} scan={} stream={} locals={} map={} resident={} owner={} total={}",
                tables.frame_count(), scan.as_micros(), (stream - scan).as_micros(), (locals - stream).as_micros(),
                (mapped - locals).as_micros(), (resident - mapped).as_micros(), (total - resident).as_micros(), total.as_micros());
        }
        result
    }
}

fn foreground_waiting() -> bool { owner::main_waiting() || owner::program_waiting() }

/// A cancelled scan must return the same resident pages as a complete one.
struct BackgroundReads<'a>(&'a HydrateGate);

impl Drop for BackgroundReads<'_> {
    fn drop(&mut self) { release_resident(self.0); }
}

/// Runs with the same lifetime as the frontend worker. Only compulsory
/// roots hold up entry. A real call never waits for a speculation: it may
/// win the slot and the speculation then discards its private metadata.
///
/// SAFETY: the caller keeps the Unit pinned until the task returns.
unsafe fn prelink<'a>(up: *mut Unit, plan: PrelinkPlan,
    mut pending: Option<&'a mut Vec<(u32, relax_pool_wire::TierRank)>>, stop: &'a (dyn Cancel + Sync))
    -> Option<impl FnOnce() + Send + 'a> {
    let PrelinkPlan { b, d, start, cause, cohort } = plan;
    let u = &*up;
    let gate = u.hydrate.clone();
    let after_present = matches!(cohort, Cohort::AfterPresent(_));
    let predict = !after_present && cause == LinkCause::Predicted;
    let mut cursor = u.start_order.len();
    let verbose = u.session.options.verbose;
    let addr = up as usize;
    // The slot table is a stable separate allocation. Workers never
    // borrow a Unit or its inline code reservation cursors.
    let table = &*u.slots as *const SlotTable as usize;
    let ended = u.code_ended.clone();
    // One background lane reads in storage order and limits speculation
    // to one in-flight batch. Startup can use every image worker.
    let workers = if after_present { 1 } else { crate::cache::image_workers().max(1) };
    let epoch = patch_epoch();
    // Each batch's share of a sealed window is whole pages where pages seal.
    let granule = u.seal_granule();
    let round = move |n: u64| n.checked_next_multiple_of(granule).unwrap_or(u64::MAX);
    Some(move || {
        let _kept = crate::zone_alloc::kept();
        let since = std::time::Instant::now();
        let up = addr as *mut Unit;
        let fast = d.fast.as_ref().unwrap();
        // (slot numbers from another page mean other slots: load answers none)
        let prefix = if let Cohort::Prefix(n) = cohort { n } else { 0 };
        let required = if let Cohort::AfterPresent(n) = cohort { n } else { 0 };
        let (cohort, sorted) = match cohort {
            Cohort::AfterPresent(_) | Cohort::Prefix(_) | Cohort::None => (Vec::new(), None),
            Cohort::File(f) => (cohort::load(&f, &fast.identity, b.slot_count() as u32), None),
            Cohort::Sorted(slots) => {
                let FrameSorted { order, spans } = FrameSorted::new(&b, fast, slots, workers);
                (order, Some(spans))
            }
        };
        let from_cohort = cohort.len().max(prefix as usize);
        let mut order = StartupOrder { cohort, start, taken: (0, 0) };
        // A cohort is the last run's evidence up to its image: it goes on past the present.
        let until_present = predict && from_cohort == 0;
        // A miss can start a private front restore before we reach the rest of the
        // observed calls. Bridge::close includes installs made during staging.
        let running = || (!until_present || !FIRST_PRESENT.load(Ordering::Acquire))
            && match gate.state() {
                HydrateState::Deferred => true,
                HydrateState::Hydrating => after_present || cause == LinkCause::Observed,
                HydrateState::Ready => after_present && !gate.runtime_missing(),
                HydrateState::Failed => false,
            }
            && !d.cancel.cancelled() && !stop.cancelled()
            && epoch == patch_epoch() && !ended.load(Ordering::Acquire) && !QUIT_SEEN.load(Ordering::Acquire)
            && !owner::exit_active() && !crate::run_threads::run_ending() && !crate::run_threads::ending();
        // Off-owner only. Return the worker budget while a higher priority
        // request waits. Never enqueue a probe or hold a lock while parked.
        let idle = || {
            while after_present && foreground_waiting() {
                if !running() { return false; }
                #[cfg(test)]
                d.checkpoint("yield");
                job_sleep(std::time::Duration::from_millis(1));
            }
            running()
        };
        let headroom = |needed| !after_present || o3_baseline::available_ram().is_some_and(|free| free >= needed);
        if after_present && (!FIRST_PRESENT.load(Ordering::Acquire)
            || !(0..required).all(|id| idle() && b.installed(id).is_some())) { return; }
        let _reads = after_present.then(|| BackgroundReads(&gate));
        if after_present {
            // Read the cold metadata sequentially. Resolve proofs and pack
            // directories only as their batch comes up, off the owner.
            let slots = b.slot_count();
            let scan = slots.saturating_mul(relax_pool_wire::fast::FastColdRow::LEN + std::mem::size_of::<[u32; 4]>());
            let mut rows = Vec::new();
            if !idle() || !headroom(scan as u64) || rows.try_reserve_exact(slots).is_err() {
                eprintln!("relax pool: skipping background prelink scan, keeping cold slots on demand");
                return;
            }
            for id in 0..slots as u32 {
                if !idle() { return; }
                if b.installed(id).is_some() { continue; }
                let Ok(row) = fast.page.row(id) else { continue };
                if row.code_len != 0 && row.alias_target == u32::MAX
                    && row.verdict().is_ok_and(|v| v.rank >= relax_pool_wire::TierRank::O3Baseline) {
                    rows.push((row.pack_idx, row.frame_id, row.raw_off, id));
                }
            }
            if !idle() { return; }
            rows.sort_unstable();
            order.start = rows.into_iter().map(|(.., id)| id).collect();
        }
        let candidates = order.start.len();
        let (mut installed, mut code_bytes, mut reserved) = (0, 0u64, 0u64);
        // Per physical slot: taken once; and whether the cohort named it.
        const SEEN: u8 = 1;
        const OBSERVED: u8 = 2;
        let mut marks = if prefix == 0 { vec![0u8; b.slot_count()] } else { Vec::new() };
        let trace = crate::preload::trace();
        let (mut owner_time, mut joined) = (std::time::Duration::ZERO, std::time::Duration::ZERO);
        let worker_ns = [const { AtomicU64::new(0) }; 4];
        // Prepare consecutive calls together so each pack frame is decoded
        // once per batch. A worker can start the next batch while the owner
        // commits this one. Release stays in recipe order, in short turns.
        // A frame-sorted cohort's batch ends only where no frame goes on into
        // the next one, so each frame it reads is decoded once.
        const BATCH: usize = 64;
        struct Stop<F>(F);
        impl<F: Fn() -> bool> Cancel for Stop<F> {
            fn cancelled(&self) -> bool { !(self.0)() }
        }
        let cancel = Stop(&running);
        // SAFETY: the run keeps the immutable table pinned for this scope.
        let table = &*(table as *const SlotTable);
        let prepare = |ids: &[u32], target: PoolTarget<'_>| -> Result<Vec<(u32, Id, Linked)>> {
            let _kept = crate::zone_alloc::kept();
            if !idle() { return Err(Error::Cancelled); }
            let mut lap = trace.then(std::time::Instant::now);
            let mut mark = |n: usize| {
                if let Some(t) = &mut lap {
                    let now = std::time::Instant::now();
                    worker_ns[n].fetch_add((now - *t).as_nanos() as u64, Ordering::Relaxed);
                    *t = now;
                }
            };
            let todo: Vec<_> = ids.iter().filter_map(|&id| {
                if b.installed(id).is_some() || after_present && !idle() { return None; }
                let (sym, entry) = d.elect_slot(&b, id)?;
                // Publication requires fault-handler names. Fault and
                // authenticate the name blocks here, before the owner turn.
                if after_present && std::iter::once(id).chain(b.aliases(id).iter().copied())
                    .any(|slot| b.slot_name(slot).is_none()) { return None; }
                Some((id, sym, entry))
            }).collect();
            if todo.is_empty() { return Ok(Vec::new()); }
            let reads: Vec<_> = todo.iter().map(|(_, _, f)| (f.object_id, f.locator, RecordKind::Fn)).collect();
            if !running() { return Err(Error::Cancelled); }
            let Ok(frames) = fast.fetch(&reads, 1, &Stop(&idle)) else { return Ok(Vec::new()) };
            mark(0);
            let mut pieces = Vec::with_capacity(todo.len());
            for (id, sym, f) in todo {
                if !idle() { return Err(Error::Cancelled); }
                let Ok(bytes) = frames.bytes(f.object_id, f.locator) else { continue };
                if let Ok(piece) = d.prepare_record(&b, table, id, sym, pieces.len() as u32, f, bytes) {
                    pieces.push(piece);
                }
            }
            drop(frames);
            if pieces.is_empty() || pieces.iter().all(|p| b.installed(p.id).is_some()) { return Ok(Vec::new()); }
            if !running() { return Err(Error::Cancelled); }
            if pieces.iter().any(|p| !p.pending.is_empty()) {
                let mut remaining = pieces.iter_mut();
                while remaining.len() != 0 {
                    if !idle() { return Err(Error::Cancelled); }
                    if let Some(Err(_)) = owner::call_within(owner::Class::Background, 2, || {
                        if !running() { return Err(Miss::Stale); }
                        let turn = std::iter::from_fn(|| if after_present && foreground_waiting() { None } else { remaining.next() });
                        // SAFETY: this worker holds the pinned Unit through the owner turn.
                        d.place_locals(unsafe { &mut *(addr as *mut Unit) }, turn)
                    }) {
                        return Ok(Vec::new());
                    }
                }
            }
            // Keep the original batch ordinals for self relocations even
            // when a caller has won one of the slots during preparation.
            let code: Vec<_> = pieces.iter().map(Piece::code).collect();
            mark(1);
            if after_present && !idle() { return Err(Error::Cancelled); }
            let Ok(mapped) = d.map(None, target, &code, 1, &cancel) else { return Ok(Vec::new()) };
            mark(2);
            let linked = pieces.into_iter().enumerate().map(|(i, p)| (p.id, p.sym, p.resident(&mapped, i))).collect();
            mark(3);
            Ok(linked)
        };
        if prefix != 0 {
            match d.startup_pack(addr, &b, table, epoch, workers, cause, &cancel) {
                Ok(done) => {
                    installed = done.len();
                    if let Some(slots) = &mut pending { slots.extend(done); }
                    else { jit_obs().record_selections(done.into_iter().map(|(id, _)| id), SelectionReason::Prelinked); }
                }
                Err(e) => {
                    eprintln!("relax pool: startup pack refused: {e:?}");
                    return;
                }
            }
        }
        crate::pool::scope(|scope| {
            if prefix != 0 { return; }
            let mut ready = std::collections::VecDeque::new();
            let mut calls = Vec::new();
            let mut neighbours = std::collections::VecDeque::new();
            let mut ids = Vec::with_capacity(BATCH * workers);
            let mut offsets = Vec::new();
            // Where each batch of the wave starts in `ids`.
            let mut bounds = Vec::new();
            // The next wave's first slot, taken but past the last one's end.
            let mut held = None;
            let prepare = &prepare;
            let mut can_reserve = true;
            let mut refs = RefList::default();
            while idle() {
                // Claim only the next wave. Reserving the entire cohort
                // would put a growing tail of demand installs above it,
                // forcing every observed insertion to move that tail.
                let mut inline = None;
                while can_reserve && inline.is_none() && ready.len() <= workers && running() {
                    // On the first run, calls that outran speculation are
                    // the only actual execution evidence. Give their direct
                    // neighbours priority over the remaining static order.
                    for id in calls.drain(..) {
                        if let Some(hit) = b.installed(id) {
                            neighbours.extend(hit.object.references.iter().copied());
                        }
                    }
                    let mut size = 0u64;
                    offsets.clear();
                    ids.clear();
                    bounds.clear();
                    // The open batch's pack and the furthest frame its records read.
                    let mut reach: Option<(u32, u64)> = None;
                    let speculate = !predict || !FIRST_PRESENT.load(Ordering::Acquire);
                    loop {
                        let next = held.take().or_else(|| {
                            let next = if speculate { neighbours.pop_front() } else { None };
                            next.map(|id| (id, false)).or_else(|| order.next(speculate))
                        });
                        let Some((id, observed)) = next else { break };
                        let id = b.physical(id);
                        if marks[id as usize] != 0 || b.installed(id).is_some() { continue; }
                        let Some(row) = fast.page.row(id).ok().filter(|row| row.code_len != 0) else {
                            marks[id as usize] = SEEN;
                            continue;
                        };
                        let span = sorted.as_ref().and_then(|s| s.get(&id).copied());
                        let shares = matches!((reach, span), (Some((pack, last)), Some((p, first, _))) if pack == p && first <= last);
                        if !shares && bounds.last().is_none_or(|&at| ids.len() - at >= BATCH) {
                            if ids.len() >= BATCH * workers {
                                held = Some((id, observed));
                                break;
                            }
                            size = round(size);
                            offsets.push(size);
                            bounds.push(ids.len());
                            reach = None;
                        }
                        if let Some((p, _, last)) = span {
                            reach = Some(match reach { Some((pack, far)) if pack == p => (p, far.max(last)), _ => (p, last) });
                        }
                        marks[id as usize] = if observed { SEEN | OBSERVED } else { SEEN };
                        size = size.saturating_add(prelink_size(&row));
                        ids.push(id);
                    }
                    if ids.is_empty() { break; }
                    size = round(size);
                    if !headroom(size) {
                        eprintln!("relax pool: RAM reserve reached, keeping remaining slots on demand");
                        return;
                    }
                    // A background request may be parked during shutdown.
                    // Withdraw it regularly to observe the stop conditions.
                    let window = loop {
                        if !idle() { return; }
                        if let Some(window) = owner::call_within(owner::Class::Background, 2, || {
                            if !running() { return None; }
                            // SAFETY: the owner has exclusive access to this pinned Unit.
                            PrelinkWindow::reserve(&*up, size)
                        }) { break window; }
                    };
                    let Some(window) = window else {
                        can_reserve = false;
                        break;
                    };
                    reserved += size;
                    if workers == 1 {
                        // A single worker prepares here, with no task to join.
                        inline = Some(prepare(&ids, window.target(&AtomicU64::new(window.base), window.end)));
                        continue;
                    }
                    let window = Arc::new(window);
                    offsets.push(size);
                    bounds.push(ids.len());
                    for (range, pair) in bounds.windows(2).zip(offsets.windows(2)) {
                        let batch = ids[range[0]..range[1]].to_vec();
                        let window = window.clone();
                        let (start, end) = (window.base + pair[0], window.base + pair[1]);
                        ready.push_back(scope.spawn(move || prepare(&batch, window.target(&AtomicU64::new(start), end))));
                    }
                }
                let wait = trace.then(std::time::Instant::now);
                let Some(Ok(batch)) = inline.or_else(|| ready.pop_front()?.join().ok()) else { break };
                if let Some(wait) = wait { joined += wait.elapsed(); }
                let mut pieces = batch.into_iter();
                let mut done = Vec::with_capacity(pieces.len());
                while pieces.len() != 0 && idle() {
                    let _ = owner::call_within(owner::Class::Background, 2, || {
                        let _kept = crate::zone_alloc::kept();
                        let start = trace.then(std::time::Instant::now);
                        if after_present && foreground_waiting() { return; }
                        for (id, sym, linked) in pieces.by_ref() {
                            if !running() { break; }
                            let cause = if marks[id as usize] & OBSERVED != 0 { LinkCause::Observed } else { cause };
                            let rank = linked.object.verdict().rank;
                            let len = linked.len;
                            if b.installed(id).is_none() && d.commit(up, &b, id, sym, epoch, linked, cause, &mut refs) {
                                done.push((id, rank));
                                code_bytes += u64::from(len);
                            }
                            if foreground_waiting() { break; }
                        }
                        if predict {
                            // SAFETY: this is the owner, and only real demand
                            // installs extend the order during prediction.
                            let order = &(*up).start_order;
                            if let Some(new) = order.get(cursor..) { calls.extend_from_slice(new); }
                            cursor = order.len();
                        }
                        if let Some(start) = start { owner_time += start.elapsed(); }
                    });
                }
                installed += done.len();
                if let Some(slots) = &mut pending {
                    slots.extend(done);
                } else {
                    jit_obs().record_selections(done.into_iter().map(|(id, _)| id), SelectionReason::Prelinked);
                }
            }
        });
        let elapsed = since.elapsed();
        if trace {
            let [fetch, decode, map, seal] = worker_ns.map(|n| n.into_inner() as f64 * 1e-6);
            eprintln!("boot-trace: pool: prelink on {workers} workers: join {:.1} owner {:.1}, worker sums fetch {fetch:.1} prepare {decode:.1} map {map:.1} seal {seal:.1} ms",
                joined.as_secs_f64() * 1e3, owner_time.as_secs_f64() * 1e3);
        }
        // Prelink and on-demand reads fault pages back after the launch
        // handoff. Their immutable backing remains pinned through teardown.
        // The device pager reads from storage again on a fault: it keeps the
        // observed set resident for startup demand until the first frame,
        // and a late worker releases its own tail here.
        if running() {
            if !after_present && (cause != LinkCause::Observed || !cfg!(feature = "makepados") || FIRST_PRESENT.load(Ordering::Acquire)) {
                if cfg!(feature = "makepados") { fast.release_frames(); }
                crate::pack::release_resident();
            }
            crate::zone_alloc::compiler_trim();
        }
        if after_present {
            eprintln!("relax pool: background prelink installed={installed} candidates={candidates} code_bytes={code_bytes} reserved_bytes={reserved} elapsed_ms={}",
                elapsed.as_millis());
        } else if verbose || cfg!(feature = "makepados") {
            let source = match cause { LinkCause::Observed => "observed", LinkCause::Pending => "domain", _ => "predicted" };
            eprintln!("relax pool: installed {installed} {source} bodies after launch in {:.1} ms ({from_cohort} slots in the startup cohort)",
                elapsed.as_secs_f64() * 1e3);
        }
    })
}

struct DemandTime(std::time::Instant);

impl Drop for DemandTime {
    fn drop(&mut self) { jit_obs().record_demand(self.0.elapsed()); }
}

/// A prepared stub can outlive the private frontend restore. The same
/// election, flight, word-version check and source fence protect its install.
pub(super) unsafe fn demand_post_attach(up: *mut Unit, id: u32) -> Option<u64> {
    let gate = (&*up).hydrate.clone();
    let b = gate.pool_bridge()?;
    if gate.runtime_missing() || gate.first_demand() == Some(HydrateDemand::Slot(id))
        || b.installed(id).is_some() || b.symbol(id).is_none() { return None; }
    let at = lookup(b)?.probe(up, b, id)?;
    jit_obs().inc_direct_exec_hits(1);
    Some(at)
}

/// A miss requests priority once. Only a synchronous call counts a stall.
/// The caller decides whether it can wait or must return to a resumable boundary.
/// A hit returns the installed body this call goes on to run. The lazy entry's receiver
/// synchronises the caller's instruction stream with it (`isb`) before it branches.
pub(super) unsafe fn demand(up: *mut Unit, id: u32) -> Option<u64> {
    let gate = (&*up).hydrate.clone();
    let b = gate.pool_bridge()?;
    if let Some(at) = installed(&*up, b, id) {
        jit_obs().inc_direct_exec_hits(1);
        return Some(at);
    }
    let demand = lookup(b);
    if let Some(at) = demand.as_ref().and_then(|d| d.probe(up, b, id)) {
        jit_obs().inc_direct_exec_hits(1);
        return Some(at);
    }
    // Do not request hydration during the exclusive exit summary.
    if owner::exit_active() { return None; }
    if let Some(d) = demand {
        d.counts.misses.fetch_add(1, Ordering::Relaxed);
        d.counts.stalls.fetch_add(1, Ordering::Relaxed);
    }
    urgent(&gate, HydrateDemand::Slot(id));
    None
}

/// Extra closed-world evidence supplied by the receiver for this launch.
/// A signature lists *all* callable identities, including host-held pointers.
/// Imports may be attested only after their own callback closure and thread
/// state are resident. Missing evidence is an open edge.
#[derive(Default)]
pub struct ClosedReach {
    pub signatures: HashMap<u64, Vec<Id>>,
    pub resident_imports: HashSet<Id>,
}

// Callback preflight only. Slab relocations are ordered by destination.
// Build the inverse address index once, without decoding legacy data records
// or assuming a pointer into an object points at its first byte.
struct ImageReach {
    spans: Vec<(u32, u32, u64, usize)>,
    relocs: Vec<FastDataReloc>,
    vtables: HashMap<u64, Id>,
}

impl ImageReach {
    fn build(image: &MappedImage, b: &Bridge, cancel: &dyn Cancel) -> Result<Self> {
        use crate::cache::pool_data::{data_map_row, DataSlabs};
        let h = DataSlabs::open(&image.data, &image.launch()?.head, image.data_map.stored_len())?.head;
        let mut spans = Vec::with_capacity(h.data_map_count as usize);
        let mut last = Id::ZERO;
        for i in 0..h.data_map_count as usize {
            if cancel.cancelled() { return Err(Error::Cancelled); }
            let m = data_map_row(&image.data_map, i)?;
            m.validate(&h)?;
            if last >= m.data_id { return Err(bad("callback image order")); }
            last = m.data_id;
            spans.push((m.slab, m.offset, u64::from(m.offset) + m.size, i));
        }
        spans.sort_unstable();
        for pair in spans.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            if a.0 == b.0 && (a.1 == b.1 || a.2 > u64::from(b.1)) { return Err(bad("callback image overlap")); }
        }
        let images = b.boot.storage.images.as_ref().ok_or(bad("callback storage"))?;
        let mut vtables = HashMap::with_capacity(image.boot.vtables.len());
        for &(id, _, _) in &image.boot.vtables {
            if cancel.cancelled() { return Err(Error::Cancelled); }
            let at = images.image(0, id).ok_or(bad("callback vtable"))?.address;
            if vtables.insert(at, id).is_some() { return Err(bad("duplicate callback vtable")); }
        }
        let mut reach = Self { spans, relocs: Vec::with_capacity(h.reloc_count as usize), vtables };
        let mut off = h.relocs_off()?;
        let mut left = u64::from(h.reloc_count) * FastDataReloc::LEN as u64;
        let mut prev = None;
        while left > 0 {
            if cancel.cancelled() { return Err(Error::Cancelled); }
            let n = left.min(u64::from(relax_pool_wire::blocks::STREAM_BLOCK));
            let bytes = image.data.read(off, n, &pack::WireSha)?;
            for row in bytes.chunks_exact(FastDataReloc::LEN) {
                let r = FastDataReloc::decode(row)?;
                r.validate(&h, image.head.total_syms(), image.boot.imports.len() as u32)?;
                if prev.is_some_and(|end| end > (r.dst_slab, u64::from(r.dst_off))) { return Err(bad("callback patch order")); }
                prev = Some((r.dst_slab, u64::from(r.dst_off) + 8));
                reach.containing(r.dst_slab, r.dst_off, 8)?;
                reach.relocs.push(r);
            }
            left -= n;
            off += n;
        }
        if reach.relocs.len() != h.reloc_count as usize { return Err(bad("callback relocation count")); }
        Ok(reach)
    }

    fn containing(&self, slab: u32, offset: u32, width: u64) -> Result<usize> {
        let i = self.spans.partition_point(|s| (s.0, s.1) <= (slab, offset));
        if i == 0 { return Err(bad("callback image span")); }
        let (kind, _, end, idx) = self.spans[i - 1];
        if kind != slab || end < u64::from(offset) + width { return Err(bad("callback image extent")); }
        Ok(idx)
    }

    fn object(&self, image: &MappedImage, id: Id) -> Result<FastDataMap> {
        let (mut lo, mut hi) = (0, self.spans.len());
        while lo < hi {
            let i = lo + (hi - lo) / 2;
            let row = crate::cache::pool_data::data_map_row(&image.data_map, i)?;
            match row.data_id.cmp(&id) {
                std::cmp::Ordering::Less => lo = i + 1,
                std::cmp::Ordering::Greater => hi = i,
                std::cmp::Ordering::Equal => return Ok(row),
            }
        }
        Err(bad("missing callback data"))
    }

    fn edges(&self, m: FastDataMap) -> impl Iterator<Item = &FastDataReloc> {
        let start = self.relocs.partition_point(|r| (r.dst_slab, r.dst_off) < (m.slab, m.offset));
        self.relocs[start..].iter().take_while(move |r| r.dst_slab == m.slab
            && u64::from(r.dst_off) < u64::from(m.offset) + m.size)
    }
}

impl Demand {
    fn image_reach(&self, image: &MappedImage, b: &Bridge) -> Result<&ImageReach> {
        if let Some(reach) = self.image_edges.get() { return Ok(reach); }
        let _kept = crate::zone_alloc::kept();
        let reach = ImageReach::build(image, b, &*self.cancel)?;
        Ok(self.image_edges.get_or_init(|| reach))
    }
}

struct Data {
    entry: index::DataEntry,
    digest: Id,
    edges: OnceLock<Vec<Id>>,
}

impl Data {
    fn decode<'a>(&self, bytes: &'a [u8]) -> Result<record::DataRecord<'a>> {
        let r = record::DataRecord::decode_verified_parts(bytes, self.digest, cert::sha).map_err(|_| Error::CorruptFrame)?;
        if r.data_id != self.entry.data_id || r.size != self.entry.size || u64::from(r.align) != self.entry.align {
            return Err(Error::CorruptFrame);
        }
        self.edges.get_or_init(|| r.syms.iter().filter(|&s| s != SELF_SYM).collect());
        Ok(r)
    }

    fn edges(&self, d: &Demand) -> Result<&[Id]> {
        if self.edges.get().is_none() {
            self.decode(&d.record(self.entry.locator, self.entry.data_id, RecordKind::Data)?)?;
        }
        Ok(self.edges.get().unwrap())
    }
}

/// Touch the first and last pages as well as every intervening page.
/// SAFETY: the caller holds the complete, initialized, readable extent.
unsafe fn touch(at: u64, len: u64) {
    if len == 0 { return; }
    for off in (0..len).step_by(os::mem::page_size() as usize) {
        (at.wrapping_add(off) as *const u8).read_volatile();
    }
    ((at + len - 1) as *const u8).read_volatile();
}

fn touch_unwind(info: &UnwindInfo) {
    std::hint::black_box(info.sp_off);
    for reg in &info.saved { std::hint::black_box(*reg); }
    for pad in &info.pads { std::hint::black_box(*pad); }
    for stage in &info.staged { std::hint::black_box(*stage); }
}

#[derive(Default)]
struct Closure {
    slots: HashSet<u32>,
    data: HashSet<Id>,
    tls: HashSet<Id>,
    notes: HashSet<u32>,
    todo: Vec<Edge>,
}

enum Edge { Slot(u32), Data(Id), Tls(Id), Note(u32) }

impl Closure {
    fn function(&mut self, b: &Bridge, sym: Id) -> Result<()> {
        self.todo.push(Edge::Slot(b.slot(sym).ok_or(Error::MissingCompulsoryObject(sym))?));
        Ok(())
    }

    fn note(&mut self, u: &Unit, b: &Bridge, d: &Demand, id: u32) -> Result<()> {
        let Some(SymKind::Note(name)) = u.syms.kind_ref(id) else { return Err(bad("reach note")); };
        let note = RtNote::parse(name).ok_or(bad("malformed reach note"))?;
        match note {
            RtNote::Sig { hash, .. } => {
                if let Some(targets) = d.reach.signatures.get(&hash).filter(|v| !v.is_empty()) {
                    for &target in targets { self.function(b, target)?; }
                } else if u.hydrate.is_ready() {
                    let targets = with_rt(|rt| rt.sig_slots.get(&hash).cloned()).unwrap_or_default();
                    if targets.is_empty() { return Err(bad("unresolved signature")); }
                    self.todo.extend(targets.into_iter().map(Edge::Slot));
                } else { return Err(bad("open signature")); }
            }
            RtNote::Virtual(key, _) | RtNote::All { key, .. } | RtNote::Share(key) => {
                let mut found = false;
                for (at, name) in u.syms.vtable_objs() {
                    if key != "-" && !crate::syms::vtable_name_keys(&name).any(|k| k == key) { continue; }
                    let images = b.boot.storage.images.as_ref().ok_or(bad("vtable storage"))?;
                    let image = d.fast.as_ref().and_then(|f| f.page.image());
                    let vt = if let Some(image) = image {
                        d.image_reach(image, b)?.vtables.get(&at).copied()
                    } else { images.images().find(|(_, _, i)| i.address == at).map(|(_, id, _)| id) }
                        .ok_or(bad("foreign vtable"))?;
                    if let RtNote::Virtual(_, word) = note {
                        let slot = if let Some(image) = image {
                            let reach = d.image_reach(image, b)?;
                            let m = reach.object(image, vt)?;
                            let off = word.checked_mul(8).and_then(|n| n.checked_add(m.offset)).ok_or(bad("vtable word"))?;
                            reach.edges(m).find(|r| r.dst_off == off && r.target_kind == FastDataReloc::SLOT).map(|r| r.target_idx)
                        } else { crate::syms::vtable_word_thunk(u, at, word) }.ok_or(bad("open vtable word"))?;
                        self.todo.push(Edge::Slot(slot));
                    }
                    // Include all methods, shared keys and supertrait thunks.
                    self.todo.push(Edge::Data(vt));
                    found = true;
                }
                if !found { return Err(bad("open vtable")); }
            }
        }
        Ok(())
    }

    unsafe fn expand(&mut self, up: *mut Unit, b: &Arc<Bridge>, d: &Demand) -> Result<()> {
        while let Some(edge) = self.todo.pop() {
            if d.cancel.cancelled() || (*up).pool_stopped() { return Err(Error::Cancelled); }
            match edge {
                Edge::Slot(id) => {
                    if !self.slots.insert(id) { continue; }
                    if id as usize >= b.slot_count() { return Err(bad("unprepared callback")); }
                    if b.installed(id).is_none() {
                        if (&*up).hydrate.is_ready() || d.probe(up, b, id).is_none() { return Err(bad("missing callback")); }
                    }
                    let phys = b.physical(id);
                    if phys != id { self.todo.push(Edge::Slot(phys)); continue; }
                    let o = &b.installed(id).ok_or(bad("unlogged callback"))?.object;
                    self.todo.extend(o.references.iter().copied().map(Edge::Slot));
                    o.proof.check_reads()?;
                    for read in o.proof.reads() {
                        if let cert::Subject::Code(s) = read.subject { self.function(b, s)?; }
                    }
                    self.todo.extend(o.links.taken.iter().chain(&o.links.kept).copied().map(Edge::Slot));
                    self.todo.extend(o.data.ids().map(Edge::Data));
                    self.todo.extend(o.tls.iter().copied().map(Edge::Tls));
                    for &s in &o.links.symbols {
                        match (&*up).syms.kind_ref(s) {
                            Some(SymKind::Note(_)) => self.todo.push(Edge::Note(s)),
                            Some(SymKind::Missing(_) | SymKind::Provided(_)) | None => return Err(bad("open external call")),
                            _ => {}
                        }
                    }
                    if o.imports.iter().any(|i| !d.reach.resident_imports.contains(i)) { return Err(bad("open import")); }
                }
                Edge::Data(id) => {
                    if !self.data.insert(id) { continue; }
                    if let Some(image) = d.fast.as_ref().and_then(|f| f.page.image()) {
                        let reach = d.image_reach(image, b)?;
                        for r in reach.edges(reach.object(image, id)?) {
                            match r.target_kind {
                                FastDataReloc::SLOT => self.todo.push(Edge::Slot(r.target_idx)),
                                FastDataReloc::RO | FastDataReloc::RW => {
                                    let i = reach.containing(r.target_kind, r.target_idx, 0)?;
                                    let target = crate::cache::pool_data::data_map_row(&image.data_map, i)?;
                                    self.todo.push(Edge::Data(target.data_id));
                                }
                                FastDataReloc::IMPORT => {
                                    let key = image.boot.imports[r.target_idx as usize].0;
                                    let Some(Target::Foreign(def)) = d.symbols.get(&key).map(|s| s.target) else {
                                        return Err(bad("callback image import"));
                                    };
                                    if !d.reach.resident_imports.contains(&def) { return Err(bad("open image import")); }
                                }
                                _ => return Err(bad("callback image edge")),
                            }
                        }
                        continue;
                    }
                    let data = d.initializer(id)?;
                    for &key in data.edges(d)? {
                        match d.symbols.get(&key).map_or(Target::Thunk(key), |s| s.target) {
                            Target::Thunk(t) | Target::TierRec(t) => self.function(b, t)?,
                            Target::Made(i) | Target::Data(i) => self.todo.push(Edge::Data(i)),
                            Target::Tls(def) => self.todo.push(Edge::Tls(def)),
                            Target::Foreign(def) if d.reach.resident_imports.contains(&def) => {}
                            Target::Site => {}
                            _ => return Err(bad("open initializer edge")),
                        }
                    }
                }
                Edge::Tls(id) => {
                    if !self.tls.insert(id) { continue; }
                    let &init = d.tls_init.get(&id).ok_or(bad("TLS template"))?;
                    self.todo.push(Edge::Data(init));
                }
                Edge::Note(id) => {
                    if self.notes.insert(id) { self.note(&*up, b, d, id)?; }
                }
            }
        }
        Ok(())
    }

    fn resident(&self, u: &Unit, b: &Bridge) -> bool {
        let code = u.code.read().unwrap_or_else(|e| e.into_inner());
        let unnoted = u.rt_unnoted.lock().unwrap_or_else(|e| e.into_inner());
        for receiver in u.thunk_receivers.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            // SAFETY: the receiver code is permanent for the Unit.
            unsafe { touch(receiver.start, receiver.end - receiver.start); }
        }
        let mut touched = HashSet::new();
        for &id in &self.slots {
            let Some(hit) = b.installed(id) else { return false };
            let phys = b.physical(id);
            let f = &u.fns[id as usize];
            if !f.is_compiled() || f.version != hit.version || f.patch_gen() != 0 || u.resolve_alias(id) != phys
                || installed(u, b, id).is_none() || unnoted.contains(&id) { return false; }
            // SAFETY: these entries are permanent for a prepared pool slot.
            unsafe {
                touch(u.slots.thunk(id), THUNK_SIZE as u64);
                touch(u.slots.callable(id), 1);
            }
            if phys != id { continue; }
            let at = hit.code;
            if f.code != at || code.entry_at(at) != Some((at, f.code_len, id)) || code.refs_at(at).is_none() {
                return false;
            }
            let Some(info) = code.unwind_at(at) else { return false };
            touch_unwind(info);
            if let Ok(k) = code.parts.binary_search_by_key(&at, |p| p.0) {
                let Some(part) = code.unwind_at(at + u64::from(code.parts[k].1)) else { return false };
                touch_unwind(part);
            }
            // SAFETY: the installed range lives as long as the Unit's window.
            // Include any branch islands of the cold body's batch.
            if let Some((base, len)) = hit.object.batch_extent() {
                if touched.insert((base, len)) { unsafe { touch(base, len); } }
            } else {
                unsafe { touch(at, u64::from(f.code_len)); }
            }
        }
        true
    }
}

/// Schedule on a loader worker before dispatch. Keep the event queued in
/// order at the caller until success or a retry against the hydrated front.
///
/// # Safety
/// Keep the running Unit alive through this call, outside owner/front locks.
pub unsafe fn preschedule_callback(up: *mut Unit, roots: &[Id]) -> Result<usize> {
    prepare_closure(up, roots, Admission::Schedule).map(|c| c.slots.len())
}

/// The guard is local to the callback thread. Drop outside the callback.
#[must_use]
pub struct PoolArm(std::marker::PhantomData<std::rc::Rc<()>>);

impl Drop for PoolArm {
    fn drop(&mut self) {
        ARMED.with(|n| n.set(n.get() - 1));
        disarm_pool();
    }
}

thread_local! {
    static ARMED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn armed_thread() -> bool { ARMED.try_with(|n| n.get() != 0).unwrap_or(false) }

/// Run on the eventual callback thread, before switching to realtime.
/// A refusal grants no guard and does not clear a prior arm or its misses.
///
/// # Safety
/// The Unit, receiver bindings and current domain must live through the
/// guard. Prearm at a quiescent boundary before mutable images are shared.
pub unsafe fn prearm_rt_pool_closure(up: *mut Unit, roots: &[Id]) -> Result<PoolArm> {
    prepare_closure(up, roots, Admission::Arm)?;
    ARMED.with(|n| n.set(n.get() + 1));
    Ok(PoolArm(std::marker::PhantomData))
}

enum Admission { Schedule, Check, Arm }

unsafe fn prepare_closure(up: *mut Unit, roots: &[Id], mode: Admission) -> Result<Closure> {
    let gate = (&*up).hydrate.clone();
    let b = gate.pool_bridge().ok_or(bad("no pool bridge"))?;
    let d = lookup(b).ok_or(bad("pool demand unavailable"))?;
    if !may_wait() { return Err(bad("callback boundary")); }
    let epoch = patch_epoch();
    let mut c = Closure::default();
    let result = (|| {
        if roots.is_empty() { return Err(bad("unknown callback")); }
        for &sym in roots { c.function(b, sym)?; }
        c.expand(up, b, &d)?;
        if !matches!(mode, Admission::Schedule) {
            pool_thread_resident(&*up, b, &c.tls, &c.data)?;
        }
        owner::call(owner::Class::Program, || {
            let u = &*up;
            let source = b.boot.current.try_read().map_err(|_| Error::AppSealMismatch)?;
            if *source != b.boot.launch.source || epoch != patch_epoch() || d.cancel.cancelled()
                || PATCH_OPEN.load(Ordering::Acquire) || RELOADING.load(Ordering::Acquire) != 0
                || u.pool_stopped() || !c.resident(u, b) { return Err(bad("callback changed")); }
            if matches!(mode, Admission::Arm) && !arm_pool(&c.slots) { return Err(bad("callback publication in progress")); }
            Ok(())
        })
    })();
    if let Err(e) = result {
        d.counts.misses.fetch_add(1, Ordering::Relaxed);
        urgent(&gate, HydrateDemand::Host);
        return Err(e);
    }
    Ok(c)
}

fn pool_thread_resident(u: &Unit, b: &Bridge, tls: &HashSet<Id>, data: &HashSet<Id>) -> Result<()> {
    ensure_altstack();
    let block = tls_block();
    if block == 0 { return Err(bad("thread block")); }
    if !data.is_empty() && crate::domain::current() != u.syms.dom0() {
        return Err(bad("unbound callback domain"));
    }
    let storage = &b.boot.storage;
    for &id in data {
        let image = storage.images.as_ref().and_then(|g| g.image(0, id)).ok_or(bad("callback image"))?;
        if image.address == 0 || image.address.checked_add(image.size).is_none() { return Err(bad("image extent")); }
        // SAFETY: the receiver owns the live image at a quiescent prearm.
        unsafe { touch(image.address, image.size); }
    }
    for key in tls {
        let t = storage.tls.get(key).ok_or(bad("thread place"))?;
        let image = storage.statics.iter().find(|s| s.def == t.def).ok_or(bad("thread initializer"))?;
        let size = usize::try_from(image.size).map_err(|_| bad("thread size"))?;
        if t.init.is_some_and(|off| u64::from(off) != image.size) || image.address == 0 { return Err(bad("thread flag")); }
        let len = size.checked_add(usize::from(t.init.is_some())).ok_or(bad("thread extent"))?;
        let init = |base: u64, cap: usize, off: usize| {
            if off > cap || len > cap - off { return Err(bad("thread bounds")); }
            let at = base + off as u64;
            // SAFETY: the checked place belongs only to this callback
            // thread. Never reset a value written on a previous invocation.
            unsafe {
                touch(at, len as u64);
                if let Some(flag) = t.init {
                    let flag = (at + u64::from(flag)) as *mut u8;
                    if flag.read() == 0 {
                        std::ptr::copy_nonoverlapping(image.address as *const u8, at as *mut u8, size);
                        flag.write(1);
                    }
                }
            }
            Ok(())
        };
        if t.fixed {
            let base = os::tls::static_tls_base().ok_or(bad("fixed TLS"))?;
            let off = usize::try_from(i64::from(t.value as i32) - i64::from(base)).map_err(|_| bad("fixed offset"))?;
            let mut words = Vec::new();
            os::tls::static_tls_swap(&mut words);
            let result = init(words.as_mut_ptr() as u64, words.len() * 8, off);
            os::tls::static_tls_swap(&mut words);
            result?;
        } else {
            if t.value < u64::from(TLS_FIRST_FREE) { return Err(bad("reserved TLS")); }
            init(block, TLS_CAP, t.value as usize)?;
        }
    }
    Ok(())
}

pub(super) unsafe fn realtime_pool_ready(up: *mut Unit, arm: bool) -> bool {
    let Some(b) = (&*up).hydrate.pool_bridge() else { return true };
    // A program that had its front before its first call has no directory: its own reach compiles
    // what the marks name. It pins nothing: pinned, a real-time thread's call that the reach did
    // not foresee would fail instead of compiling.
    if lookup(b).is_none() && (&*up).hydrate.is_ready() { return !arm; }
    let roots = with_rt(|rt| rt.set.iter().map(|&id| b.symbol(id)).collect::<Option<Vec<_>>>());
    let Some(roots) = roots else { return false };
    prepare_closure(up, &roots, if arm { Admission::Arm } else { Admission::Check }).is_ok()
}

/// The startup image's window has closed (or its bound passed): the slots this run linked on
/// demand in it join the page's startup cohort, which the next warm run prelinks, and the
/// decoded frames go. Waits off the owner for the window. Nothing for a run that never presented.
///
/// SAFETY: `up` is the run's Unit, pinned until all run threads exit.
pub(crate) unsafe fn startup_image_taken(up: *mut Unit) {
    let fp = crate::jit::FIRST_PRESENT_NS.load(Ordering::Acquire);
    if up.is_null() || fp == 0 { return; }
    let left = (fp + crate::postframe::IMAGE_WINDOW_NS).saturating_sub(crate::jit::wall_ns());
    if !crate::run_threads::sleep(std::time::Duration::from_nanos(left)) { return; }
    let taken = owner::call_within(owner::Class::Background, 50, || {
        // SAFETY: the owner has exclusive access to this pinned Unit.
        unsafe { startup_demand(up, None) }
    }).flatten();
    let Some(taken) = taken else { return };
    let path = cohort::path(&crate::dirs::relax_dir(), &taken.b.boot.launch.seal.key);
    let Some(fast) = taken.d.fast.as_ref() else { return };
    let hits = fast.release_frames();
    let Some(added) = taken.store(&path) else { return };
    if taken.verbose {
        match added {
            Ok(n) => eprintln!("relax pool: startup cohort +{n} of {} observed slots; frame cache saved {hits} decodes", taken.observed.len()),
            Err(e) => eprintln!("relax pool: startup cohort not kept ({e}); frame cache saved {hits} decodes"),
        }
    }
}

/// A device's startup cohort file, and where the run's own demand starts in
/// its Unit's install order.
pub struct StartupCohort {
    path: std::path::PathBuf,
    from: usize,
}

impl StartupCohort {
    /// Append this run's demand in first-call order, including the first
    /// steady frames. Call off the owner once the initial burst settles.
    /// Returns the slots it added and the run's startup demand.
    ///
    /// SAFETY: `up` is the run's Unit, pinned until all run threads exit.
    pub unsafe fn record(&self, up: *mut Unit) -> std::io::Result<(usize, usize)> {
        // SAFETY: the owner has exclusive access to this pinned Unit.
        let taken = owner::call(owner::Class::Background, || unsafe { startup_demand(up, Some(self.from)) });
        let Some(taken) = taken else { return Ok((0, 0)) };
        let Some(added) = taken.store(&self.path) else { return Ok((0, taken.observed.len())) };
        Ok((added?, taken.observed.len()))
    }
}

/// Device capture supplies the beginning of the run and its own quiet
/// window. Desktop capture retains the normal startup image boundary.
struct StartupDemand {
    b: Arc<Bridge>,
    d: Arc<Demand>,
    observed: Vec<u32>,
    verbose: bool,
}

/// SAFETY: on the owner, with `up` the run's pinned Unit.
unsafe fn startup_demand(up: *mut Unit, from: Option<usize>) -> Option<StartupDemand> {
    let _kept = crate::zone_alloc::kept();
    let u = &*up;
    let b = u.hydrate.pool_bridge()?.clone();
    let d = lookup(&b)?;
    d.fast.as_ref()?;
    let end = if from.is_some() { d.settled.get().copied().unwrap_or(u.start_order.len()) }
        else { ORDER_PRESENT_LEN.load(Ordering::Acquire) }.min(u.start_order.len());
    let observed = u.start_order.get(from.unwrap_or(u.observed_startup_len)..end).unwrap_or_default().to_vec();
    Some(StartupDemand { b, d, observed, verbose: u.session.options.verbose })
}

impl StartupDemand {
    /// Append the snapshot without disturbing concurrent device prelink.
    fn store(&self, path: &std::path::Path) -> Option<std::io::Result<usize>> {
        let fast = self.d.fast.as_ref()?;
        if crate::run_threads::ending() || QUIT_SEEN.load(Ordering::Acquire) { return None; }
        Some(cohort::store(path, &fast.identity, self.b.slot_count() as u32, &self.observed))
    }
}

/// A warm run's startup cohort: the slots its first frames linked on demand, in the order of their
/// first calls. The next warm run of the same app page prelinks them beside the handoff instead of
/// linking each on its first call. Run state beside the window geometry, never in the pool or
/// CodeDB (G-ALLOWLIST). A missing, stale or damaged file is no cohort.
pub(crate) mod cohort {
    use relax_pool_wire::{recipe::AppKey, Digest32};
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    const MAGIC: &[u8; 8] = b"RLXCOHO1";
    /// The magic, the page identity, its slot count and the cohort's length; then the slots and
    /// the digest of everything before it.
    const HEAD: usize = 8 + 32 + 4 + 4;

    /// The file of the app `key` under the run dir `relax`. One per app: a new page replaces it.
    pub(crate) fn path(relax: &Path, key: &AppKey) -> PathBuf {
        let key = super::pack::digest(&[&key.app_id_digest.0[..], &key.target_triple_digest.0, &key.profile_digest.0].concat());
        let name: String = key.0[..8].iter().map(|b| format!("{b:02x}")).collect();
        relax.join("startup").join(format!("{name}.order"))
    }

    pub(crate) fn encode(page: &Digest32, slots: u32, cohort: &[u32]) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEAD + cohort.len() * 4 + 32);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&page.0);
        out.extend_from_slice(&slots.to_le_bytes());
        out.extend_from_slice(&(cohort.len() as u32).to_le_bytes());
        for s in cohort { out.extend_from_slice(&s.to_le_bytes()); }
        let sum = super::pack::digest(&out);
        out.extend_from_slice(&sum.0);
        out
    }

    /// The cohort, if `bytes` hold one whole for this page.
    pub(crate) fn decode(bytes: &[u8], page: &Digest32, slots: u32) -> Option<Vec<u32>> {
        let (body, sum) = bytes.split_at_checked(bytes.len().checked_sub(32)?)?;
        let (head, rest) = body.split_at_checked(HEAD)?;
        let word = |at: usize| u32::from_le_bytes(head[at..at + 4].try_into().unwrap());
        if &head[..8] != MAGIC || head[8..40] != page.0 || word(40) != slots || rest.len() != word(44) as usize * 4
            || super::pack::digest(body).0[..] != *sum { return None; }
        if word(44) > slots { return None; }
        let cohort: Vec<u32> = rest.chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect();
        cohort.iter().all(|&s| s < slots).then_some(cohort)
    }

    pub(crate) fn load(path: &Path, page: &Digest32, slots: u32) -> Vec<u32> {
        let limit = (HEAD + 32) as u64 + u64::from(slots) * 4;
        if !std::fs::metadata(path).is_ok_and(|m| m.len() <= limit) { return Vec::new(); }
        std::fs::read(path).ok().and_then(|bytes| decode(&bytes, page, slots)).unwrap_or_default()
    }

    /// Appends what `observed` adds to the page's cohort, atomically. Returns how many slots it
    /// added: none, no write.
    pub(crate) fn store(path: &Path, page: &Digest32, slots: u32, observed: &[u32]) -> std::io::Result<usize> {
        let mut cohort = load(path, page, slots);
        let before = cohort.len();
        let mut seen: HashSet<u32> = cohort.iter().copied().collect();
        cohort.extend(observed.iter().copied().filter(|&s| s < slots && seen.insert(s)));
        if cohort.len() == before { return Ok(0); }
        let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
            return Err(std::io::ErrorKind::InvalidInput.into());
        };
        crate::pack::ensure_private_dir(dir).map_err(std::io::Error::other)?;
        crate::pack::write_atomic(dir, name, &encode(page, slots, &cohort))?;
        Ok(cohort.len() - before)
    }
}

#[cfg(all(test, any(target_arch = "aarch64", target_arch = "x86_64")))]
mod tests {
    use super::*;
    use crate::cache::{pool_bind::{Binding, Launch, Storage}, pool_identity::{CrateLogicalId, CrateRevId},
        pool_symbols::{DefBytes, Node, SymArena}};
    use pack::tests::{d, family, seal, verdict, MemFile, MemPool};
    use record::{Record, Table};
    use relax_pool_wire::{GenTuple, RelocField, RelocRole, SourceFence, TierRank, WireReloc};
    use std::sync::{Barrier, RwLock};

    struct Facts(AtomicBool);
    impl cert::FactEnv for Facts {
        fn answer(&self, _: cert::ReadKind, _: &cert::Subject, context: &Id) -> Option<cert::Fact> {
            self.0.load(Ordering::Acquire).then_some(cert::Fact::Digest(*context))
        }
        fn graph_env(&self) -> Option<Id> { None }
    }

    struct Fixture {
        u: Box<Unit>,
        syms: Vec<Id>,
        facts: Arc<Facts>,
        pool: Arc<MemPool>,
    }

    fn fixture(closed: bool) -> Fixture { fixture_with(closed, 0) }

    /// Slots 0..3 as `fixture` has them (row 3 unprepared), then `leaves` cold leaves at slots 3...
    fn fixture_with(closed: bool, leaves: u32) -> Fixture { fixture_tiered(closed, leaves, None) }

    /// `fixture_with` whose bodies are stored at `tier` (Some: tier-up on, O1 otherwise).
    fn fixture_tiered(closed: bool, leaves: u32, tier: Option<TierRank>) -> Fixture {
        let mut session = crate::Session::default();
        session.options.tier1 = tier.is_some();
        session.options.tier1_calls = 16;
        session.options.tyck_ahead = false;
        let mut u = Unit::new_code_only(&Arc::new(session), false);
        u.retired = true;
        let mut arena = SymArena::new();
        let mut rows = Vec::new();
        let mut bindings = Vec::new();
        let mut syms = Vec::new();
        for i in 0..4 + leaves {
            let r = arena.intern(d(1), Node::Instance { def: DefBytes(vec![i as u8].into()), args: vec![] }).unwrap();
            let sym = arena.sym(r);
            syms.push(sym);
            rows.push(Binding { sym, family: family(i), name: format!("cold{i}").into(), prepared: i != 3, forward: None });
            let mut identity = Vec::new();
            arena.identity(d(1), r, &mut Vec::new()).encode(&mut identity).unwrap();
            bindings.push(pack::BindingModel::new(identity, family(i), LoweringMode::Normal, None).unwrap());
        }
        let mut builder = cert::CertBuilder::new();
        builder.read(cert::ReadKind::OwnLowering, cert::Subject::SelfRef, d(9), cert::Fact::Digest(d(9)));
        let proof = builder.seal(None).unwrap();
        let mut builder = cert::CertBuilder::new();
        builder.read(cert::ReadKind::OwnLowering, cert::Subject::SelfRef, d(10), cert::Fact::Digest(d(10)));
        let unused = builder.seal(None).unwrap();
        let mut thunk = Vec::new();
        Desc::Thunk(syms[1]).encode(&mut thunk).unwrap();
        let mut note = Vec::new();
        Desc::Note("s:0000000000000007:fn() -> u64".into()).encode(&mut note).unwrap();
        for (tag, key, payload) in [(dictionary::CERT, proof.digest(), proof.encode()),
            (dictionary::CERT, unused.digest(), unused.encode()),
            (dictionary::SYMBOL, d(7), thunk), (dictionary::SYMBOL, d(8), note)] {
            let mut identity = Vec::new();
            index::Identity { namespace: key, tag, payload: &payload }.encode(&mut identity).unwrap();
            bindings.push(pack::BindingModel::new(identity, Id::ZERO, LoweringMode::Normal, None).unwrap());
        }
        #[cfg(target_arch = "aarch64")]
        let (leaf, jump) = ([0x40, 0x05, 0x80, 0xd2, 0xc0, 0x03, 0x5f, 0xd6], [0x50, 0, 0, 0x58, 0, 2, 0x1f, 0xd6]);
        #[cfg(target_arch = "x86_64")]
        let (leaf, jump) = ([0xb8, 42, 0, 0, 0, 0xc3, 0x90, 0x90], [0xff, 0x25, 2, 0, 0, 0, 0x90, 0x90]);
        let caller = [jump, [0; 8]].concat();
        let parts = [leaf, leaf].concat();
        let locals = [d(7), d(8)];
        let relocs = [
            WireReloc { off: 0, field: RelocField::Note, role: RelocRole::Sym, local: 1, addend: 0 },
            WireReloc { off: 8, field: RelocField::Pool64, role: RelocRole::Call, local: 0, addend: 0 },
        ];
        let unwind: Vec<_> = rir::unwind_info_words(&[], &[], &[], 0).into_iter().flat_map(u32::to_le_bytes).collect();
        let mut records = Vec::new();
        let codes = [caller.as_slice(), parts.as_slice()].into_iter().chain((0..1 + leaves).map(|_| leaf.as_slice()));
        for (i, code) in codes.enumerate() {
            // Record i belongs to row i, past the unprepared row 3.
            let row = if i < 3 { i as u32 } else { i as u32 + 1 };
            let mut r = pack::tests::fn_record(code, family(row), proof.digest(), verdict(tier.unwrap_or(TierRank::O1)));
            if cfg!(target_arch = "aarch64") { r.target_arch = record::TargetArch::Aarch64; }
            r.unwind = &unwind;
            if i == 0 {
                r.syms = Table::new(&locals);
                r.relocs = Table::new(&relocs);
                r.text_len = 8;
            } else if i == 1 { r.part = Some(record::FnPart { offset: 8, unwind: &unwind }); }
            r.object_id = r.digest(&pack::WireSha).unwrap();
            records.push(Record::Fn(r));
        }
        let pool = Arc::new(MemPool::default());
        let mut model = pack::IndexModel::default();
        let ids = pack::FileIds::seeded(500);
        let goals = pack::PackGoals { frame_raw: 128, ..Default::default() };
        let (packs, locs) = pack::build_packs(&records, &goals, &ids).unwrap();
        for p in packs {
            model.packs.insert(p.entry.pack_id, p.entry);
            pool.lock().files.insert(PoolFile { kind: PoolFileKind::Pack, id: p.entry.pack_id }, MemFile::Bytes(Arc::new(p.bytes)));
        }
        for (i, r) in records.iter().enumerate() {
            let Record::Fn(r) = r else { unreachable!() };
            let i = if i < 3 { i } else { i + 1 };
            let f = FunctionEntry { fn_code_key: r.fn_code_key, cert_digest: proof.digest(), object_id: r.object_id,
                verdict: r.verdict, locator: locs[&r.object_id], cert_locator: None, dep_summary_digest: proof.summary_digest() };
            model.functions.insert((f.fn_code_key, f.cert_digest), f);
            bindings[i].selected = Some(f.selection());
        }
        let recipe = pack::RecipeSpec { seal: seal(1), entry: 0, main: 0, lang_item: None,
            startup: vec![0], cold: vec![1, 2], ctors: vec![], order: vec![0, 1, 2], data: vec![], statics: vec![], vtables: vec![] };
        model.apps.insert(recipe.seal.key, pack::AppModel { recipe, bindings });
        let bytes = model.encode(1).unwrap();
        let index = GenTuple { generation: 1, index_id: ids.next(), root_len: bytes.len() as u64, root_sha256: pack::digest(&bytes) };
        pool.lock().files.insert(PoolFile { kind: PoolFileKind::Index, id: index.index_id }, MemFile::Bytes(Arc::new(bytes)));
        pool.lock().selector = Some(SelectorV2::new(index, None).unwrap());
        let source = SourceFence { sequence: 1, seal: seal(1).source_seal };
        let launch = Launch { index, seal: seal(1), source, root: CrateLogicalId(d(1)), revision: CrateRevId(d(2)),
            dispatch_abi: d(3), routes_allocator: false, ctors: vec![], main: syms[0], lang: None };
        let boot = Boot { launch, lease: Arc::new(pool.pin_generation().unwrap().unwrap()), current: Arc::new(RwLock::new(source)),
            arena, bindings: rows, sharing: Default::default(), storage: Storage::default() };
        freeze(&mut u, boot, &NeverCancel).unwrap();
        let facts = Arc::new(Facts(AtomicBool::new(true)));
        let mut reach = ClosedReach::default();
        if closed { reach.signatures.insert(7, vec![syms[2]]); }
        enable(&mut u, pool.clone(), facts.clone(), 0, reach, Arc::default()).unwrap();
        Fixture { u, syms, facts, pool }
    }

    /// A scratch directory, gone with its guard.
    struct Dir(std::path::PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    #[test]
    fn startup_cohort_keeps_to_its_page_and_survives_damage() {
        let dir = Dir(std::env::temp_dir().join(format!("relax-cohort-{:x}", crate::pack::nonce())));
        let key = seal(3).key;
        let path = cohort::path(&dir.0, &key);
        let (page, other) = (d(1), d(2));
        // Missing: no cohort. The first store keeps the observed order, minus repeats and strays.
        assert!(cohort::load(&path, &page, 100).is_empty());
        assert_eq!(cohort::store(&path, &page, 100, &[7, 3, 7, 140, 9]).unwrap(), 3);
        assert_eq!(cohort::load(&path, &page, 100), [7, 3, 9]);
        // A later run appends only what it adds, and writes nothing when that is nothing.
        let written = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(cohort::store(&path, &page, 100, &[9, 3]).unwrap(), 0);
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), written);
        assert_eq!(cohort::store(&path, &page, 100, &[3, 11]).unwrap(), 1);
        assert_eq!(cohort::load(&path, &page, 100), [7, 3, 9, 11]);
        // Another page or slot count reads none, and a store for it starts afresh.
        assert!(cohort::load(&path, &other, 100).is_empty());
        assert!(cohort::load(&path, &page, 99).is_empty());
        // Every damaged byte, and every cut, reads as no cohort.
        let bytes = std::fs::read(&path).unwrap();
        for at in 0..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[at] ^= 0x10;
            assert!(cohort::decode(&damaged, &page, 100).is_none(), "byte {at}");
            assert!(cohort::decode(&bytes[..at], &page, 100).is_none(), "cut at {at}");
        }
        // G-ALLOWLIST: run state beside the run dir's other state, never in the pool or CodeDB.
        let rel = path.strip_prefix(&dir.0).unwrap().to_str().unwrap().to_owned();
        assert!(rel.starts_with("startup/") && rel.ends_with(".order"), "{rel}");
        assert!(!rel.split('/').any(|p| p == "code" || p == "codedb" || p == "cache"), "{rel}");
        assert_eq!(crate::cache::pool_runtime::persisted_outside_allowlist(&dir.0, &[]), [rel.clone()]);
        assert_eq!(cohort::store(&path, &other, 100, &[5]).unwrap(), 1);
        assert_eq!(cohort::load(&path, &other, 100), [5]);
        assert_eq!(crate::cache::pool_runtime::persisted_outside_allowlist(&dir.0, &[]), [rel], "one file per app, no temp left");
    }

    #[test]
    fn startup_order_interleaves_the_cohort_and_stops_speculating_at_present() {
        let mut order = StartupOrder { cohort: vec![10, 11, 12, 13], start: vec![1, 2], taken: (0, 0) };
        let mut taken = Vec::new();
        while let Some(next) = order.next(true) { taken.push(next); }
        assert_eq!(taken, [(10, true), (1, false), (11, true), (12, true), (2, false), (13, true)]);
        let mut order = StartupOrder { cohort: vec![10, 11], start: vec![1, 2, 3], taken: (0, 0) };
        assert_eq!(order.next(true), Some((10, true)));
        assert_eq!(order.next(true), Some((1, false)));
        // Past the present only the cohort goes on.
        assert_eq!(order.next(false), Some((11, true)));
        assert_eq!(order.next(false), None);
        assert_eq!(order.next(true), Some((2, false)));
    }

    #[test]
    fn device_launch_prelinks_closed_images_beside_startup_on_spare_cores() {
        use PrelinkOrder::*;
        assert_eq!(PrelinkOrder::for_launch(4, true), (ObservedOrReachable, PrelinkStart::Background));
        assert_eq!(PrelinkOrder::for_launch(2, false), (ObservedOrReachable, PrelinkStart::Background));
        assert_eq!(PrelinkOrder::for_launch(1, true), (ObservedOrReachable, PrelinkStart::BeforeEntry));
        assert_eq!(PrelinkOrder::for_launch(1, false), (Observed, PrelinkStart::BeforeEntry));
    }

    #[cfg(unix)]
    #[test]
    fn lazy_names_and_dictionary_groups_are_checked_only_on_use() {
        isolated_test!(lazy_names_and_dictionary_groups_are_checked_only_on_use);
        use relax_pool_wire::{fast::{BLOCK_SIZE, FastBindings}, index::Section, PoolFile, PoolFileKind};
        // Distinct, poorly compressible identifiers span multiple blocks in both columns.
        let mut src = String::from("#![no_std]\n");
        let mut main = String::from("pub extern \"C\" fn main() -> u64 { let mut x = 1;\n");
        let mut seed = 7u32;
        for i in 0..224 {
            let suffix: String = (0..1024).map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                (b'a' + (seed >> 24) as u8 % 26) as char
            }).collect();
            let name = format!("step_{i}_{suffix}");
            src += &format!("#[inline(never)] fn {name}(x: u64) -> u64 {{ x ^ {i} }}\n");
            main += &format!("x = {name}(x);\n");
        }
        src += &(main + "x }");
        crate::cache::pool_runtime::with_precompiled_desktop(&src, |mut out, boot| {
            out.unit.retired = true;
            let session = out.unit.session.clone();
            let (b, d) = fast_demand(&out.unit).unwrap();
            let page = &d.fast.as_ref().unwrap().page;
            let names = page.mapped_tables().unwrap().1.row(Section::FastNames).unwrap();
            let mut cold: HashSet<_> = (0..page.fast_launch().unwrap().name_hashes.len()).collect();
            assert!(b.slot_count() > 200 && cold.len() >= 3);
            let mut requested = None;
            for id in 0..b.slot_count() as u32 {
                let row = page.row(id).unwrap();
                let f = &out.unit.fns[id as usize];
                assert_eq!(f.is_compiled(), f.name.is_some());
                let name = page.name(&row).unwrap();
                assert!(!name.is_empty());
                assert_eq!(out.unit.display_name(id), name);
                if f.is_compiled() {
                    assert_eq!(f.name(), name);
                    let start = row.name_off as usize;
                    for block in start / BLOCK_SIZE..(start + row.name_len as usize).div_ceil(BLOCK_SIZE) {
                        cold.remove(&block);
                    }
                } else {
                    assert!(f.name().is_empty() && f.name.is_none());
                    requested = Some((id, name.into_owned()));
                }
            }
            let (id, name) = requested.unwrap();
            // SAFETY: this private launch stays pinned until demand returns.
            assert!(unsafe { demand(&mut *out.unit, id) }.is_some());
            assert_eq!(out.unit.fns[id as usize].name(), name);
            assert!(!cold.is_empty());
            let plan = page.index.start + FastBindings::index_len(page.count).unwrap();
            let group = plan + ((page.dictionary.end - plan) / BLOCK_SIZE - 1) * BLOCK_SIZE;
            assert!(group > page.dictionary.start);
            assert!(b.arena().is_ok());
            let entry = boot.lease.desktop_pages(boot.seal.key.app_id_digest).unwrap().into_iter()
                .find(|p| p.key == boot.seal.key).unwrap();
            let root = crate::dirs::pool_root(&crate::dirs::cache_dir(), std::path::Path::new(&crate::dirs::workspace_dir()), false).unwrap();
            let path = crate::cache::pool_io::PoolLayout::new(&root).file(PoolFile { kind: PoolFileKind::Index, id: entry.file });
            drop((b, d, out));

            // Invalid hashes in every cold-only block must leave a fresh launch intact.
            let mut bytes = std::fs::read(&path).unwrap();
            for &block in &cold { bytes[names.offset as usize + block * BLOCK_SIZE] ^= 1; }
            bytes[group] ^= 1;
            std::fs::write(&path, &bytes).unwrap();
            let mut again = boot.launch(&session).unwrap();
            again.unit.retired = true;
            let (b, d) = fast_demand(&again.unit).unwrap();
            let page = &d.fast.as_ref().unwrap().page;
            let id = (0..b.slot_count() as u32).find(|&id|
                cold.contains(&(page.row(id).unwrap().name_off as usize / BLOCK_SIZE))).unwrap();
            assert!(again.unit.name_pool_slots([id]).is_err());
            assert!(again.unit.fns[id as usize].is_name_pending(Ordering::Acquire));
            assert_eq!(b.arena().err(), Some("invalid pool dictionary blocks"));
        });
    }

    /// A device keeps the slots its run linked on demand before the first present, in call order.
    /// Its next launch links those alone before entry, frame-sorted: each pack frame they read is
    /// decoded once, and nothing past the cohort links ahead of its calls.
    #[cfg(unix)]
    #[test]
    fn a_kept_startup_cohort_links_alone_and_decodes_each_frame_once() {
        isolated_test!(a_kept_startup_cohort_links_alone_and_decodes_each_frame_once);
        // Keep 65 cold steps across the background batch boundary.
        const STEPS: usize = 260;
        let mut src = String::from("#![no_std]\n");
        for i in 0..STEPS {
            src += &format!("#[inline(never)] pub extern \"C\" fn step_{i}(x: u64) -> u64 {{ (x >> 1) ^ {} }}\n", 2 * i + 3);
        }
        src += "pub extern \"C\" fn main() -> u64 {\n    let mut x = 1;\n";
        for i in 0..STEPS { src += &format!("    x = step_{i}(x);\n"); }
        src += "    x\n}\n";
        let dir = Dir(std::env::temp_dir().join(format!("relax-cohort-{:x}", crate::pack::nonce())));
        crate::cache::pool_runtime::with_precompiled_desktop(&src, |mut first, boot| {
            first.unit.retired = true;
            let session = first.unit.session.clone();
            let (b, d) = fast_demand(&first.unit).unwrap();
            let fast = d.fast.as_ref().unwrap();
            // Projected: every row names its dictionary ordinal.
            assert!((0..b.slot_count() as u32).all(|id| fast.page.row(id).unwrap().flags != 0));
            let mut steps = vec![u32::MAX; STEPS];
            for id in 0..b.slot_count() as u32 {
                let Some(row) = b.slot_binding(id) else { continue };
                let Some((_, i)) = row.name.rsplit_once("step_") else { continue };
                steps[i.parse::<usize>().unwrap()] = id;
            }
            assert!(steps.iter().all(|&id| id != u32::MAX && b.installed(id).is_none()), "{steps:?}");
            // The run's startup demand: three quarters of the steps, out of frame order.
            let mut calls: Vec<u32> = (0..STEPS * 3 / 4).map(|i| b.physical(steps[i * 7 % STEPS])).collect();
            // Two distinct cold calls sharing a frame, followed by a batch
            // reading the same verified bytes.
            let mut seen = HashMap::new();
            let (a, c, f) = calls.iter().enumerate().find_map(|(i, &id)| {
                let f = fast.page.function(&fast.page.row(id).unwrap()).unwrap();
                let loc = f.locator;
                if fast.last_frame(f.object_id, &loc, RecordKind::Fn).unwrap() != loc.frame_id { return None; }
                seen.insert((loc.pack_id, loc.frame_id), i).map(|j| (j, i, f))
            }).unwrap();
            calls.swap(0, a);
            calls.swap(1, c);
            let up = &mut *first.unit as *mut Unit;
            // SAFETY: the Unit stays pinned until both of its uses below end.
            let p = unsafe { prepare_prelink_with_cohort(up, PrelinkOrder::Observed, Some(&dir.0)) }.unwrap();
            assert_eq!(p.cohort, 0, "no cohort kept yet");
            fast.release_frames();
            let reads = jit_obs().snapshot().counters.frame_reads;
            for (i, &id) in calls.iter().enumerate() {
                // SAFETY: as above; nothing calls the linked steps.
                assert!(unsafe { demand(up, id) }.is_some());
                if i == 1 {
                    let batch = [(f.object_id, f.locator, RecordKind::Fn)];
                    let held = fast.fetch(&batch, 1, &NeverCancel).unwrap();
                    assert_eq!(jit_obs().snapshot().counters.frame_reads - reads, 1);
                    fast.release_frames();
                    let fresh = fast.fetch(&batch, 1, &NeverCancel).unwrap();
                    assert_eq!(jit_obs().snapshot().counters.frame_reads - reads, 2);
                    assert_eq!(fresh.bytes(f.object_id, f.locator).unwrap(), held.bytes(f.object_id, f.locator).unwrap());
                }
            }
            let record = p.record.unwrap();
            // SAFETY: as above.
            assert_eq!(unsafe { record.record(up) }.unwrap(), (calls.len(), calls.len()));
            let path = cohort::path(&dir.0, &b.boot.launch.seal.key);
            assert_eq!(cohort::load(&path, &fast.identity, b.slot_count() as u32), calls);
            drop((p.task, p.after_present, b, d));
            drop(first);

            let mut again = boot.launch(&session).unwrap();
            again.unit.retired = true;
            let (b, d) = fast_demand(&again.unit).unwrap();
            let fast = d.fast.as_ref().unwrap();
            let up = &mut *again.unit as *mut Unit;
            let from = again.unit.start_order.len();
            // SAFETY: the Unit stays pinned until the end of this closure.
            let p = unsafe { prepare_prelink_with_cohort(up, PrelinkOrder::Observed, Some(&dir.0)) }.unwrap();
            assert_eq!(p.cohort, calls.len());
            let frame_count = |ids: &[u32]| {
                let mut frames = HashSet::new();
                for &id in ids {
                    let f = fast.page.function(&fast.page.row(id).unwrap()).unwrap();
                    let last = fast.last_frame(f.object_id, &f.locator, RecordKind::Fn).unwrap();
                    frames.extend((f.locator.frame_id..=last).map(|n| (f.locator.pack_id, n)));
                }
                frames.len() as u64
            };
            let frames = frame_count(&calls);
            assert!(frames > 1, "the cohort spans frames");
            let installed = |b: &Bridge| (0..b.slot_count() as u32).filter(|&id| b.installed(id).is_some()).collect::<HashSet<_>>();
            let before = installed(&b);
            assert!(calls.iter().all(|id| !before.contains(id)));
            fast.release_frames();
            let reads = jit_obs().snapshot().counters.frame_reads;
            p.task.unwrap()();
            assert_eq!(jit_obs().snapshot().counters.frame_reads - reads, frames, "each frame the cohort reads is decoded once");
            let linked: HashSet<_> = installed(&b).difference(&before).copied().collect();
            assert_eq!(linked, calls.iter().copied().collect(), "the cohort links, and nothing past it");
            for (i, &id) in steps.iter().enumerate().filter(|(_, id)| linked.contains(id)) {
                // SAFETY: a linked step is `extern "C" fn(u64) -> u64`.
                let step: unsafe extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(slot_word(&again.unit, id) as usize) };
                assert_eq!(unsafe { step(5) }, 2 ^ (2 * i as u64 + 3));
            }
            // Its links are no demand: the run's own demand alone joins the cohort.
            assert_eq!(again.unit.start_order.len(), from);
            // SAFETY: as above.
            assert_eq!(unsafe { p.record.unwrap().record(up) }.unwrap(), (0, 0));
            assert_eq!(cohort::load(&path, &fast.identity, b.slot_count() as u32), calls);
            assert!(b.ready_arena().is_none(), "a projected launch decodes no dictionary");

            let tail: Vec<_> = (0..b.slot_count() as u32).filter(|&id|
                b.physical(id) == id && b.mapped_o3(id) && b.installed(id).is_none()).collect();
            assert!(tail.len() > 64);
            let frames = frame_count(&tail);
            fast.release_frames();
            let reads = jit_obs().snapshot().counters.frame_reads;
            let syncs = Arc::new(AtomicU32::new(0));
            let count = syncs.clone();
            *d.hook.lock().unwrap() = Some(Arc::new(move |phase| {
                if phase == "sync" { count.fetch_add(1, Ordering::Relaxed); }
            }));
            let previous = FIRST_PRESENT.swap(true, Ordering::AcqRel);
            p.after_present.unwrap()();
            FIRST_PRESENT.store(previous, Ordering::Release);
            *d.hook.lock().unwrap() = None;
            assert!(tail.iter().all(|&id| b.installed(id).is_some()));
            assert_eq!(syncs.load(Ordering::Relaxed) as usize, tail.len().div_ceil(64));
            assert_eq!(jit_obs().snapshot().counters.frame_reads - reads, frames);
            assert_eq!(again.unit.start_order.len(), from);
        });
    }

    /// Every unmarked pool thunk branches to one shared epoch receiver (named as such for the
    /// profiler); a call through it records the epoch the thread synchronised at, and a block a
    /// thread gives back reaches the next thread with none.
    #[cfg(all(target_os = "macos", target_arch = "aarch64", not(relax), not(feature = "makepados")))]
    #[test]
    fn cold_dispatch_shares_one_epoch_receiver_and_resets_thread_epochs() {
        isolated_test!(cold_dispatch_shares_one_epoch_receiver_and_resets_thread_epochs);
        let Fixture { mut u, .. } = fixture(true);
        let receivers = u.thunk_receivers.lock().unwrap().clone();
        assert_eq!(receivers.len(), 1, "one receiver for the whole pool");
        let range = receivers[0].clone();
        assert!(!range.is_empty() && range.end - range.start <= 112, "{range:?}");
        assert_eq!(crate::inspect::codever::glue_name(&u, range.start).unwrap().1, "jit/glue thunk");
        for id in 0..3 {
            // SAFETY: the slot's thunk is published and permanent.
            let w = unsafe { std::slice::from_raw_parts(u.slots.thunk(id) as *const u32, 4) };
            assert!(x64::is_thunk_head(w[0]), "slot {id}: {:#x}", w[0]);
            let to = (u.slots.thunk(id) + 12).wrapping_add_signed(((w[3] << 6) as i32 >> 4) as i64);
            assert_eq!(to, range.start, "slot {id}");
        }
        let entry = u.entry(0);
        let block = tls_block();
        // SAFETY: the isolated live pool has a caller and a leaf returning 42; this thread owns its
        // block and reads its epoch word between calls.
        unsafe {
            call_jit(&mut *u, entry, 0).unwrap_or_else(|e| panic!("{}", e.message));
            let f: unsafe extern "C" fn() -> u64 = std::mem::transmute(entry as usize);
            let seen = (block as *mut u8).add(TLS_SYNC_EPOCH as usize).cast::<u64>();
            seen.write(0);
            assert_eq!(f(), 42);
            let now = (*(os::mem::code_sync_epoch_addr() as *const AtomicU64)).load(Ordering::Acquire);
            assert!(seen.read() != 0 && seen.read() <= now, "{} of {now}", seen.read());
            assert_eq!(f(), 42);
            let spare = tls_block_new();
            ((spare as *mut u8).add(TLS_SYNC_EPOCH as usize) as *mut u64).write(now);
            tls_block_done(spare);
            let next = tls_block_new();
            assert_eq!(((next as *const u8).add(TLS_SYNC_EPOCH as usize) as *const u64).read(), 0);
            tls_block_done(next);
        }
    }

    /// With no room left in the code window for a receiver, pool thunks take the ordinary
    /// immutable thunk, which has no head to patch.
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn cold_dispatch_can_use_ordinary_thunks_in_a_full_window() {
        isolated_test!(cold_dispatch_can_use_ordinary_thunks_in_a_full_window);
        let mut u = Unit::new_code_only(&Arc::new(crate::Session::default()), false);
        u.retired = true;
        *u.slots = SlotTable::new(THUNK_SIZE as u64, STUB_SIZE as u64, POOL_STRIDE, TIER_REC as u64);
        u.ensure_slots(0, 1);
        let end = u.code_end;
        u.code_end = u.code_next.load(Ordering::Relaxed);
        assert_eq!(u.new_pool_slots_unnamed(1, &NeverCancel).unwrap(), 0);
        assert!(u.thunk_receivers.lock().unwrap().is_empty());
        // SAFETY: the slot's thunk is published and permanent.
        assert!(!x64::is_thunk_head(unsafe { (u.slots.thunk(0) as *const u32).read() }));
        assert_eq!(slot_word(&u, 0), u.slots.stub(0));
        u.code_end = end;
    }

    #[test]
    fn passive_startup_wait_allows_cold_publication() {
        isolated_test!(passive_startup_wait_allows_cold_publication);
        let Fixture { mut u, .. } = fixture(true);
        let gate = u.hydrate.clone();
        let b = gate.pool_bridge().unwrap();
        let linker = lookup(b).unwrap();
        let up = &mut *u as *mut Unit;
        // The startup waiter checks shutdown with the condition mutex held.
        // Publish in that exact window without depending on thread timing.
        assert!(gate.wait(|| {
            // SAFETY: the fixture pins the program through the owner turn.
            assert!(unsafe { linker.probe(up, b, 1) }.is_some());
            true
        }).is_err());
        assert_eq!(gate.state(), HydrateState::Deferred);
        assert_eq!(gate.first_demand(), None);
        assert_eq!(slot_word(&u, 1), b.installed(1).unwrap().code);
        assert!(gate.finish(|| {
            assert!(!gate.try_publish(|| true));
            Err("cancel attach".into())
        }).is_err());
        gate.mark_failed("cancelled".into());
        assert!(!gate.try_publish(|| true));
    }

    #[test]
    fn cold_call_executes_before_hydration() {
        isolated_test!(cold_call_executes_before_hydration);
        let Fixture { mut u, pool, .. } = fixture(true);
        assert_eq!(lookup(u.hydrate.pool_bridge().unwrap()).unwrap().proofs.len(), 1);
        u.hydrate.set_progress(200, "Restoring");
        let entry = u.entry(0);
        let gate = Arc::downgrade(&u.hydrate);
        u.hydrate.set_on_urgent(Box::new(move || gate.upgrade().unwrap().mark_failed("unexpected miss".into())));
        // SAFETY: the live Unit's caller tail-jumps to the leaf returning 42.
        // call_jit reports recovery status. Read the value via the host ABI.
        unsafe { call_jit(&mut *u, entry, 0) }.unwrap_or_else(|e| panic!("{}", e.message));
        let f: unsafe extern "C" fn() -> u64 = unsafe { std::mem::transmute(entry as usize) };
        assert_eq!(unsafe { f() }, 42);
        assert_eq!(u.hydrate.state(), HydrateState::Hydrating);
        assert!(!u.hydrate.is_urgent());
        assert!(u.fn_map.snapshot().is_empty());
        assert!(u.front.slot_keys.0.get().is_none());
        for id in 0..2 {
            let hit = u.hydrate.pool_bridge().unwrap().installed(id).unwrap();
            assert_eq!((hit.version, u.fns[id as usize].version, hit.code), (1, 1, slot_word(&u, id)));
            assert_eq!(u.pool_verdict(id), Some(hit.object.verdict()));
        }
        let at = u.fns[1].code;
        assert!(u.code.read().unwrap().unwind_at(at + 8).is_some());
        assert_eq!(stats(&u.hydrate).unwrap(), Stats { links: 2, installs: 2, ..Default::default() });
        drop(u);
        assert!(pool.lock().leases.is_empty());
    }

    #[test]
    fn warm_failed_restore_does_not_invoke_a_lazy_panic_hook() {
        isolated_test!(warm_failed_restore_does_not_invoke_a_lazy_panic_hook);
        rt_fn! {
            fn guarded(entry: u64) -> u64 { rt_catch_panic(entry, 0, 1) }
        }
        let Fixture { mut u, facts, .. } = fixture(true);
        // The warm caller reaches a missing callee under std's catch_unwind.
        // Its payload hook is itself a lazy slot in the same failed generation.
        let up = &mut *u as *mut Unit;
        // SAFETY: the fixture pins this Unit through both recovery points.
        let entry = unsafe { demand(up, 0) }.unwrap();
        facts.0.store(false, Ordering::Release);
        let gate = Arc::downgrade(&u.hydrate);
        u.hydrate.set_on_urgent(Box::new(move || gate.upgrade().unwrap().mark_failed("restore refused".into())));
        u.panic_hook.store(u.entry(2) as usize, Ordering::Release);
        // SAFETY: guarded calls the fixture's warm tail caller. No lazy slot
        // can reach a body once the restore fails.
        let error = unsafe { call_jit(up, guarded as *const () as u64, entry) }.unwrap_err();
        assert_eq!(error.message, "restore refused");
        assert_eq!(u.hydrate.first_demand(), Some(HydrateDemand::Slot(1)));
        assert_eq!(stats(&u.hydrate).unwrap().misses, 1);
        assert_eq!(slot_word(&u, 2), u.slots.stub(2));
    }

    #[test]
    fn warm_demand_owner_panic_reports_payload_and_location() {
        isolated_test!(warm_demand_owner_panic_reports_payload_and_location);
        let Fixture { mut u, .. } = fixture(true);
        let up = &mut *u as *mut Unit;
        // SAFETY: the fixture pins the warm caller and lazy leaf through call_jit.
        let entry = unsafe { demand(up, 0) }.unwrap();
        let d = lookup(u.hydrate.pool_bridge().unwrap()).unwrap();
        *d.hook.lock().unwrap() = Some(Arc::new(|phase| {
            if phase == "sync" {
                assert!(owner::is_owner());
                panic!("owner failed before publication");
            }
        }));
        // SAFETY: the caller jumps through the reserved lazy slot.
        let error = unsafe { call_jit(up, entry, 0) }.unwrap_err();
        assert!(error.message.contains("owner failed before publication"), "{}", error.message);
        assert!(error.message.contains("pool_demand.rs:"), "{}", error.message);
        assert!(d.flights.lock().unwrap().is_empty());
        assert_eq!(slot_word(&u, 1), u.slots.stub(1));
    }

    #[test]
    fn retiring_pool_destructor_waits_for_the_exit_summary() {
        isolated_test!(retiring_pool_destructor_waits_for_the_exit_summary);
        let Fixture { mut u, .. } = fixture(true);
        owner::begin_exit();
        // SAFETY: the exiting thread owns the fixture and cannot open
        // the frontend for an ordinary failed demand during the summary.
        let ordinary = unsafe { pool_before_front(&mut *u, 1) };
        test_retiring_pool_slot(&mut u, 0);
        assert_eq!(ordinary, Some(u.hydrate_fail_stub));
        assert_eq!(stats(&u.hydrate).unwrap().misses, 0);
        assert!(!u.hydrate.is_urgent());
    }

    #[test]
    fn retiring_pool_destructor_can_race_the_urgent_callback() {
        isolated_test!(retiring_pool_destructor_can_race_the_urgent_callback);
        let Fixture { mut u, .. } = fixture(true);
        let caller = owner::current_thread();
        u.hydrate.set_on_urgent(Box::new(move || owner::begin_exit_for(caller)));
        test_retiring_pool_slot(&mut u, 3);
        assert!(u.hydrate.is_urgent());
    }

    #[test]
    fn pool_quit_allows_destructor_calls_until_code_ends() {
        isolated_test!(pool_quit_allows_destructor_calls_until_code_ends);
        let Fixture { mut u, .. } = fixture(true);
        QUIT_SEEN.store(true, Ordering::Release);
        assert!(u.pool_stopped());
        // SAFETY: the fixture owns the live Unit through both demands.
        assert!(unsafe { demand(&mut *u, 1) }.is_some());
        let d = lookup(u.hydrate.pool_bridge().unwrap()).unwrap();
        *d.hook.lock().unwrap() = Some(Arc::new(|phase| {
            if phase == "decode" { assert!(owner::is_owner()); }
        }));
        THREAD_EXIT.with(|e| e.set(true));
        assert!(!may_wait());
        assert!(unsafe { pool_before_front(&mut *u, 0) }.is_some_and(|at| at == u.fns[0].code && at != 0));
        THREAD_EXIT.with(|e| e.set(false));
        assert!(!u.hydrate.is_urgent());
        u.code_ended.store(true, Ordering::Release);
        assert!(u.pool_call_stopped());
        QUIT_SEEN.store(false, Ordering::Release);
    }

    /// A missing callee the app's quit stopped waiting for the restore is the quit's: its thread
    /// leaves as the run ended, never with a hydration failure that would end the run with it.
    #[test]
    fn a_lazy_call_the_quit_stopped_leaves_as_the_run_ended() {
        isolated_test!(a_lazy_call_the_quit_stopped_leaves_as_the_run_ended);
        let Fixture { mut u, facts, .. } = fixture(true);
        let up = &mut *u as *mut Unit;
        // SAFETY: the fixture pins the warm caller and its lazy leaf through call_jit.
        let entry = unsafe { demand(up, 0) }.unwrap();
        facts.0.store(false, Ordering::Release);
        QUIT_SEEN.store(true, Ordering::Release);
        // SAFETY: the caller jumps through the reserved lazy slot.
        let error = unsafe { call_jit(up, entry, 0) }.unwrap_err();
        QUIT_SEEN.store(false, Ordering::Release);
        assert_eq!(error.kind, crate::jit::RUN_ENDED_KIND, "{}", error.message);
        assert!(u.hydrate.failure_message().is_none());
    }

    /// More cold installs than macOS has code regions land in the Unit's own code window, where
    /// the watchdog, the sampler and the unwinder already look.
    #[test]
    fn many_cold_installs_share_the_unit_code_window() {
        isolated_test!(many_cold_installs_share_the_unit_code_window);
        const LEAVES: u32 = 120;
        let Fixture { mut u, syms, .. } = fixture_with(true, LEAVES);
        let b = u.hydrate.pool_bridge().unwrap();
        let d = lookup(b).unwrap();
        assert_eq!(d.candidates.len(), 3 + LEAVES as usize);
        assert_eq!(d.elect(b, 3, syms[3]), None, "skip the unprepared family");
        let up = &mut *u as *mut Unit;
        let mut starts = HashSet::new();
        for id in 3..3 + LEAVES {
            // SAFETY: the fixture's Unit is live; each leaf takes no argument and returns 42.
            let at = unsafe { demand(up, id) }.unwrap();
            assert_eq!(at, slot_word(&u, id));
            assert!(starts.insert(at) && u.owns_code(at), "slot {id} is in the Unit's code window");
            assert!(u.code.read().unwrap().unwind_at(at).is_some());
            assert_eq!(u.find_fn(at), Some(id));
            let f: unsafe extern "C" fn() -> u64 = unsafe { std::mem::transmute(at as usize) };
            assert_eq!(unsafe { f() }, 42);
        }
        assert_eq!(stats(&u.hydrate).unwrap(), Stats { links: LEAVES as u64, installs: LEAVES as u64, ..Default::default() });
        assert!(jit_obs().snapshot().counters.direct_installs >= u64::from(LEAVES));
    }

    #[test]
    fn an_observed_batch_cannot_replace_a_concurrent_demand_or_survive_cancellation() {
        isolated_test!(an_observed_batch_cannot_replace_a_concurrent_demand_or_survive_cancellation);
        let Fixture { mut u, .. } = fixture_with(true, 3);
        let b = u.hydrate.pool_bridge().unwrap().clone();
        let d = lookup(&b).unwrap();
        let epoch = patch_epoch();
        let pieces: Vec<_> = (3..6).map(|id| d.prepare(&b, &u.slots, id, b.symbol(id).unwrap(), id - 3).unwrap()).collect();
        let p = &pieces[0];
        let refusal = d.prepare_record(&b, &u.slots, p.id, p.sym, 0, p.object.entry().unwrap(), &[]).err().unwrap();
        assert!(matches!(refusal, Miss::Failed("body", Error::CorruptFrame)));
        assert_eq!(refusal.decision(), RejectionReason::LinkFailed);
        let code: Vec<_> = pieces.iter().map(Piece::code).collect();
        let next = u.code_next.load(Ordering::Acquire);
        assert!(PrelinkWindow::reserve(&u, u64::MAX).is_none());
        assert_eq!(u.code_next.load(Ordering::Acquire), next);
        let before = u.first_room();
        let page = os::mem::page_size();
        let window = PrelinkWindow::reserve(&u, 2 * page).unwrap();
        let (start, mid) = (window.base, window.base + page);
        // Even when a later worker maps first, PC order follows release order.
        let later = d.map(None, window.target(&AtomicU64::new(mid), window.end), &code, 2, &*d.cancel).unwrap();
        let batch = d.map(None, window.target(&AtomicU64::new(start), mid), &code, 2, &*d.cancel).unwrap();
        // A sealed band holds the window where there is one, else the code window does.
        assert_eq!(window.seal, u.sealed_window().is_some());
        assert_eq!((batch.sealed, later.sealed), (window.seal, window.seal));
        assert_eq!(u.code_next.load(Ordering::Acquire), if window.seal { next } else { window.end });
        assert!(batch.base >= start && batch.base + batch.len <= mid);
        assert!(later.base >= mid && later.base + later.len <= window.end);
        let mut ready = pieces.into_iter().enumerate().map(|(i, p)| p.resident(&batch, i));
        let up = &mut *u as *mut Unit;
        // SAFETY: both publications finish before the fixture leaves scope.
        let first = unsafe { demand(up, 3) }.unwrap();
        let publish = |id, linked| owner::call(owner::Class::Program, || {
            d.commit(up, &b, id, b.symbol(id).unwrap(), epoch, linked, LinkCause::Observed, &mut RefList::default())
        });
        assert!(!publish(3, ready.next().unwrap()));
        assert_ne!(first, batch.at[0]);
        assert!(first >= window.end);
        assert_eq!(slot_word(&u, 3), first);
        assert!(u.code.read().unwrap().unwind_at(batch.at[0]).is_none());
        assert!(publish(4, ready.next().unwrap()));
        assert_eq!(slot_word(&u, 4), batch.at[1]);
        assert_eq!(u.find_fn(batch.at[1]), Some(4));
        d.cancel.store(true, Ordering::Release);
        assert!(!publish(5, ready.next().unwrap()));
        assert_eq!(slot_word(&u, 5), u.slots.stub(5));
        assert!(b.installed(5).is_none());
        let installed = [3, 4].map(|i| u64::from(u.fns[i].code_len));
        assert_eq!(u.first_room(), before + installed.into_iter().sum::<u64>());
        assert_eq!(u.hydrate.state(), HydrateState::Deferred);
    }

    #[test]
    fn concurrent_demanders_share_one_publication() {
        isolated_test!(concurrent_demanders_share_one_publication);
        let Fixture { mut u, .. } = fixture(true);
        let up = &mut *u as *mut Unit as usize;
        let d = lookup(u.hydrate.pool_bridge().unwrap()).unwrap();
        let barrier = Barrier::new(2);
        *d.hook.lock().unwrap() = Some(Arc::new(move |phase| {
            if phase == "join" {
                for _ in 0..3 { barrier.wait(); }
            } else { barrier.wait(); }
        }));
        let probe = move || unsafe { demand(up as *mut Unit, 1) }.unwrap();
        let at = std::thread::scope(|s| {
            let other = s.spawn(probe);
            let at = probe();
            assert_eq!(other.join().unwrap(), at);
            at
        });
        assert_eq!(at, slot_word(&u, 1));
        assert_eq!(u.fns[1].version, 1);
        assert_eq!(u.code.read().unwrap().bodies_of(1).len(), 1);
        assert_eq!(stats(&u.hydrate).unwrap(), Stats { links: 1, waits: 1, installs: 1, ..Default::default() });
        assert!(d.flights.lock().unwrap().is_empty());
    }

    #[test]
    fn stale_cancelled_and_recursive_flights_release_the_claim() {
        isolated_test!(stale_cancelled_and_recursive_flights_release_the_claim);
        let Fixture { mut u, facts, .. } = fixture(true);
        let up = &mut *u as *mut Unit as usize;
        let d = lookup(u.hydrate.pool_bridge().unwrap()).unwrap();
        let probe = move || unsafe { demand(up as *mut Unit, 1) };
        for phase in ["claim", "decode", "sync", "epoch", "facts"] {
            let facts = facts.clone();
            let cancel = d.cancel.clone();
            *d.hook.lock().unwrap() = Some(Arc::new(move |at| {
                if at == "claim" { assert!(probe().is_none()); }
                if phase == "decode" && phase == at { panic!("injected decode panic"); }
                if phase == at { cancel.store(true, Ordering::Release); }
                if at == "sync" && phase == "epoch" { bump_patch_epoch(); }
                if at == "sync" && phase == "facts" { facts.0.store(false, Ordering::Release); }
            }));
            let result = std::panic::catch_unwind(probe);
            if phase == "decode" { assert!(result.is_err()); } else { assert_eq!(result.unwrap(), None); }
            assert!(d.flights.lock().unwrap().is_empty());
            assert_eq!(slot_word(&u, 1), u.slots.stub(1));
            assert!(u.code.read().unwrap().bodies_of(1).is_empty());
            assert!(u.hydrate.pool_bridge().unwrap().installed(1).is_none());
            d.cancel.store(false, Ordering::Release);
        }
        *d.hook.lock().unwrap() = None;
        facts.0.store(true, Ordering::Release);
        assert!(probe().is_some());
        assert_eq!(u.fns[1].version, 1);
    }

    #[test]
    fn changed_dispatch_and_front_lock_never_wait_or_overwrite() {
        isolated_test!(changed_dispatch_and_front_lock_never_wait_or_overwrite);
        let Fixture { mut u, .. } = fixture(true);
        let up = &mut *u as *mut Unit as usize;
        let d = lookup(u.hydrate.pool_bridge().unwrap()).unwrap();
        {
            let _read = front_read("pool demand");
            assert_eq!(unsafe { pool_before_front(&mut *u, 1) }, Some(u.hydrate_fail_stub));
        }
        assert_eq!(stats(&u.hydrate).unwrap().links, 0);
        *d.hook.lock().unwrap() = Some(Arc::new(move |phase| {
            if phase == "sync" {
                owner::call(owner::Class::Program, || {
                    // SAFETY: this test pins the Unit across the owner turn.
                    let u = unsafe { &*(up as *const Unit) };
                    let word = SlotWord::of(&u.slots, 1);
                    word.store(u.slots.stub(2), Ordering::Release);
                    word.store(u.slots.stub(1), Ordering::Release);
                });
            }
        }));
        assert_eq!(unsafe { demand(&mut *u, 1) }, None);
        assert!(d.flights.lock().unwrap().is_empty());
        assert_eq!(slot_word(&u, 1), u.slots.stub(1));
        assert!(u.code.read().unwrap().bodies_of(1).is_empty());
        assert!(u.hydrate.pool_bridge().unwrap().installed(1).is_none());
        d.cancel.store(true, Ordering::Release);
        assert_eq!(unsafe { pool_before_front(&mut *u, 1) }, Some(u.hydrate_fail_stub));
    }

    #[test]
    fn callback_thread_initializes_tls_once_and_preserves_writes() {
        isolated_test!(callback_thread_initializes_tls_once_and_preserves_writes);
        use crate::cache::pool_bind::{Static, Tls};
        let Fixture { mut u, .. } = fixture(true);
        let def = DefBytes(vec![55].into());
        let value = u64::from(tls_block_alloc(9, 8));
        let initial = 73u64;
        let unbound = u.syms.snapshot_tls(value).id;
        let b = Arc::get_mut(Arc::get_mut(&mut u.hydrate).unwrap().pool.get_mut().unwrap()).unwrap();
        b.boot.storage.statics.push(Static { def: def.clone(), unbound, size: 8, initial: None,
            address: &initial as *const u64 as u64 });
        b.boot.storage.tls.insert(d(55), Tls { def, order: 0, unbound, value, fixed: false, init: Some(8) });
        let b = u.hydrate.pool_bridge().unwrap();
        let init = || pool_thread_resident(&u, b, &HashSet::from([d(55)]), &HashSet::new()).unwrap();
        init();
        // SAFETY: the aligned nine-byte place belongs to this test thread.
        unsafe {
            let at = (tls_block() + value) as *mut u64;
            assert_eq!(at.read(), initial);
            assert_eq!(at.add(1).cast::<u8>().read(), 1);
            at.write(99);
            init();
            assert_eq!(at.read(), 99);
        }
    }

    #[test]
    fn unprepared_and_uncertified_demand_request_urgent_hydration() {
        isolated_test!(unprepared_and_uncertified_demand_request_urgent_hydration);
        let Fixture { mut u, syms, facts, .. } = fixture(true);
        let woke = Arc::new(AtomicU32::new(0));
        let n = woke.clone();
        u.hydrate.set_on_urgent(Box::new(move || { n.fetch_add(1, Ordering::Relaxed); }));
        assert!(unsafe { preschedule_callback(&mut *u, &[syms[3]]) }.is_err());
        assert_eq!(u.hydrate.first_demand(), Some(HydrateDemand::Host));
        facts.0.store(false, Ordering::Release);
        assert!(unsafe { demand(&mut *u, 1) }.is_none());
        let up = &mut *u as *mut Unit as usize;
        let stub = owner::call(owner::Class::Program, || rt_compile_in(up, 1));
        assert_eq!(stub, u.hydrate_fail_stub);
        assert_eq!(woke.load(Ordering::Relaxed), 1);
        assert_eq!(stats(&u.hydrate).unwrap(), Stats { misses: 3, stalls: 2, links: 1, ..Default::default() });
        assert!(u.fn_map.snapshot().is_empty() && !u.fns[1].is_compiled());
    }

    #[test]
    fn pool_realtime_advisory_mark_waits_for_explicit_demand() {
        isolated_test!(pool_realtime_advisory_mark_waits_for_explicit_demand);
        for trigger in ["ready", "compiled", "lazy", "arm", "thread"] {
            let Fixture { mut u, .. } = fixture(true);
            let up = &mut *u as *mut Unit;
            // SAFETY: this isolated test holds the boxed unit through all marker calls.
            unsafe { adopt_runtime_unit(up); }
            let mark = __relax_realtime(u.entry(0) as usize, 0, 0, 0);
            assert_ne!(mark, 0);
            realtime_resume_urgent(); // startup releases ordinary deferred work
            assert_eq!(u.hydrate.first_demand(), None);
            assert!(realtime_pending() > 0 && RT_DONE.load(Ordering::Acquire) < mark);
            match trigger {
                "ready" => assert!(!__relax_realtime_ready(mark)),
                "compiled" => assert!(!__relax_realtime_compiled(mark)),
                "lazy" => assert!(__relax_realtime_lazy(mark) > 0),
                "arm" => {
                    __relax_realtime_arm(true);
                    assert_eq!(RT_ARMED.load(Ordering::Acquire), 0);
                    __relax_realtime_arm(false);
                }
                _ => __relax_realtime_thread(),
            }
            assert_eq!(u.hydrate.first_demand(), Some(HydrateDemand::Host), "{trigger}");
            assert!(!__relax_realtime_compiled(mark));
            // SAFETY: no marker call is outstanding.
            unsafe { clear_runtime_unit_for_test(up); }
        }
    }

    #[test]
    fn strict_closure_links_indirect_targets_before_arming() {
        isolated_test!(strict_closure_links_indirect_targets_before_arming);
        let Fixture { mut u, syms, .. } = fixture(true);
        assert_eq!(unsafe { preschedule_callback(&mut *u, &syms[..1]) }.unwrap(), 3);
        assert_eq!(RT_ARMED.load(Ordering::Acquire), 0);
        let guard = unsafe { prearm_rt_pool_closure(&mut *u, &syms[..1]) }.unwrap();
        assert!(realtime_frozen(&u, &[2]).is_some());
        assert!(unsafe { realtime_before_install(&mut *u, 2, &[]) }.cut);
        let before = stats(&u.hydrate).unwrap();
        assert_eq!(before, Stats { installs: 3, links: 3, ..Default::default() });
        let misses = __relax_realtime_misses();
        for id in 0..3 {
            assert_ne!(slot_word(&u, id), u.slots.stub(id));
            // SAFETY: admitted native tail caller and no-argument leaves.
            let entry: unsafe extern "C" fn() -> u64 = unsafe { std::mem::transmute(u.entry(id) as usize) };
            assert_eq!(unsafe { entry() }, 42);
        }
        assert_eq!(stats(&u.hydrate).unwrap(), before);
        assert_eq!(__relax_realtime_misses(), misses);
        assert!(unsafe { prearm_rt_pool_closure(&mut *u, &syms[3..]) }.is_err());
        assert!(realtime_frozen(&u, &[2]).is_some());
        drop(guard);
        assert!(realtime_frozen(&u, &[2]).is_none());
        drop(u);
        let Fixture { mut u, syms, .. } = fixture(false);
        assert!(unsafe { prearm_rt_pool_closure(&mut *u, &syms[..1]) }.is_err());
        assert!(!armed_thread() && u.hydrate.is_urgent());
        assert_eq!(RT_ARMED.load(Ordering::Acquire), 0);
    }
    /// A settled warm launch whose bodies are all final arms no counter: no
    /// stub, no tier unit, and the front stays deferred.
    #[test]
    fn settled_final_warm_launch_arms_nothing() {
        isolated_test!(settled_final_warm_launch_arms_nothing);
        let Fixture { mut u, .. } = fixture_tiered(true, 2, Some(TierRank::O3Baseline));
        assert!(!pgo_on(&u.session.options));
        queue::stop_workers(std::time::Duration::from_secs(1));
        let up = &mut *u as *mut Unit;
        // SAFETY: the fixture pins the Unit. Its leaf takes no argument and returns 42.
        let at = unsafe { demand(up, 3) }.unwrap();
        let f: unsafe extern "C" fn() -> u64 = unsafe { std::mem::transmute(at as usize) };
        assert_eq!(unsafe { f() }, 42);
        // SAFETY: the test pins the Unit throughout the off-owner pass.
        unsafe { Unit::arm_restored_pool_counters(up) };
        assert_eq!(unsafe { demand(up, 4) }, Some(slot_word(&u, 4)));
        assert_eq!(slot_word(&u, 3), at);
        assert_ne!(slot_word(&u, 4), u.slots.stub(4));
        assert!(TIER_UNIT.load(Ordering::Acquire).is_null());
        assert!(!u.hydrate.request_if_hot());
        let c = jit_obs().snapshot().counters;
        assert_eq!((c.tier_stubs_emitted, c.frontend_starts, c.frontend_requests), (0, 0, 0));
        assert_eq!((u.hydrate.state(), u.hydrate.first_demand()), (HydrateState::Deferred, None));
    }

    /// A restored O1 body counts from the settle on without the front. Cold, it
    /// asks for nothing. Hot loops and calls only note it for the monitor, which
    /// requests the front once. After the front attaches its next hot call queues O3.
    #[test]
    fn settled_o1_warm_launch_wakes_the_front_only_when_hot() {
        isolated_test!(settled_o1_warm_launch_wakes_the_front_only_when_hot);
        let Fixture { mut u, .. } = fixture_tiered(true, 2, Some(TierRank::O1));
        queue::stop_workers(std::time::Duration::from_secs(1));
        HEADLESS.store(true, Ordering::Release);
        let up = &mut *u as *mut Unit;
        let gate = u.hydrate.clone();
        let threshold = u.tier1.as_ref().unwrap().threshold;
        // SAFETY: the fixture pins the Unit. Its leaves take no argument.
        let call = |id: u32| { unsafe { call_jit(up, (*up).entry(id), 0) }.unwrap_or_else(|e| panic!("{}", e.message)); };
        let early = unsafe { demand(up, 3) }.unwrap();
        assert_eq!(slot_word(&u, 3), early, "a startup link arms nothing");
        // SAFETY: the test pins the Unit throughout the off-owner pass.
        unsafe { Unit::arm_restored_pool_counters(up) };
        let stub = slot_word(&u, 3);
        assert_ne!(stub, early, "a restored O1 body counts towards O3");
        assert_eq!(unsafe { demand(up, 3) }, Some(stub), "an armed body is no cold miss");
        let late = unsafe { demand(up, 4) }.unwrap();
        assert_ne!(late, gate.pool_bridge().unwrap().installed(4).unwrap().code, "a later link counts too");
        assert_eq!(jit_obs().snapshot().counters.tier_stubs_emitted, 2);
        for id in [3, 4] { call(id); }
        assert!(!gate.request_if_hot());
        // A loop's first hot chunks only mark it. It has to stay hot for IN_LOOP_NS.
        let counter = u.slots.tier(3) + TIER_LOOP;
        for _ in 0..=LOOP_CHUNK_DIV { rt_loop_hot(counter, 0); }
        assert!(!gate.request_if_hot());
        std::thread::sleep(std::time::Duration::from_nanos(IN_LOOP_NS + 5_000_000));
        rt_loop_hot(counter, 0);
        // SAFETY: the fixture's installed slots pin their tier records.
        let state = |id| unsafe { (*tier_rec(&u.slots, id).add(3)).load(Ordering::Acquire) };
        assert_eq!(state(3), T_COUNTING, "no O3 build without the front");
        assert!(gate.request_if_hot());
        assert!(!gate.request_if_hot(), "one request per run");
        assert_eq!(gate.first_demand(), Some(HydrateDemand::Host));
        // Calls confirm their heat across WARM_CONFIRM_WINDOW_NS, then fold it into the record.
        for _ in 0..1000 { call(4); }
        std::thread::sleep(std::time::Duration::from_nanos(WARM_CONFIRM_WINDOW_NS + 20_000_000));
        for _ in 0..1000 { call(4); }
        // SAFETY: as above.
        assert!(unsafe { (*tier_rec(&u.slots, 4).add(9)).load(Ordering::Acquire) } >= threshold);
        assert_eq!((state(4), slot_word(&u, 4)), (T_COUNTING, late));
        let c = jit_obs().snapshot().counters;
        assert_eq!((c.frontend_starts, gate.state()), (0, HydrateState::Deferred));
        gate.finish(|| Ok(())).unwrap();
        for _ in 0..1000 { call(4); }
        assert_eq!(state(4), T_QUEUED);
        assert_ne!(slot_word(&u, 4), late, "the queued slot leaves its count stub");
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::Release);
    }
}
