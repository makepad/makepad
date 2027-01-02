//! Cold linking for a frozen v2 namespace. One lease per Unit owns the
//! directory and flights; bodies go into the Unit's own code window. No process
//! address goes on disk. Each pack a demand can read is opened once: at enable,
//! on the loader, or for a fast page on its first read. A cold demand never
//! reopens or re-stats a pack.
use super::*;
use crate::cache::{PoolBackendMode, pool_app::{ArchiveApp, Reader, Startup}, pool_bind::{Boot, Bridge, LinkCause, Object, SlotNames}, pool_cert as cert,
    pool_data::{PoolSymDesc as Desc, TierField}, pool_index::{open_app, IndexBytes, MappedImage},
    pool_pack::{self as pack, DetachedPack, PoolOpError}, pool_reloc::{Key, Local}};
use crate::syms::SymKind;
use pool_layout::Bind;
use code_mem::DirectCalls;
use pool_link::{admit_body, diag_name, dictionary, PoolLinkError as Error, Refusal};
use relax_backend::rir::{self, SlotTable, Sym};
use relax_pool_wire::{lines::{FunctionLines, LineFrame, PackLines}, Cancel, Digest32 as Id, FileId16, FrameLocator, LoweringMode, NeverCancel,
    PoolFile, PoolFileKind, PoolLease, PoolReader, SelectorV2, WireError,
    frame::PackLayout, image::{FastDataMap, FastDataReloc}, index::{self, FunctionEntry, Section}, page::BlockPack,
    record::{self, RecordKind, SELF_SYM}};
use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::atomic::AtomicUsize;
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
pub(super) struct Demand {
    boot: Arc<dyn PoolLease + Send + Sync>,
    pub(super) facts: Arc<dyn cert::FactEnv + Send + Sync>,
    cancel: Arc<AtomicBool>,
    pub(super) fast: Option<pool_link::FastPage>,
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
    background: BackgroundPrelink,
    companions: Mutex<Companions>,
    /// The link of every remaining body, while it runs beside the restore ([`end_restore_link`]).
    rest: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// The line tables of the packs last asked for, oldest first.
    lines: Mutex<Vec<(FileId16, Arc<PackLines>)>>,
    #[cfg(test)]
    hook: Mutex<Option<Arc<dyn Fn(&str) + Send + Sync>>>,
}

/// Bodies linked beside a demanded one during startup, by that one's slot. Their calls never reach
/// the linker, so nothing else records them: the startup cohort keeps each beside its caller.
type Companions = crate::fxhash::HashMap<u32, Vec<u32>>;

impl PoolLease for Demand {
    fn selector(&self) -> &SelectorV2 { self.boot.selector() }
}

// Bridge owns an erased PoolLease. This weak directory does not extend a
// Unit's lifetime. Removing the entry precedes releasing its address.
static UNITS: OnceLock<Mutex<HashMap<usize, Weak<Demand>>>> = OnceLock::new();

pub(super) fn reset_statics() {
    PRELINK_ALL.store(false, Ordering::Relaxed);
    LAUNCH_QUIET_UNTIL.store(0, Ordering::Relaxed);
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

pub(super) fn lookup(b: &Bridge) -> Option<Arc<Demand>> {
    directory().lock().unwrap_or_else(|e| e.into_inner()).get(&lease_key(b))?.upgrade()
}

/// Runs `f` while the program of `b` has no directory, as one that had its front before its first call.
#[cfg(test)]
pub(super) fn without_directory<R>(b: &Bridge, f: impl FnOnce() -> R) -> R {
    let held = directory().lock().unwrap().remove(&lease_key(b)).unwrap();
    let out = f();
    directory().lock().unwrap().insert(lease_key(b), held);
    out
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
        background: BackgroundPrelink::default(), companions: Mutex::default(), rest: Mutex::default(), lines: Mutex::default(),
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
    let descriptors: Vec<_> = descriptors.into_iter().filter(|(key, desc)| !matches!(desc, Desc::Thunk(id) if id == key)).collect();
    // An archive has no binding table for the descriptors to agree with.
    if fast.page.image().is_none_or(|image| image.archive().is_none()) {
        let count = (fast.page.count as usize).checked_sub(b.slot_count()).ok_or(bad("fast symbol count"))?;
        if descriptors.len() > count || fast.page.image().is_none() && descriptors.len() != count {
            return Err(bad("fast symbol count"));
        }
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
        background: BackgroundPrelink::default(), companions: Mutex::default(), rest: Mutex::default(), lines: Mutex::default(),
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
        Desc::TierRec { slot, field: TierField::Loop } => {
            let s = loop_counter_sym(u, b.slot(*slot)?);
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

/// A step of startup_pack, in the order it runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum StartupPhase { Scan, Stream, Locals, Map, Resident, Admit, Publish }

impl StartupPhase {
    #[cfg(test)]
    const ALL: [Self; 7] = [Self::Scan, Self::Stream, Self::Locals, Self::Map, Self::Resident, Self::Admit, Self::Publish];
    // Each step's share of a slot's work, from a 16.8k-slot device launch
    // on six workers (scan 61, stream 300, locals 91, map 90, resident 72
    // and owner 125 ms, split evenly between admission and publication).
    const SHARES: [u64; 7] = [8, 40, 12, 12, 10, 9, 9];
    /// One slot's units across the whole pack.
    const SLOT: u64 = 100;

    fn share(self) -> u64 { Self::SHARES[self as usize] }

    /// A slot's units through the end of this step.
    fn end(self) -> u64 { Self::SHARES[..=self as usize].iter().sum() }
}

const _: () = {
    let (shares, mut sum, mut i) = (StartupPhase::SHARES, 0, 0);
    while i < shares.len() { sum += shares[i]; i += 1; }
    assert!(sum == StartupPhase::SLOT);
};

/// Lock-free startup progress in weighted units. Each step advances as it
/// works, then lands on its own boundary, so a step that skips a slot never
/// leaves a gap and none ever moves the total back. A whole-pool prelink
/// adds one slot's units per cold body after the pack.
#[derive(Default)]
struct StartupMeter {
    done: AtomicU64,
    total: AtomicU64,
}

impl StartupMeter {
    fn begin(&self, total: u64) {
        self.done.store(0, Ordering::Relaxed);
        self.total.store(total, Ordering::Release);
    }

    /// `slots` more slots finished `phase`.
    fn tick(&self, phase: StartupPhase, slots: u64) { self.add(slots * phase.share()); }

    fn add(&self, units: u64) { self.done.fetch_add(units, Ordering::Relaxed); }

    /// All `slots` of the pack finished `phase`.
    fn reach(&self, phase: StartupPhase, slots: u64) { self.done.fetch_max(slots * phase.end(), Ordering::Relaxed); }

    fn finish(&self) { self.done.fetch_max(self.total.load(Ordering::Relaxed), Ordering::Relaxed); }

    /// (done, total), scaled to fit u32 for any slot count.
    fn snapshot(&self) -> Option<(u32, u32)> {
        let total = self.total.load(Ordering::Acquire);
        if total == 0 { return None; }
        let done = self.done.load(Ordering::Relaxed).min(total);
        let scale = total.div_ceil(u64::from(u32::MAX));
        Some(((done / scale) as u32, (total / scale) as u32))
    }
}

/// Batch a worker's per-slot progress into one atomic add per `EVERY` slots.
struct PhaseTicks<'a> {
    meter: &'a StartupMeter,
    phase: StartupPhase,
    pending: u64,
}

impl<'a> PhaseTicks<'a> {
    const EVERY: u64 = 256;

    fn new(meter: &'a StartupMeter, phase: StartupPhase) -> Self { Self { meter, phase, pending: 0 } }

    fn one(&mut self) {
        self.pending += 1;
        if self.pending == Self::EVERY { self.flush(); }
    }

    fn flush(&mut self) {
        if self.pending != 0 { self.meter.tick(self.phase, std::mem::take(&mut self.pending)); }
    }
}

impl Drop for PhaseTicks<'_> {
    fn drop(&mut self) { self.flush(); }
}

#[derive(Default)]
struct Counters {
    startup: StartupMeter,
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
    let open = || Body::decode(bytes, 0, item.object_id, fast.page.inputs, pool_link::ARCH, image.total_syms()).unwrap();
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
    bad.targets.push(Target::Slot(image.total_syms()));
    reject(bad, fast.page.inputs);
    let mut bad = open();
    bad.targets.push(Target::DataRo(u32::MAX));
    reject(bad, fast.page.inputs);
}

/// The tail links a whole image of bodies, few of which ever run. All they keep of their
/// index entries and certificates is a handle: what the pass decoded goes back, and an edit
/// that asks for the reads decodes the same certificate from the mapping.
#[cfg(test)]
pub(super) fn check_settled_prelink(u: &mut Unit, root: &std::path::Path) {
    let gate = u.hydrate.clone();
    let b = gate.pool_bridge().unwrap();
    let d = lookup(b).unwrap();
    let inflated = |d: &Demand| d.fast.as_ref().unwrap().page.image().unwrap().decoded_bytes();
    let tail: Vec<_> = (0..b.slot_count() as u32).filter(|&id| b.mapped_o3(id) && b.installed(id).is_none()).collect();
    assert!(tail.len() > 60);
    let peak = Arc::new(AtomicU64::new(0));
    let (seen, demand) = (peak.clone(), Arc::downgrade(&d));
    *d.hook.lock().unwrap() = Some(Arc::new(move |phase| if phase == "sync" {
        seen.fetch_max(inflated(&demand.upgrade().unwrap()) as u64, Ordering::Relaxed);
    }));
    let previous = FIRST_PRESENT.swap(true, Ordering::AcqRel);
    // SAFETY: the isolated test pins the private Unit through this synchronous run.
    unsafe { prepare_prelink_with_cohort(u, PrelinkOrder::Observed, Some(root)) }.unwrap().after_present.unwrap()();
    FIRST_PRESENT.store(previous, Ordering::Release);
    *d.hook.lock().unwrap() = None;
    assert!(peak.load(Ordering::Relaxed) > 0, "the pass reads through the inflated blocks");
    assert_eq!(inflated(&d), 0, "the pass is over");
    let linked: Vec<_> = tail.iter().map(|&id| (id, b.installed(id).expect("background O3 winner"))).collect();
    assert_eq!(linked.iter().map(|(_, hit)| hit.object.decoded_bytes()).sum::<usize>(), 0);
    let mut decoded = 0;
    for (id, hit) in linked {
        let entry = hit.object.entry().unwrap();
        let proof = &hit.object.proof;
        assert_eq!((proof.digest(), proof.summary_digest()), (entry.cert_digest, entry.dep_summary_digest));
        assert_eq!(hit.object.decoded_bytes(), 0, "naming a body's entry decodes nothing");
        let again = cert::CertRecord::open(&proof.encode(), &entry.cert_digest).unwrap();
        assert_eq!(&again, proof);
        assert!(again.proves(&entry, &b.symbol(id).unwrap(), &*d.facts));
        decoded += proof.decoded_bytes();
    }
    eprintln!("settled prelink: {} bodies, {decoded} bytes of certificates and {} of blocks went back", tail.len(), peak.load(Ordering::Relaxed));
    assert!(decoded > tail.len() * std::mem::size_of::<cert::Cert>());
}

#[cfg(test)]
pub(crate) fn check_settled_archive(u: &Unit) {
    let d = lookup(u.hydrate.pool_bridge().unwrap()).unwrap();
    d.fast.as_ref().unwrap().page.image().unwrap().archive().unwrap().check_settled();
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
    let units = n as u32 * StartupPhase::SLOT as u32;
    assert_eq!(startup_progress(&gate), Some((units, units)));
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

/// Weighted (done, total) through every step of the startup pack, and
/// through a whole-pool prelink after it (`--prelink=all`). It only moves
/// forward and reaches total as the last body publishes. A splash tick can
/// skip a contended sample.
pub fn startup_progress(gate: &HydrateGate) -> Option<(u32, u32)> {
    let key = lease_key(gate.pool_bridge()?);
    let d = directory().try_lock().ok()?.get(&key)?.upgrade()?;
    d.counts.startup.snapshot()
}

/// The line table of slot `id`'s pooled body of `len` bytes at `start`, from its pack. None for code that is no
/// pooled body, and where the pack has no readable table: positions are never needed to run.
/// It may read the pack and wait for another reader of it.
pub(crate) fn source_lines(u: &Unit, id: u32, start: u64, len: u32) -> Option<FunctionLines> {
    let b = u.hydrate.pool_bridge()?;
    if id as usize >= b.slot_count() || b.installed(id)?.code != start { return None; }
    let _kept = crate::zone_alloc::kept();
    lookup(b)?.source_lines(b, id, len)
}

/// `file:line:col` of a line table's frame, the column one-based as `Unit::pos_str` has it.
pub(crate) fn line_str(at: &LineFrame<'_>) -> String {
    format!("{}:{}:{}", at.file, at.line, at.column + 1)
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

fn can_probe() -> bool { probe_refusal().is_none() }

/// Why this thread cannot probe now: `Busy` while another thread holds the front's write lock
/// (a crate load, a reload, a unit's teardown), `Never` where the thread itself is in the way
/// (the owner, a held front read, a probe further up its stack).
fn probe_refusal() -> Option<ProbeRefusal> {
    if owner::is_owner() || front_reads_held() != 0 || PROBING.try_with(|p| p.get()).unwrap_or(true) {
        return Some(ProbeRefusal::Never);
    }
    FRONT_RW.try_read().is_err().then_some(ProbeRefusal::Busy)
}

/// Why a probe linked nothing. `Busy` passes: the process is between states a probe must not
/// link across (a front write, a patch or reload, a moving source read), or another caller's
/// flight for the slot ended without a body. `Never` stays: the slot has no body here, the link
/// failed, or the run is stopping.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ProbeRefusal { Busy, Never }

/// A patch or reload is open, or opened since `epoch`: a refused link may succeed after it.
fn patching_since(epoch: u64) -> bool {
    patch_epoch() != epoch || PATCH_OPEN.load(Ordering::Acquire) || RELOADING.load(Ordering::Acquire) != 0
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
    ui: bool,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        let background = &self.demand.background;
        if self.ui { background.ui_demand_ns.store(wall_ns().max(1), Ordering::Release); }
        let mut flights = self.demand.flights.lock().unwrap_or_else(|e| e.into_inner());
        let flight = flights.remove(&self.key).unwrap();
        if flights.is_empty() { background.demand_active.store(false, Ordering::Release); }
        drop(flights);
        if let Some(flight) = flight {
            *flight.done.lock().unwrap_or_else(|e| e.into_inner()) = true;
            flight.wake.notify_all();
        }
    }
}

enum ImageLocal {
    Tier(u32),
    /// `writable`: as [`DomainRehomer::placed`](crate::cache::pool_data::DomainRehomer) says.
    Object { at: u64, size: u64, align: u64, writable: bool, desc: Desc },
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
    /// What its installation names, read off the owner.
    names: SlotNames,
    /// It installs with its name still pending (`Naming::Later`).
    unnamed: bool,
}

/// When an archive's body gets its name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Naming {
    /// Its worker reads it, and it installs with it.
    Now,
    /// It installs without: a launch's thousands of names cost it time and nothing asks for them.
    /// A diagnostic reads one from the pinned image (`Unit::display_name`), and the background
    /// tail makes them resident for the fault handler (`name_installed`).
    Later,
}

impl Piece<'_> {
    fn code(&self) -> PoolCode<'_> {
        assert!(self.pending.is_empty(), "unplaced local");
        let twin = self.object.verdict().mode == LoweringMode::Plain;
        PoolCode { kind: PoolCodeKind::Body { id: self.id, kind: self.kind, twin }, code: &self.code,
            relocs: &self.relocs, binds: &self.binds, align: self.align, group: None }
    }

    /// Makes this the batch's item `i`: its only item binds name itself.
    fn number(&mut self, i: u32) {
        for bind in &mut self.binds {
            if let Bind::Item(n) = bind { *n = i; }
        }
    }

    fn resident(mut self, batch: &PublishedPoolBatch, i: usize) -> Linked {
        let at = batch.at[i];
        // SAFETY: link_pool_batch synchronized this complete extent in
        // the pinned Unit's window. Its code remains immutable.
        unsafe { self.object.linked_at(batch, at, self.len); }
        Linked { at, len: self.len, kind: self.kind, unwind: Some(self.unwind),
            part: self.part, object: Arc::new(self.object), name: self.name, names: self.names, unnamed: self.unnamed }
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
    names: SlotNames,
    unnamed: bool,
}

/// Runs `publish` for `slots`, which install unnamed: a publication would read each pending name
/// on the owner. They are pending again after it, installed or not.
fn publish_unnamed<R>(u: &mut Unit, b: &Bridge, slots: impl Iterator<Item = u32>, publish: impl FnOnce(&mut Unit) -> R) -> R {
    let mut pending = Vec::new();
    for id in slots {
        for &slot in std::iter::once(&id).chain(b.aliases(id)) {
            let f = &u.fns[slot as usize];
            if f.is_name_pending(Ordering::Acquire) {
                f.set_name_pending(false, Ordering::Release);
                pending.push(slot);
            }
        }
    }
    let out = publish(u);
    for slot in pending { u.fns[slot as usize].set_name_pending(true, Ordering::Release); }
    out
}

impl Linked {
    fn references(&self, refs: &mut RefList, symbols: impl Iterator<Item = code_mem::SymbolRef>) {
        refs.clear();
        refs.slots.extend_from_slice(&self.object.references);
        for &taken in &self.object.links.taken { refs.slot(taken, true); }
        for target in symbols { target.record(refs); }
    }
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

    /// Callback preparation and reload need reverse lookup by data identity.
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

    fn archive(&self) -> Option<&ArchiveApp> { self.fast.as_ref()?.page.image()?.archive() }

    fn source_lines(&self, b: &Bridge, slot: u32, len: u32) -> Option<FunctionLines> {
        if let Some(app) = self.archive() { return app.lines(slot).ok(); }
        // The canonical row: a startup pack repeats records without their tables.
        let (loc, object) = if let Some(fast) = &self.fast {
            let row = fast.page.row(slot).ok()?;
            if row.raw_len == 0 || !b.boot.bindings.matches(&fast.page, slot, &row) { return None; }
            (fast.page.locator(row.pack_idx, row.frame_id, row.raw_off, row.raw_len).ok()?, row.object_id)
        } else {
            let entry = b.installed(slot)?.object.entry()?;
            (entry.locator, entry.object_id)
        };
        let ordinal = match &self.fast {
            Some(fast) => fast.pack(&loc.pack_id).ok()?.directory.ordinal(&loc),
            None => self.packs.get(&loc.pack_id)?.directory().ordinal(&loc),
        }.ok()?;
        self.pack_lines(loc.pack_id)?.function(ordinal, &object, pool_link::ARCH, len.into()).ok()
    }

    fn pack_lines(&self, id: FileId16) -> Option<Arc<PackLines>> {
        /// A backtrace's neighbours share a few packs.
        const PACKS: usize = 4;
        let mut held = self.lines.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = held.iter().position(|(pack, _)| *pack == id) {
            let hit = held.remove(i);
            held.push(hit);
        } else {
            let lines = match &self.fast {
                Some(fast) => fast.pack(&id).ok()?.lines().ok()?,
                None => self.packs.get(&id)?.lines(&relax_pool_wire::NeverCancel).ok()?,
            };
            if held.len() == PACKS { held.remove(0); }
            held.push((id, Arc::new(lines)));
        }
        held.last().map(|(_, lines)| lines.clone())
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

    fn prepare(&self, b: &Bridge, table: &SlotTable, id: u32, sym: Id, item: u32, reads: &mut ArchiveReads) -> std::result::Result<Piece<'static>, Miss> {
        if let Some(app) = self.archive() {
            let (reader, scratch) = reads.get_or_insert_with(|| (app.reader(), StartupScratch::default()));
            let row = app.fn_row(id, reader)?;
            let piece = self.archived_piece(app, b, table, id, &row, item, Naming::Now, reader, scratch)?;
            return if piece.sym == sym { Ok(piece) } else { Err(Miss::NoCandidate) };
        }
        let entry = self.elect(b, id, sym).ok_or(Miss::NoCandidate)?;
        let bytes = self.record(entry.locator, entry.object_id, RecordKind::Fn).map_err(|e| Miss::Failed("record", e))?;
        self.prepare_record(b, table, id, sym, item, entry, &bytes)
    }

    // Workers authenticate descriptors and resolve slab addresses. Only the
    // owner can intern receiver symbols and allocate diagnostic site numbers.
    fn image_local(&self, image: &crate::cache::pool_index::MappedImage, b: &Bridge, object: &mut Object,
        key: Id, desc: Desc, placed: Option<(usize, &FastDataMap)>) -> Result<ImageLocal> {
        let images = b.boot.storage.images.as_ref();
        Ok(match desc {
            Desc::TierRec { slot, field: TierField::Loop } => {
                let id = b.slot(slot).ok_or(Error::MissingCompulsoryObject(slot))?;
                object.references.push(id);
                ImageLocal::Tier(id)
            }
            Desc::Made(id) | Desc::Data(id) | Desc::Static(id) | Desc::StaticAddr(id) | Desc::Rw(id) => {
                let (at, size, align, writable) = if let Some((index, item)) = placed {
                    if item.data_id != id { return Err(bad("image ordinal")); }
                    (object.data.bind_at(images, object.domain, index, id)?, item.size, item.align, item.slab == FastDataReloc::RW)
                } else {
                    let at = object.data.bind(images, object.domain, id)?;
                    let (writable, item) = images.and_then(|m| m.placed(object.domain, id)).ok_or(bad("image object"))?;
                    (at, item.size, item.align, writable)
                };
                if matches!(desc, Desc::Made(_)) { object.links.makes.push(at); }
                if matches!(desc, Desc::StaticAddr(_)) && !self.absolute.contains(&id) { return Err(bad("absolute static")); }
                ImageLocal::Object { at, size, align: u64::from(align), writable, desc }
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

    /// `placed`: symbols of read-only objects, by address, that the caller has just registered.
    fn place_locals<'a, 'p: 'a>(&self, u: &mut Unit, pieces: impl IntoIterator<Item = &'a mut Piece<'p>>, placed: &crate::fxhash::HashMap<u64, Sym>)
        -> std::result::Result<(), Miss> {
        let mut writable = None;
        for p in pieces {
            if p.pending.is_empty() { continue; }
            p.object.links.symbols.reserve(p.pending.len());
            for (index, pending) in p.pending.drain(..) {
                if u.syms.len() >= crate::syms::SYM_CAP { return Err(Error::RelayoutRequired.into()); }
                let (local, sym) = match pending {
                    ImageLocal::Tier(id) => {
                        let sym = loop_counter_sym(u, id);
                        (Local::Symbol(u.syms.value(sym)), sym)
                    }
                    ImageLocal::Object { at, size, align, writable: private, desc } => match desc {
                        Desc::Made(_) => {
                            let s = u.syms.data_at(at).filter(|&s| u.syms.is_vtable_sym(s)).ok_or(bad("image vtable"))?;
                            let sym = u.syms.made_sym(s);
                            (Local::Symbol(u.syms.value(sym)), sym)
                        }
                        Desc::Data(_) if !private => {
                            let s = placed.get(&at).copied().or_else(|| u.syms.data_at(at)).unwrap_or_else(||
                                u.syms.add_data(at, size, align, crate::syms::DataKind::Relocs(Vec::new()), false));
                            (Local::Symbol(at), s)
                        }
                        Desc::Static(_) | Desc::StaticAddr(_) | Desc::Rw(_) if private => {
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
            let proof = fast.page.verify(id, sym, self.facts.as_ref()).map_err(|e| Miss::Failed("certificate", e.into()))?;
            let links = links(proof.reads())?;
            (proof, links)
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
        let (name, names) = if self.fast.is_none() { (diag_name(&r), Vec::new()) } else {
            (None, b.slot_names(id, None).ok_or(Miss::Failed("name", Error::CorruptFrame))?)
        };
        Ok(Piece { pending, id, sym, kind, len: split.code_len as u32, code: Cow::Owned(code), relocs, binds, align: u64::from(r.code_align),
            unwind: split.host.unwrap(), part: split.part, object, name, names, unnamed: false })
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

    fn commit(&self, up: *mut Unit, b: &Arc<Bridge>, id: u32, sym: Id, epoch: u64, mut linked: Linked, cause: LinkCause,
        refs: &mut RefList) -> bool {
        let names = std::mem::take(&mut linked.names);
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
        let published = Bridge::publish_at(u, id, sym, slot.version, object.clone(), names, answers, cause, |u, id| {
            let _kept = crate::zone_alloc::kept();
            let stamp = Unit::first_code_timestamp();
            let ms = crate::clock::ms_since_start() as u32;
            let mut body = linked;
            let object = &body.object;
            body.references(refs, object.links.symbols.iter().filter_map(|&s| code_mem::SymbolRef::of(s, &u.syms)));
            let verdict = object.verdict();
            // The PC table and tier locks must be disjoint and both released before dispatch.
            let mut code = u.code.write().unwrap_or_else(|e| e.into_inner());
            code.install_body(body.at, body.len, id, body.unwind.take(), body.part.take(),
                body.kind, verdict.mode == LoweringMode::Plain, Some(&object.links.inlined), None, None, ms);
            code.note_pool_refs(body.at, refs);
            drop(code);
            u.code_groups.lock().unwrap_or_else(|e| e.into_inner()).pool_tiers.insert(body.at, verdict);
            let len = u64::from(body.len);
            if self.release(u, id, slot, body, cause, stamp) { SlotWord::flush_heads(&u.slots, &mut [id]); }
            u.first_code.fetch_add(len, Ordering::Relaxed);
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

    /// Turns slot `id` to its body. True: the caller owes it a [`SlotWord::flush_heads`]. It also
    /// counts the body in `first_code`.
    fn release(&self, u: &mut Unit, id: u32, slot: InitialVersion, linked: Linked, cause: LinkCause, stamp: u64) -> bool {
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
        if cause != LinkCause::Pending { pool_link::linked_tier(f, verdict.rank, u.aux); }
        u.note_first_code_at(id, stamp);
        if u.aux && cause == LinkCause::Demand {
            // A pooled child's own launch order: its startup cohort for the next launch
            // (StartupCohort::capture). The run's order and present window are the program's.
            crate::zone_alloc::kept_with(|| u.start_order.push(id));
            // Its startup is kept: what it calls from here on is interaction (`ChildSettle::save_calls`).
            if self.settled.get().is_some() {
                if let Some(session) = self.background.session.get() { session.note(id); }
            }
        } else if cause == LinkCause::Demand {
            // Snapshot before the next install so a busy UI cannot
            // turn an idle-delayed cohort save into a whole session.
            if StartupCohort::settled() {
                self.settled.get_or_init(|| u.start_order.len());
                if let Some(session) = self.background.session.get() { session.note(id); }
            }
            order_install(u, id);
            if !object.links.body_calls.is_empty() { crate::harness::reach::note(id, object.links.body_calls.iter().copied()); }
        }
        // SAFETY: link_pool_batch synchronized the entire mapping,
        // pinned above through Unit teardown. Metadata precedes dispatch.
        let turned = unsafe { SlotWord::of(&u.slots, id).commit_install_deferred_head(slot.expected, at) }
            .expect("exclusive pre-front lazy word");
        if cause == LinkCause::Demand {
            self.counts.installs.fetch_add(1, Ordering::Relaxed);
            jit_obs().inc_direct_installs(1);
            if !u.aux { jit_obs().record_decision(id, ObsDecision::Selected(SelectionReason::DemandLinked)); }
        }
        turned
    }

    /// Ends a publication of several bodies: `heads`, the slots `release` answered true for, and
    /// their code bytes.
    fn released(u: &Unit, heads: &mut [u32], bytes: u64) {
        SlotWord::flush_heads(&u.slots, heads);
        u.first_code.fetch_add(bytes, Ordering::Relaxed);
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

/// One order for a batch that installs in one publication: that goes by slot, and the code tables
/// take its bodies by address. A body names itself by its place in the batch.
fn order_by_slot(pieces: &mut [Piece]) {
    pieces.sort_unstable_by_key(|p| p.id);
    for (i, p) in pieces.iter_mut().enumerate() { p.number(i as u32); }
}

/// What links beside one demanded body, at most: its own is counted. The caller waits for the
/// whole wave, and one more miss costs an owner turn and a code sync of its own.
const COMPANION_SLOTS: usize = 6;
const COMPANION_BYTES: usize = 48 << 10;
const COMPANION_TIME: std::time::Duration = std::time::Duration::from_micros(if cfg!(test) { 1_000_000 } else { 500 });

impl Demand {
    /// The window borrows inline Unit counters. Finish mapping on the
    /// owner before the exclusive dispatch update.
    unsafe fn map_one(&self, up: *mut Unit, b: &Arc<Bridge>, epoch: u64, mut piece: Piece, cause: LinkCause)
        -> std::result::Result<bool, Miss> {
        let _kept = crate::zone_alloc::kept();
        if self.cancel.cancelled() || (*up).pool_call_stopped() || b.installed(piece.id).is_some() { return Ok(false); }
        self.place_locals(&mut *up, std::slice::from_mut(&mut piece), &Default::default())?;
        // One cold body seals only where that takes no page of its own.
        let sealed = (*up).sealed_window().filter(|_| (*up).seal_granule() == 1);
        let mapped = self.map(sealed, (*up).pool_window(), &[piece.code()], 1, &*self.cancel)?;
        Ok(self.commit(up, b, piece.id, piece.sym, epoch, piece.resident(&mapped, 0), cause, &mut RefList::default()))
    }

    /// `map_one` for a wave of pieces: one batch, sealed where the band has room, and one
    /// publication. `primary`: the body a call waits for, a demand whatever `cause` the others
    /// have. A body that another caller won, or that is refused, is left out. Whether any installed.
    unsafe fn map_wave(&self, up: *mut Unit, b: &Arc<Bridge>, epoch: u64, mut pieces: Vec<Piece>, cause: LinkCause, primary: Option<u32>)
        -> std::result::Result<bool, Miss> {
        let _kept = crate::zone_alloc::kept();
        if self.cancel.cancelled() || (*up).pool_call_stopped() || pieces.iter().all(|p| b.installed(p.id).is_some()) { return Ok(false); }
        self.place_locals(&mut *up, &mut pieces, &Default::default())?;
        order_by_slot(&mut pieces);
        let code: Vec<_> = pieces.iter().map(Piece::code).collect();
        // A demanded wave seals only where that takes no page of its own (map_one).
        let sealed = (*up).sealed_window().filter(|_| primary.is_none() || (*up).seal_granule() == 1);
        let mapped = self.map(sealed, (*up).pool_window(), &code, 1, &*self.cancel)?;
        drop(code);
        let span = (mapped.base, mapped.base + mapped.len);
        let linked = pieces.into_iter().enumerate().map(|(i, p)| (p.id, p.sym, p.resident(&mapped, i)));
        if self.fast.is_some() { return Ok(!self.commit_wave(up, b, epoch, span, linked, cause, primary).is_empty()); }
        // Without a fast page each body is elected again as it installs.
        let mut refs = RefList::default();
        let mut any = false;
        for (id, sym, body) in linked {
            if b.installed(id).is_none() { any |= self.commit(up, b, id, sym, epoch, body, cause, &mut refs); }
        }
        Ok(any)
    }

    /// Installs the bodies of one mapped batch, ascending by slot and by address, in one
    /// publication. The slots it installed, and their tiers.
    unsafe fn commit_wave(&self, up: *mut Unit, b: &Arc<Bridge>, epoch: u64, span: (u64, u64), linked: impl Iterator<Item = (u32, Id, Linked)>,
        cause: LinkCause, primary: Option<u32>) -> Vec<(u32, relax_pool_wire::TierRank)> {
        // SAFETY: the requesting call pins this Unit through the owner turn.
        let u = &mut *up;
        let (mut rows, mut bodies) = (Vec::new(), Vec::new());
        let mut refs = RefList::default();
        for (id, sym, mut body) in linked {
            if b.installed(id).is_some() { continue; }
            let Some(slot) = self.available(u, b, id, epoch, &body.object) else { continue };
            if !b.accepts_symbols(u, &body.object) { continue; }
            let Some(ticket) = b.admit(id, sym, body.object.clone(), &*self.facts) else { continue };
            body.references(&mut refs, body.object.links.symbols.iter().filter_map(|&s| code_mem::SymbolRef::of(s, &u.syms)));
            rows.push((ticket.named(std::mem::take(&mut body.names)), slot.version));
            bodies.push((slot, body, code_mem::CodeRefs::collect(&mut refs)));
        }
        if rows.is_empty() { return Vec::new(); }
        let unnamed: Vec<_> = rows.iter().zip(&bodies).filter(|(_, (_, body, _))| body.unnamed).map(|((ticket, _), _)| ticket.id()).collect();
        let bytes = bodies.iter().map(|(_, body, _)| u64::from(body.len)).sum();
        let mut heads = Vec::with_capacity(rows.len());
        let turned = &mut heads;
        let published = publish_unnamed(u, b, unnamed.into_iter(), |u| Bridge::publish_group(u, &rows, cause, &*self.cancel, |u| {
            let stamp = Unit::first_code_timestamp();
            let ms = crate::clock::ms_since_start() as u32;
            let mut entries = Vec::with_capacity(rows.len());
            for ((ticket, _), (_, body, refs)) in rows.iter().zip(&mut bodies) {
                let object = ticket.object();
                entries.push(code_mem::PoolEntry { at: body.at, len: body.len, id: ticket.id(), kind: body.kind,
                    twin: object.verdict().mode == LoweringMode::Plain, unwind: body.unwind.take()?, part: body.part.take(),
                    edges: Some((std::mem::take(refs), &object.links.inlined)) });
            }
            // Both table locks are released before the first dispatch word changes.
            let registered = u.code.write().unwrap_or_else(|e| e.into_inner()).add_pool_batch(span, entries, &[], ms);
            if let Err(why) = registered {
                eprintln!("relax pool: code table refused a wave ({why})");
                return None;
            }
            u.code_groups.lock().unwrap_or_else(|e| e.into_inner()).pool_tiers
                .extend(bodies.iter().map(|(_, body, _)| (body.at, body.object.verdict())));
            let mut bodies = bodies.into_iter();
            Some(move |u: &mut Unit, id| {
                let (slot, body, _) = bodies.next().unwrap();
                if self.release(u, id, slot, body, if primary == Some(id) { LinkCause::Demand } else { cause }, stamp) { turned.push(id); }
            })
        }));
        if !published { return Vec::new(); }
        Self::released(u, &mut heads, bytes);
        #[cfg(test)]
        self.checkpoint("publish");
        for (ticket, _) in &rows { Self::after_install(u, b, ticket.id()); }
        if primary.is_some() {
            let beside: Vec<_> = rows.iter().map(|(t, _)| t.id()).filter(|&id| primary != Some(id)).collect();
            // (startup_demand takes those of the calls in its window)
            if let Some(id) = primary.filter(|_| u.aux || !StartupCohort::settled()) {
                crate::zone_alloc::kept_with(|| self.companions.lock().unwrap_or_else(|e| e.into_inner()).entry(id).or_default().extend(&beside));
            }
            if u.aux { jit_obs().count_selections(beside.len() as u64, SelectionReason::Prelinked); }
            else { jit_obs().record_selections(beside, SelectionReason::Prelinked); }
        }
        rows.iter().map(|(ticket, _)| (ticket.id(), ticket.object().verdict().rank)).collect()
    }

    /// What the demanded body calls, breadth first through what those call: the next misses.
    /// Bounded by count, bytes and time, since the demanded call waits for it. A body that
    /// cannot link, or that another caller links now, is left to its own demand. Their names stay
    /// pending. `reads`: what read the demanded body.
    fn companions(&self, app: &ArchiveApp, b: &Bridge, table: &SlotTable, first: &Piece, reads: &mut ArchiveReads) -> Vec<Piece<'static>> {
        use relax_pool_wire::v3::{FnPlace, Tier};
        let since = std::time::Instant::now();
        let (reader, scratch) = reads.get_or_insert_with(|| (app.reader(), StartupScratch::default()));
        let mut queue: std::collections::VecDeque<u32> = first.object.references.iter().copied().collect();
        let mut seen = crate::fxhash::HashSet::default();
        seen.insert(first.id);
        let mut bytes = first.code.len();
        let mut out = Vec::new();
        while let Some(id) = queue.pop_front() {
            if out.len() + 1 >= COMPANION_SLOTS || since.elapsed() >= COMPANION_TIME || self.cancel.cancelled() { break; }
            if id as usize >= b.slot_count() { continue; }
            let id = b.physical(id);
            if !seen.insert(id) || b.installed(id).is_some() { continue; }
            // Never wait for the flights: a busy table counts as in flight.
            if !self.flights.try_lock().is_ok_and(|f| !f.keys().any(|k| k.0 == id)) { continue; }
            let Ok(row) = app.fn_row(id, reader) else { continue };
            // A body the build kept below O3 is one it found cold.
            let FnPlace::Code { verdict, code_len, .. } = row.place else { continue };
            if !matches!(verdict.tier, Tier::O3 | Tier::O3Full | Tier::O3Pgo) || bytes + code_len as usize > COMPANION_BYTES { continue; }
            let Ok(piece) = self.archived_piece(app, b, table, id, &row, 0, Naming::Later, reader, scratch) else { continue };
            bytes += piece.code.len();
            queue.extend(&piece.object.references);
            out.push(piece);
        }
        out
    }

    unsafe fn probe(&self, up: *mut Unit, b: &Arc<Bridge>, requested: u32) -> Option<u64> {
        self.try_probe(up, b, requested).ok()
    }

    /// `probe`, saying why it linked nothing.
    unsafe fn try_probe(&self, up: *mut Unit, b: &Arc<Bridge>, requested: u32) -> std::result::Result<u64, ProbeRefusal> {
        use ProbeRefusal::{Busy, Never};
        if requested as usize >= b.slot_count() { return Err(Never); }
        let id = b.physical(requested);
        let sym = b.symbol(id).ok_or(Never)?;
        let epoch = patch_epoch();
        if self.cancel.cancelled() || (*up).pool_call_stopped()
            || (&*up).hydrate.state() == HydrateState::Failed || (&*up).hydrate.is_ready() && (&*up).hydrate.runtime_missing() {
            return Err(Never);
        }
        if let Some(refusal) = probe_refusal() { return Err(refusal); }
        match b.boot.current.try_read() {
            Ok(source) if *source == b.boot.launch.source => {}
            Ok(_) => return Err(Never),
            Err(_) => return Err(Busy),
        }
        PROBING.with(|p| p.set(true));
        let _probe = Probe;
        let _kept = crate::zone_alloc::kept();
        let obs = jit_obs();
        obs.inc_direct_probes(1);
        let since = std::time::Instant::now();
        let _time = DemandTime(since);
        let ui = on_ui_thread();
        let mut flights = self.flights.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = installed(&*up, b, requested) {
            drop(flights);
            return Ok(at);
        }
        let key = (id, self.slots.get(&(*up).slots, id).ok_or(Never)?.version);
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
            return installed(&*up, b, requested).ok_or(Busy);
        }
        flights.insert(key, None);
        if flights.len() == 1 { self.background.demand_active.store(true, Ordering::Release); }
        drop(flights);
        let _claim = Claim { demand: self, key, ui };
        #[cfg(test)]
        self.checkpoint("claim");
        self.counts.links.fetch_add(1, Ordering::Relaxed);
        // Host TLS may already be gone during a program destructor. As
        // for compile_slot, do compiler work on the owner. Join flights
        // only on the caller, since their commit needs the owner too.
        let mut reads = None;
        let mut prepare = || {
            let _kept = crate::zone_alloc::kept();
            self.prepare(b, &(*up).slots, id, sym, 0, &mut reads)
        };
        let piece = if in_thread_exit() { owner::call(owner::Class::Program, prepare) } else { prepare() };
        let committed = piece.and_then(|piece| {
            if self.cancel.cancelled() || (*up).pool_call_stopped() { return Ok(false); }
            // An observed body may have won while its caller read the frame.
            if installed(&*up, b, requested).is_some() { return Ok(false); }
            let beside = match self.archive() {
                Some(app) if !in_thread_exit() => self.companions(app, b, &(*up).slots, &piece, &mut reads),
                _ => Vec::new(),
            };
            if ui { obs.inc_ui_owner_waits(1); }
            if beside.is_empty() { return owner::call(owner::Class::Program, || self.map_one(up, b, epoch, piece, LinkCause::Demand)); }
            let pieces: Vec<_> = std::iter::once(piece).chain(beside).collect();
            let wave = owner::call(owner::Class::Program, || self.map_wave(up, b, epoch, pieces, LinkCause::Predicted, Some(id)));
            if b.installed(id).is_some() { return wave; }
            // A companion can refuse the batch. The demanded body then links alone.
            let piece = self.prepare(b, &(*up).slots, id, sym, 0, &mut reads)?;
            if ui { obs.inc_ui_owner_waits(1); }
            owner::call(owner::Class::Program, || self.map_one(up, b, epoch, piece, LinkCause::Demand))
        });
        let published = match committed {
            Ok(published) => published,
            Err(miss) => {
                // A pooled child has no front to fall back to: its refusal ends its run.
                if (&*up).session.options.verbose || (*up).aux {
                    let name = b.binding(sym).map(|row| row.name.into_owned()).unwrap_or_default();
                    match &miss {
                        Miss::Failed(phase, cause) => eprintln!("relax pool: demand slot {id} {name} refused: Failed ({phase}, {cause:?})"),
                        _ => eprintln!("relax pool: demand slot {id} {name} refused: {miss:?}"),
                    }
                }
                if matches!(miss, Miss::NoCandidate | Miss::Stale) { obs.inc_genuine_misses(1); }
                let refusal = if matches!(miss, Miss::Stale) && patching_since(epoch) { Busy } else { Never };
                if !(*up).aux { obs.record_decision(id, ObsDecision::Rejected(miss.decision())); }
                return Err(refusal);
            }
        };
        if self.cancel.cancelled() || (*up).pool_call_stopped() { return Err(Never); }
        if !published && b.installed(id).is_none() && !(*up).aux {
            obs.record_decision(id, ObsDecision::Rejected(RejectionReason::CertificateStale));
        }
        // An unpublished body another caller did not install either: refused for a patch or
        // reload that passes, else for good.
        installed(&*up, b, requested).ok_or(if published || patching_since(epoch) { Busy } else { Never })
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
                    let Ok(piece) = d.prepare(b, slots, id, sym, wave.len() as u32, &mut None) else { continue };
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
                            let _ = unsafe { d.map_wave(addr as *mut Unit, b, epoch, pieces.take().unwrap(), LinkCause::Predicted, None) };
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
/// relocation, and an entry pad. The receiver's checked layout still determines actual sites.
pub(crate) fn prelink_size(row: &relax_pool_wire::fast::FastColdRow) -> u64 {
    prelink_extent(u64::from(row.code_align), u64::from(row.code_len) + u64::from(row.unwind_len), row.reloc_count)
}

fn prelink_extent(align: u64, bytes: u64, relocs: u32) -> u64 {
    use pool_layout::{ISLAND_ALIGN, ISLAND_SIZE};
    let padding = (align.max(ISLAND_ALIGN) - 1) * 2 + 2 * (ISLAND_ALIGN - 1);
    bytes + padding + u64::from(relocs) * ISLAND_SIZE
}

/// What each batch's share of a sealed window starts at: a whole page where pages seal, else what
/// an island does. The bytes that saves are the entry pad's room in `prelink_extent`.
fn share_align(u: &Unit) -> u64 { u.seal_granule().max(pool_layout::ISLAND_ALIGN) }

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
        // The sealed band first: `prelink` rounds each batch's share up to `share_align`.
        let take = |target| {
            let PoolTarget::Window { next, end, used, seal } = target else { return None };
            let base = code_mem::try_bump(next, size, share_align(u), end)?;
            used.fetch_add(size, Ordering::Relaxed);
            Some(Self { base, end: base + size, used: AtomicU64::new(0), seal })
        };
        if let Some(w) = u.sealed_window().and_then(take).or_else(|| u.upper_window(size, share_align(u)).and_then(take)) {
            return Some(w);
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
    /// Then every other pooled body, before entry (`--prelink=all`).
    whole: bool,
}

static PRELINK_ALL: AtomicBool = AtomicBool::new(false);

/// `--prelink=all` (RELAX_PRELINK_ALL=1): a desktop launch from a precompiled
/// pool links every pooled body before entry, under the startup progress, so
/// no call after the first frame links on demand. Live edits still compile.
pub fn set_prelink_all(on: bool) { PRELINK_ALL.store(on, Ordering::Relaxed); }

pub fn prelink_all() -> bool { PRELINK_ALL.load(Ordering::Relaxed) }

/// The page's startup cohort in a prelink.
enum Cohort {
    None,
    Prefix(u32),
    /// Once the prefix is installed and the first frame is visible, the
    /// remaining winners can link without becoming startup evidence. A child's
    /// tail counts its code with the other children's.
    AfterPresent(u32, std::path::PathBuf, EarlyPrelink, Option<Arc<TailCode>>),
    /// A desktop run's file, read off the launch and taken in call order beside the start order.
    File(std::path::PathBuf),
    /// A device's loaded cohort, the whole prelink: frame-sorted, so each
    /// pack frame it reads is decoded once.
    Sorted(Vec<u32>),
    /// What a running child is likely to call, the first calls first. Each run of `WAVE` slots
    /// links in storage order.
    Waves(Vec<u32>),
}

/// How many slots of a running child's cohort link in storage order at a time. A wave from an
/// archive is one publication (`Demand::archived_startup_wave`).
const WAVE: usize = 2048;

/// How many startup slots of an archive a child links before its entry on a small board, in the
/// order the build put them. The contiguous rest of the pack links beside its `main`
/// (`ChildSettle::stream`) in storage order so the archive streams sequentially without waiting
/// for scattered demand misses.
pub(crate) const CHILD_PRE_ENTRY_SLOTS: u32 = 8_192;

/// Lowers `CHILD_PRE_ENTRY_SLOTS` for a small test app, on any board.
#[cfg(test)]
pub(crate) static PRE_ENTRY: AtomicU32 = AtomicU32::new(u32::MAX);

/// How many of an archive's `startup` slots a child links before its entry here.
pub(crate) fn pre_entry_slots(startup: u32) -> u32 {
    let slots = pre_entry_on(startup, makepad_cpu_budget::cores() as usize);
    #[cfg(test)]
    let slots = slots.min(PRE_ENTRY.load(Ordering::Relaxed));
    slots
}

fn pre_entry_on(startup: u32, cores: usize) -> u32 { if cores <= 6 { startup.min(CHILD_PRE_ENTRY_SLOTS) } else { startup } }

/// How many bodies of a kept cohort one publication installs. A larger one holds the owner, which
/// the program's own calls need, for longer.
const BATCH_COHORT: usize = 32;

/// The workers beside a running child, for its tail or, `cohort`, its startup cohort, of the
/// `workers` there would be. A small board has few cores beside the ones its foreground app needs,
/// but that app waits for its cohort.
fn child_workers(workers: usize, cores: usize, cohort: bool) -> usize {
    if cores <= 6 { workers.min(if cohort { 4 } else { 2 }) } else { workers }
}

/// Orders what `ChildSettle::stream` links beside a running child: first any kept cohort slots
/// past `head` (up to one wave, deduplicated in call order), then the contiguous remaining pack
/// `head..startup` (so Pack 0 streams sequentially at full archive speed), then any late kept
/// slots.
fn stream_order(head: u32, startup: u32, mut kept: Vec<u32>, physical: impl Fn(u32) -> u32) -> Vec<u32> {
    kept.retain(|&id| physical(id) >= head);
    let pack = head..startup;
    if kept.is_empty() { return pack.collect(); }
    let mut seen = HashSet::with_capacity(kept.len());
    kept.retain(|&id| seen.insert(physical(id)));
    let late = kept.split_off(kept.len().min(WAVE));
    kept.extend(pack.filter(|id| !seen.contains(id)));
    kept.extend(late);
    kept
}

/// A frame-sorted cohort's slots, and where each one's record lies.
struct FrameSorted {
    order: Vec<u32>,
    spans: HashMap<u32, Placed>,
}

/// The record of a frame-sorted slot, and what its code takes of a window (`prelink_size`).
#[derive(Clone, Copy)]
struct Placed { pack: u32, first: u64, last: u64, size: u64 }

impl FrameSorted {
    /// The cohort's linkable slots by pack, frame and offset. The packs it
    /// reads open together first, each on its own worker.
    fn new(b: &Bridge, fast: &pool_link::FastPage, cohort: Vec<u32>, workers: usize) -> Self {
        let mut seen = HashSet::new();
        let mut found = Vec::with_capacity(cohort.len());
        for id in cohort {
            let id = b.physical(id);
            if !seen.insert(id) || b.installed(id).is_some() { continue; }
            let Some(row) = fast.page.row(id).ok().filter(|row| row.code_len != 0) else { continue };
            let Ok(f) = fast.page.function(&row) else { continue };
            found.push((id, row.pack_idx, prelink_size(&row), f));
        }
        let archived = fast.page.image().is_some_and(|image| image.archive().is_some());
        if !archived { let _ = fast.open_packs(found.iter().map(|(.., f)| f.locator.pack_id), workers, &NeverCancel); }
        let mut sorted: Vec<_> = found.into_iter().filter_map(|(id, pack, size, f)| {
            let last = if archived {
                // One stream cut in blocks: a body goes on in the next one.
                f.locator.frame_id + (f.locator.raw_offset + f.locator.raw_len).saturating_sub(1) / u64::from(relax_pool_wire::v3::BLOCK)
            } else {
                fast.last_frame(f.object_id, &f.locator, RecordKind::Fn).ok()?
            };
            Some((pack, f.locator.frame_id, f.locator.raw_offset, id, last, size))
        }).collect();
        sorted.sort_unstable();
        let order = sorted.iter().map(|&(_, _, _, id, ..)| id).collect();
        let spans = sorted.into_iter().map(|(pack, first, _, id, last, size)| (id, Placed { pack, first, last, size })).collect();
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

/// The startup cohort kept in `path`, by this build of the app or another one.
/// The file names each slot, so linking them derives no symbol.
fn kept_cohort(b: &Bridge, fast: &pool_link::FastPage, path: &std::path::Path) -> Vec<u32> {
    let image = fast.page.image();
    cohort::load_named(path, &fast.identity, b.slot_count() as u32, |id, sym| image.is_none_or(|i| i.learn(id, &sym)),
        |sym| if let Some(image) = image { image.slot_learned(&sym) } else { b.slot(sym) })
}

/// A device launch's prelink beside the page's startup cohort.
pub struct CohortPrelink<F, G> {
    /// The cohort alone when one is kept, else the launch order. None: nothing to link.
    pub task: Option<F>,
    /// Device-only speculation. Run off the owner on a background worker
    /// or drop before waiting for the prelink. Capture is independent.
    pub after_present: Option<G>,
    /// The kept cohort's slots this prelink links. 0: none kept yet.
    pub cohort: usize,
    /// Keeps this run's startup demand for the next launch: StartupCohort::record.
    pub record: Option<StartupCohort>,
}

/// An embedded host's prelink with the page's startup cohort under
/// `cohort_root` (`<root>/startup/<app>.order`). A kept cohort is the whole
/// startup task, frame-sorted on all image workers. Without one this uses
/// `prepare_prelink`'s order. A separate task can link the remaining
/// bodies after presentation without extending the Unit's start order.
///
/// SAFETY: the caller keeps the Unit pinned until all run threads exit.
pub unsafe fn prepare_prelink_with_cohort(up: *mut Unit, order: PrelinkOrder, cohort_root: Option<&std::path::Path>)
    -> Option<CohortPrelink<impl FnOnce() + Send + 'static, impl FnOnce() + Send + 'static>> {
    let u = &*up;
    // (the slabs have every body)
    if super::slab_load::runs_slabs(u) { return None; }
    let (b, d) = fast_demand(u)?;
    let fast = d.fast.as_ref()?;
    // The run's own demand installs follow the launch's order in the Unit's.
    let record = cohort_root.map(|root| StartupCohort {
        path: cohort::path(root, &b.boot.launch.seal.key), from: u.start_order.len(),
        session: d.background.session.get_or_init(|| Arc::new(InteractiveDemand::new(b.slot_count()))).clone(),
        early_ready: Arc::new(AtomicBool::new(false)) });
    let prefix = fast.page.image().and_then(|i| i.launch().ok()).map_or(0, |l| l.head.startup_slot_count);
    // A pool's repack moves the kept slots into its prefix. An archive is never rewritten:
    // its launch links them after the prefix the build chose.
    let kept = record.as_ref().filter(|_| prefix == 0 || d.archive().is_some()).map(|r| kept_cohort(&b, fast, &r.path)).unwrap_or_default();
    let cohort = prefix as usize + kept.len();
    // Capture only pinned handles here. Even the scan for eligible rows
    // must wait for presentation: it faults the cold index into memory.
    let tail = record.as_ref().map(|r| PrelinkPlan { b: b.clone(), d: d.clone(), start: Vec::new(),
        cause: LinkCause::Predicted, cohort: Cohort::AfterPresent(prefix, r.path.clone(), EarlyPrelink(r.early_ready.clone()), None), whole: false });
    let plan = if prefix != 0 {
        Some(PrelinkPlan { b: b.clone(), d: d.clone(), start: Vec::new(), cause: LinkCause::Observed, cohort: Cohort::Prefix(prefix), whole: false })
    } else if kept.is_empty() {
        launch_plan(u, b.clone(), d.clone(), order, false)
    } else { None };
    let kept = (!kept.is_empty())
        .then(|| PrelinkPlan { b, d, start: Vec::new(), cause: LinkCause::Observed, cohort: Cohort::Sorted(kept), whole: false });
    // SAFETY: both tasks are covered by the caller's launch pin.
    let prepare = |plan| unsafe { prelink(up, plan, None, &NeverCancel) };
    let (plan, kept) = (plan.and_then(prepare), kept.and_then(prepare));
    let task = (plan.is_some() || kept.is_some()).then_some(move || {
        if let Some(link) = plan { link(); }
        if let Some(link) = kept { link(); }
    });
    Some(CohortPrelink { task, after_present: tail.and_then(prepare), cohort, record })
}

/// A launch's own order: a pending domain's or the observed calls, else a
/// prediction from the static order when `order` allows one.
fn launch_plan(u: &Unit, b: Arc<Bridge>, d: Arc<Demand>, order: PrelinkOrder, pending: bool) -> Option<PrelinkPlan> {
    if let Some(n) = d.fast.as_ref()?.page.image().and_then(|i| i.launch().ok()).map(|l| l.head.startup_slot_count).filter(|n| *n != 0) {
        let n = if pending && d.archive().is_some() { pre_entry_slots(n) } else { n };
        let cause = if pending { LinkCause::Pending } else { LinkCause::Observed };
        return Some(PrelinkPlan { b, d, start: Vec::new(), cause, cohort: Cohort::Prefix(n), whole: false });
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
    Some(PrelinkPlan { b, d, start: start.to_vec(), cause, cohort: Cohort::None, whole: false })
}

/// A pending child domain's prelink before entry: its sealed startup pack (Pack 0: the
/// compulsory roots and the build's startup closure), else its observed order. On a small board
/// what an archive's pack holds past `CHILD_PRE_ENTRY_SLOTS`, and everywhere the startup
/// cohort its last launch kept, link beside its `main` (`ChildSettle::stream`), every other
/// body on the child's own demand (`child_demand`) or in its tail after its first frame.
///
/// SAFETY: the pending launch pins its private Unit through this call and owns its private
/// selection list until the host commits or rolls it back.
pub(super) unsafe fn prelink_pending_child(up: *mut Unit, pending: &mut Vec<(u32, relax_pool_wire::TierRank)>, stop: &(dyn Cancel + Sync)) {
    let u = &*up;
    let Some((b, d)) = fast_demand(u) else { return };
    let Some(plan) = launch_plan(u, b, d, PrelinkOrder::Observed, true) else { return };
    // SAFETY: as for this function.
    if let Some(task) = unsafe { prelink(up, plan, Some(pending), stop) } { task(); }
}

/// Holds every child's startup stream before its first read.
#[cfg(test)]
pub(crate) static HOLD_STREAM: AtomicBool = AtomicBool::new(false);

/// A pooled child's work beside its `main`, prepared before its entry: link the startup cohort
/// its last launch kept. After its first frame (the program's after-present tail, for a child)
/// keep the demand its startup linked as its next launch's cohort, then link the bodies it has
/// not reached on spare cores, yielding to its own calls. Where the board's memory is measured,
/// the tails of all children share its code budget.
pub(crate) struct ChildSettle {
    /// Every app's tail stays parked until this child settled (`launched`).
    pause: Option<BackgroundPrelinkPause>,
    record: Option<StartupCohort>,
    b: Arc<Bridge>,
    d: Arc<Demand>,
    /// None once it ran.
    tail: Option<PrelinkPlan>,
    code: Arc<TailCode>,
}

impl ChildSettle {
    /// Before the child's entry: its own demand from here on is its startup.
    pub(crate) fn prepare(u: &Unit, cohort_root: Option<&std::path::Path>) -> Option<Self> {
        if !u.pooled_child() { return None; }
        let (b, d) = fast_demand(u)?;
        let prefix = d.fast.as_ref()?.page.image().and_then(|i| i.launch().ok()).map_or(0, |l| l.head.startup_slot_count);
        let required = if d.archive().is_some() { pre_entry_slots(prefix) } else { prefix };
        let early = Arc::new(AtomicBool::new(false));
        let path = cohort_root.map(|root| cohort::path(root, &b.boot.launch.seal.key));
        let record = path.clone().map(|path| StartupCohort { path, from: u.start_order.len(), early_ready: early.clone(),
            session: d.background.session.get_or_init(|| Arc::new(InteractiveDemand::new(b.slot_count()))).clone() });
        let code = Arc::new(TailCode::default());
        // The slabs have every body: what is left is to give back what the launch decoded.
        if super::slab_load::runs_slabs(u) { return Some(Self { pause: Some(pause_background_prelink()), record: None, b, d, tail: None, code }); }
        let tail = PrelinkPlan { b: b.clone(), d: d.clone(), start: Vec::new(), cause: LinkCause::Predicted,
            cohort: Cohort::AfterPresent(required, path.unwrap_or_default(), EarlyPrelink(early), Some(code.clone())), whole: false };
        Some(Self { pause: Some(pause_background_prelink()), record, b, d, tail: Some(tail), code })
    }

    /// The tail's code, which counts until the child's unit goes.
    pub(crate) fn code(&self) -> Arc<TailCode> { self.code.clone() }

    /// Links what the entry left of the child's startup pack and the cohort its last launch kept,
    /// both in the order of the calls. A call that comes first links on demand and wins its slot.
    /// The pages the launch read stay for the child's own demand, which reads them again until its
    /// first frames are out (`launched`).
    ///
    /// SAFETY: the caller keeps the child's Unit pinned until this returns.
    pub(crate) unsafe fn stream(&self, up: *mut Unit, stop: &(dyn Cancel + Sync)) {
        #[cfg(test)]
        while HOLD_STREAM.load(Ordering::Acquire) && !stop.cancelled() { job_sleep(std::time::Duration::from_millis(1)); }
        let (b, d) = (&self.b, &self.d);
        if self.tail.is_none() { return; }
        let Some(fast) = d.fast.as_ref().filter(|_| !stop.cancelled()) else { return };
        let link = |slots: Vec<u32>| {
            if slots.is_empty() || stop.cancelled() { return; }
            let plan = PrelinkPlan { b: b.clone(), d: d.clone(), start: Vec::new(), cause: LinkCause::Observed,
                cohort: Cohort::Waves(slots), whole: false };
            // SAFETY: as for this function.
            if let Some(task) = unsafe { prelink(up, plan, None, stop) } { task(); }
        };
        let startup = d.archive().map_or(0, ArchiveApp::startup);
        let head = pre_entry_slots(startup);
        let kept = self.record.as_ref().map(|r| kept_cohort(b, fast, &r.path)).unwrap_or_default();
        link(stream_order(head, startup, kept, |id| b.physical(id)));
    }

    /// The other apps' tails go on: the child settled, or shows no frame to wait for.
    pub(crate) fn resume_tails(&mut self) { self.pause = None; }

    /// The child's startup is over: give back what its launch decoded, then the pages it read.
    pub(crate) fn launched(&mut self, stop: &(dyn Cancel + Sync)) {
        self.resume_tails();
        settle_image(&self.d);
        if let Some(fast) = self.d.fast.as_ref().filter(|_| !stop.cancelled()) { release_launch(fast); }
    }

    /// Keeps the startup demand of the child, `app`, for its next launch. `last`: its startup is
    /// over with this. An earlier save leaves the window open, so a child closed soon still keeps
    /// what it linked. Each adds to what the file holds.
    ///
    /// SAFETY: the caller keeps the child's Unit pinned until this returns.
    pub(crate) unsafe fn save(&self, up: *mut Unit, app: &str, last: bool, stop: &(dyn Cancel + Sync)) {
        let Some(record) = self.record.as_ref().filter(|_| !stop.cancelled()) else { return };
        let window = if last { CaptureWindow::Startup(record.from) } else { CaptureWindow::First(record.from) };
        // SAFETY: as for this function.
        match unsafe { record.capture(up, window, &[], stop, || !stop.cancelled()) } {
            Ok(Captured { added: 0, .. }) => {}
            Ok(Captured { added, kept, .. }) => eprintln!("relax pool: {app} startup cohort +{added}, {kept} kept"),
            Err(e) => eprintln!("relax pool: {app} startup cohort not kept ({e})"),
        }
    }

    /// How many calls the child linked since its startup was kept.
    pub(crate) fn calls(&self) -> usize { self.record.as_ref().map_or(0, StartupCohort::interactive_len) }

    /// Sleeps until the child linked more calls than `saved`. False: stopped, or none are counted.
    pub(crate) fn wait_for_calls(&self, saved: usize, stop: &AtomicBool) -> bool {
        self.record.as_ref().is_some_and(|record| record.wait_for_interactive(saved, || stop.load(Ordering::Acquire)))
    }

    /// Keeps what the child, `app`, called after its startup: the page or view a person opened. A
    /// later launch links it ahead behind the startup, and a build seals both (`decode_symbols`).
    ///
    /// SAFETY: the caller keeps the child's Unit pinned until this returns.
    pub(crate) unsafe fn save_calls(&self, up: *mut Unit, app: &str, stop: &(dyn Cancel + Sync)) {
        let Some(record) = self.record.as_ref().filter(|_| !stop.cancelled()) else { return };
        let calls = record.session.snapshot();
        // SAFETY: as for this function.
        match unsafe { record.capture(up, CaptureWindow::Interactive, &calls, stop, || !stop.cancelled()) } {
            Ok(Captured { added: 0, .. }) => {}
            Ok(Captured { added, .. }) => eprintln!("relax pool: {app} interactive cohort +{added}, {} since its startup", calls.len()),
            Err(e) => eprintln!("relax pool: {app} interactive cohort not kept ({e})"),
        }
    }

    /// After the child's first frame and a quiet interval (domain.rs): link the rest in the
    /// background until done or `stop`. Once.
    ///
    /// SAFETY: the caller keeps the child's Unit pinned until this returns.
    pub(crate) unsafe fn run(&mut self, up: *mut Unit, stop: &(dyn Cancel + Sync)) {
        let Some(tail) = self.tail.take().filter(|_| !stop.cancelled()) else { return };
        // SAFETY: as for this function.
        if let Some(task) = unsafe { prelink(up, tail, None, stop) } { task(); }
    }
}

/// Whether the startup window of the child behind `b` is closed: its last startup save was taken.
#[cfg(test)]
pub(crate) fn startup_closed(b: &Bridge) -> bool { lookup(b).unwrap().settled.get().is_some() }

/// How many children gave back their launch's pages.
#[cfg(test)]
pub(crate) static LAUNCH_RELEASES: AtomicUsize = AtomicUsize::new(0);

/// Drops the pages a launch's links read. Their backing stays pinned.
fn release_launch(fast: &pool_link::FastPage) {
    #[cfg(test)]
    LAUNCH_RELEASES.fetch_add(1, Ordering::Relaxed);
    if cfg!(feature = "makepados") { fast.release_frames(); }
    crate::pack::release_resident();
    crate::zone_alloc::compiler_trim();
}

/// Drops what a launch decoded of its image. Identities stay unread: a cold link hashes its own,
/// and who needs them all learns them together (`ArchiveApp::arena`, `MappedImage::settle`).
fn settle_image(d: &Demand) {
    let Some(image) = d.fast.as_ref().and_then(|f| f.page.image()).filter(|i| i.archive().is_some()) else { return };
    image.release_launch();
    if cfg!(feature = "makepados") { crate::memstat::release_unused_heap_pages(); }
}

/// Code bytes the tail of one child reserved, part of `TAIL_CODE` while the child lives.
#[derive(Default)]
pub(crate) struct TailCode(AtomicU64);

static TAIL_CODE: AtomicU64 = AtomicU64::new(0);

impl TailCode {
    /// Less than this links too few bodies to read the index for them.
    const LEAST: u64 = 256 << 10;

    /// Whether the budget `limit` for all children, and this child's half of it, have room for
    /// more of a tail. The other half stays for the apps launched after it.
    fn room(&self, limit: Option<u64>) -> bool {
        limit.is_none_or(|limit| TAIL_CODE.load(Ordering::Relaxed).saturating_add(Self::LEAST) <= limit
            && self.0.load(Ordering::Relaxed).saturating_add(Self::LEAST) <= limit / 2)
    }

    /// Whether `size` more bytes stay within `limit` for all children and half of it for this
    /// one, and then counts them. Only the child's one tail thread asks.
    fn take(&self, size: u64, limit: Option<u64>) -> bool {
        let within = |used: u64, limit: Option<u64>| used.checked_add(size).filter(|&n| limit.is_none_or(|limit| n <= limit));
        if within(self.0.load(Ordering::Relaxed), limit.map(|n| n / 2)).is_none() { return false; }
        let taken = TAIL_CODE.try_update(Ordering::Relaxed, Ordering::Relaxed, |used| within(used, limit)).is_ok();
        if taken { self.0.fetch_add(size, Ordering::Relaxed); }
        taken
    }

    /// Gives back what a reservation did not fill.
    fn refund(&self, size: u64) {
        self.0.fetch_sub(size, Ordering::Relaxed);
        TAIL_CODE.fetch_sub(size, Ordering::Relaxed);
    }
}

/// Bytes taken for code not mapped yet. A reservation allows for the worst padding and islands:
/// what the mapped code leaves of it goes back, and all of it where nothing is mapped.
struct TailShare<'a> { code: Option<&'a TailCode>, left: u64 }

impl TailShare<'_> {
    fn split(&mut self, size: u64) -> Self {
        let size = size.min(self.left);
        self.left -= size;
        Self { code: self.code, left: size }
    }

    fn keep(&mut self, mapped: u64) { self.left = self.left.saturating_sub(mapped); }
}

impl Drop for TailShare<'_> {
    fn drop(&mut self) {
        if let Some(code) = self.code { code.refund(self.left); }
    }
}

impl Drop for TailCode {
    fn drop(&mut self) { TAIL_CODE.fetch_sub(*self.0.get_mut(), Ordering::Relaxed); }
}

/// The one background tail of the process that links now. The others wait: each holds its own
/// decoded batches, and together they would take the cores the frames need.
struct TailTurn;

static TAIL_BUSY: relax_session::sync::Mutex<bool> = relax_session::sync::Mutex::new(false);
static TAIL_DONE: relax_session::sync::Condvar = relax_session::sync::Condvar::new();

impl TailTurn {
    /// None once `running` ends first.
    fn wait(running: &dyn Fn() -> bool) -> Option<Self> {
        let mut busy = TAIL_BUSY.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if !running() { return None; }
            if !*busy {
                *busy = true;
                return Some(Self);
            }
            busy = TAIL_DONE.wait_timeout(busy, std::time::Duration::from_millis(20)).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

impl Drop for TailTurn {
    fn drop(&mut self) {
        *TAIL_BUSY.lock().unwrap_or_else(|e| e.into_inner()) = false;
        TAIL_DONE.notify_one();
    }
}

/// The desktop run's prelink: the page's startup cohort beside the
/// observed calls, or a prediction from static discovery.
///
/// SAFETY: the caller still owns the private Unit and keeps it pinned until
/// all run threads exit.
pub(crate) unsafe fn prepare_startup_prelink(u: &mut Unit, callbacks: &[u32]) -> Option<impl FnOnce() + Send + 'static> {
    let (b, d) = fast_demand(u)?;
    let (demand, gate, slabs) = (d.clone(), u.hydrate.clone(), super::slab_load::runs_slabs(u));
    // The slots that no slab has a body for must all have one before an edit.
    let whole = prelink_all() || slabs;
    let cohort_file = cohort::path(&crate::dirs::relax_dir(), &b.boot.launch.seal.key);
    // Only the observed prefix belongs in the runtime history. A first
    // demand must append at its real position, not behind all static slots.
    let remaining = u.start_order.split_off(u.observed_startup_len);
    u.pool_order_len = u.start_order.len();
    if d.fast.as_ref()?.page.image().is_some_and(|i| i.launch().is_ok_and(|l| l.head.startup_slot_count != 0)) {
        let mut plan = launch_plan(u, b, d, PrelinkOrder::Observed, false)?;
        plan.whole = whole;
        // SAFETY: the desktop run pins the Unit for the worker lifetime.
        return beside_restore(demand, gate, slabs, unsafe { prelink(u, plan, None, &NeverCancel) });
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
    if start.is_empty() && !cohort_file.is_file() && !whole { return None; }
    let plan = PrelinkPlan { b, d, start, cause, cohort: Cohort::File(cohort_file), whole };
    // SAFETY: as for this function.
    beside_restore(demand, gate, slabs, unsafe { prelink(u, plan, None, &NeverCancel) })
}

/// A restore needs the slots that no slab has a body for linked where its front end attaches, not
/// where it starts: the task then only starts the link ([`end_restore_link`]).
fn beside_restore(d: Arc<Demand>, gate: Arc<HydrateGate>, slabs: bool, task: Option<impl FnOnce() + Send + 'static>)
    -> Option<impl FnOnce() + Send + 'static> {
    let task = task?;
    Some(move || {
        if !slabs || !gate.is_urgent() { return task(); }
        let mut rest = d.rest.lock().unwrap_or_else(|e| e.into_inner());
        match crate::run_threads::spawn("run-pool-link-rest", task) {
            Ok(link) => *rest = Some(link),
            Err(e) => eprintln!("relax pool: the whole-pool prelink failed ({e}); the rest links on demand"),
        }
    })
}

/// Waits for the link that runs beside a restore, before the front end attaches: once an edit moved
/// the sources, a slot still lazy has no body in the pool to bind. Not on the owner, which commits it.
pub(crate) fn end_restore_link(b: &Bridge) {
    let link = lookup(b).and_then(|d| d.rest.lock().unwrap_or_else(|e| e.into_inner()).take());
    if link.is_some_and(|link| link.join().is_err()) {
        eprintln!("relax pool: the whole-pool prelink failed; the rest links on demand");
    }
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

/// What reads the archive's bodies for one miss, made by the first of them: the demanded body and
/// its companions share the blocks and the buffers.
type ArchiveReads = Option<(Reader, StartupScratch)>;

#[derive(Default)]
struct StartupFrame {
    records: Vec<(u32, FrameLocator, Option<(Arc<SplitRecord>, usize)>)>,
}

/// Runs `turn` with the Unit to itself. A pending launch's Unit is the loader's alone until it
/// commits, so its turns run here and hold up no other program's request. For any other Unit the
/// owner runs it: a queued background request may be parked during shutdown, so withdraw it to
/// observe cancellation until the owner actually starts the turn.
fn startup_owner<T>(cause: LinkCause, cancel: &dyn Cancel, mut turn: impl FnMut() -> std::result::Result<T, Miss>)
    -> std::result::Result<T, Miss> {
    loop {
        if cancel.cancelled() { return Err(Error::Cancelled.into()); }
        if cause == LinkCause::Pending { return turn(); }
        if let Some(result) = owner::call_within(owner::Class::Background, 2, &mut turn) { return result; }
    }
}

impl Demand {
    fn sealed_piece<'a>(&self, b: &Bridge, table: &SlotTable, item: relax_pool_wire::fast::FastStartupFn,
        bytes: &'a mut [u8], symbols: &[Id], generation: u64, scratch: &mut StartupScratch) -> std::result::Result<Piece<'a>, Miss> {
        use record::startup::Body;
        let fast = self.fast.as_ref().ok_or(Miss::NoCandidate)?;
        let image = fast.page.image().ok_or(Miss::NoCandidate)?;
        let id = item.slot_id;
        let raw_len = bytes.len() as u64;
        let Body { row, name, stamp, abi, frame, part, code, targets, relocs, edges, .. } =
            Body::decode_in_place(bytes, id, item.object_id, fast.page.inputs, pool_link::ARCH, image.total_syms(),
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
        let proof = fast.page.pin_startup(id, row, name, stamp as usize, generation)?;
        let [inlined, kept, nounwind, nocapture, taken] = edges;
        let mut links = crate::cache::pool_bind::Links { taken, ..Default::default() };
        links.inlined.extend(inlined);
        links.kept.extend(kept);
        links.nounwind.extend(nounwind);
        links.nocapture.extend(nocapture);
        scratch.targets = targets;
        let external = |n: usize| symbols.get(n);
        self.operand_piece(b, table, id, id, &row, frame, part, abi, Cow::Borrowed(&*code), relocs, entry, proof, links, external, scratch)
    }

    /// One body of a release archive, wherever it is linked from.
    fn archived_piece(&self, app: &ArchiveApp, b: &Bridge, table: &SlotTable, id: u32, row: &relax_pool_wire::v3::FnRow, item: u32, naming: Naming, reader: &mut Reader, scratch: &mut StartupScratch)
        -> std::result::Result<Piece<'static>, Miss> {
        let fast = self.fast.as_ref().ok_or(Miss::NoCandidate)?;
        let image = fast.page.image().ok_or(Miss::NoCandidate)?;
        if b.physical(id) != id { return Err(Miss::NoCandidate); }
        let body = app.body_of(id, row, reader)?.ok_or(Miss::NoCandidate)?;
        if body.abi & !self.abi_flags != 0 { return Err(Miss::Stale); }
        let entry = fast.page.function(&body.row)?;
        cert::admit(b.mode(id), &entry.verdict).map_err(|_| Miss::Stale)?;
        let names = match naming {
            Naming::Now => {
                let name: Arc<str> = crate::zone_alloc::slots_with(|| app.name(&body.row, reader).map(Arc::from))?;
                b.slot_names(id, Some(name)).ok_or(Miss::Failed("name", Error::CorruptFrame))?
            }
            Naming::Later => Vec::new(),
        };
        let proof = fast.page.pin_archived(id, body.stamp)?;
        let [inlined, kept, nounwind, nocapture, taken] = body.edges;
        let mut links = crate::cache::pool_bind::Links { taken, ..Default::default() };
        links.inlined.extend(inlined);
        links.kept.extend(kept);
        links.nounwind.extend(nounwind);
        links.nocapture.extend(nocapture);
        scratch.targets = body.targets;
        // The plan lists the descriptors before the definitions.
        let external = |n: usize| image.boot.declarations.get(n).map(|d| &d.1);
        let piece = self.operand_piece(b, table, id, item, &body.row, body.frame, body.part, body.abi, Cow::Owned(body.code), body.relocs, entry, proof, links, external, scratch)?;
        Ok(Piece { names, unnamed: naming == Naming::Later, ..piece })
    }

    /// Binds a body whose operands are slots, data rows and places in the boot plan, those in
    /// `scratch`. `external` names the plan's descriptors.
    fn operand_piece<'a, 's>(&self, b: &Bridge, table: &SlotTable, id: u32, item: u32, row: &relax_pool_wire::fast::FastColdRow, frame: u32, part: u32, abi: u32,
        code: Cow<'a, [u8]>, relocs: Vec<relax_pool_wire::WireReloc>, entry: FunctionEntry, proof: cert::Cert, links: crate::cache::pool_bind::Links,
        external: impl Fn(usize) -> Option<&'s Id>, scratch: &mut StartupScratch) -> std::result::Result<Piece<'a>, Miss> {
        use record::startup::Target as Operand;
        let fast = self.fast.as_ref().ok_or(Miss::NoCandidate)?;
        let image = fast.page.image().ok_or(Miss::NoCandidate)?;
        let split = rir::split_unwind_info(&code);
        if code.len() % 4 != 0 || split.code_len != row.code_len as usize || split.host.as_ref().map(|h| h.sp_off) != Some(frame)
            || split.part.as_ref().map(|p| p.0) != (part != 0).then_some(part) {
            return Err(bad("startup unwind").into());
        }
        let kind = CodeKind::from_pool_tier(entry.verdict, origin::IMAGE).ok_or(bad("startup tier"))?;
        let mut object = Object::new(entry, proof, u64::from(abi), links)?;
        pool_link::FunctionUse::roles_into(&relocs, scratch.targets.len(), &mut scratch.uses)?;
        let mut binds = Vec::with_capacity(scratch.targets.len());
        let mut pending = Vec::new();
        for (i, target) in scratch.targets.drain(..).enumerate() {
            let local = match target {
                Operand::SelfOff => { binds.push(Bind::Item(item)); continue; }
                Operand::Slot(slot) | Operand::Callable(slot) => {
                    let callable = self.callable.get(slot as usize).copied().unwrap_or_else(|| table.thunk(slot));
                    let proven = matches!(target, Operand::Callable(_)) && object.links.taken.contains(&slot);
                    binds.push(scratch.uses[i].resolved(&mut object, slot, table, callable, proven)?);
                    continue;
                }
                Operand::TierRec(slot, field) => {
                    object.references.push(slot);
                    if field != TierField::Loop as u8 { return Err(bad("tier field").into()); }
                    ImageLocal::Tier(slot)
                }
                Operand::Import(_) | Operand::Runtime(_) | Operand::Tls(_) => {
                    let key = match target {
                        Operand::Import(n) => image.boot.imports.get(n as usize).map(|p| &p.0),
                        Operand::Runtime(n) => external(n as usize),
                        Operand::Tls(n) => external(n as usize),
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
                    let data = image.prepared_data_rows().and_then(|rows| rows.get(n as usize)).ok_or(Error::CorruptFrame)?;
                    let key = data.data_id;
                    let desc = match target {
                        Operand::DataRo(_) if data.slab == FastDataReloc::RO => Desc::Data(key),
                        Operand::Made(_) if data.slab == FastDataReloc::RO => Desc::Made(key),
                        Operand::DataRw(_) if data.slab == FastDataReloc::RW => Desc::Rw(key),
                        Operand::StaticAddr(_) if data.slab == FastDataReloc::RW => Desc::StaticAddr(key),
                        _ => return Err(bad("startup slab").into()),
                    };
                    self.image_local(image, b, &mut object, key, desc, Some((n as usize, data)))?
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
        Ok(Piece { pending, id, sym: row.sym, kind, len: row.code_len, code, relocs, binds, align: u64::from(row.code_align),
            unwind: split.host.ok_or(bad("startup frame"))?, part: split.part, object, name: None, names: Vec::new(), unnamed: false })
    }

    /// Stream one authenticated native pack. Keep final layout, branch
    /// islands, W^X and checked instruction synchronization in code_mem.
    /// `n`: the slots to link, the whole pack but for an archive (`pre_entry_slots`).
    /// `tail`: progress units the caller links after the pack.
    fn startup_pack(&self, addr: usize, b: &Arc<Bridge>, table: &SlotTable, epoch: u64, n: u32,
        workers: usize, cause: LinkCause, tail: u64, direct: Option<&DirectCalls>, cancel: &(dyn Cancel + Sync))
        -> std::result::Result<Vec<(u32, relax_pool_wire::TierRank)>, Miss> {
        let t0 = std::time::Instant::now();
        let fast = self.fast.as_ref().ok_or(Miss::NoCandidate)?;
        let image = fast.page.image().ok_or(Miss::NoCandidate)?;
        let launch = image.launch()?;
        let meter = &self.counts.startup;
        meter.begin(u64::from(n) * StartupPhase::SLOT + tail);
        let sealed = image.sealed();
        if launch.head.seal != b.boot.launch.seal || !self.facts.attests_seal(&launch.head.seal)
            || self.facts.sealed_inputs() != Some(launch.head.sealed_inputs) || launch.head.sealed_inputs != fast.page.inputs {
            return Err(Error::AppSealMismatch.into());
        }
        if let Some(app) = image.archive() {
            return self.archived_startup_wave(app, &(0..n).collect::<Vec<_>>(), addr, b, table, epoch, workers, cause, direct, cancel);
        }
        let rows = image.startup_rows(n)?;
        if !sealed { image.startup_prefix(rows)?; }
        let symbols: Vec<_> = image.boot.declarations.iter().filter(|(tag, ..)| *tag == dictionary::SYMBOL)
            .map(|(_, key, _)| *key).collect();
        let first = image.packs.first().ok_or(Error::CorruptFrame)?.entry.pack_id;
        let pack = fast.pack(&first)?;
        let tables = pack.directory.tables();
        if tables.record_count() != u64::from(n) { return Err(Error::CorruptFrame.into()); }
        // A split frame can straddle two worker ranges. Merge their
        // record lists in slot order before lending each frame to a decoder.
        let scan_rows = |range: std::ops::Range<u32>| -> std::result::Result<_, Miss> {
            let _kept = crate::zone_alloc::kept();
            let mut frames = Vec::<(u64, StartupFrame)>::new();
            let mut add = |id, span: FrameLocator, split| {
                if frames.last().is_none_or(|(index, _)| *index != span.frame_id) {
                    frames.push((span.frame_id, StartupFrame::default()));
                }
                frames.last_mut().unwrap().1.records.push((id, span, split));
            };
            let mut size = 0u64;
            let start = rows.get(range.start as usize)?.exec_off;
            let mut ticks = PhaseTicks::new(meter, StartupPhase::Scan);
            for id in range {
                if cancel.cancelled() { return Err(Error::Cancelled.into()); }
                ticks.one();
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
                    add(id, first, None);
                    continue;
                }
                let parts = spans.clone().count();
                let join = Arc::new(SplitRecord {
                    parts: (0..parts).map(|_| OnceLock::new()).collect(), left: parts.into(),
                });
                for (i, span) in spans.enumerate() { add(id, span, Some((join.clone(), i))); }
            }
            Ok((start, size, frames))
        };
        // Generic packs compute a running bound. Only sealed rows carry
        // independent absolute offsets.
        let per = if sealed { (n as usize).div_ceil(workers.max(1)) } else { n as usize };
        let mut frames: Vec<_> = (0..tables.frame_count()).map(|_| StartupFrame::default()).collect();
        let size = crate::pool::scope(|scope| -> std::result::Result<_, Miss> {
            let scan_rows = &scan_rows;
            let jobs: Vec<_> = (0..n).step_by(per).map(|first| {
                scope.spawn(move || scan_rows(first..n.min(first.saturating_add(per as u32))))
            }).collect();
            let mut end = 0;
            for job in jobs {
                let (first, last, part) = job.join().map_err(|_| Error::CorruptFrame)??;
                if first < end { return Err(bad("startup overlap").into()); }
                end = last;
                for (index, frame) in part {
                    let dest = frames.get_mut(index as usize).ok_or(Error::CorruptFrame)?;
                    if dest.records.is_empty() { *dest = frame; } else { dest.records.extend(frame.records); }
                }
            }
            Ok(if sealed { launch.head.exec_len } else { end })
        })?;
        let window = startup_window(addr, size, cause, cancel)?;
        // A frame owns its decompressed records until the checked linker
        // writes the final PCs. Only split records need separate storage.
        let mut buffers: Vec<_> = frames.iter().map(|frame| {
            let joins = frame.records.iter().filter(|(_, _, split)| split.is_some()).map(|_| Vec::new()).collect::<Vec<_>>();
            (Vec::new(), joins)
        }).collect();
        let scan = t0.elapsed();
        meter.reach(StartupPhase::Scan, n.into());
        // A split record finishes on whichever worker receives its last
        // part. Write directly to its slot instead of copying whole decoded
        // objects through a producer-side reorder buffer.
        let pieces: Vec<_> = (0..n).map(|_| OnceLock::new()).collect();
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
            meter.tick(StartupPhase::Stream, prepared);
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
                if cfg!(feature = "makepados") { MappedImage::prefault_range(bytes); }
                jobs.push(scope.spawn(move || prepare(frame, f.frame_id, bytes, buffer)));
            }
            for job in jobs { job.join().map_err(|_| Error::CorruptFrame)??; }
            Ok(())
        })?;
        let stream = t0.elapsed();
        meter.reach(StartupPhase::Stream, n.into());
        let offsets = if sealed { Some(rows.iter().map(|row| row.map(|r| r.exec_off)).collect::<std::result::Result<Vec<_>, _>>()?) } else { None };
        let times = StartupTimes { t0, scan, stream, frames: tables.frame_count() as usize };
        self.link_startup(addr, b, epoch, workers, cause, direct, cancel, pieces, offsets, size, window, times)
    }

    /// Links bodies of a release archive as one run, in one publication. They lie by slot, and
    /// their places follow from their sizes. A pending launch needs every one of `slots`. Beside a
    /// running program a call may win some first: those, and any that cannot link here, are left out.
    fn archived_startup_wave(&self, app: &ArchiveApp, slots: &[u32], addr: usize, b: &Arc<Bridge>, table: &SlotTable, epoch: u64, workers: usize, cause: LinkCause,
        direct: Option<&DirectCalls>, cancel: &(dyn Cancel + Sync)) -> std::result::Result<Vec<(u32, relax_pool_wire::TierRank)>, Miss> {
        let t0 = std::time::Instant::now();
        let live = cause != LinkCause::Pending;
        let mut ids = slots.to_vec();
        if live {
            for id in &mut ids { *id = b.physical(*id); }
            ids.retain(|&id| b.installed(id).is_none());
        }
        ids.sort_unstable();
        ids.dedup();
        let n = ids.len() as u32;
        let meter = &self.counts.startup;
        meter.reach(StartupPhase::Scan, n.into());
        let Startup { rows, order } = &app.rows_for_slots(&ids, workers)?;
        let mut pieces: Vec<_> = ids.iter().map(|_| OnceLock::new()).collect();
        // Several parts per worker even out bodies of different sizes.
        let parts = if workers > 1 { workers * 4 } else { 1 };
        let per = order.len().div_ceil(parts).max(1);
        let frames = order.len().div_ceil(per);
        crate::pool::scope(|scope| -> std::result::Result<(), Miss> {
            let (pieces, ids) = (&pieces, &ids);
            let jobs: Vec<_> = order.chunks(per).map(|part| scope.spawn(move || {
                let _kept = crate::zone_alloc::kept();
                let (mut reader, mut scratch) = (app.reader(), StartupScratch::default());
                for &i in part {
                    if cancel.cancelled() { return Err(Miss::from(Error::Cancelled)); }
                    let id = ids[i as usize];
                    if live && b.installed(id).is_some() { continue; }
                    let piece = match self.archived_piece(app, b, table, id, &rows[i as usize], i, Naming::Later, &mut reader, &mut scratch) {
                        Ok(piece) => piece,
                        // Its own call links it or says why not.
                        Err(_) if live => continue,
                        Err(e) => return Err(e),
                    };
                    pieces[i as usize].set(piece).map_err(|_| Error::CorruptFrame)?;
                }
                meter.tick(StartupPhase::Stream, part.len() as u64);
                Ok(())
            })).collect();
            for job in jobs { job.join().map_err(|_| Error::CorruptFrame)??; }
            Ok(())
        })?;
        if live {
            pieces.retain(|p| p.get().is_some());
            for (i, p) in pieces.iter_mut().filter_map(OnceLock::get_mut).enumerate() { p.number(i as u32); }
            if pieces.is_empty() { return Ok(Vec::new()); }
        }
        let mut end = 0u64;
        let mut offsets = Vec::with_capacity(pieces.len());
        for piece in pieces.iter().filter_map(OnceLock::get) {
            let pos = end.checked_next_multiple_of(piece.align).ok_or(Error::RelayoutRequired)?;
            offsets.push(pos);
            end = pos.checked_add(prelink_extent(piece.align, piece.code.len() as u64, piece.relocs.len() as u32)).ok_or(Error::RelayoutRequired)?;
        }
        let stream = t0.elapsed();
        meter.reach(StartupPhase::Stream, n.into());
        let window = startup_window(addr, end, cause, cancel)?;
        let times = StartupTimes { t0, scan: std::time::Duration::ZERO, stream, frames };
        self.link_startup(addr, b, epoch, workers, cause, direct, cancel, pieces, Some(offsets), end, window, times)
    }

    /// Links and publishes the prepared bodies, ascending by slot, as one run in `window`.
    /// `offsets`: their places in its `size` bytes, None to lay them out here.
    fn link_startup(&self, addr: usize, b: &Arc<Bridge>, epoch: u64, workers: usize, cause: LinkCause, direct: Option<&DirectCalls>, cancel: &(dyn Cancel + Sync),
        mut pieces: Vec<OnceLock<Piece<'_>>>, offsets: Option<Vec<u64>>, size: u64, window: PrelinkWindow, times: StartupTimes)
        -> std::result::Result<Vec<(u32, relax_pool_wire::TierRank)>, Miss> {
        let StartupTimes { t0, scan, stream, frames } = times;
        let live = cause != LinkCause::Pending;
        let fast = self.fast.as_ref().ok_or(Miss::NoCandidate)?;
        let image = fast.page.image().ok_or(Miss::NoCandidate)?;
        let launch = image.launch()?;
        let n = pieces.len() as u32;
        let meter = &self.counts.startup;
        let mut data = Vec::new();
        if let Some(offsets) = &offsets {
            if offsets.len() != pieces.len() { return Err(Error::CorruptFrame.into()); }
            let mut end = 0u64;
            for (cell, &pos) in pieces.iter().zip(offsets) {
                let piece = cell.get().ok_or(Error::CorruptFrame)?;
                if end.checked_next_multiple_of(piece.align) != Some(pos) { return Err(bad("startup layout").into()); }
                let extent = prelink_extent(piece.align, piece.code.len() as u64, piece.relocs.len() as u32);
                end = pos.checked_add(extent).ok_or(Error::RelayoutRequired)?;
                for (_, local) in &piece.pending {
                    if let ImageLocal::Object { at, size, align, writable, desc: Desc::Data(_) } = local {
                        if *writable { return Err(bad("image slab binding").into()); }
                        data.push((*at, *size, *align, None));
                    }
                }
            }
            if end != size { return Err(bad("startup extent").into()); }
            // Syms keeps a sorted address vector. Prepare one entry per
            // address off-owner, retaining the first binding in slot order.
            data.sort_by_key(|r| r.0);
            data.dedup_by_key(|r| r.0);
        } else if pieces.iter().any(|p| p.get().is_none()) {
            return Err(Error::CorruptFrame.into());
        }
        // A relocation can introduce an owner-local site or data symbol.
        // Register those together before the parallel linker derives PCs.
        let mut placed = crate::fxhash::HashMap::default();
        let (symbols, ends) = startup_owner(cause, cancel, || {
            if cancel.cancelled() { return Err(Miss::Stale); }
            if !self.facts.attests_seal(&launch.head.seal) || self.facts.sealed_inputs() != Some(fast.page.inputs) {
                return Err(Error::AppSealMismatch.into());
            }
            // SAFETY: only this owner turn mutates the pinned Unit.
            let u = unsafe { &mut *(addr as *mut Unit) };
            u.syms.retain_missing_data(&mut data);
            // Near the symbol limit leave the original per-binding capacity
            // checks in place, including the last usable slot.
            if !data.is_empty() && u.syms.len().saturating_add(data.len()) < crate::syms::SYM_CAP {
                let starts: Vec<_> = data.iter().map(|r| r.0).collect();
                placed = starts.into_iter().zip(u.syms.add_data_batch(std::mem::take(&mut data), |_, _| Vec::new())).collect();
            }
            let mut ticks = PhaseTicks::new(meter, StartupPhase::Locals);
            self.place_locals(u, pieces.iter_mut().filter_map(OnceLock::get_mut).inspect(|_| ticks.one()), &placed)?;
            // Snapshot only the immutable reference targets. No worker
            // borrows the Unit across a possible owner turn or hydration.
            let mut symbols = Vec::with_capacity(pieces.iter().filter_map(OnceLock::get).map(|p| p.object.links.symbols.len()).sum());
            let mut ends = Vec::with_capacity(pieces.len() + 1);
            ends.push(0);
            for p in pieces.iter().filter_map(OnceLock::get) {
                symbols.extend(p.object.links.symbols.iter().filter_map(|&id| code_mem::SymbolRef::of(id, &u.syms)));
                ends.push(symbols.len());
            }
            Ok((symbols, ends))
        })?;
        let mut code = Vec::with_capacity(pieces.len());
        code.extend(pieces.iter().filter_map(OnceLock::get).map(Piece::code));
        let next = AtomicU64::new(window.base);
        let locals = t0.elapsed();
        meter.reach(StartupPhase::Locals, n.into());
        let target = window.target(&next, window.end);
        let batch = if let Some(offsets) = &offsets {
            crate::pool::scope(|scope| -> std::result::Result<_, Miss> {
                // An archive's bodies pin no winner in the image: they are at hand here.
                let unique = scope.spawn(|| if image.archive().is_some() {
                    let mut syms: Vec<_> = pieces.iter().filter_map(OnceLock::get).map(|p| p.sym).collect();
                    syms.sort_unstable();
                    if syms.windows(2).any(|p| p[0] == p[1]) { Err(WireError::Invalid { field: "duplicate startup body" }) } else { Ok(()) }
                } else { image.check_startup() });
                let batch = PoolBatch { code: &code, target, tls_key: Some(self.tls_key), tls_slow: Some(self.tls_slow),
                    resume: Some(self.resume), separate_groups: None, strict_wx: true, workers };
                let result = code_mem::link_startup_batch(&batch, offsets, cancel);
                unique.join().map_err(|_| Error::CorruptFrame)??;
                let batch = result?;
                #[cfg(test)]
                self.checkpoint("sync");
                Ok(batch)
            })?
        } else {
            self.map(None, target, &code, workers, cancel)?
        };
        let mapped = t0.elapsed();
        meter.reach(StartupPhase::Map, n.into());
        if let Some(direct) = direct { direct.note_calls(&code, &batch); }
        drop(code);
        // Admission and the five sorted reference sets depend only on
        // pinned image data and the symbol targets copied above.
        let mut linked = Vec::new();
        crate::pool::scope(|scope| -> std::result::Result<(), Miss> {
            let chunks = if workers > 1 { frames.max(workers) } else { 1 };
            let per = pieces.len().div_ceil(chunks);
            let (batch, symbols, ends) = (&batch, &symbols, &ends);
            let mut jobs = Vec::new();
            for (part, first) in pieces.chunks_mut(per).zip((0..).step_by(per)) {
                jobs.push(scope.spawn(move || -> std::result::Result<_, Miss> {
                    let _kept = crate::zone_alloc::kept();
                    let mut out = Vec::with_capacity(part.len());
                    let mut refs = RefList::default();
                    for (slot, i) in part.iter_mut().zip(first..) {
                        if cancel.cancelled() { return Err(Error::Cancelled.into()); }
                        let p = slot.take().ok_or(Error::CorruptFrame)?;
                        let (id, sym) = (p.id, p.sym);
                        let mut body = p.resident(batch, i);
                        let Some(ticket) = b.admit(id, sym, body.object.clone(), &*self.facts) else {
                            if live { continue; }
                            return Err(Miss::Stale);
                        };
                        let ticket = ticket.named(std::mem::take(&mut body.names));
                        body.references(&mut refs, symbols[ends[i]..ends[i + 1]].iter().copied());
                        out.push((ticket, body, code_mem::CodeRefs::collect(&mut refs)));
                    }
                    meter.tick(StartupPhase::Resident, out.len() as u64);
                    Ok(out)
                }));
            }
            for job in jobs { linked.push(job.join().map_err(|_| Error::CorruptFrame)??); }
            Ok(())
        })?;
        drop(pieces);
        let resident = t0.elapsed();
        meter.reach(StartupPhase::Resident, n.into());
        let mut heads = Vec::with_capacity(n as usize);
        let result = startup_owner(cause, cancel, || {
            let _kept = crate::zone_alloc::kept();
            // SAFETY: the owner has exclusive access through this turn.
            let u = unsafe { &mut *(addr as *mut Unit) };
            let mut rows = Vec::with_capacity(n as usize);
            let mut bodies = Vec::with_capacity(n as usize);
            let mut admitted = PhaseTicks::new(meter, StartupPhase::Admit);
            for (ticket, body, refs) in linked.drain(..).flatten() {
                admitted.one();
                let id = ticket.id();
                if b.installed(id).is_some() { continue; }
                let slot = match self.available(u, b, id, epoch, &body.object) {
                    Some(slot) if !live || b.accepts_symbols(u, &body.object) => slot,
                    _ if live => continue,
                    _ => return Err(Miss::Stale),
                };
                rows.push((ticket, slot.version));
                bodies.push((slot, body, refs));
            }
            drop(admitted);
            meter.reach(StartupPhase::Admit, n.into());
            if cancel.cancelled() { return Err(Error::Cancelled.into()); }
            // Recheck authority once at the publication boundary.
            if !self.facts.attests_seal(&b.boot.launch.seal) || self.facts.sealed_inputs() != Some(fast.page.inputs) {
                return Err(Error::AppSealMismatch.into());
            }
            // Calls won them all.
            if rows.is_empty() { return Ok(Vec::new()); }
            let unnamed: Vec<_> = rows.iter().zip(&bodies).filter(|(_, (_, body, _))| body.unnamed).map(|((ticket, _), _)| ticket.id()).collect();
            let bytes = bodies.iter().map(|(_, body, _)| u64::from(body.len)).sum();
            let turned = &mut heads;
            if !publish_unnamed(u, b, unnamed.into_iter(), |u| Bridge::publish_group(u, &rows, cause, cancel, |u| {
                let stamp = Unit::first_code_timestamp();
                let ms = crate::clock::ms_since_start() as u32;
                // The checked window is disjoint and already in PC order.
                // Register one contiguous run, then release both table locks
                // before changing the first dispatch word.
                let mut entries = Vec::with_capacity(rows.len());
                for ((ticket, _), (_, body, refs)) in rows.iter().zip(&mut bodies) {
                    let object = ticket.object();
                    entries.push(code_mem::PoolEntry {
                        at: body.at, len: body.len, id: ticket.id(), kind: body.kind,
                        twin: object.verdict().mode == LoweringMode::Plain,
                        unwind: body.unwind.take()?, part: body.part.take(),
                        edges: Some((std::mem::take(refs), &object.links.inlined)),
                    });
                }
                let span = (batch.base, batch.base + batch.len);
                let registered = u.code.write().unwrap_or_else(|e| e.into_inner()).add_pool_batch(span, entries, &[], ms);
                if let Err(why) = registered {
                    eprintln!("relax pool: startup code table refused the batch ({why})");
                    return None;
                }
                let mut groups = u.code_groups.lock().unwrap_or_else(|e| e.into_inner());
                groups.pool_tiers.reserve(bodies.len());
                groups.pool_tiers.extend(bodies.iter().map(|(_, body, _)| (body.at, body.object.verdict())));
                drop(groups);
                let mut bodies = bodies.into_iter();
                let mut published = PhaseTicks::new(meter, StartupPhase::Publish);
                Some(move |u: &mut Unit, id| {
                    let (slot, body, _) = bodies.next().unwrap();
                    if self.release(u, id, slot, body, cause, stamp) { turned.push(id); }
                    published.one();
                })
            })) { return Err(Miss::Stale); }
            Self::released(u, &mut heads, bytes);
            #[cfg(test)]
            self.checkpoint("publish");
            Ok(rows.into_iter().map(|(ticket, _)| {
                let id = ticket.id();
                if let Some(direct) = direct { direct.note_body(id, u.fns[id as usize].code); }
                Self::after_install(u, b, id);
                (id, ticket.object().verdict().rank)
            }).collect())
        });
        if result.is_ok() { meter.reach(StartupPhase::Publish, n.into()); }
        if cfg!(feature = "makepados") || cfg!(test) || crate::preload::trace() {
            let total = t0.elapsed();
            eprintln!("[boot-prof] startup_pack-us: slots={n} frames={frames} workers={workers} scan={} stream={} locals={} map={} resident={} owner={} total={}",
                scan.as_micros(), (stream - scan).as_micros(), (locals - stream).as_micros(),
                (mapped - locals).as_micros(), (resident - mapped).as_micros(), (total - resident).as_micros(), total.as_micros());
        }
        result
    }
}

/// The start of a startup run, what its bodies took until they were decoded, and in how many parts.
struct StartupTimes { t0: std::time::Instant, scan: std::time::Duration, stream: std::time::Duration, frames: usize }

fn startup_window(addr: usize, size: u64, cause: LinkCause, cancel: &(dyn Cancel + Sync)) -> std::result::Result<PrelinkWindow, Miss> {
    startup_owner(cause, cancel, || {
        // SAFETY: this is the Unit's owner turn, and the task pins the Unit.
        let u = unsafe { &*(addr as *const Unit) };
        if cancel.cancelled() { return Err(Miss::Stale); }
        let size = size.checked_next_multiple_of(u.seal_granule()).ok_or(Error::RelayoutRequired)?;
        PrelinkWindow::reserve(u, size).ok_or_else(|| Error::RelayoutRequired.into())
    })
}

fn foreground_waiting() -> bool { owner::main_waiting() || owner::program_waiting() }

// Leave two cores to foreground work. The pool inherits the host's
// background class, including for the workers doing the actual reads.
fn background_workers(grant: usize) -> usize { grant.saturating_sub(2).clamp(1, 3) }

const BATCH_BG: usize = 128;

/// What a tail's waves take beside their code: the recent decoded blocks and the batches in flight.
const TAIL_SCRATCH: u64 = 48 << 20;

/// Start the clock on the owner. Check before taking each piece so the
/// next turn resumes the same decoded batch, including when a waiter wins.
fn prelink_slice<'a, T: 'a>(pending: &'a mut impl Iterator<Item = T>, background: Option<&'a BackgroundPrelink>,
    now: impl Fn() -> u64 + 'a) -> impl Iterator<Item = T> + 'a {
    let slice_deadline = background.map(|bg| (bg, now().saturating_add(800_000)));
    std::iter::from_fn(move || {
        if slice_deadline.is_some_and(|(bg, end)| { let now = now(); bg.should_yield(now) || now >= end }) { return None; }
        pending.next()
    })
}

/// Release idle work even if launch drops the task or a scan is cancelled.
struct EarlyPrelink(Arc<AtomicBool>);

impl Drop for EarlyPrelink {
    fn drop(&mut self) { self.0.store(true, Ordering::Release); }
}

#[derive(Default)]
struct BackgroundPrelink {
    // Demand faults and decodes a record before it queues an owner request.
    // Only real callers claim flights. Mirror nonempty under the flights lock
    // so speculative workers can yield without ever taking that lock.
    demand_active: AtomicBool,
    /// When the UI thread's last demand ended (0: never). Its misses come in bursts (a view's
    /// first calls, frame after frame): between two of them a worker's batch would take the
    /// store again, and the next miss's read queues behind it on the UI thread.
    ui_demand_ns: AtomicU64,
    /// The run was replaced: speculation for it ends (`stop_background_prelink`).
    stopped: AtomicBool,
    pending: relax_session::sync::Mutex<usize>,
    finished: relax_session::sync::Condvar,
    session: OnceLock<Arc<InteractiveDemand>>,
}

/// The pooled children linking now. Every app's background prelink stays parked meanwhile: its
/// reads would take the storage and the cores from the launch a person waits for.
static BACKGROUND_PAUSED: AtomicUsize = AtomicUsize::new(0);

/// Parks background prelink until dropped. Holds nest.
#[must_use]
pub(crate) struct BackgroundPrelinkPause(());

pub(crate) fn pause_background_prelink() -> BackgroundPrelinkPause {
    BACKGROUND_PAUSED.fetch_add(1, Ordering::AcqRel);
    BackgroundPrelinkPause(())
}

impl Drop for BackgroundPrelinkPause {
    fn drop(&mut self) { BACKGROUND_PAUSED.fetch_sub(1, Ordering::Release); }
}

pub(crate) fn background_prelink_paused() -> bool { BACKGROUND_PAUSED.load(Ordering::Acquire) != 0 }

/// Until when (`wall_ns`) background prelink stays parked after a pooled child's launch.
static LAUNCH_QUIET_UNTIL: AtomicU64 = AtomicU64::new(0);

/// How long a launch keeps the storage and the cores from every app's background prelink: its
/// first pages and views still link.
pub(crate) const LAUNCH_QUIET: std::time::Duration = std::time::Duration::from_millis(if cfg!(test) { 200 } else { 15_000 });

/// A pooled child launches now.
pub(crate) fn quiet_after_launch() {
    LAUNCH_QUIET_UNTIL.fetch_max(wall_ns().saturating_add(LAUNCH_QUIET.as_nanos() as u64), Ordering::AcqRel);
}

/// Background prelink stays parked this long after the UI thread's last demand.
const UI_DEMAND_HOLD_NS: u64 = 250_000_000;

impl BackgroundPrelink {
    fn should_yield(&self, now: u64) -> bool {
        let ui_demand = self.ui_demand_ns.load(Ordering::Acquire);
        background_prelink_paused() || now < LAUNCH_QUIET_UNTIL.load(Ordering::Acquire) || self.demand_active.load(Ordering::Acquire) || foreground_waiting()
            || ui_demand != 0 && now.saturating_sub(ui_demand) < UI_DEMAND_HOLD_NS
    }

    fn wait(&self) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        while *pending != 0 {
            // A refused worker can return its task to this thread.
            pending = crate::pool::wait(&self.finished, &self.pending, pending).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Register before handing the task to the host. Dropping an unstarted
/// task (e.g. failed worker spawn) releases the same wait as normal exit.
struct PendingPrelink(Arc<Demand>);

impl Drop for PendingPrelink {
    fn drop(&mut self) {
        let bg = &self.0.background;
        let mut pending = bg.pending.lock().unwrap_or_else(|e| e.into_inner());
        *pending -= 1;
        if *pending == 0 { bg.finished.notify_all(); }
    }
}

/// Call the returned wait on the boot worker before other storage I/O.
/// A busy display alone no longer delays preparation.
pub fn background_prelink_wait(gate: &HydrateGate, _ui_busy: fn() -> bool) -> Option<impl FnOnce() + Send + 'static> {
    let d = lookup(gate.pool_bridge()?)?;
    Some(move || d.background.wait())
}

/// Ends the speculative links of a run that another one replaced. Its real calls still link.
pub fn stop_background_prelink(gate: &HydrateGate) {
    if let Some(d) = gate.pool_bridge().and_then(|b| lookup(b)) { d.background.stopped.store(true, Ordering::Release); }
}

/// A cancelled scan must return the same resident pages as a complete one,
/// and what it decoded: few of the image's cold rows are read again.
struct BackgroundReads<'a>(&'a HydrateGate);

impl Drop for BackgroundReads<'_> {
    fn drop(&mut self) {
        if let Some(d) = self.0.pool_bridge().and_then(|b| lookup(b)) {
            if let Some(image) = d.fast.as_ref().and_then(|f| f.page.image()) { image.release_decoded(); }
        }
        release_resident(self.0);
    }
}

/// Makes the names resident that an archive's launch left pending (`Naming::Later`): the fault
/// handler names a frame from memory alone. Reads off the owner, a slice at a time while `idle`.
fn name_installed(up: usize, b: &Bridge, d: &Demand, idle: &dyn Fn() -> bool) {
    let Some(app) = d.archive() else { return };
    let mut reader = app.reader();
    let mut next = 0;
    while (next as usize) < b.slot_count() {
        let mut names = SlotNames::new();
        while (next as usize) < b.slot_count() && names.len() < BATCH_BG {
            if !idle() { return; }
            let id = next;
            next += 1;
            if b.installed(b.physical(id)).is_none() { continue; }
            let name = app.fn_row(id, &mut reader).and_then(|row|
                app.name(&relax_pool_wire::fast::FastColdRow { name_off: row.name.into(), ..Default::default() }, &mut reader));
            // (one that does not read stays pending, as it was)
            let Ok(name) = name else { continue };
            names.push((id, (!name.is_empty()).then(|| crate::zone_alloc::slots_with(|| Arc::from(name)))));
        }
        while !names.is_empty() {
            if !idle() { return; }
            let _ = owner::call_within(owner::Class::Background, 1, || {
                // SAFETY: the owner has exclusive access to the Unit, which the caller's task pins.
                let u = unsafe { &mut *(up as *mut Unit) };
                for (id, name) in names.drain(..) {
                    let f = &mut u.fns[id as usize];
                    if !f.is_name_pending(Ordering::Acquire) { continue; }
                    f.name = name;
                    f.set_name_pending(false, Ordering::Release);
                }
            });
        }
    }
}

/// Runs with the same lifetime as the frontend worker. Only compulsory
/// roots hold up entry. A real call never waits for a speculation: it may
/// win the slot and the speculation then discards its private metadata.
///
/// SAFETY: the caller keeps the Unit pinned until the task returns.
unsafe fn prelink<'a>(up: *mut Unit, plan: PrelinkPlan,
    mut pending: Option<&'a mut Vec<(u32, relax_pool_wire::TierRank)>>, stop: &'a (dyn Cancel + Sync))
    -> Option<impl FnOnce() + Send + 'a> {
    let PrelinkPlan { b, d, start, cause, cohort, whole } = plan;
    let u = &*up;
    let gate = u.hydrate.clone();
    // A pooled child's slot numbers are its own: count its selections, never record per slot.
    let aux = u.aux;
    let selected = move |done: Vec<(u32, relax_pool_wire::TierRank)>| if aux {
        jit_obs().count_selections(done.len() as u64, SelectionReason::Prelinked);
    } else {
        jit_obs().record_selections(done.into_iter().map(|(id, _)| id), SelectionReason::Prelinked);
    };
    let after_present = matches!(cohort, Cohort::AfterPresent(..));
    let whole = whole && !after_present;
    let scheduled = after_present.then(|| {
        *d.background.pending.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        PendingPrelink(d.clone())
    });
    // A whole-pool pass is no bet on what the first frame calls: it goes on past the present.
    let predict = !after_present && !whole && cause == LinkCause::Predicted;
    // After presentation the owner is still appending to the startup order.
    let mut cursor = if predict { u.start_order.len() } else { 0 };
    let verbose = u.session.options.verbose;
    let addr = up as usize;
    // The slot table is a stable separate allocation. Workers never
    // borrow a Unit or its inline code reservation cursors.
    let table = &*u.slots as *const SlotTable as usize;
    let ended = u.code_ended.clone();
    let grant = crate::cache::image_workers();
    // Beside a running `main`, which keeps a core for itself.
    let beside = matches!(cohort, Cohort::Waves(_));
    // A kept cohort alone: each of its batches is one publication.
    let grouped = matches!(cohort, Cohort::Waves(_) | Cohort::Sorted(_));
    let mut workers = if after_present { background_workers(grant) } else { grant.saturating_sub(beside.into()).max(1) };
    if beside || aux && after_present { workers = child_workers(workers, makepad_cpu_budget::cores() as usize, beside); }
    let epoch = patch_epoch();
    let granule = share_align(u);
    let round = move |n: u64| n.checked_next_multiple_of(granule).unwrap_or(u64::MAX);
    Some(move || {
        let _scheduled = scheduled;
        let _kept = crate::zone_alloc::kept();
        let since = std::time::Instant::now();
        let up = addr as *mut Unit;
        let fast = d.fast.as_ref().unwrap();
        // (slot numbers from another page mean other slots: load answers none)
        let prefix = if let Cohort::Prefix(n) = cohort { n } else { 0 };
        let mut early = None;
        // The child whose tail this is: it shares the board's code budget with the others.
        let mut budget = None;
        // What a running child's cohort links after this wave.
        let mut later = Vec::new().into_iter();
        let (cohort, mut sorted) = match cohort {
            Cohort::AfterPresent(n, path, guard, code) => {
                early = Some((n, path, guard));
                budget = code;
                (Vec::new(), None)
            }
            Cohort::Prefix(_) | Cohort::None => (Vec::new(), None),
            Cohort::File(f) => (cohort::load(&f, &fast.identity, b.slot_count() as u32), None),
            Cohort::Sorted(slots) => {
                let FrameSorted { order, spans } = FrameSorted::new(&b, fast, slots, workers);
                (order, Some(spans))
            }
            Cohort::Waves(slots) => {
                later = slots.into_iter();
                (Vec::new(), None)
            }
        };
        let from_cohort = (cohort.len() + later.len()).max(prefix as usize);
        let mut order = StartupOrder { cohort, start, taken: (0, 0) };
        // A cohort is the last run's evidence up to its image: it goes on past the present.
        let until_present = predict && from_cohort == 0;
        // A miss can start a private front restore before we reach the rest of the
        // observed calls. Bridge::close includes installs made during staging.
        let running = || (!until_present || !FIRST_PRESENT.load(Ordering::Acquire))
            && match gate.state() {
                HydrateState::Deferred => true,
                HydrateState::Hydrating => after_present || whole || cause == LinkCause::Observed,
                HydrateState::Ready => after_present && !gate.runtime_missing(),
                HydrateState::Failed => false,
            }
            && !d.cancel.cancelled() && !stop.cancelled() && !(after_present && d.background.stopped.load(Ordering::Acquire))
            && epoch == patch_epoch() && !ended.load(Ordering::Acquire) && !QUIT_SEEN.load(Ordering::Acquire)
            && !owner::exit_active() && !crate::run_threads::run_ending() && !crate::run_threads::ending();
        struct Stop<F>(F);
        impl<F: Fn() -> bool> Cancel for Stop<F> {
            fn cancelled(&self) -> bool { !(self.0)() }
        }
        let background = after_present.then_some(&d.background);
        // Off-owner only. Return the worker budget while a higher priority
        // request waits. Never enqueue a probe or hold a lock while parked.
        let idle = || {
            while background.is_some_and(|bg| bg.should_yield(wall_ns())) {
                if !running() { return false; }
                #[cfg(test)]
                d.checkpoint("yield");
                job_sleep(std::time::Duration::from_millis(1));
            }
            running()
        };
        // A clear of the cache and each step that links exclude each other. Held for the step only,
        // so a tail parked between its batches holds up no clear, and taken off the owner, which a
        // clear needs to end.
        let cache = || crate::cache::clear_gate().work(|| !running());
        // Asked before each scan: a full budget leaves nothing for one to find.
        let full = |budget: &Option<Arc<TailCode>>| {
            let full = budget.as_ref().is_some_and(|code| !code.room(aot_opt::tail_code_limit()));
            if full { eprintln!("relax pool: child code budget reached, keeping remaining slots on demand"); }
            full
        };
        let headroom = |needed| !after_present || available_ram().is_some_and(|free| free >= needed);
        // Slots below `pack` are the startup pack's, linked as one batch.
        let scan = |priority: Option<Vec<u32>>, pack: u32| {
            // Read the cold metadata sequentially. Resolve proofs and pack
            // directories only as their batch comes up, off the owner.
            let slots = priority.as_ref().map_or_else(|| b.slot_count(), Vec::len);
            if slots == 0 { return Some((Vec::new(), 0)); }
            #[cfg(test)]
            d.checkpoint("scan");
            type Candidate = (bool, u32, u32, u32, u32);
            let scan = slots.saturating_mul(relax_pool_wire::fast::FastColdRow::LEN + std::mem::size_of::<Candidate>());
            let mut rows = Vec::<Candidate>::new();
            if !idle() || !headroom(scan as u64) || rows.try_reserve_exact(slots).is_err() {
                eprintln!("relax pool: skipping background prelink scan, keeping cold slots on demand");
                return None;
            }
            for i in 0..slots {
                if !idle() { return None; }
                let id = priority.as_ref().map_or(i as u32, |ids| b.physical(ids[i]));
                if id < pack || b.installed(id).is_some() { continue; }
                let Ok(row) = fast.page.row(id) else { continue };
                if row.code_len == 0 || row.alias_target != u32::MAX { continue; }
                let Ok(verdict) = row.verdict() else { continue };
                // One metadata scan, then two storage-ordered passes. O3
                // (baseline and PGO) links first, followed by every fallback.
                let fallback = verdict.rank < relax_pool_wire::TierRank::O3Baseline;
                rows.push((fallback, row.pack_idx, row.frame_id, row.raw_off, id));
            }
            if !idle() { return None; }
            rows.sort_unstable();
            let fallback = rows.partition_point(|row| !row.0);
            Some((rows.into_iter().map(|(.., id)| id).collect::<Vec<_>>(), fallback))
        };
        // Held until this tail gave back what it read.
        let _turn;
        let mut reads = None;
        if let Some((required, path, _)) = &early {
            // (a pooled child's tail starts after its own first frame: ChildSettle)
            if !(aux || FIRST_PRESENT.load(Ordering::Acquire)) || !(0..*required).all(|id| idle() && b.installed(id).is_some()) { return; }
            settle_image(&d);
            let Some(turn) = TailTurn::wait(&running) else { return };
            _turn = turn;
            // The wait for the turn may have ended inside a child's launch.
            if !idle() { return; }
            reads = Some(BackgroundReads(&gate));
            name_installed(addr, &b, &d, &idle);
            if !idle() || full(&budget) { return; }
            // Sort just the predicted calls by storage location. No symbol
            // names or unrelated cold rows are needed to open the idle gate.
            let slots = cohort::load_early(path, &fast.identity, b.slot_count() as u32, |sym| b.slot(sym));
            let Some((priority, _)) = scan(Some(slots), 0) else { return };
            order.start = priority;
        }
        // Every pooled body the pack and the order leave, counted up front so
        // the progress total never grows. Linked last, in storage order.
        let mut tail = if whole { scan(None, prefix) } else { None };
        let pooled = prefix as usize + tail.as_ref().map_or(0, |(ids, _)| ids.len());
        let tail_units = tail.as_ref().map_or(0, |(ids, _)| ids.len() as u64 * StartupPhase::SLOT);
        if whole && prefix == 0 { d.counts.startup.begin(tail_units); }
        let mut fallback_at = None;
        let mut candidates = order.start.len();
        let (mut installed, mut code_bytes, mut reserved) = (0, 0u64, 0u64);
        // Per physical slot: taken once; and whether the cohort named it.
        const SEEN: u8 = 1;
        const OBSERVED: u8 = 2;
        let mut marks = if prefix == 0 || tail.is_some() { vec![0u8; b.slot_count()] } else { Vec::new() };
        let trace = crate::preload::trace();
        let (mut owner_time, mut joined) = (std::time::Duration::ZERO, std::time::Duration::ZERO);
        let worker_ns = [const { AtomicU64::new(0) }; 4];
        // Prepare consecutive calls together so each pack frame is decoded
        // once per batch. A worker can start the next batch while the owner
        // commits this one. Release stays in recipe order, in short turns.
        // A frame-sorted cohort's batch ends only where no frame goes on into
        // the next one, so each frame it reads is decoded once.
        let batch_size = if after_present { BATCH_BG } else if grouped { BATCH_COHORT } else { 64 };
        // What the launch waits for, or runs beside, links unnamed.
        let naming = if after_present { Naming::Now } else { Naming::Later };
        let cancel = Stop(&running);
        // SAFETY: the run keeps the immutable table pinned for this scope.
        let table = &*(table as *const SlotTable);
        // A launch that links every body before entry then links their calls to each other.
        let direct = whole.then(DirectCalls::default);
        let prepare = |ids: &[u32], target: PoolTarget<'_>, mut share: TailShare<'_>| -> Result<((u64, u64), Vec<(u32, Id, Linked)>)> {
            let _kept = crate::zone_alloc::kept();
            if !idle() { return Err(Error::Cancelled); }
            let Some(_cache) = cache() else { return Err(Error::Cancelled) };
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
                // An archive's body checks its own row (archived_piece).
                if d.archive().is_some() { return Some((id, None)); }
                let (sym, entry) = d.elect_slot(&b, id)?;
                // Publication requires fault-handler names. Fault and
                // authenticate the name blocks here, before the owner turn.
                if (after_present || beside) && std::iter::once(id).chain(b.aliases(id).iter().copied())
                    .any(|slot| b.slot_name(slot).is_none()) { return None; }
                Some((id, Some((sym, entry))))
            }).collect();
            if todo.is_empty() { return Ok(Default::default()); }
            let mut pieces = Vec::with_capacity(todo.len());
            if let Some(app) = d.archive() {
                let (mut reader, mut scratch) = (app.reader(), StartupScratch::default());
                for (id, _) in todo {
                    if !idle() { return Err(Error::Cancelled); }
                    let Ok(row) = app.fn_row(id, &mut reader) else { continue };
                    if let Ok(piece) = d.archived_piece(app, &b, table, id, &row, pieces.len() as u32, naming, &mut reader, &mut scratch) { pieces.push(piece); }
                }
                mark(0);
            } else {
            let todo: Vec<_> = todo.into_iter().filter_map(|(id, elected)| elected.map(|(sym, f)| (id, sym, f))).collect();
            let reads: Vec<_> = todo.iter().map(|(_, _, f)| (f.object_id, f.locator, RecordKind::Fn)).collect();
            if !idle() { return Err(Error::Cancelled); }
            let Ok(frames) = fast.fetch(&reads, 1, &Stop(&idle)) else { return Ok(Default::default()) };
            mark(0);
            for (id, sym, f) in todo {
                if !idle() { return Err(Error::Cancelled); }
                let Ok(bytes) = frames.bytes(f.object_id, f.locator) else { continue };
                if let Ok(piece) = d.prepare_record(&b, table, id, sym, pieces.len() as u32, f, bytes) {
                    pieces.push(piece);
                }
            }
            drop(frames);
            }
            if pieces.is_empty() || pieces.iter().all(|p| b.installed(p.id).is_some()) { return Ok(Default::default()); }
            if !running() { return Err(Error::Cancelled); }
            if pieces.iter().any(|p| !p.pending.is_empty()) {
                let mut remaining = pieces.iter_mut();
                while remaining.len() != 0 {
                    if !idle() { return Err(Error::Cancelled); }
                    if let Some(Err(_)) = owner::call_within(owner::Class::Background, 1, || {
                        let turn = prelink_slice(&mut remaining, background, wall_ns);
                        if !running() { return Err(Miss::Stale); }
                        // SAFETY: this worker holds the pinned Unit through the owner turn.
                        d.place_locals(unsafe { &mut *(addr as *mut Unit) }, turn, &Default::default())
                    }) {
                        return Ok(Default::default());
                    }
                    if after_present && remaining.len() != 0 { std::thread::yield_now(); }
                }
            }
            if grouped { order_by_slot(&mut pieces); }
            // Keep the original batch ordinals for self relocations even
            // when a caller has won one of the slots during preparation.
            let code: Vec<_> = pieces.iter().map(Piece::code).collect();
            mark(1);
            if after_present && !idle() { return Err(Error::Cancelled); }
            let Ok(mapped) = d.map(None, target, &code, 1, &cancel) else { return Ok(Default::default()) };
            share.keep(mapped.len);
            mark(2);
            if let Some(direct) = &direct { direct.note_calls(&code, &mapped); }
            let linked = pieces.into_iter().enumerate().map(|(i, p)| (p.id, p.sym, p.resident(&mapped, i))).collect();
            mark(3);
            Ok(((mapped.base, mapped.base + mapped.len), linked))
        };
        if prefix != 0 {
            let Some(_cache) = cache() else { return };
            match d.startup_pack(addr, &b, table, epoch, prefix, workers, cause, tail_units, direct.as_ref(), &cancel) {
                Ok(done) => {
                    installed = done.len();
                    if let Some(slots) = &mut pending { slots.extend(done); } else { selected(done); }
                }
                Err(e) => {
                    eprintln!("relax pool: startup pack refused: {e:?}");
                    return;
                }
            }
        }
        // An archive's waves beside a running child each link as the pack does.
        if let Some(app) = d.archive().filter(|_| beside) {
            for wave in later.by_ref().collect::<Vec<_>>().chunks(WAVE) {
                if !idle() { break; }
                let Some(_cache) = cache() else { break };
                match d.archived_startup_wave(app, wave, addr, &b, table, epoch, workers, cause, None, &cancel) {
                    Ok(done) => {
                        installed += done.len();
                        selected(done);
                    }
                    Err(_) if !running() => break,
                    Err(e) => {
                        eprintln!("relax pool: startup wave refused: {e:?}");
                        // The next one would find no room either.
                        if matches!(e, Miss::Failed(_, Error::RelayoutRequired)) { break; }
                    }
                }
            }
        }
        crate::pool::scope(|scope| {
            if prefix != 0 && tail.is_none() { return; }
            let mut ready = std::collections::VecDeque::new();
            let mut calls = Vec::new();
            let mut neighbours = std::collections::VecDeque::new();
            let mut ids = Vec::with_capacity(batch_size * workers);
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
                    // Bound outstanding preparation, including queued jobs.
                    // Drain all O3 publications before scheduling fallback I/O.
                    if after_present && (ready.len() == workers ||
                        !ready.is_empty() && fallback_at == Some(order.taken.1)) { break; }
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
                        // Publish the last O3 batch before reading any fallback.
                        if !ids.is_empty() && fallback_at == Some(order.taken.1) { break; }
                        let next = held.take().or_else(|| {
                            let next = if speculate { neighbours.pop_front() } else { None };
                            next.map(|id| (id, false)).or_else(|| order.next(speculate))
                        });
                        let Some((id, observed)) = next else { break };
                        let id = b.physical(id);
                        if marks[id as usize] != 0 || b.installed(id).is_some() { continue; }
                        // A frame-sorted slot's row was read as it was sorted.
                        let placed = sorted.as_ref().and_then(|s| s.get(&id).copied());
                        let (span, bytes) = if let Some(Placed { pack, first, last, size }) = placed {
                            (Some((pack, first, last)), size)
                        } else if let Some(row) = fast.page.row(id).ok().filter(|row| row.code_len != 0) {
                            // Keep adjacent starts from one compressed frame on
                            // one worker. Split records may span many more frames.
                            let frame = u64::from(row.frame_id);
                            (after_present.then_some((row.pack_idx, frame, frame)), prelink_size(&row))
                        } else {
                            marks[id as usize] = SEEN;
                            continue;
                        };
                        let shares = matches!((reach, span), (Some((pack, last)), Some((p, first, _))) if pack == p && first <= last);
                        if !shares && bounds.last().is_none_or(|&at| ids.len() - at >= batch_size) {
                            let full = if after_present { bounds.len() + ready.len() == workers }
                                else { ids.len() >= batch_size * workers };
                            if full {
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
                        size = size.saturating_add(bytes);
                        ids.push(id);
                    }
                    if ids.is_empty() {
                        if later.len() == 0 { break; }
                        let wave = FrameSorted::new(&b, fast, later.by_ref().take(WAVE).collect(), workers);
                        (order.cohort, order.taken.0, sorted) = (wave.order, 0, Some(wave.spans));
                        continue;
                    }
                    size = round(size);
                    if !headroom(size.saturating_add(TAIL_SCRATCH)) {
                        eprintln!("relax pool: RAM reserve reached, keeping remaining slots on demand");
                        return;
                    }
                    if budget.as_ref().is_some_and(|code| !code.take(size, aot_opt::tail_code_limit())) {
                        eprintln!("relax pool: child code budget reached, keeping remaining slots on demand");
                        return;
                    }
                    let mut share = TailShare { code: budget.as_deref(), left: size };
                    // A background request may be parked during shutdown.
                    // Withdraw it regularly to observe the stop conditions.
                    let window = loop {
                        if !idle() { return; }
                        if let Some(window) = owner::call_within(owner::Class::Background, 1, || {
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
                        inline = Some(prepare(&ids, window.target(&AtomicU64::new(window.base), window.end), share));
                        continue;
                    }
                    let window = Arc::new(window);
                    offsets.push(size);
                    bounds.push(ids.len());
                    for (range, pair) in bounds.windows(2).zip(offsets.windows(2)) {
                        let batch = ids[range[0]..range[1]].to_vec();
                        let window = window.clone();
                        let (start, end) = (window.base + pair[0], window.base + pair[1]);
                        let share = share.split(end - start);
                        ready.push_back(scope.spawn(move || prepare(&batch, window.target(&AtomicU64::new(start), end), share)));
                    }
                }
                // The order is done and committed: link the rest of the pool.
                if inline.is_none() && ready.is_empty() && can_reserve {
                    if let Some((cold, fallback)) = tail.take() {
                        candidates += cold.len();
                        order.start = cold;
                        order.taken.1 = 0;
                        fallback_at = Some(fallback);
                        continue;
                    }
                }
                // The priority wave has committed all its owner slices. Only
                // now may the sequential metadata scan touch the cold tail.
                if inline.is_none() && ready.is_empty() && can_reserve && early.take().is_some() {
                    if !aot_opt::cold_tail_scan() { break; }
                    if full(&budget) { return; }
                    #[cfg(test)]
                    d.checkpoint("cold scan");
                    // Every cold row states its symbol.
                    if let Err(e) = fast.page.image().map_or(Ok(()), |image| image.settle(&Stop(&idle))) {
                        eprintln!("relax pool: keeping cold slots on demand ({e})");
                        return;
                    }
                    let Some((cold, fallback)) = scan(None, 0) else { return };
                    candidates += cold.len();
                    order.start = cold;
                    order.taken.1 = 0;
                    fallback_at = Some(fallback);
                    continue;
                }
                let wait = trace.then(std::time::Instant::now);
                let Some(Ok((span, batch))) = inline.or_else(|| ready.pop_front()?.join().ok()) else { break };
                if let Some(wait) = wait { joined += wait.elapsed(); }
                if grouped {
                    let mut batch = Some(batch);
                    let mut done = Vec::new();
                    while batch.is_some() && idle() {
                        // Beside a running program, its own requests go first.
                        if beside && foreground_waiting() {
                            job_sleep(std::time::Duration::from_millis(1));
                            continue;
                        }
                        let Some(_cache) = cache() else { break };
                        let _ = owner::call_within(owner::Class::Background, 1, || {
                            if !running() { return; }
                            let start = trace.then(std::time::Instant::now);
                            let _kept = crate::zone_alloc::kept();
                            done = d.commit_wave(up, &b, epoch, span, batch.take().unwrap().into_iter(), cause, None);
                            if let Some(start) = start { owner_time += start.elapsed(); }
                        });
                    }
                    installed += done.len();
                    selected(done);
                    continue;
                }
                let mut pieces = batch.into_iter();
                let mut done = Vec::with_capacity(pieces.len());
                while pieces.len() != 0 && idle() {
                    let before = done.len();
                    let Some(_cache) = cache() else { break };
                    let _ = owner::call_within(owner::Class::Background, 1, || {
                        let turn = prelink_slice(&mut pieces, background, wall_ns);
                        let _kept = crate::zone_alloc::kept();
                        let start = trace.then(std::time::Instant::now);
                        for (id, sym, linked) in turn {
                            if !running() { break; }
                            // (a pending launch's bodies stay its own until it commits)
                            let cause = if marks[id as usize] & OBSERVED != 0 && cause != LinkCause::Pending { LinkCause::Observed } else { cause };
                            let rank = linked.object.verdict().rank;
                            let (at, len) = (linked.at, linked.len);
                            if b.installed(id).is_none() && d.commit(up, &b, id, sym, epoch, linked, cause, &mut refs) {
                                if let Some(direct) = &direct { direct.note_body(id, at); }
                                done.push((id, rank));
                                code_bytes += u64::from(len);
                            }
                            if !after_present && foreground_waiting() { break; }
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
                    if whole { d.counts.startup.add((done.len() - before) as u64 * StartupPhase::SLOT); }
                    if after_present && pieces.len() != 0 { std::thread::yield_now(); }
                }
                installed += done.len();
                if let Some(slots) = &mut pending { slots.extend(done); } else { selected(done); }
            }
        });
        if let Some(direct) = direct.filter(|_| running()) {
            let start = std::time::Instant::now();
            let (linked, kept) = direct.link(table, workers);
            if trace { eprintln!("boot-trace: pool: {linked} direct calls to entry pads, {kept} through thunks in {:.1} ms", start.elapsed().as_secs_f64() * 1e3); }
        }
        let elapsed = since.elapsed();
        if trace {
            let [fetch, decode, map, seal] = worker_ns.map(|n| n.into_inner() as f64 * 1e-6);
            eprintln!("boot-trace: pool: prelink on {workers} workers: join {:.1} owner {:.1}, worker sums fetch {fetch:.1} prepare {decode:.1} map {map:.1} seal {seal:.1} ms",
                joined.as_secs_f64() * 1e3, owner_time.as_secs_f64() * 1e3);
        }
        drop(reads);
        // Prelink and on-demand reads fault pages back after the launch
        // handoff. Their immutable backing remains pinned through teardown.
        // The device pager reads from storage again on a fault: it keeps the
        // observed set resident for startup demand until the first frame,
        // and a late worker releases its own tail here. A child gives back
        // what its launch read once it settled (ChildSettle::launched).
        if running() && cause != LinkCause::Pending && !beside {
            if !after_present && (cause != LinkCause::Observed || !cfg!(feature = "makepados") || FIRST_PRESENT.load(Ordering::Acquire)) {
                if cfg!(feature = "makepados") { fast.release_frames(); }
                crate::pack::release_resident();
            }
            // A device's malloc sweeps without holding a lock across it. The pass
            // over the whole image is the largest thing its heap ever freed.
            if after_present && cfg!(feature = "makepados") { crate::memstat::release_unused_heap_pages(); }
            else { crate::zone_alloc::compiler_trim(); }
        }
        if whole {
            if running() { d.counts.startup.finish(); }
            // (the program may have linked some of them itself meanwhile)
            let left = tail.iter().flat_map(|(ids, _)| ids).chain(&order.start).filter(|&&id| b.installed(b.physical(id)).is_none()).count();
            crate::tui::startup_line(format_args!("relax pool: prelink=all installed {installed} of {pooled} pooled bodies in {:.1} ms{}",
                elapsed.as_secs_f64() * 1e3, if left == 0 { String::new() } else { format!(", {left} stay on demand") }));
        } else if after_present {
            crate::tui::startup_line(format_args!("relax pool: background prelink installed={installed} candidates={candidates} code_bytes={code_bytes} reserved_bytes={reserved} workers={workers} elapsed_ms={}",
                elapsed.as_millis()));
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

/// A pooled child domain's cold call (`Unit::pooled_child`). The child has no front to hydrate
/// and never compiles: its image holds every body it runs, so the call links here or fails. A
/// refusal that passes (`ProbeRefusal::Busy`) is retried; only a stop, or a body the image
/// cannot link, fails the call. It counts as the domain's compile (`domain::compile_state`):
/// launch progress and the domain's quiet interval see demand links.
pub(super) unsafe fn child_demand(up: *mut Unit, id: u32) -> Option<u64> {
    let u = &*up;
    let b = u.hydrate.pool_bridge()?;
    if let Some(at) = installed(u, b, id) {
        jit_obs().inc_direct_exec_hits(1);
        return Some(at);
    }
    let d = lookup(b)?;
    let _domain = crate::domain::begin_compile();
    let _cache = crate::cache::clear_gate().work(|| u.pool_call_stopped() || d.cancel.cancelled())?;
    let mut busy: Option<(std::time::Instant, bool)> = None;
    loop {
        match d.try_probe(up, b, id) {
            Ok(at) => {
                jit_obs().inc_direct_exec_hits(1);
                return Some(at);
            }
            Err(ProbeRefusal::Never) => {
                d.counts.misses.fetch_add(1, Ordering::Relaxed);
                if !u.pool_call_stopped() && !d.cancel.cancelled() {
                    let name = slot_diag_name(&u.hydrate, id).unwrap_or_default();
                    eprintln!("relax pool: child domain slot {id} {name} has no linkable body");
                }
                return None;
            }
            Err(ProbeRefusal::Busy) => {}
        }
        if u.pool_call_stopped() || d.cancel.cancelled() { return None; }
        let (since, noted) = busy.get_or_insert_with(|| {
            d.counts.stalls.fetch_add(1, Ordering::Relaxed);
            (std::time::Instant::now(), false)
        });
        if !*noted && since.elapsed() >= std::time::Duration::from_secs(1) {
            *noted = true;
            let name = slot_diag_name(&u.hydrate, id).unwrap_or_default();
            eprintln!("relax pool: child domain slot {id} {name} waits for a front write, patch or reload to pass");
        }
        job_sleep(std::time::Duration::from_millis(1));
    }
}

/// A miss requests priority once. Only a synchronous call counts a stall.
/// The caller decides whether it can wait or must return to a resumable boundary.
/// A hit returns the installed body this call goes on to run. The lazy entry's receiver
/// synchronises the caller's instruction stream with it (`isb`) before it branches.
pub(crate) unsafe fn demand(up: *mut Unit, id: u32) -> Option<u64> {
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

// Slab relocations are ordered by destination.
// Build the inverse address index once, without decoding legacy data records
// or assuming a pointer into an object points at its first byte.
struct ImageReach {
    spans: Vec<(u32, u32, u64, usize)>,
    relocs: Vec<FastDataReloc>,
    vtables: HashMap<u64, Id>,
}

impl ImageReach {
    fn build(image: &MappedImage, b: &Bridge, cancel: &dyn Cancel) -> Result<Self> {
        use crate::cache::pool_data::DataSlabs;
        let h = DataSlabs::of(image)?.head;
        let mut spans = Vec::with_capacity(h.data_map_count as usize);
        let mut last = Id::ZERO;
        for i in 0..h.data_map_count as usize {
            if cancel.cancelled() { return Err(Error::Cancelled); }
            let m = image.data_row(i)?;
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
        if let Some(app) = image.archive() {
            // The launch placed these pointers in this order.
            for r in app.data_relocs() {
                r.validate(&h, image.total_syms(), image.boot.imports.len() as u32)?;
                reach.containing(r.dst_slab, r.dst_off, 8)?;
                reach.relocs.push(*r);
            }
            return Ok(reach);
        }
        let data = &image.columns()?.data;
        let mut off = h.relocs_off()?;
        let mut left = u64::from(h.reloc_count) * FastDataReloc::LEN as u64;
        let mut prev = None;
        while left > 0 {
            if cancel.cancelled() { return Err(Error::Cancelled); }
            let n = left.min(u64::from(relax_pool_wire::blocks::STREAM_BLOCK));
            let bytes = data.read(off, n, &pack::WireSha)?;
            for row in bytes.chunks_exact(FastDataReloc::LEN) {
                let r = FastDataReloc::decode(row)?;
                r.validate(&h, image.total_syms(), image.boot.imports.len() as u32)?;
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
            let row = image.data_row(i)?;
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
        self.edges.get_or_init(|| crate::zone_alloc::kept_with(|| r.syms.iter().filter(|&s| s != SELF_SYM).collect()));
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

impl Demand {
    fn initializer_edges(&self, b: &Bridge, id: Id, mut push: impl FnMut(Edge), import: impl Fn(Id) -> bool) -> Result<()> {
        if let Some(image) = self.fast.as_ref().and_then(|f| f.page.image()) {
            let reach = self.image_reach(image, b)?;
            for r in reach.edges(reach.object(image, id)?) {
                match r.target_kind {
                    FastDataReloc::SLOT if (r.target_idx as usize) < b.slot_count() => push(Edge::Slot(r.target_idx)),
                    FastDataReloc::RO | FastDataReloc::RW => {
                        let i = reach.containing(r.target_kind, r.target_idx, 0)?;
                        let target = image.data_row(i)?;
                        push(Edge::Data(target.data_id));
                    }
                    FastDataReloc::IMPORT => {
                        let key = image.boot.imports[r.target_idx as usize].0;
                        let Some(Target::Foreign(def)) = self.symbols.get(&key).map(|s| s.target) else {
                            return Err(bad("callback image import"));
                        };
                        if !import(def) { return Err(bad("open image import")); }
                    }
                    _ => return Err(bad("callback image edge")),
                }
            }
            return Ok(());
        }
        for &key in self.initializer(id)?.edges(self)? {
            match self.symbols.get(&key).map_or(Target::Thunk(key), |s| s.target) {
                Target::Thunk(t) | Target::TierRec(t) => push(Edge::Slot(b.slot(t).ok_or(Error::MissingCompulsoryObject(t))?)),
                Target::Made(i) | Target::Data(i) => push(Edge::Data(i)),
                Target::Tls(def) => push(Edge::Tls(def)),
                Target::Foreign(def) if import(def) => {}
                Target::Site => {}
                _ => return Err(bad("open initializer edge")),
            }
        }
        Ok(())
    }
}

/// The image linker wrote these pointers from checked slab relocations. On
/// attachment the live front needs the same symbolic method and supertable
/// identities as a record-based launch. No method bodies are loaded here.
pub(super) fn restore_image_vtables(u: &Unit, b: &Bridge) -> Result<()> {
    let Some(d) = lookup(b) else { return Ok(()) };
    let Some(image) = d.fast.as_ref().and_then(|f| f.page.image()) else { return Ok(()) };
    if image.boot.vtables.is_empty() { return Ok(()); }
    let reach = d.image_reach(image, b)?;
    let images = b.boot.storage.images.as_ref().ok_or(bad("missing vtable storage"))?;
    let table = |id| {
        let at = images.image(0, id).ok_or(bad("missing vtable image"))?.address;
        if !u.syms.is_vtable(at) { return Err(bad("unnamed image vtable")); }
        Ok(at)
    };
    for &(id, _, _) in &image.boot.vtables {
        let row = reach.object(image, id)?;
        let mut ptrs = Vec::new();
        for r in reach.edges(row) {
            let sym = match r.target_kind {
                FastDataReloc::SLOT if (r.target_idx as usize) < b.slot_count() => {
                    u.syms.intern(SymKind::Thunk(r.target_idx), u.slots.callable(r.target_idx))
                }
                FastDataReloc::RO => {
                    let i = reach.containing(r.target_kind, r.target_idx, 0)?;
                    let sup = image.data_row(i)?;
                    if sup.offset != r.target_idx { return Err(bad("interior supertable")); }
                    u.syms.data_at(table(sup.data_id)?).ok_or(bad("missing supertable symbol"))?
                }
                _ => return Err(bad("invalid image vtable edge")),
            };
            ptrs.push((r.dst_off - row.offset, sym));
        }
        u.syms.set_data_kind(table(id)?, crate::syms::DataKind::Relocs(ptrs));
    }
    Ok(())
}

/// Only data edges contribute to a storage certificate. Imports and slots
/// terminate this walk, unlike a callback which must also admit their code.
pub(crate) fn initializer_reach(b: &Bridge, object: &Object) -> Result<HashSet<Id>> {
    let d = lookup(b).ok_or(bad("missing initializer reader"))?;
    if !object.data.valid(b.boot.storage.images.as_ref(), object.domain) { return Err(bad("initializer layout")); }
    let mut todo: Vec<_> = object.data.ids().map(Edge::Data).chain(object.tls.iter().copied().map(Edge::Tls)).collect();
    let mut reached = HashSet::new();
    while let Some(edge) = todo.pop() {
        if d.cancel.cancelled() { return Err(Error::Cancelled); }
        let id = match edge {
            Edge::Data(id) => id,
            Edge::Tls(def) => *d.tls_init.get(&def).ok_or(bad("TLS template"))?,
            Edge::Slot(_) => continue,
            Edge::Note(_) => return Err(bad("unexpected initializer input")),
        };
        if reached.insert(id) {
            d.initializer_edges(b, id, |edge| todo.push(edge), |_| true)?;
        }
    }
    Ok(reached)
}

/// The body of physical slot `id` with all that its code names. Of a slab's body that is read from the
/// pool here, at the first use, and its reference record made. Err: it cannot be read, and what the
/// body reaches stays unknown.
///
/// # Safety
/// `up` stays live through the call, and the caller holds neither its code tables nor the reach.
unsafe fn operands(up: *mut Unit, b: &Bridge, d: &Demand, id: u32) -> Result<Arc<Object>> {
    let hit = b.installed(id).ok_or(bad("unlogged callback"))?;
    if !hit.object.slab_only { return Ok(hit.object.clone()); }
    if let Some(o) = b.operands.lock().unwrap_or_else(|e| e.into_inner()).get(&id) { return Ok(o.clone()); }
    if d.cancel.cancelled() { return Err(Error::Cancelled); }
    let _kept = crate::zone_alloc::kept();
    let failed = |miss: Miss| match miss { Miss::Failed(_, e) => e, _ => bad("slab body's record") };
    let sym = b.symbol(id).ok_or(bad("unnamed callback"))?;
    let mut piece = d.prepare(b, &(*up).slots, id, sym, 0, &mut None).map_err(failed)?;
    owner::call(owner::Class::Program, || {
        let u = &mut *up;
        d.place_locals(u, std::slice::from_mut(&mut piece), &Default::default()).map_err(failed)?;
        let refs = CodeRefs::new(u.pool_refs(b, &piece.object));
        {
            let mut code = u.code.write().unwrap_or_else(|e| e.into_inner());
            if code.slab_extent(id).map(|e| (e.1, e.2)) != Some((hit.code, piece.len)) { return Err(bad("slab body's extent")); }
            code.note_refs(hit.code, refs);
        }
        let object = Arc::new(piece.object);
        b.operands.lock().unwrap_or_else(|e| e.into_inner()).insert(id, object.clone());
        Ok(object)
    })
}

/// Before the walk reads what the code of slot `id` names: of a slab's body it is not known yet.
/// Owner only.
pub(super) unsafe fn read_slab_refs(up: *mut Unit, id: u32) -> Result<()> {
    let Some(b) = (&*up).hydrate.pool_bridge().filter(|b| (id as usize) < b.slot_count() && b.physical(id) == id) else { return Ok(()) };
    if !b.installed(id).is_some_and(|hit| hit.object.slab_only && hit.code == (&*up).fns[id as usize].code) { return Ok(()); }
    operands(up, b, &*lookup(b).ok_or(bad("pool demand unavailable"))?, id).map(|_| ())
}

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
                    let o = operands(up, b, d, id)?;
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
                    d.initializer_edges(b, id, |edge| self.todo.push(edge), |def| d.reach.resident_imports.contains(&def))?;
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
            // (an alias a slab has a copy for runs that one)
            let copy = code.slab_extent(id).filter(|e| e.1 == f.code);
            if !f.is_compiled() || f.version != hit.version || f.patch_gen() != 0 || u.resolve_alias(id) != phys
                || unnoted.contains(&id) || installed(u, b, id).is_none()
                    && !(phys != id && copy.is_some_and(|e| SlotWord::of(&u.slots, id).load(Ordering::Acquire) == e.1)) { return false; }
            // SAFETY: these entries are permanent for a prepared pool slot.
            unsafe {
                touch(u.slots.thunk(id), THUNK_SIZE as u64);
                touch(u.slots.callable(id), 1);
            }
            if let Some((pad, at, len)) = copy {
                // SAFETY: a slab stays mapped as long as the Unit.
                unsafe { touch(pad, at + u64::from(len) - pad); }
            }
            if phys != id { continue; }
            let at = hit.code;
            if f.code != at || code.refs_at(at).is_none() { return false; }
            if let Some((_, _, len)) = copy {
                let Some(info) = code.slab_frame_at(at).filter(|_| len == f.code_len) else { return false };
                touch_unwind(&info);
                continue;
            }
            if code.entry_at(at) != Some((at, f.code_len, id)) { return false; }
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
    let Some(added) = taken.store(&path, &[], || true) else { return };
    if taken.verbose {
        match added {
            Ok((n, total)) => eprintln!("relax pool: startup cohort +{n} of {} observed slots, {total} kept; frame cache saved {hits} decodes", taken.observed.len()),
            Err(e) => eprintln!("relax pool: startup cohort not kept ({e}); frame cache saved {hits} decodes"),
        }
    }
}

// A bounded prediction budget, independent of the number of bodies that
// may link. Only the owner appends, once per physical demand install. Keep
// aliases, fresh compilations and speculative publications out by construction.
// Room for the share Pack 0 takes and as many background predictions after it.
const INTERACTIVE_SLOTS: usize = 2 * cohort::EARLY_STARTUP_SLOTS;

struct InteractiveDemand {
    ids: Box<[AtomicU32]>,
    len: AtomicUsize,
    waiter: OnceLock<std::thread::Thread>,
    armed: AtomicBool,
}

impl InteractiveDemand {
    fn new(slots: usize) -> Self {
        Self { ids: (0..slots.min(INTERACTIVE_SLOTS)).map(|_| AtomicU32::new(0)).collect(),
            len: AtomicUsize::new(0), waiter: OnceLock::new(), armed: AtomicBool::new(false) }
    }

    fn note(&self, id: u32) {
        let n = self.len.load(Ordering::Relaxed);
        let Some(slot) = self.ids.get(n) else { return };
        slot.store(id, Ordering::Relaxed);
        self.len.store(n + 1, Ordering::Release);
        if self.armed.swap(false, Ordering::AcqRel) {
            self.waiter.get().unwrap().unpark();
        }
    }

    fn snapshot(&self) -> Vec<u32> {
        self.ids[..self.len.load(Ordering::Acquire)].iter().map(|id| id.load(Ordering::Relaxed)).collect()
    }
}

/// A device's startup cohort file, and where the run's own demand starts in
/// its Unit's install order.
pub struct StartupCohort {
    path: std::path::PathBuf,
    from: usize,
    early_ready: Arc<AtomicBool>,
    session: Arc<InteractiveDemand>,
}

#[derive(Clone, Copy)]
enum CaptureWindow {
    Startup(usize),
    /// `Startup` so far, which leaves the window open.
    First(usize),
    Interactive,
}

/// What one capture did, in functions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Captured {
    /// New in the file, in either window.
    added: usize,
    /// This run's startup.
    observed: usize,
    /// The startup the file holds now, of every run.
    kept: usize,
}

impl StartupCohort {
    /// End the device startup order after the first five presented frames.
    pub fn settled() -> bool { crate::postframe::FRAMES.load(Ordering::Relaxed) >= 5 }

    /// Set when the priority pass finishes or its task is dropped.
    pub fn early_ready(&self) -> Arc<AtomicBool> { self.early_ready.clone() }

    pub fn interactive_len(&self) -> usize { self.session.len.load(Ordering::Acquire) }

    /// One device recorder can sleep until the first unsaved call. Arm
    /// before checking the count so a racing install cannot lose its wake.
    /// False: no more calls are counted, or `stopped`. Who makes that true unparks the thread.
    pub fn wait_for_interactive(&self, saved: usize, stopped: impl Fn() -> bool) -> bool {
        if saved >= self.session.ids.len() { return false; }
        let _ = self.session.waiter.set(std::thread::current());
        self.session.armed.swap(true, Ordering::AcqRel);
        while self.interactive_len() == saved && !stopped() { std::thread::park(); }
        self.session.armed.store(false, Ordering::Release);
        !stopped()
    }

    /// Append the boot order alone. The background task may still be pending. Return what it added
    /// and this run's startup count.
    ///
    /// SAFETY: `up` is the run's Unit, pinned until all run threads exit.
    pub unsafe fn record(&self, up: *mut Unit) -> std::io::Result<(usize, usize)> {
        // SAFETY: the caller holds the run pin through this capture.
        unsafe { self.capture(up, CaptureWindow::Startup(self.from), &[], &NeverCancel, || true) }.map(|c| (c.added, c.observed))
    }

    /// Save the boot order so far, before the run settles: a device switched off early still
    /// learns its startup. `record_session` completes it. Return what it
    /// added and the startup functions the file holds now.
    ///
    /// SAFETY: as for record, with the same pinned Unit.
    pub unsafe fn record_first(&self, up: *mut Unit, quiet: impl Fn() -> bool) -> std::io::Result<(usize, usize)> {
        // SAFETY: the caller holds the run pin through this capture.
        unsafe { self.capture(up, CaptureWindow::First(self.from), &[], &NeverCancel, quiet) }.map(|c| (c.added, c.kept))
    }

    /// Keep demand since the fifth frame separate from the boot order.
    ///
    /// SAFETY: as for record, with the same pinned Unit.
    pub unsafe fn record_early(&self, up: *mut Unit) -> std::io::Result<(usize, usize)> {
        let idle = self.session.snapshot();
        // SAFETY: the caller holds the run pin through this capture.
        let c = unsafe { self.capture(up, CaptureWindow::Interactive, &idle, &NeverCancel, || true) }?;
        Ok((c.added, idle.len()))
    }

    /// Save both windows in one atomic replacement, or only refresh the
    /// predictions after later interaction. Return what `record_first` does, and
    /// this run's idle count.
    ///
    /// SAFETY: as for record, with the same pinned Unit.
    pub unsafe fn record_session(&self, up: *mut Unit, boot: bool, quiet: impl Fn() -> bool)
        -> std::io::Result<(usize, usize, usize)> {
        let idle = self.session.snapshot();
        let window = if boot { CaptureWindow::Startup(self.from) } else { CaptureWindow::Interactive };
        // SAFETY: the caller holds the run pin through this capture.
        let c = unsafe { self.capture(up, window, &idle, &NeverCancel, quiet) }?;
        Ok((c.added, c.kept, idle.len()))
    }

    unsafe fn capture(&self, up: *mut Unit, window: CaptureWindow, idle: &[u32], stop: &dyn Cancel, quiet: impl Fn() -> bool)
        -> std::io::Result<Captured> {
        let taken = loop {
            // A child can be stopped by the very owner this turn needs.
            if stop.cancelled() || QUIT_SEEN.load(Ordering::Acquire) || owner::exit_active()
                || crate::run_threads::run_ending() || crate::run_threads::ending() { return Ok(Captured::default()); }
            // SAFETY: the owner has exclusive access to this pinned Unit.
            if let Some(snapshot) = owner::call_within(owner::Class::Background, 1, ||
                unsafe { startup_demand(up, Some(window)) }) { break snapshot; }
            std::thread::yield_now();
        };
        let Some(mut taken) = taken else { return Ok(Captured::default()) };
        let b = &taken.b;
        taken.observed.retain(|&id| b.installed(id).is_some() && b.physical(id) == id);
        if matches!(window, CaptureWindow::Interactive) && idle.is_empty() { return Ok(Captured::default()); }
        let (added, kept) = taken.store(&self.path, idle, quiet).unwrap_or(Ok((0, 0)))?;
        Ok(Captured { added, observed: taken.observed.len(), kept })
    }
}

/// Desktop capture retains the normal startup image boundary.
struct StartupDemand {
    b: Arc<Bridge>,
    d: Arc<Demand>,
    observed: Vec<u32>,
    verbose: bool,
}

/// SAFETY: on the owner, with `up` the run's pinned Unit.
unsafe fn startup_demand(up: *mut Unit, device: Option<CaptureWindow>) -> Option<StartupDemand> {
    let _kept = crate::zone_alloc::kept();
    let u = &*up;
    let b = u.hydrate.pool_bridge()?.clone();
    let d = lookup(&b)?;
    d.fast.as_ref()?;
    let len = u.start_order.len();
    let range = match device {
        Some(CaptureWindow::Startup(from)) => from..*d.settled.get_or_init(|| len),
        Some(CaptureWindow::First(from)) => from..d.settled.get().copied().unwrap_or(len),
        Some(CaptureWindow::Interactive) => 0..0,
        None => u.observed_startup_len..ORDER_PRESENT_LEN.load(Ordering::Acquire).min(len),
    };
    let calls = u.start_order.get(range).unwrap_or_default();
    let mut observed = Vec::with_capacity(calls.len());
    {
        let companions = d.companions.lock().unwrap_or_else(|e| e.into_inner());
        for &id in calls {
            observed.push(id);
            observed.extend(companions.get(&id).into_iter().flatten());
        }
    }
    Some(StartupDemand { b, d, observed, verbose: u.session.options.verbose })
}

impl StartupDemand {
    /// Append the snapshot outside the owner turn (`cohort::merge`).
    fn store(&self, path: &std::path::Path, idle: &[u32], quiet: impl Fn() -> bool) -> Option<std::io::Result<(usize, usize)>> {
        let fast = self.d.fast.as_ref()?;
        if crate::run_threads::ending() || QUIT_SEEN.load(Ordering::Acquire) { return None; }
        let slots = self.b.slot_count() as u32;
        Some(cohort::merge(path, &fast.identity, slots, &self.observed, idle, |id| self.b.symbol(id), |sym| self.b.slot(sym), quiet))
    }
}

/// A warm run's startup cohort: the slots its first frames linked on demand, in the order of their
/// first calls. The next warm run of the same app page prelinks them beside the handoff instead of
/// linking each on its first call. Run state beside the window geometry, never in the pool or
/// CodeDB (G-ALLOWLIST). A missing, stale or damaged file is no cohort.
pub mod cohort {
    use relax_pool_wire::{page::PageEntry, recipe::AppKey, Digest32};
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    const LEGACY: &[u8; 8] = b"RLXCOHO1";
    const MAGIC: &[u8; 8] = b"RLXCOHO2";
    const HEAD: usize = 8 + 32 + 4 + 4;
    // Only the earliest distinct predictions spend boot time. The rest
    // still run in the priority pass before the background scan. Sized for
    // a device's whole interactive closure (UI pages, hardware bring-up).
    pub(super) const EARLY_STARTUP_SLOTS: usize = 16384;

    pub fn identity(entry: &PageEntry) -> Digest32 {
        super::pack::digest(&[&entry.seal.0[..], &entry.file.0, &entry.head_sha256.0].concat())
    }

    /// One run-state file per app and target, independent of the source seal.
    pub fn path(relax: &Path, key: &AppKey) -> PathBuf {
        let key = super::pack::digest(&[&key.app_id_digest.0[..], &key.target_triple_digest.0, &key.profile_digest.0].concat());
        let name: String = key.0[..8].iter().map(|b| format!("{b:02x}")).collect();
        relax.join("startup").join(format!("{name}.order"))
    }

    /// Ordinals for this page followed by structural keys for the next build.
    pub fn encode(page: &Digest32, slots: u32, cohort: &[(u32, Digest32)]) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEAD + cohort.len() * 36 + 32);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&page.0);
        out.extend_from_slice(&slots.to_le_bytes());
        out.extend_from_slice(&(cohort.len() as u32).to_le_bytes());
        for (s, _) in cohort { out.extend_from_slice(&s.to_le_bytes()); }
        for (_, sym) in cohort { out.extend_from_slice(&sym.0); }
        let sum = super::pack::digest(&out);
        out.extend_from_slice(&sum.0);
        out
    }

    struct Columns<'a> {
        page: Digest32,
        slots: u32,
        ids: &'a [u8],
        symbols: Option<&'a [u8]>,
    }

    fn columns(bytes: &[u8]) -> Option<Columns<'_>> {
        let (body, sum) = bytes.split_at_checked(bytes.len().checked_sub(32)?)?;
        let (head, rest) = body.split_at_checked(HEAD)?;
        let word = |at: usize| u32::from_le_bytes(head[at..at + 4].try_into().unwrap());
        let (slots, len) = (word(40), word(44) as usize);
        let width = match &head[..8] {
            m if m == MAGIC => 36,
            m if m == LEGACY => 4,
            _ => return None,
        };
        if len > slots as usize || rest.len() != len.checked_mul(width)? || super::pack::digest(body).0[..] != *sum { return None; }
        let (ids, syms) = rest.split_at(len * 4);
        if ordinals(ids).any(|s| s >= slots) { return None; }
        Some(Columns { page: Digest32(head[8..40].try_into().unwrap()), slots, ids, symbols: (width == 36).then_some(syms) })
    }

    // Two independently checked cohorts in one atomic run-state file.
    fn runs(bytes: &[u8]) -> Option<(Columns<'_>, Option<Columns<'_>>)> {
        let len = u32::from_le_bytes(bytes.get(44..48)?.try_into().ok()?) as usize;
        let width = if bytes.starts_with(LEGACY) { 4 } else { 36 };
        let (boot, rest) = bytes.split_at_checked(len.checked_mul(width)?.checked_add(HEAD + 32)?)?;
        let boot = columns(boot)?;
        if rest.is_empty() { return Some((boot, None)); }
        let idle = columns(rest)?;
        if boot.page != idle.page || boot.slots != idle.slots || idle.symbols.is_none()
            || boot.symbols.is_none() || len + idle.ids.len() / 4 > boot.slots as usize { return None; }
        Some((boot, Some(idle)))
    }

    fn ordinals(bytes: &[u8]) -> impl Iterator<Item = u32> + '_ {
        bytes.chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap()))
    }

    /// The boot order, then the earliest distinct calls after it. Ordinals
    /// and structural symbols select the same Pack 0.
    fn prioritized<T: Copy + Eq + std::hash::Hash>(mut order: Vec<T>, idle: Option<impl Iterator<Item = T>>) -> Vec<T> {
        if let Some(idle) = idle {
            let mut seen = HashSet::new();
            order.retain(|&id| seen.insert(id));
            order.extend(idle.filter(|&id| seen.insert(id)).take(EARLY_STARTUP_SLOTS));
        }
        order
    }

    pub(crate) fn decode(bytes: &[u8], page: &Digest32, slots: u32) -> Option<Vec<u32>> {
        let (boot, idle) = runs(bytes)?;
        if boot.page != *page || boot.slots != slots { return None; }
        Some(prioritized(ordinals(boot.ids).collect(), idle.map(|c| ordinals(c.ids))))
    }

    fn symbols(c: Columns<'_>) -> Option<Vec<Digest32>> {
        c.symbols?.chunks_exact(32).map(|s| {
            let sym = Digest32(s.try_into().unwrap());
            (!sym.is_zero()).then_some(sym)
        }).collect()
    }

    /// Both columns, for a build that seals them into Pack 0 (jit-prewarm,
    /// desktop precompile). A damaged column reads as no cohort.
    pub fn decode_symbols(bytes: &[u8]) -> Option<Vec<Digest32>> {
        let (boot, idle) = runs(bytes)?;
        let idle = match idle { Some(c) => Some(symbols(c)?), None => None };
        Some(prioritized(symbols(boot)?, idle.map(Vec::into_iter)))
    }

    pub fn load_symbols(path: &Path) -> Vec<Digest32> {
        std::fs::read(path).ok().and_then(|b| decode_symbols(&b)).unwrap_or_default()
    }

    /// One selection for the on-device Pack 0 rewrite and the frame-sorted
    /// prelink of images that have no startup prefix yet.
    pub(crate) fn load(path: &Path, page: &Digest32, slots: u32) -> Vec<u32> {
        let limit = 2 * (HEAD + 32) as u64 + u64::from(slots) * 36;
        if !std::fs::metadata(path).is_ok_and(|m| m.len() <= limit) { return Vec::new(); }
        std::fs::read(path).ok().and_then(|bytes| decode(&bytes, page, slots)).unwrap_or_default()
    }

    fn resolve(c: Columns<'_>, page: &Digest32, slots: u32, slot: impl Fn(Digest32) -> Option<u32>) -> Vec<u32> {
        if c.page == *page && c.slots == slots { return ordinals(c.ids).collect(); }
        symbols(c).unwrap_or_default().into_iter().filter_map(slot).filter(|&id| id < slots).collect()
    }

    /// `load`, with `named` told each slot's symbol: a slot it refuses is left out. A cohort another
    /// page kept resolves its structural keys in this one through `slot`.
    pub(super) fn load_named(path: &Path, page: &Digest32, slots: u32, named: impl Fn(u32, Digest32) -> bool,
        slot: impl Fn(Digest32) -> Option<u32>) -> Vec<u32> {
        let bytes = std::fs::read(path).unwrap_or_default();
        let Some((boot, idle)) = runs(&bytes) else { return Vec::new() };
        let order = |c: Columns<'_>| -> Vec<u32> {
            let Some(syms) = c.symbols.filter(|_| c.page == *page && c.slots == slots) else { return resolve(c, page, slots, &slot) };
            ordinals(c.ids).zip(syms.chunks_exact(32)).filter(|&(id, s)| named(id, Digest32(s.try_into().unwrap()))).map(|(id, _)| id).collect()
        };
        let boot = order(boot);
        prioritized(boot, idle.map(|c| order(c).into_iter()))
    }

    pub(super) fn load_early(path: &Path, page: &Digest32, slots: u32, slot: impl Fn(Digest32) -> Option<u32>) -> Vec<u32> {
        let bytes = std::fs::read(path).unwrap_or_default();
        let Some((_, Some(idle))) = runs(&bytes) else { return Vec::new() };
        let mut ids = resolve(idle, page, slots, slot);
        ids.drain(..ids.len().saturating_sub(super::INTERACTIVE_SLOTS));
        ids
    }

    /// A rebuild can move or drop any ordinal. Remap surviving observations
    /// before appending new calls, including when the old prefix was prelinked.
    #[cfg(test)]
    pub(crate) fn store(path: &Path, page: &Digest32, slots: u32, observed: &[u32],
        symbol: impl Fn(u32) -> Option<Digest32>, slot: impl Fn(Digest32) -> Option<u32>) -> std::io::Result<usize> {
        merge(path, page, slots, observed, &[], symbol, slot, || true).map(|(added, _)| added)
    }

    /// Appends a run's startup calls and later ones to the kept file. How many it added, and how
    /// many startup functions the file holds now. `WouldBlock`, with nothing written, unless `quiet`
    /// or while the cache is being cleared: the file and what it read of it go with that.
    pub(super) fn merge(path: &Path, page: &Digest32, slots: u32, observed: &[u32], early: &[u32],
        symbol: impl Fn(u32) -> Option<Digest32>, slot: impl Fn(Digest32) -> Option<u32>,
        quiet: impl Fn() -> bool) -> std::io::Result<(usize, usize)> {
        let Some(_cache) = crate::cache::clear_gate().try_work() else { return Err(std::io::ErrorKind::WouldBlock.into()) };
        let bytes = std::fs::read(path).unwrap_or_default();
        let (mut cohort, mut idle, current) = match runs(&bytes) {
            Some((boot, idle)) => {
                let current = boot.page == *page && boot.slots == slots && boot.symbols.is_some();
                if current && observed.is_empty() && early.is_empty() { return Ok((0, boot.ids.len() / 4)); }
                (resolve(boot, page, slots, &slot), idle.map(|c| resolve(c, page, slots, &slot)).unwrap_or_default(), current)
            }
            None => (Vec::new(), Vec::new(), false),
        };
        let mut seen = HashSet::new();
        let mut append = |set: &mut Vec<u32>, new: &[u32]| {
            set.retain(|&s| seen.insert(s));
            let before = set.len();
            set.extend(new.iter().copied().filter(|&s| s < slots && seen.insert(s)));
            set.len() - before
        };
        // A call that moved into startup takes precedence over an old idle prediction.
        let added = append(&mut cohort, observed) + append(&mut idle, early);
        // A repack retains the entire sealed prefix. Evicting its early
        // calls here would promote another batch on every full-log merge.
        // Rotate the background portion only, keeping new misses there.
        if idle.len() > super::INTERACTIVE_SLOTS {
            let excess = idle.len() - super::INTERACTIVE_SLOTS;
            idle.drain(EARLY_STARTUP_SLOTS..EARLY_STARTUP_SLOTS + excess);
        }
        if cohort.is_empty() && idle.is_empty() || current && added == 0 { return Ok((0, cohort.len())); }
        let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
            return Err(std::io::ErrorKind::InvalidInput.into());
        };
        let encoded = |ids: &[u32]| {
            let rows = ids.iter().map(|&id| symbol(id).map(|sym| (id, sym)))
                .collect::<Option<Vec<_>>>().ok_or(std::io::ErrorKind::InvalidData)?;
            Ok::<_, std::io::Error>(encode(page, slots, &rows))
        };
        let mut out = encoded(&cohort)?;
        if !idle.is_empty() { out.extend(encoded(&idle)?); }
        if !quiet() { return Err(std::io::ErrorKind::WouldBlock.into()); }
        crate::pack::ensure_private_dir(dir).map_err(std::io::Error::other)?;
        crate::pack::write_atomic(dir, name, &out)?;
        Ok((added, cohort.len()))
    }
}

#[cfg(all(test, any(target_arch = "aarch64", target_arch = "x86_64")))]
pub(crate) mod tests {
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
        let store = |ids: &[u32]| cohort::store(&path, &page, 100, ids, |id| Some(d(id)), |_| None);
        // Missing: no cohort. The first store keeps the observed order, minus repeats and strays.
        assert!(cohort::load(&path, &page, 100).is_empty());
        assert_eq!(store(&[7, 3, 7, 140, 9]).unwrap(), 3);
        assert_eq!(cohort::load(&path, &page, 100), [7, 3, 9]);
        // A later run appends only what it adds, and writes nothing when that is nothing.
        let written = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(store(&[9, 3]).unwrap(), 0);
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), written);
        assert_eq!(store(&[3, 11]).unwrap(), 1);
        assert_eq!(cohort::load(&path, &page, 100), [7, 3, 9, 11]);
        // It answers with what the file holds, not with what this run saw.
        let merge = |ids: &[u32], idle: &[u32]| cohort::merge(&path, &page, 100, ids, idle, |id| Some(d(id)), |_| None, || true).unwrap();
        assert_eq!([merge(&[3], &[]), merge(&[], &[])], [(0, 4), (0, 4)]);
        assert_eq!(cohort::load_symbols(&path), [d(7), d(3), d(9), d(11)]);
        // No ordinal survives a page or slot count change.
        assert!(cohort::load(&path, &other, 100).is_empty());
        assert!(cohort::load(&path, &page, 99).is_empty());
        // Every damaged byte, and every cut, reads as no cohort.
        let bytes = std::fs::read(&path).unwrap();
        for at in 0..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[at] ^= 0x10;
            assert!(cohort::decode_symbols(&damaged).is_none());
            assert!(cohort::decode(&damaged, &page, 100).is_none(), "byte {at}");
            assert!(cohort::decode(&bytes[..at], &page, 100).is_none(), "cut at {at}");
        }
        // G-ALLOWLIST: run state beside the run dir's other state, never in the pool or CodeDB.
        let rel = path.strip_prefix(&dir.0).unwrap().to_str().unwrap().to_owned();
        assert!(rel.starts_with("startup/") && rel.ends_with(".order"), "{rel}");
        assert!(!rel.split('/').any(|p| p == "code" || p == "codedb" || p == "cache"), "{rel}");
        assert_eq!(crate::cache::pool_runtime::persisted_outside_allowlist(&dir.0, &[]), [rel.clone()]);
        assert_eq!(cohort::store(&path, &other, 50, &[5, 1], |id| Some(d(id + 2)),
            |sym| (sym == d(7) || sym == d(9)).then(|| u32::from(sym.0[0]) - 2)).unwrap(), 1);
        assert_eq!(cohort::load(&path, &other, 50), [5, 7, 1]);
        assert_eq!(cohort::load_symbols(&path), [d(7), d(9), d(3)]);
        let mut legacy = bytes[..48 + 4 * 4].to_vec();
        legacy[..8].copy_from_slice(b"RLXCOHO1");
        legacy.extend_from_slice(&pack::digest(&legacy).0);
        assert_eq!(cohort::decode(&legacy, &page, 100).unwrap(), [7, 3, 9, 11]);
        assert!(cohort::decode_symbols(&legacy).is_none());
        std::fs::write(&path, legacy).unwrap();
        assert_eq!(store(&[]).unwrap(), 0);
        assert_eq!(cohort::load_symbols(&path), [d(7), d(3), d(9), d(11)]);
        assert_eq!(crate::cache::pool_runtime::persisted_outside_allowlist(&dir.0, &[]), [rel], "one file per app, no temp left");
    }

    #[test]
    fn early_calls_extend_device_startup_and_structural_exports() {
        let dir = Dir(std::env::temp_dir().join(format!("relax-cohort-{:x}", crate::pack::nonce())));
        let path = cohort::path(&dir.0, &seal(3).key);
        let symbol = |id| Some(d(id));
        assert_eq!(cohort::merge(&path, &d(1), 10, &[3], &[4, 3, 5, 4], symbol, |_| None, || true).unwrap().0, 3);
        assert_eq!(cohort::load(&path, &d(1), 10), [3, 4, 5]);
        // An image build seals the interactive calls into Pack 0 too, in the same order.
        assert_eq!(cohort::load_symbols(&path), [d(3), d(4), d(5)]);
        assert_eq!(cohort::load_early(&path, &d(1), 10, |_| None), [4, 5]);
        let slot = |key| if key == d(5) { Some(1) } else { None };
        assert_eq!(cohort::load_early(&path, &d(2), 8, slot), [1]);
        assert_eq!(cohort::store(&path, &d(1), 10, &[5], symbol, |_| None).unwrap(), 1);
        assert_eq!(cohort::load(&path, &d(1), 10), [3, 5, 4]);
        assert_eq!(cohort::load_symbols(&path), [d(3), d(5), d(4)]);
        assert_eq!(cohort::load_early(&path, &d(1), 10, |_| None), [4]);
        let mut bytes = std::fs::read(&path).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        assert!(cohort::decode_symbols(&bytes).is_none());
        assert!(cohort::decode(&bytes, &d(1), 10).is_none());
    }

    #[test]
    fn a_clear_and_a_startup_save_exclude_each_other() {
        isolated_test!(a_clear_and_a_startup_save_exclude_each_other);
        let dir = Dir(std::env::temp_dir().join(format!("relax-cohort-{:x}", crate::pack::nonce())));
        let path = cohort::path(&dir.0, &seal(3).key);
        let gate = crate::cache::clear_gate();
        let save = |id: u32, writing: &dyn Fn()| cohort::merge(&path, &d(1), 10, &[id], &[], |id| Some(d(id)), |_| None, || { writing(); true });
        // From its read of the file to its write.
        assert_eq!(save(3, &|| assert!(gate.begin_clear().is_none(), "a clear beside a save")).unwrap(), (1, 1));
        let clear = gate.begin_clear().unwrap();
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        assert_eq!(save(4, &|| ()).unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        assert!(!path.parent().unwrap().exists(), "the clear's files came back");
        drop(clear);
        save(4, &|| ()).unwrap();
        assert_eq!(cohort::load(&path, &d(1), 10), [4], "nothing from before the clear");
    }

    #[test]
    fn pack_zero_bounds_distinct_early_calls_after_startup() {
        let n = cohort::EARLY_STARTUP_SLOTS as u32;
        let slots = n + 10;
        let mut bytes = cohort::encode(&d(1), slots, &[(2, d(2)), (0, d(0))]);
        // Even independently valid columns can overlap or repeat.
        let idle: Vec<_> = [2, 1, 1, 0].into_iter().chain(3..=n+2).map(|id| (id, d(id))).collect();
        bytes.extend(cohort::encode(&d(1), slots, &idle));
        let expected: Vec<_> = [2, 0, 1].into_iter().chain(3..=n+1).collect();
        assert_eq!(cohort::decode(&bytes, &d(1), slots).unwrap(), expected);
        // The structural export selects exactly the slots the device's repack does.
        assert_eq!(cohort::decode_symbols(&bytes).unwrap(), expected.iter().map(|&id| d(id)).collect::<Vec<_>>());
        assert!(cohort::decode(&bytes, &d(2), slots).is_none());
        assert!(cohort::decode(&bytes, &d(1), slots + 1).is_none());
    }

    #[test]
    fn interactive_cohort_bounds_predictions_and_keeps_learning() {
        let slots = INTERACTIVE_SLOTS as u32 + 3;
        let session = InteractiveDemand::new(slots as usize);
        for id in 1..slots { session.note(id); }
        let calls = session.snapshot();
        assert_eq!(calls, (1..=INTERACTIVE_SLOTS as u32).collect::<Vec<_>>());
        let dir = Dir(std::env::temp_dir().join(format!("relax-cohort-{:x}", crate::pack::nonce())));
        let path = cohort::path(&dir.0, &seal(4).key);
        let save = |ids: &[u32]| cohort::merge(&path, &d(1), slots, &[0], ids,
            |id| Some(d(id + 1)), |_| None, || true).unwrap().0;
        assert_eq!(save(&calls), INTERACTIVE_SLOTS + 1);
        assert_eq!(save(&[slots - 2, slots - 1]), 2);
        let n = cohort::EARLY_STARTUP_SLOTS as u32;
        assert_eq!(cohort::load(&path, &d(1), slots), (0..=n).collect::<Vec<_>>());
        assert_eq!(cohort::load_early(&path, &d(1), slots, |_| None), (1..=n).chain(n+3..slots).collect::<Vec<_>>());
    }

    #[test]
    fn startup_progress_moves_through_every_phase_and_never_back() {
        let meter = StartupMeter::default();
        assert_eq!(meter.snapshot(), None);
        let slots = 10;
        meter.begin(slots * StartupPhase::SLOT + 7 * StartupPhase::SLOT);
        let mut last = 0;
        let mut advance = || {
            let (done, total) = meter.snapshot().unwrap();
            assert!(last <= done && done <= total, "{last} -> {done} of {total}");
            last = done;
            u64::from(done)
        };
        for phase in StartupPhase::ALL {
            let from = advance();
            // A phase that skips a slot still lands on its boundary.
            for _ in 1..slots {
                meter.tick(phase, 1);
                assert!(advance() > from);
            }
            meter.reach(phase, slots);
            assert_eq!(advance(), slots * phase.end());
        }
        assert_eq!(advance(), 1000, "the pack alone leaves a whole-pool prelink's tail");
        meter.add(3 * StartupPhase::SLOT);
        assert_eq!(advance(), 1300);
        meter.finish();
        assert_eq!(meter.snapshot(), Some((1700, 1700)));
        // Workers add in batches; the rest lands when a batch ends.
        meter.begin(1000 * StartupPhase::SLOT);
        let mut ticks = PhaseTicks::new(&meter, StartupPhase::Stream);
        for _ in 0..300 { ticks.one(); }
        let share = StartupPhase::Stream.share() as u32;
        assert_eq!(meter.snapshot().unwrap().0, 256 * share);
        drop(ticks);
        assert_eq!(meter.snapshot().unwrap().0, 300 * share);
        // Any slot count keeps a u32 ratio.
        meter.begin(u64::from(u32::MAX) * 4);
        meter.add(u64::from(u32::MAX));
        let (done, total) = meter.snapshot().unwrap();
        assert_eq!(total / done, 4);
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
            assert_eq!(b.arena().err(), Some("invalid pool dictionary"));
        });
    }

    #[test]
    fn after_present_reserves_foreground_cores() {
        assert_eq!([1, 2, 3, 4, 5, 6, 12].map(background_workers), [1, 1, 1, 2, 3, 3, 3]);
        assert_eq!([(20_000, 6), (20_000, 8), (300, 4)].map(|(startup, cores)| pre_entry_on(startup, cores)), [CHILD_PRE_ENTRY_SLOTS, 20_000, 300]);
        let workers = |cohort| [(1, 2), (5, 6), (3, 6), (7, 8)].map(|(workers, cores)| child_workers(workers, cores, cohort));
        assert_eq!((workers(false), workers(true)), ([1, 2, 2, 7], [1, 4, 3, 7]));
        // Kept slots past `head` lead the stream, followed by the contiguous pack tail `head..startup`.
        assert_eq!(stream_order(2, 6, vec![1, 5, 9, 5, 3], |id| id), vec![5, 9, 3, 2, 4]);
        assert_eq!(stream_order(2, 5, Vec::new(), |id| id), vec![2, 3, 4]);
        assert_eq!(stream_order(5, 5, vec![1, 8, 6], |id| id), vec![8, 6]);
    }

    #[test]
    fn background_tails_take_turns_and_children_share_one_code_budget() {
        isolated_test!(background_tails_take_turns_and_children_share_one_code_budget);
        let first = TailTurn::wait(&|| true).unwrap();
        let asked = std::cell::Cell::new(0);
        assert!(TailTurn::wait(&|| { asked.set(asked.get() + 1); asked.get() < 3 }).is_none(), "a waiting tail stops with its app");
        std::thread::scope(|s| {
            let (send, next) = std::sync::mpsc::channel();
            s.spawn(move || {
                let _turn = TailTurn::wait(&|| true).unwrap();
                send.send(()).unwrap();
            });
            assert!(next.recv_timeout(std::time::Duration::from_millis(50)).is_err(), "two tails link at once");
            drop(first);
            next.recv_timeout(std::time::Duration::from_secs(20)).unwrap();
        });

        let (a, b) = (TailCode::default(), TailCode::default());
        assert!(!a.take(51, Some(100)) && a.take(50, Some(100)), "one app takes at most half");
        assert!(!a.take(1, Some(100)) && a.take(1, None));
        assert!(!b.take(50, Some(100)) && b.take(49, Some(100)));
        drop(a);
        let c = TailCode::default();
        assert!(c.take(50, Some(100)), "a closed app gives its share back");
        drop((b, c));
        assert_eq!(TAIL_CODE.load(Ordering::Relaxed), 0);

        // A reservation keeps what its code fills, batch by batch, and gives back the rest.
        let code = TailCode::default();
        assert!(code.take(100, None));
        let mut wave = TailShare { code: Some(&code), left: 100 };
        let (mut mapped, failed) = (wave.split(60), wave.split(30));
        mapped.keep(20);
        drop((mapped, failed));
        assert_eq!(TAIL_CODE.load(Ordering::Relaxed), 30, "the wave still holds what no batch took");
        drop(wave);
        assert_eq!((code.0.load(Ordering::Relaxed), TAIL_CODE.load(Ordering::Relaxed)), (20, 20));
        drop(code);
        assert_eq!(TAIL_CODE.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn after_present_resumes_the_decoded_batch_at_the_slice_deadline() {
        isolated_test!(after_present_resumes_the_decoded_batch_at_the_slice_deadline);
        let now = std::cell::Cell::new(40u64);
        let bg = BackgroundPrelink::default();
        let mut batch = [7, 9, 11].into_iter();
        {
            let mut turn = prelink_slice(&mut batch, Some(&bg), || now.get());
            assert_eq!(turn.next(), Some(7));
            now.set(800_039);
            assert_eq!(turn.next(), Some(9));
            now.set(800_040);
            assert_eq!(turn.next(), None);
        }
        assert_eq!(prelink_slice(&mut batch, Some(&bg), || now.get()).collect::<Vec<_>>(), [11]);
    }

    #[test]
    fn after_present_stays_parked_through_a_ui_demand_burst() {
        isolated_test!(after_present_stays_parked_through_a_ui_demand_burst);
        let bg = BackgroundPrelink::default();
        assert!(!bg.should_yield(5), "no UI demand yet");
        let ended = 1_000_000_000;
        bg.ui_demand_ns.store(ended, Ordering::Release);
        let mut batch = [7, 9].into_iter();
        let last = ended + UI_DEMAND_HOLD_NS - 1;
        assert_eq!(prelink_slice(&mut batch, Some(&bg), || last).next(), None);
        assert_eq!(batch.len(), 2);
        assert_eq!(prelink_slice(&mut batch, Some(&bg), || last + 1).collect::<Vec<_>>(), [7, 9]);
    }

    #[test]
    fn background_prelink_parks_while_a_pooled_child_links() {
        isolated_test!(background_prelink_parks_while_a_pooled_child_links);
        let (scope, desktop) = (BackgroundPrelink::default(), BackgroundPrelink::default());
        let yields = || (scope.should_yield(5), desktop.should_yield(5));
        assert_eq!(yields(), (false, false));
        let first = pause_background_prelink();
        let second = pause_background_prelink();
        assert_eq!(yields(), (true, true), "a launch parks every app's tail");
        let mut batch = [7, 9].into_iter();
        assert_eq!(prelink_slice(&mut batch, Some(&scope), || 5).next(), None);
        drop(first);
        assert_eq!(yields(), (true, true), "another child still links");
        drop(second);
        assert_eq!(yields(), (false, false));
        assert_eq!(prelink_slice(&mut batch, Some(&scope), || 5).collect::<Vec<_>>(), [7, 9]);
        // What the child does first after its launch goes before the tails too.
        quiet_after_launch();
        assert_eq!(yields(), (true, true), "a launch leaves a quiet time");
        assert!(!scope.should_yield(wall_ns() + LAUNCH_QUIET.as_nanos() as u64), "which ends");
    }

    /// A pooled child's calls count as interaction once its startup is kept: they wake its saver
    /// and join the kept file behind the startup.
    #[cfg(unix)]
    #[test]
    fn a_childs_calls_after_its_startup_are_kept_behind_it() {
        isolated_test!(a_childs_calls_after_its_startup_are_kept_behind_it);
        let dir = Dir(std::env::temp_dir().join(format!("relax-cohort-{:x}", crate::pack::nonce())));
        crate::cache::pool_runtime::with_precompiled_desktop(r#"#![no_std]
            #[inline(never)] pub fn startup() -> u64 { 40 }
            #[inline(never)] pub fn page() -> u64 { 2 }
            pub extern "C" fn main() -> u64 { startup() + page() }
        "#, |mut out, _| {
            out.unit.retired = true;
            out.unit.aux = true;
            let (b, d) = fast_demand(&out.unit).unwrap();
            let slot = |name| (0..b.slot_count() as u32).find(|&id| b.slot_binding(id).unwrap().name.ends_with(name)).unwrap();
            let (startup, page) = (slot("::startup"), slot("::page"));
            let path = cohort::path(&dir.0, &b.boot.launch.seal.key);
            let record = StartupCohort { path: path.clone(), from: out.unit.start_order.len(), early_ready: Default::default(),
                session: d.background.session.get_or_init(|| Arc::new(InteractiveDemand::new(b.slot_count()))).clone() };
            let up = &mut *out.unit as *mut Unit;
            let stop = AtomicBool::new(false);
            // SAFETY: only this test holds the private launch.
            unsafe {
                assert!(demand(up, startup).is_some());
                assert_eq!(record.interactive_len(), 0, "a startup is no interaction");
                assert_eq!(record.record(up).unwrap(), (1, 1));
                assert!(demand(up, page).is_some());
                assert!(record.wait_for_interactive(0, || stop.load(Ordering::Acquire)));
                assert_eq!(record.record_session(up, false, || true).unwrap(), (1, 1, 1));
            }
            let fast = d.fast.as_ref().unwrap();
            assert_eq!(kept_cohort(&b, fast, &path), [startup, page]);
            stop.store(true, Ordering::Release);
            assert!(!record.wait_for_interactive(1, || stop.load(Ordering::Acquire)), "an ended child wakes its saver");
        });
    }

    #[test]
    fn a_stop_wakes_a_recorder_that_waits_for_calls() {
        let record = StartupCohort { path: Default::default(), from: 0, early_ready: Default::default(), session: Arc::new(InteractiveDemand::new(1)) };
        let stop = AtomicBool::new(false);
        let (looked, waits) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let recorder = scope.spawn(|| record.wait_for_interactive(0, || {
                let stopped = stop.load(Ordering::Acquire);
                let _ = looked.send(());
                stopped
            }));
            // It saw no stop: it parks now, or already did.
            waits.recv().unwrap();
            stop.store(true, Ordering::Release);
            recorder.thread().unpark();
            assert!(!recorder.join().unwrap());
        });
    }

    #[cfg(unix)]
    #[test]
    fn settled_order_saves_while_pending_and_idle_demand_precedes_the_cold_scan() {
        isolated_test!(settled_order_saves_while_pending_and_idle_demand_precedes_the_cold_scan);
        let dir = Dir(std::env::temp_dir().join(format!("relax-cohort-{:x}", crate::pack::nonce())));
        crate::cache::pool_runtime::with_precompiled_desktop(r#"#![no_std]
            #[inline(never)] pub fn startup() -> u64 { 40 }
            #[cold] pub fn idle() -> u64 { 2 }
            #[inline(never)] pub fn later() -> u64 { 8 }
            #[inline(never)] pub fn priority() -> u64 { 9 }
            #[inline(never)] pub fn tail() -> u64 { 7 }
            pub extern "C" fn main() -> u64 { startup() + idle() + later() + priority() + tail() }
        "#, |mut out, boot| {
            out.unit.retired = true;
            let session = out.unit.session.clone();
            let (b, _) = fast_demand(&out.unit).unwrap();
            let slot = |name| (0..b.slot_count() as u32).find(|&id| b.slot_binding(id).unwrap().name.ends_with(name)).unwrap();
            let (start, idle, tail) = (slot("::startup"), slot("::idle"), slot("::tail"));
            let later = slot("::later");
            let priority = slot("::priority");
            let up = &mut *out.unit as *mut Unit;
            let frames = crate::postframe::FRAMES.swap(4, Ordering::Relaxed);
            // SAFETY: this test pins the private launch through both captures.
            let launch = unsafe { prepare_prelink_with_cohort(up, PrelinkOrder::Observed, Some(&dir.0)) }.unwrap();
            let record = launch.record.unwrap();
            assert!(!record.early_ready().load(Ordering::Acquire));
            // SAFETY: no other thread calls either body or mutates the Unit.
            unsafe {
                assert!(demand(up, start).is_some());
                crate::postframe::FRAMES.store(5, Ordering::Relaxed);
                assert!(demand(up, idle).is_some());
                // A non-pool install after hydration must not become an idle prediction.
                (*up).start_order.push(tail);
            }
            // A regression waiting for the pending task fails without hanging the suite.
            std::thread::scope(|scope| {
                let (saved, wait) = std::sync::mpsc::channel();
                let worker = scope.spawn(move || {
                    let result = wait.recv_timeout(std::time::Duration::from_millis(500));
                    drop(launch.after_present);
                    result.unwrap();
                });
                // SAFETY: only the test holds the Unit. The worker merely drops a task.
                assert_eq!(unsafe { record.record(up) }.unwrap(), (1, 1));
                saved.send(()).unwrap();
                worker.join().unwrap();
            });
            assert!(record.early_ready().load(Ordering::Acquire));
            // SAFETY: same private launch.
            assert_eq!(unsafe { record.record_early(up) }.unwrap(), (1, 1));
            // A later interaction wakes the same saver, even after its
            // first idle snapshot. Input during encoding defers the write.
            crate::postframe::FRAMES.store(2400, Ordering::Relaxed);
            // SAFETY: no other thread uses this launch.
            unsafe {
                assert!(demand(up, later).is_some());
                assert!(record.wait_for_interactive(1, || false));
                let stopped = AtomicBool::new(true);
                assert_eq!(record.capture(up, CaptureWindow::Startup(record.from), &[], &stopped, || panic!("stopped")).unwrap(), Captured::default());
                assert_eq!(record.record_session(up, false, || false).unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
                assert_eq!(record.record_session(up, false, || true).unwrap(), (1, 1, 2));
                assert_eq!(record.record_session(up, true, || true).unwrap(), (0, 1, 2));
                assert_eq!(record.record_first(up, || true).unwrap(), (0, 1));
            }
            crate::postframe::FRAMES.store(frames, Ordering::Relaxed);
            drop((b, launch.task, out));
            let mut next = boot.launch(&session).unwrap();
            next.unit.retired = true;
            let (b, d) = fast_demand(&next.unit).unwrap();
            // SAFETY: both tasks run synchronously before this launch is dropped.
            let launch = unsafe { prepare_prelink_with_cohort(&mut *next.unit, PrelinkOrder::Observed, Some(&dir.0)) }.unwrap();
            assert_eq!(launch.cohort, 3);
            launch.task.unwrap()();
            assert!(b.installed(start).is_some() && b.installed(idle).is_some() && b.installed(later).is_some());
            assert!(b.installed(priority).is_none() && b.installed(tail).is_none());
            let record = launch.record.unwrap();
            // A prediction saved after the startup snapshot still gets
            // priority over the full scan without becoming demand.
            assert_eq!(cohort::merge(&record.path, &d.fast.as_ref().unwrap().identity, b.slot_count() as u32, &[], &[priority],
                |id| b.symbol(id), |sym| b.slot(sym), || true).unwrap(), (1, 1));
            let ready = record.early_ready();
            let seen = Arc::new(AtomicBool::new(false));
            let (checked, bridge) = (seen.clone(), b.clone());
            *d.hook.lock().unwrap() = Some(Arc::new(move |phase| {
                if phase == "cold scan" {
                    assert!(ready.load(Ordering::Acquire));
                    assert!(bridge.installed(idle).is_some() && bridge.installed(later).is_some());
                    assert!(bridge.installed(priority).is_some());
                    assert!(bridge.installed(tail).is_none());
                    checked.store(true, Ordering::Release);
                }
            }));
            let previous = FIRST_PRESENT.swap(true, Ordering::AcqRel);
            launch.after_present.unwrap()();
            FIRST_PRESENT.store(previous, Ordering::Release);
            *d.hook.lock().unwrap() = None;
            assert!(seen.load(Ordering::Acquire) && b.installed(tail).is_some());
            assert_eq!(record.interactive_len(), 0);
        });
    }

    /// A share that starts at `share_align` holds its batch however its bodies are aligned.
    #[test]
    fn a_sealed_share_has_room_for_the_entry_pads() {
        use relax_backend::asm::TargetArch;
        let arch = if cfg!(target_arch = "aarch64") { TargetArch::Arm64 } else { TargetArch::X64 };
        for align in [16, 32, 64] {
            let item = pool_layout::Item { lead: code_mem::heads::PAD_LEAD, len: 100, align, group: None, sites: &[] };
            let need = pool_layout::bound(arch, &[item], None, &NeverCancel).unwrap();
            let to_first = align - pool_layout::ISLAND_ALIGN;
            assert!(to_first + need <= prelink_extent(align, 100, 0), "align {align}: {to_first} + {need}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_whole_pool_prelink_goes_on_past_the_first_frame() {
        isolated_test!(a_whole_pool_prelink_goes_on_past_the_first_frame);
        crate::cache::pool_runtime::with_precompiled_desktop(r#"#![no_std]
            #[inline(never)] pub fn far() -> u64 { 40 }
            pub extern "C" fn main() -> u64 { far() + 2 }
        "#, |mut out, _| {
            out.unit.retired = true;
            let (b, d) = fast_demand(&out.unit).unwrap();
            let far = (0..b.slot_count() as u32).find(|&id| b.slot_binding(id).unwrap().name.ends_with("::far")).unwrap();
            let up = &mut *out.unit as *mut Unit;
            let previous = FIRST_PRESENT.swap(true, Ordering::AcqRel);
            for whole in [false, true] {
                let plan = PrelinkPlan { b: b.clone(), d: d.clone(), start: vec![far], cause: LinkCause::Predicted, cohort: Cohort::None, whole };
                // SAFETY: this test pins the private Unit through every pass.
                unsafe { prelink(up, plan, None, &NeverCancel) }.unwrap()();
                assert_eq!(b.installed(far).is_some(), whole);
            }
            FIRST_PRESENT.store(previous, Ordering::Release);
        });
    }

    #[cfg(unix)]
    #[test]
    fn a_prelink_waits_for_the_clear_that_runs() {
        isolated_test!(a_prelink_waits_for_the_clear_that_runs);
        crate::cache::pool_runtime::with_precompiled_desktop(r#"#![no_std]
            #[inline(never)] pub fn far() -> u64 { 40 }
            pub extern "C" fn main() -> u64 { far() + 2 }
        "#, |mut out, _| {
            out.unit.retired = true;
            let (b, d) = fast_demand(&out.unit).unwrap();
            let far = (0..b.slot_count() as u32).find(|&id| b.slot_binding(id).unwrap().name.ends_with("::far")).unwrap();
            let up = &mut *out.unit as *mut Unit;
            let gate = crate::cache::clear_gate();
            for stopped in [true, false] {
                let stop = AtomicBool::new(false);
                let plan = PrelinkPlan { b: b.clone(), d: d.clone(), start: vec![far], cause: LinkCause::Observed, cohort: Cohort::None, whole: false };
                // SAFETY: this test pins the private Unit until the scope has joined the pass.
                let task = unsafe { prelink(up, plan, None, &stop) }.unwrap();
                let clear = gate.begin_clear().unwrap();
                std::thread::scope(|s| {
                    let pass = s.spawn(task);
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    assert!(!pass.is_finished() && b.installed(far).is_none(), "it linked beside the clear");
                    // A child that ends meanwhile does not wait for the clear.
                    if stopped { stop.store(true, Ordering::Release); } else { drop(clear); }
                });
                assert_eq!(b.installed(far).is_some(), !stopped);
            }
            assert!(gate.begin_clear().is_some(), "a pass that ended holds nothing");
        });
    }

    #[cfg(unix)]
    #[test]
    fn after_present_prelinks_o3_before_o1() {
        isolated_test!(after_present_prelinks_o3_before_o1);
        let dir = Dir(std::env::temp_dir().join(format!("relax-cohort-{:x}", crate::pack::nonce())));
        crate::cache::pool_runtime::with_precompiled_desktop(r#"#![no_std]
            #[cold] pub fn slow() -> u64 { 2 }
            #[inline(never)] pub fn fast() -> u64 { 40 }
            pub extern "C" fn main() -> u64 { slow() + fast() }
        "#, |mut out, _| {
            out.unit.retired = true;
            let (b, d) = fast_demand(&out.unit).unwrap();
            let slot = |name| (0..b.slot_count() as u32).find(|&id| b.slot_binding(id).unwrap().name.ends_with(name)).unwrap();
            let (fast, slow) = (slot("::fast"), slot("::slow"));
            assert!(b.installed(fast).is_none() && b.installed(slow).is_none());
            // A replaced run's tail links nothing.
            // SAFETY: this test pins the private Unit through every pass.
            let replaced = unsafe { prepare_prelink_with_cohort(&mut *out.unit, PrelinkOrder::Observed, Some(&dir.0)) }.unwrap();
            stop_background_prelink(&out.unit.hydrate);
            replaced.after_present.unwrap()();
            assert!(b.installed(fast).is_none() && b.installed(slow).is_none());
            d.background.stopped.store(false, Ordering::Release);
            // Nor one whose waves would reach into the free-RAM reserve.
            set_upgrade_probes(|| false, || (256 << 20) + TAIL_SCRATCH);
            // SAFETY: as above.
            let short = unsafe { prepare_prelink_with_cohort(&mut *out.unit, PrelinkOrder::Observed, Some(&dir.0)) }.unwrap();
            let previous = FIRST_PRESENT.swap(true, Ordering::AcqRel);
            short.after_present.unwrap()();
            FIRST_PRESENT.store(previous, Ordering::Release);
            assert!(b.installed(fast).is_none() && b.installed(slow).is_none());
            // Nor a child's where the other children's tails took the code budget: it reads no
            // row of the index to find that out.
            set_upgrade_probes(|| false, || 1 << 30);
            set_upgrade_limits(UpgradeLimits { max_code_bytes: 1 << 20, ..Default::default() });
            let (others, code) = (TailCode::default(), Arc::new(TailCode::default()));
            assert!(others.take((1 << 20) - TailCode::LEAST + 1, None));
            let scans = Arc::new(AtomicU32::new(0));
            let count = scans.clone();
            *d.hook.lock().unwrap() = Some(Arc::new(move |phase| if phase == "scan" { count.fetch_add(1, Ordering::Relaxed); }));
            let previous = FIRST_PRESENT.swap(true, Ordering::AcqRel);
            let up = &mut *out.unit as *mut Unit;
            let plan = PrelinkPlan { b: b.clone(), d: d.clone(), start: Vec::new(), cause: LinkCause::Predicted, whole: false,
                cohort: Cohort::AfterPresent(0, dir.0.join("none"), EarlyPrelink(Default::default()), Some(code)) };
            // SAFETY: as above.
            unsafe { prelink(up, plan, None, &NeverCancel) }.unwrap()();
            assert_eq!(scans.load(Ordering::Relaxed), 0, "a full budget scans nothing");
            assert!(b.installed(fast).is_none() && b.installed(slow).is_none());
            FIRST_PRESENT.store(previous, Ordering::Release);
            *d.hook.lock().unwrap() = None;
            drop(others);
            assert!(TailCode::default().room(Some(1 << 20)), "an ended child gives its share back");
            set_upgrade_probes(|| false, || u64::MAX);
            // Nor where the host leaves the bodies no launch has called to demand.
            set_cold_tail_scan(false);
            // SAFETY: as above.
            let warm = unsafe { prepare_prelink_with_cohort(&mut *out.unit, PrelinkOrder::Observed, Some(&dir.0)) }.unwrap();
            let previous = FIRST_PRESENT.swap(true, Ordering::AcqRel);
            warm.after_present.unwrap()();
            FIRST_PRESENT.store(previous, Ordering::Release);
            assert!(b.installed(fast).is_none() && b.installed(slow).is_none());
            set_cold_tail_scan(true);
            // SAFETY: as above.
            let launch = unsafe { prepare_prelink_with_cohort(&mut *out.unit, PrelinkOrder::Observed, Some(&dir.0)) }.unwrap();
            let wait = background_prelink_wait(&out.unit.hydrate, || true).unwrap();
            let seen = Arc::new(AtomicBool::new(false));
            let (synced, bridge) = (seen.clone(), b.clone());
            *d.hook.lock().unwrap() = Some(Arc::new(move |phase| {
                if phase == "sync" && bridge.installed(fast).is_some() && bridge.installed(slow).is_none() {
                    synced.store(true, Ordering::Release);
                }
            }));
            let previous = FIRST_PRESENT.swap(true, Ordering::AcqRel);
            crate::pool::scope(|scope| {
                scope.spawn(launch.after_present.unwrap());
                wait();
                assert!(seen.load(Ordering::Acquire));
                assert_eq!(b.installed(fast).unwrap().object.verdict().rank, TierRank::O3Baseline);
                assert_eq!(b.installed(slow).unwrap().object.verdict().rank, TierRank::O1);
            });
            FIRST_PRESENT.store(previous, Ordering::Release);
            *d.hook.lock().unwrap() = None;
        });
    }

    /// A device keeps the slots its run linked on demand before the first present, in call order.
    /// Its next launch links those alone before entry, frame-sorted: each pack frame they read is
    /// decoded once, and nothing past the cohort links ahead of its calls.
    #[cfg(unix)]
    #[test]
    fn a_kept_startup_cohort_links_alone_and_decodes_each_frame_once() {
        isolated_test!(a_kept_startup_cohort_links_alone_and_decodes_each_frame_once);
        // Keep at least one full background batch across a frame boundary.
        const STEPS: usize = 4 * (BATCH_BG + 1);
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
            drop(p.after_present);
            let record = p.record.unwrap();
            // SAFETY: as above.
            assert_eq!(unsafe { record.record(up) }.unwrap(), (calls.len(), calls.len()));
            let path = cohort::path(&dir.0, &b.boot.launch.seal.key);
            assert_eq!(cohort::load(&path, &fast.identity, b.slot_count() as u32), calls);
            drop((p.task, b, d));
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
            assert!(b.ready_arena().is_none(), "a projected launch decodes no dictionary");

            let tail: Vec<_> = (0..b.slot_count() as u32).filter(|&id|
                b.physical(id) == id && b.mapped_o3(id) && b.installed(id).is_none()).collect();
            assert!(tail.len() > BATCH_BG);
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
            let mut locations: Vec<_> = tail.iter().map(|&id| {
                let row = fast.page.row(id).unwrap();
                (row.pack_idx, row.frame_id)
            }).collect();
            locations.sort_unstable();
            let mut batches = 1;
            let mut first = 0;
            for i in BATCH_BG..locations.len() {
                if i - first >= BATCH_BG && locations[i-1] != locations[i] {
                    batches += 1;
                    first = i;
                }
            }
            assert_eq!(syncs.load(Ordering::Relaxed), batches);
            assert_eq!(jit_obs().snapshot().counters.frame_reads - reads, frames);
            assert_eq!(again.unit.start_order.len(), from);
            // SAFETY: as above. Neither prelink extends the demand snapshot.
            assert_eq!(unsafe { p.record.unwrap().record(up) }.unwrap(), (0, 0));
            assert_eq!(cohort::load(&path, &fast.identity, b.slot_count() as u32), calls);
        });
    }

    /// From a release archive, the calls ahead of a demanded body install with it, in one owner
    /// turn that decodes no name. They are no demand, but the startup cohort keeps them beside
    /// their caller: the next launch links them all in one publication, their names left pending
    /// till the background makes them resident.
    #[cfg(unix)]
    #[test]
    fn an_archive_demand_brings_its_callees_in_one_publication() {
        isolated_test!(an_archive_demand_brings_its_callees_in_one_publication);
        use crate::cache::{pool_app::ReleaseArchive, pool_archive, pool_bind::OWNER_NAME_READS, pool_publish, pool_runtime::PoolGenerationLease};
        use crate::jit::cache_target::{MakepadOsTarget, TargetFacts};
        use crate::jit::pool_link::{launch_archive, PoolHost, PoolLinkRequest};
        struct Held(Vec<u8>);
        impl AsRef<[u8]> for Held { fn as_ref(&self) -> &[u8] { &self.0 } }
        impl relax_pool_wire::MappedBytes for Held {}
        crate::borrowck::lazy::disable_gandalf();
        let dir = Dir(std::env::temp_dir().join(format!("relax-companions-{:x}", crate::pack::nonce())));
        let target = if cfg!(target_arch = "x86_64") { MakepadOsTarget::X86_64 } else { MakepadOsTarget::Arm64Llsc };
        let mut graph = target.test_graph(&dir.0, r#"#![no_std]
            #[inline(never)] fn third(x: u64) -> u64 { x ^ 7 }
            #[inline(never)] fn second(x: u64) -> u64 { third(x) ^ 5 }
            #[inline(never)] fn first(x: u64) -> u64 { second(x) ^ 3 }
            #[inline(never)] fn other(x: u64) -> u64 { x ^ 9 }
            #[inline(never)] fn warm(x: u64) -> u64 { x ^ 1 }
            pub fn main() { let _v = warm(other(first(12))); }"#);
        let session = graph.unit.session.clone();
        let keys = crate::codegen_id::TargetKeyOverride::for_prewarm(&session, target, 11, 12).unwrap();
        let old = crate::codegen_id::set_target_key_override(Some(keys));
        let mut seal = target.test_seal();
        seal.key.profile_digest = pool_publish::release_profile();
        let mut pool = target.prepare_target_pool(&mut graph, &Default::default(), dir.0.join("rows"), seal, &Default::default(), &[]).unwrap();
        drop(graph);
        let ends = ["::first", "::second", "::third", "::other"];
        let hot: Vec<_> = pool.startup_names().unwrap().into_iter().filter(|(name, _)| !ends.iter().any(|end| name.ends_with(end))).map(|n| n.1).collect();
        pool.set_startup_cohort(&hot).unwrap();
        let store = crate::store::desktop_pool(&dir.0.join("pool")).unwrap();
        let source = SourceFence { sequence: store.source_sequence(), seal: seal.source_seal };
        pool.publish(&store, pool_publish::PublishRequest { source, overlay_gen: 0, attempts: 1, cancel: &NeverCancel }).unwrap();
        drop(PoolGenerationLease::pin(store.clone()).unwrap().unwrap());
        let archive = ReleaseArchive::open(Arc::new(Held(pool_archive::release_archive(&*store, &NeverCancel).unwrap())), None).unwrap();

        let facts = Arc::new(TargetFacts::new(&seal, crate::codegen_id::pool_abi().0).unwrap());
        let host = PoolHost::for_receiver(&seal, facts.abi, target.pool_features(), &[]).unwrap();
        let req = PoolLinkRequest { session: &session, seal, source, current: Arc::new(RwLock::new(source)), dispatch_abi: facts.abi,
            routes_allocator: false, host: &host, facts: &*facts, callbacks: &[], workers: 1, cancel: &NeverCancel, slabs: None };
        let launch = || {
            let demand = PoolDemandRequest { facts: facts.clone(), abi_flags: target.pool_features(), reach: ClosedReach::default(), cancel: Arc::default() };
            let mut out = launch_archive(&archive, &req, demand, || Ok(()), || true).unwrap().0;
            out.unit.retired = true;
            out
        };
        let mut out = launch();
        let (b, d) = fast_demand(&out.unit).unwrap();
        let [first, second, third, other] = ends.map(|end|
            (0..b.slot_count() as u32).find(|&id| b.slot_name(id).is_some_and(|name| name.ends_with(end))).unwrap());
        let up = &mut *out.unit as *mut Unit;
        // SAFETY: this test owns the quiescent unit until its end; nothing calls the linked code.
        let cohort = unsafe { prepare_prelink_with_cohort(up, PrelinkOrder::Observed, Some(&dir.0)) }.unwrap();
        cohort.task.unwrap()();
        drop(cohort.after_present);
        assert!([first, second, third, other].iter().all(|&id| b.installed(id).is_none()));
        let syncs = Arc::new(AtomicU32::new(0));
        let count = syncs.clone();
        *d.hook.lock().unwrap() = Some(Arc::new(move |phase| if phase == "sync" { count.fetch_add(1, Ordering::Relaxed); }));
        let from = out.unit.start_order.len();
        let read = OWNER_NAME_READS.load(Ordering::Relaxed);
        // SAFETY: as above.
        assert!(unsafe { demand(up, first) }.is_some());
        assert!([first, second, third].iter().all(|&id| b.installed(id).is_some()));
        assert!(b.installed(other).is_none(), "nothing `first` calls");
        assert_eq!(syncs.load(Ordering::Relaxed), 1, "one batch for all three");
        assert_eq!(OWNER_NAME_READS.load(Ordering::Relaxed), read, "the caller read the name");
        assert!(out.unit.fns[first as usize].name.as_deref().is_some_and(|name| name.ends_with("::first")));
        for (id, end) in [(second, "::second"), (third, "::third")] {
            assert!(out.unit.fns[id as usize].is_name_pending(Ordering::Acquire), "nobody waits for a companion's name");
            assert!(out.unit.display_name(id).ends_with(end));
        }
        assert_eq!(out.unit.start_order[from..], [first], "a companion is no startup demand");
        // A call that raced the wave reaches the linker for `second`: no second link.
        // SAFETY: as above.
        assert!(unsafe { demand(up, second) }.is_some());
        assert_eq!(syncs.load(Ordering::Relaxed), 1);
        assert_eq!(out.unit.start_order[from..], [first]);
        *d.hook.lock().unwrap() = None;
        // SAFETY: as above.
        assert_eq!(unsafe { cohort.record.unwrap().record(up) }.unwrap(), (3, 3));
        let path = cohort::path(&dir.0, &seal.key);
        let kept = cohort::load(&path, &d.fast.as_ref().unwrap().identity, b.slot_count() as u32);
        assert_eq!(kept[0], first, "a caller comes before what linked beside it");
        assert_eq!(kept.iter().copied().collect::<HashSet<_>>(), [first, second, third].into());
        drop((b, d));
        drop(out);

        let mut out = launch();
        let (b, d) = fast_demand(&out.unit).unwrap();
        let up = &mut *out.unit as *mut Unit;
        let phases = Arc::new(Mutex::new(Vec::new()));
        let seen = phases.clone();
        *d.hook.lock().unwrap() = Some(Arc::new(move |phase| if matches!(phase, "sync" | "publish") { seen.lock().unwrap().push(phase.to_string()); }));
        let read = OWNER_NAME_READS.load(Ordering::Relaxed);
        let plan = PrelinkPlan { b: b.clone(), d: d.clone(), start: Vec::new(), cause: LinkCause::Observed,
            cohort: Cohort::Waves(kept_cohort(&b, d.fast.as_ref().unwrap(), &path)), whole: false };
        // SAFETY: as above.
        unsafe { prelink(up, plan, None, &NeverCancel) }.unwrap()();
        *d.hook.lock().unwrap() = None;
        assert_eq!(*phases.lock().unwrap(), ["sync", "publish"], "one batch, one publication");
        assert_eq!(OWNER_NAME_READS.load(Ordering::Relaxed), read);
        let named = [(first, "::first"), (second, "::second"), (third, "::third")];
        for (id, end) in named {
            let f = &out.unit.fns[id as usize];
            assert!(b.installed(id).is_some() && f.is_name_pending(Ordering::Acquire) && f.name.is_none());
            assert!(out.unit.display_name(id).ends_with(end) && slot_diag_name(&out.unit.hydrate, id).unwrap().ends_with(end));
        }
        // Pack 0 too: a diagnostic reads its names from the image.
        // SAFETY: as above.
        let cohort = unsafe { prepare_prelink_with_cohort(up, PrelinkOrder::Observed, None) }.unwrap();
        cohort.task.unwrap()();
        let pack = 0..d.archive().unwrap().startup();
        assert!(pack.clone().all(|id| b.installed(id).is_some() && !out.unit.display_name(id).is_empty() && out.unit.display_name(id) != "<unnamed>"));
        name_installed(up as usize, &b, &d, &|| true);
        for id in pack.chain([first, second, third]) {
            let f = &out.unit.fns[id as usize];
            assert!(!f.is_name_pending(Ordering::Acquire) && f.name() == b.slot_name(id).unwrap(), "slot {id}");
        }
        // SAFETY: `third` is linked code of this signature, which calls nothing.
        let call: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(b.installed(third).unwrap().code as usize) };
        assert_eq!(call(12), 12 ^ 7);
        drop((b, d));
        drop(out);

        // A wave takes any slots in any order. Calls win one before it and one while it maps: it
        // leaves both to them and links the rest.
        let mut out = launch();
        let (b, d) = fast_demand(&out.unit).unwrap();
        let app = d.archive().unwrap();
        let up = &mut *out.unit as *mut Unit;
        let addr = up as usize;
        let wave = |slots: &[u32], workers, cancel: &(dyn Cancel + Sync)| {
            // SAFETY: the unit's table stays in place until the unit goes.
            let table = unsafe { &*(&*(*up).slots as *const SlotTable) };
            d.archived_startup_wave(app, slots, addr, &b, table, patch_epoch(), workers, LinkCause::Observed, None, cancel)
        };
        struct Stopped;
        impl Cancel for Stopped { fn cancelled(&self) -> bool { true } }
        assert!(wave(&[other, first], 2, &Stopped).is_err());
        assert!([first, second, third, other].iter().all(|&id| b.installed(id).is_none()));
        // SAFETY: as above.
        assert!(unsafe { demand(up, third) }.is_some());
        let won = b.installed(third).unwrap().code;
        let raced = AtomicBool::new(false);
        *d.hook.lock().unwrap() = Some(Arc::new(move |phase| if phase == "sync" && !raced.swap(true, Ordering::AcqRel) {
            // SAFETY: as above; the wave holds no owner turn while it maps.
            assert!(unsafe { demand(addr as *mut Unit, other) }.is_some());
        }));
        let before: HashSet<_> = (0..b.slot_count() as u32).filter(|&id| b.installed(id).is_some()).collect();
        let slots: Vec<_> = [other, third, first].into_iter().chain((0..b.slot_count() as u32).rev()).collect();
        let done: Vec<_> = wave(&slots, 2, &NeverCancel).unwrap().into_iter().map(|d| d.0).collect();
        *d.hook.lock().unwrap() = None;
        assert!(done.is_sorted() && done.contains(&first) && done.contains(&second));
        assert!(!done.contains(&third) && !done.contains(&other) && done.iter().all(|id| !before.contains(id)));
        assert_eq!(b.installed(third).unwrap().code, won);
        for id in 0..b.slot_count() as u32 {
            let code = d.fast.as_ref().unwrap().page.row(b.physical(id)).unwrap().code_len;
            assert_eq!(b.installed(b.physical(id)).is_some(), code != 0, "slot {id}");
            if code != 0 { assert_eq!(slot_word(&out.unit, id), b.installed(b.physical(id)).unwrap().code); }
        }
        for (id, x) in [(third, 7), (other, 9)] {
            // SAFETY: linked code of this signature, which calls nothing.
            let call: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(b.installed(id).unwrap().code as usize) };
            assert_eq!(call(12), 12 ^ x);
        }
        assert!(wave(&slots, 1, &NeverCancel).unwrap().is_empty(), "nothing is left to link");
        drop((b, d));
        drop(out);

        // A small board's child enters with the head of its pack. Its stream links the kept cohort
        // past that head followed by the contiguous rest of its pack.
        PRE_ENTRY.store(1, Ordering::Relaxed);
        let mut out = launch();
        out.unit.aux = true;
        let (b, d) = fast_demand(&out.unit).unwrap();
        let startup = d.archive().unwrap().startup();
        assert!(startup > 1);
        let up = &mut *out.unit as *mut Unit;
        let settle = ChildSettle::prepare(&out.unit, Some(&dir.0)).unwrap();
        let roots: HashSet<_> = (0..startup).filter(|&id| b.installed(id).is_some()).collect();
        let mut selected = Vec::new();
        // SAFETY: as above.
        unsafe { prelink_pending_child(up, &mut selected, &NeverCancel) };
        assert!(b.installed(0).is_some() && (1..startup).all(|id| b.installed(id).is_some() == roots.contains(&id)));
        assert!(selected.iter().all(|s| s.0 == 0));
        // SAFETY: as above.
        unsafe { settle.stream(up, &NeverCancel) };
        assert!((0..startup).chain([first, second, third]).all(|id| b.installed(id).is_some()), "kept cohort and contiguous pack tail link cleanly");
        assert!(b.installed(other).is_none());
        drop(settle);
        drop((b, d));
        drop(out);
        PRE_ENTRY.store(u32::MAX, Ordering::Relaxed);
        crate::codegen_id::set_target_key_override(old);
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

    pub(crate) fn warm_caller_with_missing_leaf() -> Box<Unit> {
        let Fixture { mut u, facts, .. } = fixture(true);
        // SAFETY: the fixture pins the warm caller and its lazy leaf.
        unsafe { demand(&mut *u, 0) }.unwrap();
        facts.0.store(false, Ordering::Release);
        assert_eq!(u.hydrate.state(), HydrateState::Deferred);
        u
    }

    /// A missing callee the app's quit stopped waiting for the restore is the quit's: its thread
    /// leaves as the run ended, never with a hydration failure that would end the run with it.
    #[test]
    fn a_lazy_call_the_quit_stopped_leaves_as_the_run_ended() {
        isolated_test!(a_lazy_call_the_quit_stopped_leaves_as_the_run_ended);
        let mut u = warm_caller_with_missing_leaf();
        let up = &mut *u as *mut Unit;
        let entry = u.entry(0);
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
    fn prelink_can_seal_beyond_the_thunks_and_still_retarget() {
        isolated_test!(prelink_can_seal_beyond_the_thunks_and_still_retarget);
        use code_mem::heads;
        let Fixture { mut u, .. } = fixture_with(true, 2);
        // Model a full lower band without faulting in its pages.
        u.sealed_next.store(u.sealed_end, Ordering::Release);
        let page = os::mem::page_size();
        let first = u.code_next.load(Ordering::Acquire);
        u.shrink_code_window(u.first_room() + 10 * page);
        assert!(PrelinkWindow::reserve(&u, u64::MAX).is_none());
        assert_eq!(u.code_next.load(Ordering::Acquire), first);
        let window = PrelinkWindow::reserve(&u, page).unwrap();
        let second = PrelinkWindow::reserve(&u, page).unwrap();
        assert!(window.base >= first && second.base >= window.end);
        assert_eq!(window.seal, u.sealed_end != 0);
        assert_eq!(second.seal, window.seal);
        assert!(u.code_next.load(Ordering::Acquire) + u.first_room() + 2 * page <= u.code_end);
        let b = u.hydrate.pool_bridge().unwrap().clone();
        let d = lookup(&b).unwrap();
        let sym = b.symbol(4).unwrap();
        let piece = d.prepare(&b, &u.slots, 4, sym, 0, &mut None).unwrap();
        let batch = d.map(None, window.target(&AtomicU64::new(window.base), window.end),
            &[piece.code()], 1, &*d.cancel).unwrap();
        let target = batch.at[0];
        assert_eq!(os::mem::sealed_code(target), window.seal);
        let linked = piece.resident(&batch, 0);
        let up = &mut *u as *mut Unit;
        assert!(owner::call(owner::Class::Program, || {
            d.commit(up, &b, 4, sym, patch_epoch(), linked, LinkCause::Observed, &mut RefList::default())
        }));
        let thunk = u.slots.thunk(4);
        // SAFETY: the fixture owns the published, aligned thunk through both installs.
        let head = || unsafe { heads::read(thunk) };
        let table = heads::table(&u.slots, 4).unwrap();
        if window.seal {
            assert_ne!(head(), table);
            assert_eq!(Some(head()), heads::direct(thunk, target, table));
        }
        // SAFETY: this fixture's leaf takes no arguments and returns 42.
        let call: unsafe extern "C" fn() -> u64 = unsafe { std::mem::transmute(thunk as usize) };
        assert_eq!(unsafe { call() }, 42);
        let slot = SlotWord::of(&u.slots, 4);
        // SAFETY: the lazy stub was published with the slots and stays resident.
        let set = |to| unsafe { slot.commit_install(slot.version(), to, &[], &NeverCancel, || {}) }.unwrap();
        // One of many: the head turns in place, and the caller syncs it. A second commit of the
        // same body turns nothing.
        set(u.slots.stub(4));
        assert_eq!(head(), table);
        for turns in [window.seal, false] {
            assert_eq!(unsafe { slot.commit_install_deferred_head(slot.version(), target) }, Ok(turns));
            if turns { SlotWord::flush_heads(&u.slots, &mut [4]); }
            assert_eq!(head() != table, window.seal);
            assert_eq!(unsafe { call() }, 42);
        }
        {
            // The pad is no part of the body for a backtrace, the unwinder or a trap fill.
            let code = u.code.read().unwrap();
            assert_eq!(code.entry_at(target).map(|e| (e.0, e.2)), Some((target, 4)));
            for pc in [target - heads::SIZE, target - heads::PAD_LEAD] {
                assert!(code.entry_at(pc).is_none() && code.unwind_at(pc).is_none());
            }
            assert_eq!(code.entry_pad_at(target - heads::SIZE), window.seal.then_some(4));
            assert_eq!([target - heads::SIZE - 1, target].map(|pc| code.entry_pad_at(pc)), [None; 2]);
        }
        // Callers of slot 4 (installed), slot 3 (not installed) and slot 0, whose body is slot 4's.
        const CALLS: [u32; 3] = [4, 3, 0];
        #[cfg(target_arch = "aarch64")]
        let (caller, field) = ([0xa9bf_7bfd_u32, 0x9400_0000, 0xa8c1_7bfd, 0xd65f_03c0].map(u32::to_le_bytes).concat(), 4);
        // push rbp; call rel32; pop rbp; ret
        #[cfg(target_arch = "x86_64")]
        let (caller, field) = ([0x55u8, 0xe8, 0, 0, 0, 0, 0x5d, 0xc3], 2);
        let relocs = [WireReloc { off: field, field: heads::CALL, role: RelocRole::Call, local: 0, addend: 0 }];
        let binds = CALLS.map(|id| [Bind::Fixed(Local::Function { table: u.slots.table(id), body: u.slots.body(id), callable: u.slots.thunk(id), thunk: u.slots.thunk(id) })]);
        let callers = binds.each_ref().map(|binds| PoolCode { kind: PoolCodeKind::Jump, code: &caller, relocs: &relocs, binds, align: 16, group: None });
        let calls = d.map(None, second.target(&AtomicU64::new(second.base), second.end), &callers, 1, &*d.cancel).unwrap();
        let dest = |k: usize| {
            let at = calls.at[k] + u64::from(field);
            // SAFETY: a published caller's branch.
            let w = unsafe { std::ptr::read_unaligned(at as *const u32) };
            if cfg!(target_arch = "x86_64") { return (at + 4).wrapping_add_signed(i64::from(w as i32)); }
            assert_eq!(w >> 26, 0b100101, "still a bl");
            at.wrapping_add_signed(((w << 6) as i32 >> 4) as i64)
        };
        assert_eq!([0, 1, 2].map(dest), CALLS.map(|id| u.slots.thunk(id)));
        let direct = DirectCalls::default();
        direct.note_calls(&callers, &calls);
        direct.note_body(4, target);
        direct.note_body(0, target);
        assert_eq!(direct.link(&u.slots, 2), if window.seal { (1, 2) } else { (0, 0) });
        let entry = if window.seal { target - heads::SIZE } else { thunk };
        assert_eq!([0, 1, 2].map(dest), [entry, u.slots.thunk(3), u.slots.thunk(0)]);
        // SAFETY: the caller keeps the leaf's signature.
        let through: unsafe extern "C" fn() -> u64 = unsafe { std::mem::transmute(calls.at[0] as usize) };
        assert_eq!(unsafe { through() }, 42);
        // An edit reaches the linked caller, and a rollback opens the pad again.
        rt_fn! { leaf fn edited() -> u64 { 43 } }
        let pad = || unsafe { heads::read(target - heads::SIZE) };
        for _ in 0..2 {
            set(edited as *const () as u64);
            assert_eq!(unsafe { through() }, 43);
            if window.seal { assert_eq!(Some(pad()), heads::jump(target - heads::SIZE, thunk)); }
            set(target);
            assert_eq!(unsafe { through() }, 42);
            if window.seal { assert_eq!(pad(), heads::OPEN); }
        }
        set(u.slots.stub(4));
        assert_eq!(head(), table);
    }

    #[test]
    fn an_observed_batch_cannot_replace_a_concurrent_demand_or_survive_cancellation() {
        isolated_test!(an_observed_batch_cannot_replace_a_concurrent_demand_or_survive_cancellation);
        let Fixture { mut u, .. } = fixture_with(true, 3);
        let b = u.hydrate.pool_bridge().unwrap().clone();
        let d = lookup(&b).unwrap();
        let epoch = patch_epoch();
        let pieces: Vec<_> = (3..6).map(|id| d.prepare(&b, &u.slots, id, b.symbol(id).unwrap(), id - 3, &mut None).unwrap()).collect();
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
            let linker = Arc::downgrade(&d);
            *d.hook.lock().unwrap() = Some(Arc::new(move |at| {
                if at == "claim" {
                    // The caller has yet to read its record or queue the owner.
                    let d = linker.upgrade().unwrap();
                    let mut batch = [7].into_iter();
                    assert_eq!(prelink_slice(&mut batch, Some(&d.background), || 0).next(), None);
                    assert_eq!(batch.len(), 1);
                    assert!(probe().is_none());
                }
                if phase == "decode" && phase == at { panic!("injected decode panic"); }
                if phase == at { cancel.store(true, Ordering::Release); }
                if at == "sync" && phase == "epoch" { bump_patch_epoch(); }
                if at == "sync" && phase == "facts" { facts.0.store(false, Ordering::Release); }
            }));
            let result = std::panic::catch_unwind(probe);
            if phase == "decode" { assert!(result.is_err()); } else { assert_eq!(result.unwrap(), None); }
            assert!(d.flights.lock().unwrap().is_empty());
            assert!(!d.background.demand_active.load(Ordering::Acquire));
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
                    // (it pins nothing, and no edit may go under it)
                    __relax_realtime_arm(true);
                    assert_eq!([&RT_ARMED, &RT_PINNED].map(|n| n.load(Ordering::Acquire)), [1, 0]);
                    assert!(realtime_frozen(&u, &[2]).is_some());
                    __relax_realtime_arm(false);
                    assert_eq!(RT_ARMED.load(Ordering::Acquire), 0);
                    assert!(realtime_frozen(&u, &[2]).is_none());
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
    /// A settled warm launch whose bodies are all O3 marks none as running: no
    /// tier unit, and the front stays deferred.
    #[test]
    fn settled_final_warm_launch_arms_nothing() {
        isolated_test!(settled_final_warm_launch_arms_nothing);
        let Fixture { mut u, .. } = fixture_tiered(true, 2, Some(TierRank::O3Baseline));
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
        let c = jit_obs().snapshot().counters;
        assert_eq!((c.frontend_starts, c.frontend_requests), (0, 0));
        assert_eq!((u.hydrate.state(), u.hydrate.first_demand()), (HydrateState::Deferred, None));
    }

    /// A restored O1 body is marked running from the settle on, so an O3 build can be
    /// queued for it. Its loops and calls ask for nothing, the front included.
    #[test]
    fn settled_o1_warm_launch_keeps_the_front_deferred() {
        isolated_test!(settled_o1_warm_launch_keeps_the_front_deferred);
        let Fixture { mut u, .. } = fixture_tiered(true, 2, Some(TierRank::O1));
        queue::stop_workers(std::time::Duration::from_secs(1));
        HEADLESS.store(true, Ordering::Release);
        let up = &mut *u as *mut Unit;
        let gate = u.hydrate.clone();
        // SAFETY: the fixture pins the Unit. Its leaves take no argument.
        let call = |id: u32| { unsafe { call_jit(up, (*up).entry(id), 0) }.unwrap_or_else(|e| panic!("{}", e.message)); };
        // SAFETY: the fixture's installed slots pin their tier records.
        let state = |id| unsafe { (*tier_rec(&u.slots, id).add(3)).load(Ordering::Acquire) };
        let early = unsafe { demand(up, 3) }.unwrap();
        assert_eq!((slot_word(&u, 3), state(3)), (early, 0), "a startup link marks nothing");
        // SAFETY: the test pins the Unit throughout the off-owner pass.
        unsafe { Unit::arm_restored_pool_counters(up) };
        assert_eq!((slot_word(&u, 3), state(3)), (early, T_COUNTING));
        assert_eq!(unsafe { demand(up, 3) }, Some(early), "a marked body is no cold miss");
        let late = unsafe { demand(up, 4) }.unwrap();
        assert_eq!(late, gate.pool_bridge().unwrap().installed(4).unwrap().code);
        assert_eq!(state(4), T_COUNTING, "a later link is marked too");
        let counter = u.slots.tier(3) + TIER_LOOP;
        for _ in 0..1000 {
            for id in [3, 4] { call(id); }
            rt_loop_hot(counter);
        }
        assert_eq!((state(3), state(4)), (T_COUNTING, T_COUNTING));
        assert_eq!((slot_word(&u, 3), slot_word(&u, 4)), (early, late));
        let c = jit_obs().snapshot().counters;
        assert_eq!((c.frontend_starts, c.frontend_requests), (0, 0));
        assert_eq!((gate.state(), gate.first_demand()), (HydrateState::Deferred, None));
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::Release);
    }
}
