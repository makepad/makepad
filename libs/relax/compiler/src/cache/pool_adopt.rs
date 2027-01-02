//! Offline discovery is separate from launch. A catalog hit is only a
//! candidate until its structural identity, measured closure, proof,
//! machine record and reachable initializer graph have all checked out.
use super::*;
use pool_desktop::DesktopPool;
use pool_publish::PoolPublisher;
use pool_runtime::desktop::Lease;
use pool_stream::{Packed, Stream};
use relax_pool_wire::{FileId16, NeverCancel, PoolFile, PoolFileKind, PoolLease, RelocRole, TierRank, TierVerdict,
    index::{DataEntry, FunctionEntry}, page::{BlockPack, Catalog, PageEntry, PageKind}, recipe::AppKey, record::RecordKind};

enum Source {
    Image(Box<pool_source::Source>),
    Store(Box<checkpoint::Resume>),
}

impl Source {
    fn arena(&self) -> Result<&SymArena, String> {
        match self {
            Self::Image(page) => page.arena(),
            Self::Store(store) => Ok(&store.arena),
        }
    }

    fn definitions(&self) -> Result<(&FxHashMap<Id, Desc>, &FxHashMap<Id, Arc<[u8]>>), String> {
        match self {
            Self::Image(image) => image.directory().map(|d| (&d.descriptors, &d.defs)),
            Self::Store(store) => Ok((&store.descriptors, &store.defs)),
        }
    }

    fn function(&self, sym: Id, family: Id, probes: Option<&mut pool_source::Probes>)
        -> Result<Option<(FunctionEntry, BlockPack, std::borrow::Cow<'_, [u8]>)>, String> {
        match self {
            Self::Image(page) => Ok(page.function(sym, family, probes)?.map(|(entry, pack, proof)| (entry, pack, proof.into()))),
            Self::Store(store) => Ok(store.function(sym).map(|(entry, pack, proof)| (entry, pack, proof.into()))),
        }
    }
}

struct Page {
    source: Source,
    key: Id,
    app: Id,
    // A verified descriptor and all its transitive edges enter the
    // receiving dictionary and the walk together. Different pages may
    // carry different initializers for a storage id, so cache per page.
    installed: FxHashSet<Id>,
    hits: usize,
    empty_waves: u8,
    probes: Option<pool_source::Probes>,
    ahead: Ahead,
}

/// An image verified in one pass over all workers, as the walk reaches it in many rounds too
/// narrow to share out: the app's own last one, or another's that keeps giving bodies.
enum Ahead {
    Off,
    Due,
    Read { winners: Vec<Winners>, at: crate::conc::MemoMap<Id, (u32, u32)>, table: Table },
}

/// The scope of each symbol in the receiving graph, whichever page names it.
type Scopes = crate::conc::MemoMap<Id, pool_dag::Scope>;

struct Query {
    /// Only a build in full will do: neither a bounded one nor a cold O1 body (jit aot_class.rs).
    full: bool,
    index: usize,
    slot: u32,
    sym: Id,
    family: Id,
    mode: LoweringMode,
    krate: Id,
}

impl Query {
    fn takes(&self, v: &TierVerdict) -> bool {
        v.mode == self.mode && !(self.full && v.rank < TierRank::O3Full)
    }
}

/// A verified body. Its edges are numbers of its pass ([`Numbers`]), in one list with those of
/// all bodies that its worker verified: the owner has no small lists to free.
struct Winner {
    body: Packed,
    head: BlockPack,
    refs: std::ops::Range<usize>,
    inputs: std::ops::Range<usize>,
    calls: std::ops::Range<usize>,
    proofs: std::ops::Range<usize>,
}

/// The bodies one worker read ahead, until they are adopted, and their edges.
struct Winners {
    bodies: Vec<Option<Winner>>,
    edges: Vec<u32>,
}

/// Bodies name the same few hundred thousand keys millions of times. The workers of
/// a pass hash each mention once and number the keys. The owner goes by number, and
/// settles a key where the first committed body names it. Numbers differ between
/// runs, so nothing may be ordered by them.
struct Numbers {
    ids: crate::conc::MemoMap<Id, u32>,
    next: std::sync::atomic::AtomicU32,
    /// The types of the keys that the workers compared.
    types: Spellings,
}

impl Numbers {
    fn new(bodies: usize) -> Self {
        let bits = (bodies * 4).max(1).ilog2();
        Self { ids: crate::conc::MemoMap::with_bits(bits.clamp(8, 20)), next: Default::default(),
            types: Spellings::with_bits(bits.clamp(8, 16)) }
    }

    /// The number of `key`, and whether it is a new one. Two workers that race for a key
    /// agree on one number and leave the other unused.
    fn of(&self, key: Id) -> (u32, bool) {
        if let Some(n) = self.ids.get(&key) { return (n, false); }
        let new = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let n = self.ids.insert_first(key, new);
        (n, n == new)
    }
}

/// A type as a worker encodes it, and what the owner checks before it takes the bytes.
struct Spelling {
    bytes: TyBytes,
    defs: Vec<DefId>,
    /// Each closure, and whether the worker knew it for a coroutine. That set can still grow.
    closures: Vec<(pool_bind::ClosureSite, bool)>,
}

impl Spelling {
    /// Whether the type checker still knows the same closures for coroutines.
    fn is_current(&self, u: &Unit) -> bool {
        self.closures.iter().all(|(site, coroutine)| u.tcx.coroutines.contains(&site.at) == *coroutine)
    }
}

type Spellings = crate::conc::MemoMap<TyId, Arc<Spelling>>;

/// A leaf symbol and the key a worker decoded from it.
struct Leaf {
    source: SymRef,
    key: FnKey,
    /// The key encodes to this symbol again, but for what a [`Spelling`] leaves open.
    spelled: bool,
}

/// What a worker can work out about a key without changing the receiving image.
enum Ready {
    Instance(Leaf, pool_dag::Scope),
    /// Glue or a shim.
    Leaf(Leaf, Option<pool_dag::Scope>),
    /// A drop plan, which the owner decodes itself, or a leaf no worker could decode.
    Symbol(SymRef, Option<pool_dag::Scope>),
    /// A closure, and the number of the symbol it belongs to.
    Closure(SymRef, pool_bind::ClosureSite, u32),
    /// A plain twin, by the number of the symbol it belongs to.
    Plain(u32),
    Data(Box<Result<Initializer, String>>),
    Descriptor(Box<Described>),
}

impl Ready {
    /// The symbol that the worker looked up.
    fn source(&self) -> Option<SymRef> {
        match self {
            Self::Instance(leaf, _) | Self::Leaf(leaf, _) => Some(leaf.source),
            Self::Symbol(r, _) | Self::Closure(r, ..) => Some(*r),
            Self::Plain(_) | Self::Data(_) | Self::Descriptor(_) => None,
        }
    }
}

/// A key, in the worker that numbered it.
struct Named {
    number: u32,
    key: Id,
    ready: Option<Ready>,
    /// No descriptor has this key.
    code: bool,
}

type OpenPack = std::sync::OnceLock<Result<(BlockPack, pool_pack::DetachedPack), String>>;

struct Reader {
    pin: Lease,
    packs: FxHashMap<FileId16, OpenPack>,
    /// The line tables of the packs a forced build compared a body with, None where unreadable.
    lines: std::sync::Mutex<FxHashMap<FileId16, Option<Arc<relax_pool_wire::lines::PackLines>>>>,
}

impl Reader {
    /// Whether `body`'s lines are the ones stored for it at `loc`, in the pack `head` names.
    fn same_lines(&self, head: BlockPack, loc: &relax_pool_wire::FrameLocator, body: &record::FnRecord<'_>) -> Option<bool> {
        let pack = self.open(head).ok()?;
        let lines = self.lines.lock().unwrap_or_else(|e| e.into_inner()).entry(loc.pack_id)
            .or_insert_with(|| pack.lines(&NeverCancel).ok().map(Arc::new)).clone()?;
        let stored = lines.function(pack.directory().ordinal(loc).ok()?, &body.object_id, body.target_arch, body.text_len).ok()?;
        Some(stored.encode(body.target_arch, body.text_len).ok()? == body.diag.lines())
    }

    fn open(&self, head: BlockPack) -> Result<&pool_pack::DetachedPack, String> {
        let id = head.entry.pack_id;
        let (old, pack) = self.packs.get(&id).ok_or("unlisted pack")?.get_or_init(|| {
            let (pool, lease) = self.pin.backend();
            // The generation lease protects the immutable file. Keep its
            // mapping, without one open file descriptor per adopted pack.
            let file = PoolFile { kind: PoolFileKind::Pack, id };
            let handle = pool.pin_file(lease, file).map_err(|e| e.to_string())?;
            let len = handle.metadata().map_err(|e| e.to_string())?.len();
            if len != head.entry.file_len || len > isize::MAX as u64 { return Err("invalid pack length".into()); }
            let read: crate::cache::pool_live::ReadFile = if let Some((Some(map), _)) = crate::pack::map_range(&handle, 0, len as usize) {
                Box::new(move |f, off, out| {
                    if f != file { return Err(relax_pool_wire::PoolError::NotFound); }
                    let end = relax_pool_wire::checked_range(off, out.len() as u64, len, "pool read")?;
                    out.copy_from_slice(&map[off as usize..end as usize]);
                    Ok(())
                })
            } else {
                pool.detach(lease, &[file]).map_err(|e| e.to_string())?
            };
            let pack = pool_pack::DetachedPack::open(head, read, &NeverCancel).map_err(|e| e.to_string())?;
            Ok((head, pack))
        }).as_ref().map_err(Clone::clone)?;
        if old != &head { return Err("conflicting pack header".into()); }
        Ok(pack)
    }
}

#[derive(Default)]
struct Times {
    open: std::time::Duration,
    families: std::time::Duration,
    verify: std::time::Duration,
    bind: std::time::Duration,
}

/// The image a walk's first round reads whole, with its dictionary decoded, before the
/// receiving program is measured.
pub(super) struct FirstImage {
    pin: Lease,
    entry: PageEntry,
    source: pool_source::Source,
}

/// The row of a [`FirstImage`] in the generation that `pin` holds.
pub(in crate::cache) struct FirstEntry {
    pin: Lease,
    entry: PageEntry,
}

impl FirstImage {
    fn find(publisher: Arc<PoolPublisher<DesktopPool>>, key: &AppKey) -> Result<Option<FirstEntry>, String> {
        let Some(pin) = Lease::pin(publisher).map_err(|e| e.to_string())? else { return Ok(None) };
        let tuple = pin.selector().current;
        let root = pool_pack::read_root(&pin, &pin, tuple, &NeverCancel).map_err(|e| e.to_string())?;
        if !pool_index::is_paged(&root) { return Ok(None); }
        let catalog = Catalog::decode(&root, tuple, &pool_pack::WireSha).map_err(|e| e.to_string())?;
        let entry = pool_source::first_image(catalog.pages(), key).map_err(|e| e.to_string())?;
        Ok(entry.map(|entry| FirstEntry { pin, entry }))
    }

    fn open(FirstEntry { pin, entry }: FirstEntry) -> Result<Option<Self>, String> {
        let _slot = crate::zone_alloc::slots();
        let Some(source) = pool_source::Source::open_if(&pin, &entry, |_| true)? else { return Ok(None) };
        source.directory()?;
        Ok(Some(Self { pin, entry, source }))
    }

    /// The source of `entry` under `pin`, when both are the ones opened here.
    fn take(self, pin: &Lease, entry: &PageEntry, current: &AppSeal) -> Option<pool_source::Source> {
        (self.pin.selector().current == pin.selector().current && self.entry == *entry
            && pool_source::compatible(&self.source.seal, current)).then_some(self.source)
    }
}

pub(super) struct Reuse {
    times: Times,
    reader: Reader,
    pages: Vec<Page>,
    prior: Option<PageEntry>,
    // A forced build compiles every body and can retain only byte-identical output.
    bindings: Option<pool_bind::PrecompileBindings>,
    hits: FxHashMap<Id, usize>,
    rejected: BTreeMap<String, usize>,
    scopes: Scopes,
}

impl Reuse {
    fn open(publisher: Arc<PoolPublisher<DesktopPool>>, recorder: &PoolRecorder, u: &Unit, force: bool,
        base: &mut pool_index::InstallBase, resume_count: &mut Option<usize>, index: &mut pool_identity::DefPathIndex, first: Option<FirstImage>) -> Result<Option<Self>, String> {
        let start = std::time::Instant::now();
        let Some(pin) = Lease::pin(publisher).map_err(|e| e.to_string())? else { return Ok(None) };
        let tuple = pin.selector().current;
        base.generation = tuple.generation;
        let root = pool_pack::read_root(&pin, &pin, tuple, &NeverCancel).map_err(|e| e.to_string())?;
        if !pool_index::is_paged(&root) { return Ok(None); }
        let catalog = Catalog::decode(&root, tuple, &pool_pack::WireSha).map_err(|e| e.to_string())?;
        let current = &recorder.seal;
        let (mut entries, mut prior) = pool_source::candidates(catalog.pages(), current, force).map_err(|e| e.to_string())?;
        if entries.is_empty() { return Ok(None); }
        let verbose = u.session.options.verbose;
        // The first round reads all of the app's own image. An app without one reads the latest
        // image of another app in the same way: they share the std crates at least.
        let whole = entries.iter().find(|e| !force && e.kind == PageKind::Image).map(|e| e.key);
        let first = Mutex::new(first);
        let open = |entry: &PageEntry| -> Result<Option<Page>, String> {
            let _slot = crate::zone_alloc::slots();
            if entry.kind == PageKind::Image {
                let first = if whole == Some(entry.key) { first.lock().unwrap_or_else(|e| e.into_inner()).take() } else { None };
                let page = Page::open_image(&pin, entry, recorder, verbose, first);
                if whole != Some(entry.key) { return Ok(page); }
                // Decode its dictionary while the receiver's index is made.
                return Ok(page.map(|p| { let _ = p.source.definitions(); Page { ahead: Ahead::Due, ..p } }));
            }
            let Some(graph) = &recorder.graph else { return Ok(None) };
            let accept = |seal: &AppSeal, journaled: Id|
                seal.key == current.key && pool_source::compatible(seal, current) && journaled == graph.global;
            match checkpoint::Resume::open(&pin, entry, accept) {
                Ok(Some(store)) => {
                    let app = TargetFacts::new(&store.seal, store.seal.abi)?.environment;
                    Ok(Some(Page { source: Source::Store(Box::new(store)), key: entry.key.app_id_digest,
                        app, installed: FxHashSet::default(), hits: 0, empty_waves: 0, probes: None, ahead: Ahead::Off }))
                }
                Ok(None) => Ok(None),
                Err(why) => {
                    eprintln!("relax precompile: ignoring unusable checkpoint: {why}");
                    Ok(None)
                }
            }
        };
        // Open independent sources alongside the receiver index. Join in
        // priority order so scheduling never affects which body wins.
        let (mut pages, bindings) = crate::pool::scope(|scope| {
            let jobs: Vec<_> = entries.iter().map(|entry| scope.spawn(|| open(entry))).collect();
            let bindings = if force { None } else {
                Some(pool_bind::PrecompileBindings::new(u, &recorder.crates, &recorder.anchors, index)?)
            };
            let mut pages = Vec::new();
            for job in jobs {
                if let Some(page) = job.join().map_err(|_| "adoption catalog worker failed")?? { pages.push(page); }
            }
            Ok::<_, String>((pages, bindings))
        })?;
        // An exact journal sets the replacement floor even if this walk
        // cannot adopt it. An unreadable prefix has unknown length.
        if entries.iter().any(|e| e.kind == PageKind::Store && Some(e.seal) == pool_index::seal_id(current).ok()) {
            *resume_count = pages.iter().find_map(|p| match &p.source {
                Source::Store(store) if store.seal == *current => Some(store.len()),
                _ => None,
            });
            if force {
                pages.retain(|p| matches!(p.source, Source::Image(_)));
                entries.retain(|e| e.kind == PageKind::Image);
            }
        }
        let mut packs = FxHashMap::default();
        for entry in entries.iter().chain(prior.iter()) {
            for pack in catalog.page_packs(entry) {
                packs.entry(pack.map_err(|e| e.to_string())?.pack_id).or_insert_with(OpenPack::new);
            }
        }
        if pages.is_empty() {
            if let Some(entry) = prior.take() { pages.extend(open(&entry)?); }
            if pages.is_empty() { return Ok(None); }
        }
        let times = Times { open: start.elapsed(), ..Default::default() };
        Ok(Some(Self { times, reader: Reader { pin, packs, lines: Default::default() }, pages, prior, bindings,
            hits: FxHashMap::default(), rejected: BTreeMap::new(), scopes: Scopes::with_bits(16) }))
    }

    pub(super) fn pin(&self) -> Lease { self.reader.pin.clone() }

    pub(super) fn checks_identical(&self) -> bool { self.bindings.is_none() }

    /// A forced compile bypasses adoption. When the newly verified bytes
    /// already exist, retain their location without writing a duplicate.
    pub(super) fn identical(&self, body: &CapturedFn) -> Option<(Packed, BlockPack)> {
        if !self.checks_identical() { return None; }
        let source = &self.pages.first()?.source;
        let (entry, head, _) = source.function(body.sym, body.family, None).ok()??;
        if entry.object_id != body.object_id { return None; }
        let bytes = self.reader.open(head).ok()?.bytes(&entry.locator, entry.object_id, RecordKind::Fn, &NeverCancel).ok()?;
        let own = body.stamped().ok()?;
        // The bytes may be stored under another identity. This gives the record its own back.
        let record = record::StampedFnRecord::decode_as(&bytes, entry.object_id, entry.fn_code_key, entry.cert_digest, pool_cert::sha).ok()?;
        if record != own.without_lines() || !self.reader.same_lines(head, &entry.locator, &own.body)? { return None; }
        let proof = body.certificate().ok()?;
        let mut packed = Packed::new(body.sym, &record.body, &proof, entry.locator).ok()?;
        packed.published = true;
        (packed.entry == entry).then_some((packed, head))
    }

    pub(super) fn retain_initializers(&self, names: &Names, stream: &mut Stream) {
        if !self.checks_identical() { return; }
        let Some(Page { source: Source::Image(source), .. }) = self.pages.first() else { return };
        for (id, original) in names.images.records() {
            let Ok(Some((entry, head, digest, _))) = source.data(id) else { continue };
            let Ok(pack) = self.reader.open(head) else { continue };
            let Ok(bytes) = pack.bytes(&entry.locator, id, RecordKind::Data, &NeverCancel) else { continue };
            if bytes[..] != *original || record::DataRecord::decode_verified_parts(&bytes, digest, pool_cert::sha).is_err() { continue; }
            stream.placed.heads.insert(head.entry.pack_id, head);
            stream.placed.data.insert(id, (entry, digest));
        }
    }

    pub(super) fn report(reuse: Option<&Self>, arena: &SymArena, slots: impl Iterator<Item = SymRef>) {
        if let Some(reuse) = reuse {
            let t = &reuse.times;
            eprintln!("pool reuse ms open {}, families {}, verify {}, bind {}",
                t.open.as_millis(), t.families.as_millis(), t.verify.as_millis(), t.bind.as_millis());
            for p in &reuse.pages {
                if let Some(stats) = &p.probes {
                    eprintln!("pool reuse source={:?} hits={} absent={} revised={} inactive={}",
                        p.key, p.hits, stats.absent, stats.revised, stats.inactive);
                } else {
                    eprintln!("pool reuse source={:?} hits={}", p.key, p.hits);
                }
            }
            for (why, count) in &reuse.rejected { eprintln!("pool reuse refused {count}: {why}"); }
        }
        let mut totals: FxHashMap<Id, usize> = FxHashMap::default();
        for r in slots {
            if arena.alias(r).is_none() { *totals.entry(arena.krate(r)).or_default() += 1; }
        }
        let mut totals: Vec<_> = totals.into_iter().collect();
        totals.sort_unstable_by_key(|&(id, _)| id);
        for (krate, n) in totals {
            let count = reuse.and_then(|r| r.hits.get(&krate)).copied().unwrap_or(0);
            eprintln!("pool reuse crate={krate:?} hits={count} total={n}");
        }
    }
}

/// A descriptor of a source page, checked against the receiving program.
struct Described {
    desc: Desc,
    /// The code it is a thunk or a tier record of.
    code: Option<u32>,
    /// The number of its storage, once it has one.
    storage: Option<u32>,
    definition: Option<(Id, Arc<[u8]>)>,
    file: Option<(u32, Id)>,
}

impl Described {
    /// Nothing here depends on what was adopted before, so any thread may find it out.
    fn new(desc: &Desc, defs: &FxHashMap<Id, Arc<[u8]>>, recorder: &PoolRecorder, u: &Unit,
        bindings: &pool_bind::PrecompileBindings, number: &mut dyn FnMut(Id) -> u32) -> Result<Self, String> {
        let mut file = None;
        let definition = match desc {
            Desc::Foreign(i) | Desc::Missing(i) => {
                let path = defs.get(&i.def).ok_or("missing import definition")?;
                if !bindings.import(u, path, i) { return Err("unresolved import declaration".into()); }
                let function = i.kind == pool_data::ImportKind::Function;
                if pool_dag::import_policy(&recorder.exports, &recorder.optional, &i.name, function) != Some(i.policy)
                    || pool_import_abi(recorder.facts.abi, i.def, &i.name, function) != i.abi {
                    return Err("unavailable import".into());
                }
                Some(i.def)
            }
            Desc::ThreadLocal(t) => {
                if t.form != pool_data::TlsForm::Block || t.key != crate::jit::pool_link::tls_key_of(u).0
                    || t.slow != pool_rt_abi(recorder.facts.abi, "tls_slow") {
                    return Err("incompatible thread-local access".into());
                }
                Some(t.def)
            }
            Desc::Static(s) | Desc::StaticAddr(s) => Some(*s),
            Desc::Site { file: id, .. } => {
                file = Some((bindings.site_file(*id).ok_or("source site moved")?, *id));
                None
            }
            _ => None,
        };
        let definition = match definition {
            Some(d) => Some((d, defs.get(&d).ok_or("missing source definition")?.clone())),
            None => None,
        };
        if let (Some((d, bytes)), Desc::ThreadLocal(_) | Desc::Static(_) | Desc::StaticAddr(_)) = (&definition, desc) {
            let logical = DefPathId::namespace(bytes).ok_or("missing static namespace")?;
            let text = bindings.text(&recorder.texts, &u.prog, bytes);
            let scope = recorder.graph.as_ref().and_then(|g| g.storage(logical, text)).ok_or("missing static inputs")?;
            let (domain, def, storage): (&[u8], _, _) = match desc {
                Desc::ThreadLocal(t) => (b"relax-target-tls-v2", t.def, t.initializer),
                _ => (b"relax-target-static-v2", pool_pack::digest(bytes), *d),
            };
            if pool_cert::key_of(domain, &[&def.0, &scope.env.0]) != storage {
                return Err("static initializer changed".into());
            }
        }
        let code = match desc { Desc::Thunk(s) | Desc::TierRec { slot: s, .. } => Some(number(*s)), _ => None };
        Ok(Self { desc: desc.clone(), code, storage: None, definition, file })
    }
}

struct Initializer {
    image: Image,
    /// What it points to, after the function a vtable is made for.
    refs: Vec<u32>,
    entry: DataEntry,
    pack: BlockPack,
    digest: Id,
}

impl Initializer {
    fn read(source: &pool_source::Source, reader: &Reader, id: Id, frames: &mut pool_pack::Frames,
        number: &mut dyn FnMut(Id) -> u32) -> Result<Self, String> {
        let (entry, pack, digest, metadata) = source.data(id)?.ok_or("missing adopted initializer")?;
        let bytes = reader.open(pack)?.bytes_from(&entry.locator, id, RecordKind::Data, &NeverCancel, frames).map_err(|e| e.to_string())?;
        let record = record::DataRecord::decode_verified_parts(&bytes, digest, pool_cert::sha).map_err(|e| e.to_string())?;
        let mut meta = pool_data::DataMeta::decode(metadata, &record).map_err(|e| e.to_string())?;
        let kind = pool_pack::index_data_kind(record.kind, meta.owner == pool_data::Owner::Static).map_err(|e| e.to_string())?;
        if (record.data_id, record.size, u64::from(record.align), kind) != (id, entry.size, entry.align, entry.kind) {
            return Err("adopted data layout".into());
        }
        let mut refs = Vec::with_capacity(record.syms.len() + 1);
        if let Some(vtable) = &mut meta.vtable {
            // The makers here are the source app's. Those this image takes over come with their
            // bodies, whose proofs name every table they make.
            vtable.makers.clear();
            refs.push(number(vtable.made));
        }
        refs.extend(record.syms.iter().filter(|s| *s != record::SELF_SYM).map(&mut *number));
        Ok(Self { image: Image { bytes: bytes.into_owned(), meta }, refs, entry, pack, digest })
    }
}

/// One verification worker's share of a pass.
#[derive(Default)]
struct Part {
    results: Vec<Result<Option<Winner>, String>>,
    probes: pool_source::Probes,
    /// The keys this worker numbered.
    named: Vec<Named>,
    edges: Vec<u32>,
    frames: pool_pack::Frames,
}

impl Part {
    /// Number the keys that a body names, and list them.
    fn list(&mut self, numbers: &Numbers, keys: impl Iterator<Item = Id>) -> std::ops::Range<usize> {
        let start = self.edges.len();
        for key in keys {
            let number = self.number(numbers, key);
            self.edges.push(number);
        }
        start..self.edges.len()
    }

    fn number(&mut self, numbers: &Numbers, key: Id) -> u32 { Self::enter(&mut self.named, numbers, key) }

    fn enter(named: &mut Vec<Named>, numbers: &Numbers, key: Id) -> u32 {
        let (number, new) = numbers.of(key);
        if new { named.push(Named { number, key, ready: None, code: false }); }
        number
    }

    /// Get the keys from `at` on ready for the owner, with all that their descriptors lead to.
    fn prepare(&mut self, mut at: usize, numbers: &Numbers, page: &Page, reader: &Reader, recorder: &PoolRecorder, names: &Names,
        scopes: &Scopes, bindings: &pool_bind::PrecompileBindings, u: &Unit) {
        // Without a hit there is nothing to prepare, and no reason to open the dictionary.
        if at >= self.named.len() { return; }
        let (Ok(arena), Some(graph)) = (page.source.arena(), &recorder.graph) else { return };
        let Ok((descriptors, defs)) = page.source.definitions() else { return };
        let texts = |path: &[u8]| bindings.text(&recorder.texts, &u.prog, path);
        let mut decode = bindings.worker();
        let mut speller = Speller { recorder, index: names.index.as_ref(), bindings, types: &numbers.types,
            crates: Default::default(), writes: Vec::new(), spare: Vec::new(), defs: Vec::new(), closures: Vec::new() };
        while let Some(&Named { key, ref ready, .. }) = self.named.get(at) {
            at += 1;
            if ready.is_some() || bindings.confirmed(&key).is_some() { continue; }
            let Some(desc) = descriptors.get(&key) else {
                self.named[at - 1].code = true;
                let Some(r) = arena.lookup(&key) else { continue };
                let node = arena.node(r);
                // (an alias, a coroutine and a rare twin take the owner's path as they are)
                if !node.has_code() || matches!(node, Node::Coroutine(_) | Node::Sandbox { .. } | Node::Ctfe { .. }) { continue; }
                let prepared = decode(u, arena, r);
                self.named[at - 1].ready = match (node, prepared) {
                    (Node::Plain { base }, _) => Some(Ready::Plain(self.number(numbers, arena.sym(*base)))),
                    (Node::Closure { owner, .. }, Some(pool_bind::Prepared::Closure(site))) =>
                        Some(Ready::Closure(r, site, self.number(numbers, arena.sym(*owner)))),
                    (Node::Closure { .. }, _) => None,
                    (node, prepared) => {
                        let scope = Page::scope(graph, arena, names, scopes, key, &texts);
                        let leaf = match prepared {
                            Some(pool_bind::Prepared::Key(key)) => Some(Leaf { source: r, spelled: names_leaf(&mut speller, u, arena, r, &key), key }),
                            _ => None,
                        };
                        match (node, leaf) {
                            (Node::Instance { .. }, leaf) => leaf.zip(scope).map(|(leaf, scope)| Ready::Instance(leaf, scope)),
                            (_, Some(leaf)) => Some(Ready::Leaf(leaf, scope)),
                            (_, None) => Some(Ready::Symbol(r, scope)),
                        }
                    }
                };
                continue;
            };
            if page.installed.contains(&key) { continue; }
            let Self { named, frames, .. } = &mut *self;
            let mut number = |key| Self::enter(named, numbers, key);
            // The owner looks again at one that is refused, for the reason.
            let Ok(mut found) = Described::new(desc, defs, recorder, u, bindings, &mut number) else { continue };
            if let Some(id) = desc.storage() {
                let (n, new) = numbers.of(id);
                found.storage = Some(n);
                if new {
                    let ready = match &page.source {
                        Source::Image(source) => Some(Ready::Data(Box::new(Initializer::read(source, reader, id, frames, &mut number)))),
                        Source::Store(_) => None,
                    };
                    named.push(Named { number: n, key: id, ready, code: false });
                }
            }
            self.named[at - 1].ready = Some(Ready::Descriptor(Box::new(found)));
        }
    }
}

/// What the owner has checked in a pass, once for all symbols that name it.
#[derive(Default)]
struct Checked {
    /// The crate and canonical path of each definition.
    paths: FxHashMap<DefId, (Id, Arc<[u8]>)>,
    /// The definitions, by index, that the receiver has.
    defined: Column,
    /// The types, by index, whose [`Spelling`] is the receiver's own for good.
    spelled: Column,
    /// Those whose [`Spelling`] can go stale.
    closures: FxHashMap<TyId, Arc<Spelling>>,
    /// The leaves the owner had to compare itself.
    #[cfg(test)]
    compared: Vec<pool_symbols::SymTag>,
}

/// A set of the dense numbers that the compiler gives definitions and types.
#[derive(Default)]
struct Column(Vec<bool>);

impl Column {
    fn has(&self, i: u32) -> bool { self.0.get(i as usize).is_some_and(|&b| b) }

    fn insert(&mut self, i: u32) {
        let i = i as usize;
        if i >= self.0.len() { self.0.resize(i + 1, false); }
        self.0[i] = true;
    }
}

/// The keys of a pass, for the owner. What it settles about a key, in the columns below,
/// never changes back while the pass lasts.
struct Table {
    numbers: Numbers,
    /// The last one holds what the owner numbered itself.
    named: Vec<Vec<Named>>,
    /// Where `named` has each number.
    at: Vec<(u32, u32)>,
    /// The receiving slot, once confirmed.
    slots: Vec<u32>,
    settled: Vec<u8>,
    checked: Checked,
    frames: pool_pack::Frames,
}

impl Table {
    const UNBOUND: u32 = u32::MAX;
    /// No descriptor has this key: it names code.
    const CODE: u8 = 1;
    const INSTALLED: u8 = 2;
    /// The receiving dictionary has its scope.
    const SCOPED: u8 = 4;
    /// The body being committed brings this descriptor, or the initializer of this storage.
    /// These two alone are taken back when the body is refused.
    const FRESH: u8 = 8;
    const FRESH_DATA: u8 = 16;
    /// The initializer of this page is placed under this storage.
    const PLACED: u8 = 32;

    fn new(numbers: Numbers, mut named: Vec<Vec<Named>>) -> Self {
        named.push(Vec::new());
        let n = numbers.next.load(std::sync::atomic::Ordering::Relaxed) as usize;
        let (mut at, mut settled) = (vec![(u32::MAX, u32::MAX); n], vec![0; n]);
        for (part, keys) in named.iter().enumerate() {
            for (i, key) in keys.iter().enumerate() {
                at[key.number as usize] = (part as u32, i as u32);
                if key.code { settled[key.number as usize] = Self::CODE; }
            }
        }
        Self { numbers, named, at, slots: vec![Self::UNBOUND; n], settled, checked: Default::default(), frames: Default::default() }
    }

    /// Room for all that the bodies of the pass can bring, so that no table grows step by step.
    fn reserve(&self, page: &mut Page, names: &mut Names, stream: &mut Stream, bindings: &mut pool_bind::PrecompileBindings) {
        let (mut symbols, mut descriptors, mut data) = (0, 0, 0);
        for key in self.named.iter().flatten() {
            match key.ready {
                Some(Ready::Descriptor(_)) => descriptors += 1,
                Some(Ready::Data(_)) => data += 1,
                _ => symbols += 1,
            }
        }
        page.installed.reserve(descriptors);
        names.symbols.pending.reserve(descriptors);
        names.images.pending.reserve(data);
        stream.placed.data.reserve(data);
        names.arena.reserve(symbols);
        bindings.reserve(symbols);
    }

    fn number(&mut self, key: Id) -> u32 {
        let (number, new) = self.numbers.of(key);
        if new {
            debug_assert_eq!(number as usize, self.at.len());
            let part = self.named.len() - 1;
            self.at.push((part as u32, self.named[part].len() as u32));
            self.slots.push(Self::UNBOUND);
            self.settled.push(0);
            self.named[part].push(Named { number, key, ready: None, code: false });
        }
        number
    }

    fn named(&mut self, number: u32) -> &mut Named {
        let (part, i) = self.at[number as usize];
        &mut self.named[part as usize][i as usize]
    }

    fn settle(&mut self, number: u32, what: u8) { self.settled[number as usize] |= what; }

    fn confirmed(&mut self, number: u32, bindings: &pool_bind::PrecompileBindings) -> Option<u32> {
        let known = self.slots[number as usize];
        if known != Self::UNBOUND { return Some(known); }
        let slot = bindings.confirmed(&self.named(number).key)?;
        self.slots[number as usize] = slot;
        Some(slot)
    }

    fn initializer(&mut self, source: &pool_source::Source, reader: &Reader, number: u32) -> Result<Initializer, String> {
        let Named { key, ready, .. } = self.named(number);
        if let Some(Ready::Data(data)) = ready.take_if(|r| matches!(r, Ready::Data(_))) { return *data; }
        let (id, mut frames) = (*key, std::mem::take(&mut self.frames));
        let data = Initializer::read(source, reader, id, &mut frames, &mut |key| self.number(key));
        self.frames = frames;
        data
    }

    /// The descriptor `desc` of the page, which has this number, as a worker or the owner checks it.
    fn described(&mut self, number: u32, desc: &Desc, defs: &FxHashMap<Id, Arc<[u8]>>, recorder: &PoolRecorder, u: &Unit,
        bindings: &pool_bind::PrecompileBindings) -> Result<Described, String> {
        if let Some(Ready::Descriptor(found)) = self.named(number).ready.take_if(|r| matches!(r, Ready::Descriptor(_))) { return Ok(*found); }
        let mut found = Described::new(desc, defs, recorder, u, bindings, &mut |key| self.number(key))?;
        found.storage = desc.storage().map(|id| self.number(id));
        Ok(found)
    }
}

/// All changes to the receiving image are committed together after checking
/// the record and walking the transitive data graph. A bad pack is a miss.
#[derive(Default)]
struct Edges {
    symbols: Vec<(u32, Id, Desc)>,
    defs: Vec<(Id, Arc<[u8]>)>,
    files: Vec<(u32, Id)>,
    images: Vec<(u32, Id, Image)>,
    data: Vec<(u32, DataEntry, Id, BlockPack)>,
    code: Vec<u32>,
}

impl Edges {
    fn follow(&mut self, page: &Page, reader: &Reader, recorder: &PoolRecorder, names: &Names,
        u: &Unit, bindings: &pool_bind::PrecompileBindings, refs: &[u32], inputs: &[u32],
        placed: &pool_stream::Placements, table: &mut Table) -> Result<(), String> {
        let source = &page.source;
        let mut definitions = None;
        let mut direct = refs.iter().rev();
        let mut todo = Vec::new();
        self.code.reserve(refs.len() + inputs.len());
        self.code.extend(inputs);
        while let Some(number) = todo.pop().or_else(|| direct.next().copied()) {
            let settled = table.settled[number as usize];
            if settled & Table::CODE != 0 { self.code.push(number); }
            if settled & (Table::CODE | Table::INSTALLED | Table::FRESH) != 0 { continue; }
            let (descriptors, defs) = match definitions {
                Some(known) => known,
                None => *definitions.insert(source.definitions()?),
            };
            let key = table.named(number).key;
            let Some(desc) = descriptors.get(&key) else {
                table.settle(number, Table::CODE);
                self.code.push(number);
                continue;
            };
            // What a page installed, the receiver has.
            if let Some(old) = names.symbols.get(&key).map_err(|e| e.to_string())?.as_deref() {
                if page.installed.contains(&key) {
                    table.settle(number, Table::INSTALLED);
                    continue;
                }
                if old != desc { return Err("symbol changed".into()); }
            }
            let Described { desc, code, storage, definition, file } = table.described(number, desc, defs, recorder, u, bindings)?;
            table.settle(number, Table::FRESH);
            self.symbols.push((number, key, desc));
            self.code.extend(code);
            self.files.extend(file);
            if let Some((d, bytes)) = definition {
                match names.defs.get(&d) {
                    Some(known) => if *known != bytes { return Err("source definition changed".into()); },
                    None => self.defs.push((d, bytes)),
                }
            }
            let Some(place) = storage else { continue };
            if table.settled[place as usize] & (Table::FRESH_DATA | Table::PLACED) != 0 { continue; }
            let id = table.named(place).key;
            let Source::Image(source) = source else {
                let Source::Store(store) = source else { unreachable!() };
                let image = store.images.get(&id).ok_or("missing checkpoint initializer")?;
                if let Some(old) = names.images.bytes(&id) {
                    if old != image.bytes { return Err("conflicting checkpoint initializer".into()); }
                    continue;
                }
                let mut image = image.clone();
                let r = record::DataRecord::decode(&image.bytes).map_err(|e| e.to_string())?;
                if let Some(vtable) = &mut image.meta.vtable {
                    // (as in `Initializer::read`)
                    vtable.makers.clear();
                    todo.push(table.number(vtable.made));
                }
                todo.extend(r.syms.iter().filter(|s| *s != record::SELF_SYM).map(|s| table.number(s)));
                table.settle(place, Table::FRESH_DATA);
                self.images.push((place, id, image));
                continue;
            };
            if let Some((_, prior)) = placed.data.get(&id) {
                let (_, _, digest, _) = source.data(id)?.ok_or("missing adopted initializer")?;
                if *prior != digest { return Err("conflicting initializer digest".into()); }
                table.settle(place, Table::PLACED);
                continue;
            }
            let Initializer { image, refs, entry, pack, digest } = table.initializer(source, reader, place)?;
            // The compiler or a checkpoint can reach this initializer
            // first. Retain the proven location in either discovery order.
            if let Some(old) = names.images.get(&id).map_err(|e| e.to_string())? {
                if old.bytes != image.bytes || old.meta.layout != image.meta.layout { return Err("conflicting initializer".into()); }
                self.data.push((place, entry, digest, pack));
                continue;
            }
            todo.extend(refs);
            table.settle(place, Table::FRESH_DATA);
            self.images.push((place, id, image));
            self.data.push((place, entry, digest, pack));
        }
        Ok(())
    }

    /// The body is refused, and with it all that it brings.
    fn withdraw(&self, table: &mut Table) {
        for &(number, ..) in &self.symbols { table.settled[number as usize] &= !Table::FRESH; }
        for &(number, ..) in &self.images { table.settled[number as usize] &= !Table::FRESH_DATA; }
    }

    fn install(&mut self, page: &mut Page, names: &mut Names, stream: &mut Stream, table: &mut Table) {
        for (number, key, desc) in self.symbols.drain(..) {
            table.settle(number, Table::INSTALLED);
            page.installed.insert(key);
            names.symbols.pending.insert(key, desc);
        }
        names.defs.extend(self.defs.drain(..));
        names.files.extend(self.files.drain(..).map(|(file, id)| (file, Some(id))));
        for (number, id, image) in self.images.drain(..) {
            table.settled[number as usize] &= !Table::FRESH_DATA;
            names.images.pending.insert(id, image);
        }
        for (number, row, digest, pack) in self.data.drain(..) {
            table.settle(number, Table::PLACED);
            stream.placed.heads.insert(pack.entry.pack_id, pack);
            stream.placed.data.insert(row.data_id, (row, digest));
        }
    }
}

/// The bodies another app's image gives level by level before all of it is worth a check. A level
/// waits for its slowest worker, and the walk has dozens.
const READ_AHEAD: usize = if cfg!(test) { 4 } else { 1024 };

impl Page {
    /// Whether to check the rest of the image at once. An app that shares this much with it takes
    /// most of what their common crates have there, and the others' bodies are ruled out by key.
    fn reads_ahead(&self, wanted: usize, before: usize) -> bool {
        matches!((&self.source, &self.ahead), (Source::Image(_), Ahead::Off))
            && self.hits >= READ_AHEAD && (self.hits - before) * 2 >= wanted
    }

    fn note_wave(&mut self, current: Id, queries: usize, before: usize) {
        if self.key == current { return; }
        if self.hits != before { self.empty_waves = 0; }
        else if queries >= 256 { self.empty_waves += 1; }
    }

    fn open_image(pin: &Lease, entry: &PageEntry, recorder: &PoolRecorder, verbose: bool, first: Option<FirstImage>) -> Option<Self> {
        let ready = first.and_then(|image| image.take(pin, entry, &recorder.seal));
        let source = match ready.map_or_else(|| pool_source::Source::open(pin, entry, &recorder.seal), |source| Ok(Some(source))) {
            Ok(Some(s)) => s,
            Ok(None) => return None,
            Err(why) => {
                if verbose { eprintln!("relax precompile: skipped input page: {why}"); }
                return None;
            }
        };
        if source.lookup.global != recorder.graph.as_ref().map(|g| g.global) { return None; }
        let app = TargetFacts::new(&source.seal, source.seal.abi).ok()?.environment;
        Some(Page { source: Source::Image(Box::new(source)), key: entry.key.app_id_digest, app,
            installed: FxHashSet::default(), hits: 0, empty_waves: 0, probes: verbose.then(Default::default), ahead: Ahead::Off })
    }

    /// Workers check immutable bytes. Only the owner assigns new runtime
    /// slots and extends the walk, always in the original discovery order.
    fn check_wave(&self, reader: &Reader, recorder: &PoolRecorder, names: &Names,
        scopes: &Scopes, queries: &[Query], bindings: &pool_bind::PrecompileBindings, front: &crate::jit::FrontShared) -> Result<(Vec<Part>, Table), String> {
        // The first hit opens and verifies the dictionary in parallel.
        // Leave the workers free for it instead of blocking them on OnceLock.
        let numbers = Numbers::new(queries.len());
        let check = |part: &mut Part, queries: &[Query], until_open: bool| {
            let read = crate::jit::front_read("precompile sources");
            let Some((prog, _)) = read.live(front) else {
                part.results.extend(queries.iter().map(|_| Err("retired precompile front".into())));
                return;
            };
            let texts = |path: &[u8]| bindings.text(&recorder.texts, prog, path);
            for q in queries {
                if until_open && matches!(&self.source, Source::Image(page) if page.opened()) { break; }
                let probes = self.probes.as_ref().map(|_| &mut part.probes);
                let result = self.source.function(q.sym, q.family, probes).and_then(|candidate| {
                    let Some((entry, pack, proof)) = candidate else { return Ok(None) };
                    self.checked(reader, recorder, names, scopes, q.sym, q.family, entry, pack, &proof, &texts, &numbers, part)
                });
                part.results.push(result);
            }
            part.prepare(0, &numbers, self, reader, recorder, names, scopes, bindings, read.unit_of(front));
        };
        let mut out = vec![Part::default()];
        if matches!(&self.source, Source::Image(page) if !page.opened()) { check(&mut out[0], queries, true); }
        let queries = &queries[out[0].results.len()..];
        if !queries.is_empty() {
            let workers = crate::cache::image_workers().min(queries.len().div_ceil(64)).max(1);
            let work = |queries: &[Query]| {
                let _slot = crate::zone_alloc::slots();
                let mut part = Part::default();
                check(&mut part, queries, false);
                part
            };
            let mut chunks = queries.chunks(queries.len().div_ceil(workers));
            let first = chunks.next().unwrap_or_default();
            crate::pool::scope(|scope| {
                let work = &work;
                let jobs: Vec<_> = chunks.map(|part| scope.spawn(move || work(part))).collect();
                out.push(work(first));
                for job in jobs { out.push(job.join().map_err(|_| "adoption worker failed")?); }
                Ok::<_, String>(())
            })?;
        }
        let named = out.iter_mut().map(|p| std::mem::take(&mut p.named)).collect();
        Ok((out, Table::new(numbers, named)))
    }

    /// Verify every body whose family is what this program would give it. A body the
    /// pass leaves out is looked up again by the query that wants it, with its reason.
    fn read_ahead(&self, reader: &Reader, recorder: &PoolRecorder, names: &Names, scopes: &Scopes,
        bindings: &pool_bind::PrecompileBindings, front: &crate::jit::FrontShared) -> Result<Ahead, String> {
        let (Source::Image(page), Some(graph)) = (&self.source, &recorder.graph) else { return Ok(Ahead::Off) };
        // The app can do without this image. Leave it to the queries, which refuse body by body
        // what the damage reaches. Read, though empty, it is not tried again.
        let (arena, stored) = match self.source.arena().and_then(|arena| Ok((arena, page.stored()?))) {
            Ok(read) => read,
            Err(why) => {
                if self.probes.is_some() { eprintln!("relax precompile: input page not read ahead: {why}"); }
                return Ok(Ahead::Read { winners: Vec::new(), at: crate::conc::MemoMap::with_bits(8), table: Table::new(Numbers::new(0), Vec::new()) });
            }
        };
        let rows = &stored.order;
        const CHUNK: usize = 256;
        let next = std::sync::atomic::AtomicUsize::new(0);
        let numbers = Numbers::new(rows.len());
        let at = crate::conc::MemoMap::with_bits(16);
        let abi = recorder.facts.abi;
        let work = |worker: u32| {
            let _slot = crate::zone_alloc::slots();
            let (mut winners, mut part) = (Vec::new(), Part::default());
            let mut proof = Vec::new();
            loop {
                let lo = next.fetch_add(CHUNK, std::sync::atomic::Ordering::Relaxed);
                if lo >= rows.len() { break; }
                // Taken per chunk, so a waiting writer gets its turn.
                let read = crate::jit::front_read("precompile sources");
                let Some((prog, _)) = read.live(front) else { break };
                let texts = |path: &[u8]| bindings.text(&recorder.texts, prog, path);
                let first = part.named.len();
                for &(_, _, _, slot) in &rows[lo..rows.len().min(lo.saturating_add(CHUNK))] {
                    let Ok(row) = stored.row(slot) else { continue };
                    let (sym, family) = (row.sym, row.family);
                    let current = || {
                        let r = arena.lookup(&sym)?;
                        let own = Self::scope(graph, arena, names, scopes, sym, &texts)?.own(sym, abi)?;
                        Some(pool_cert::fn_code_key(&sym, &own, &abi, arena.mode(r)).ok()? == family)
                    };
                    if current() != Some(true) { continue; }
                    let Ok(Some((entry, pack))) = stored.function(&row, &mut proof) else { continue };
                    if let Ok(Some(w)) = self.checked(reader, recorder, names, scopes, sym, family, entry, pack, &proof, &texts, &numbers, &mut part) {
                        at.insert(sym, (worker, winners.len() as u32));
                        winners.push(Some(w));
                    }
                }
                part.prepare(first, &numbers, self, reader, recorder, names, scopes, bindings, read.unit_of(front));
            }
            (Winners { bodies: winners, edges: part.edges }, part.named)
        };
        let workers = crate::cache::image_workers().min(rows.len().div_ceil(CHUNK)).max(1);
        let parts = crate::pool::scope(|scope| {
            let work = &work;
            let jobs: Vec<_> = (1..workers).map(|i| scope.spawn(move || work(i as u32))).collect();
            let mut parts = vec![work(0)];
            for job in jobs { parts.push(job.join().map_err(|_| "adoption worker failed")?); }
            Ok::<_, String>(parts)
        })?;
        let _slot = crate::zone_alloc::slots();
        let (winners, named) = parts.into_iter().unzip();
        Ok(Ahead::Read { winners, at, table: Table::new(numbers, named) })
    }

    /// Each instance's substitutions are measured once for all reads,
    /// retained-input proofs and direct edges that name it.
    fn scope(graph: &pool_dag::Graph, arena: &SymArena, names: &Names, scopes: &Scopes, key: Id,
        texts: &dyn Fn(&[u8]) -> items::ItemText) -> Option<pool_dag::Scope> {
        if let Some(known) = names.scope(&key).or_else(|| scopes.get(&key)) { return Some(known); }
        let scope = graph.symbol(arena, arena.lookup(&key)?, texts)?;
        Some(scopes.insert_first(key, scope))
    }

    fn checked(&self, reader: &Reader, recorder: &PoolRecorder, names: &Names, scopes: &Scopes, sym: Id, family: Id,
        entry: FunctionEntry, pack: BlockPack, proof: &[u8], texts: &dyn Fn(&[u8]) -> items::ItemText,
        numbers: &Numbers, part: &mut Part) -> Result<Option<Winner>, String> {
        if entry.fn_code_key != family { return Ok(None); }
        let proof = pool_cert::StoredProof::open(proof, &entry.cert_digest).map_err(|_| "invalid adoption proof")?;
        let cert = proof.cert();
        if cert.summary_digest() != entry.dep_summary_digest { return Err("adoption summary changed".into()); }
        let graph = recorder.graph.as_ref().ok_or("unmeasured pool graph")?;
        let arena = self.source.arena()?;
        let (arch, stamp) = cert.features().ok_or("missing adoption features")?;
        let scope = graph.body(sym, cert.reads(), stamp.ir_feature_mask,
            |key| Self::scope(graph, arena, names, scopes, key, texts)).ok_or("missing input crate")?;
        let proof = proof.reproject(sym, scope, self.app, &recorder.facts).map_err(|_| "stale adoption proof")?;
        let cert = proof.cert();
        let bytes = reader.open(pack)?.bytes_from(&entry.locator, entry.object_id, RecordKind::Fn, &NeverCancel, &mut part.frames).map_err(|e| e.to_string())?;
        let stamped = record::StampedFnRecord::decode_as(&bytes, entry.object_id, family, entry.cert_digest, pool_cert::sha).map_err(|e| e.to_string())?;
        let r = stamped.body;
        if r.verdict != entry.verdict || !pool_stream::baseline_tier(r.verdict) || !r.verdict.eligible() || r.verdict.provisional
            || r.object_id != entry.object_id || r.fn_code_key != family || r.cert_digest != entry.cert_digest
            || (arch, stamp) != (r.target_arch, stamped.stamp) || !cert.matches_profile(&r)
            || !pool_runtime::host_features_current(r.target_arch, stamped.stamp)
            || (u64::from(r.abi_flags) & !recorder.seal.feature_flags) != 0 {
            return Err("stale adoption record".into());
        }
        let mut body = Packed::adopted(sym, &r, &proof, entry.locator).map_err(|e| e.to_string())?;
        body.published = matches!(self.source, Source::Image(_));
        // A direct call indexes this very symbol table. Keep its checked number
        // instead of copying and interning the target a second time.
        let first = part.edges.len();
        part.edges.extend(body.refs().map(|key| Part::enter(&mut part.named, numbers, key)));
        let refs = first..part.edges.len();
        let first = part.edges.len();
        for w in r.relocs.iter().filter(|r| matches!(r.role, RelocRole::Call | RelocRole::Body | RelocRole::Slot)) {
            let number = *part.edges[refs.clone()].get(w.local as usize).ok_or("direct call target")?;
            part.edges.push(number);
        }
        let calls = first..part.edges.len();
        let inputs = part.list(numbers, body.inputs());
        let proofs = part.list(numbers, cert.reads().iter().filter_map(pool_cert::CertRead::proof_input).filter(|key| names.scope(key).is_none()));
        Ok(Some(Winner { body, head: pack, refs, inputs, calls, proofs }))
    }
}

/// What a definition or a type encodes to, as a worker or the owner finds out.
trait Spell {
    /// The crate of `d`, or that of the glue, which no definition names.
    fn krate(&mut self, u: &Unit, d: Option<DefId>) -> Option<Id>;
    fn is_def(&mut self, u: &Unit, d: DefId, def: &DefBytes) -> bool;
    fn is_ty(&mut self, u: &Unit, ty: TyId, bytes: &TyBytes) -> bool;

    fn are_args(&mut self, u: &Unit, types: &[TyId], args: &[Arg]) -> bool {
        args.len() == types.len() && args.iter().zip(types).all(|(arg, &ty)| match arg {
            Arg::Ty(t) => self.is_ty(u, ty, t),
            Arg::Const { .. } => false,
        })
    }
}

/// Whether `key` encodes to leaf `r` of `arena`, field by field, and is of its crate.
fn names_leaf(spell: &mut impl Spell, u: &Unit, arena: &SymArena, r: SymRef, key: &FnKey) -> bool {
    has_fields(spell, u, arena.node(r), key) && spell.krate(u, leaf_defs(key)[0]) == Some(arena.krate(r))
}

fn has_fields(spell: &mut impl Spell, u: &Unit, node: &Node, key: &FnKey) -> bool {
    use crate::jit::{GLUE_CLONE, GLUE_CTOR, GLUE_DROP, GLUE_DROP_PLAN_BASE};
    use pool_symbols::ReifyReason as Reason;
    use relax_types::instance::{ReifyReason, ShimKind};
    match (key, node) {
        (FnKey::Inst(d, types), Node::Instance { def, args }) => spell.are_args(u, types, args) && spell.is_def(u, *d, def),
        (&FnKey::Glue(glue, t), node) => {
            let ty = match node {
                Node::DropGlue { ty } if glue == GLUE_DROP => ty,
                Node::CloneGlue { ty } if glue == GLUE_CLONE => ty,
                Node::CtorGlue { variant, fn_ptr } if (GLUE_CTOR..GLUE_DROP_PLAN_BASE).contains(&glue) && glue - GLUE_CTOR == *variant => fn_ptr,
                _ => return false,
            };
            spell.is_ty(u, t, ty)
        }
        (FnKey::Shim(shim), node) => {
            let (d, def, args) = match (shim.kind, node) {
                (ShimKind::VTable(d), Node::VTableShim { def, args }) => (d, def, args),
                (ShimKind::Reify(d, why), Node::ReifyShim { def, reason, args }) if *reason == match why {
                    None => Reason::Absent,
                    Some(ReifyReason::FnPtr) => Reason::FnPtr,
                    Some(ReifyReason::Vtable) => Reason::Vtable,
                } => (d, def, args),
                (ShimKind::FnPtr(d, t), Node::FnPtrShim { def, fn_ptr, args })
                | (ShimKind::FnPtrAsPtr(d, t), Node::FnPtrAsPtrShim { def, fn_ptr, args })
                | (ShimKind::FnPtrFromPtr(d, t), Node::FnPtrFromPtrShim { def, fn_ptr, args }) if spell.is_ty(u, t, fn_ptr) => (d, def, args),
                (ShimKind::ClosureOnce { call_once: d, closure: c, track_caller: tracked }, Node::ClosureOnceShim { call_once, closure, track_caller, args })
                    if tracked == *track_caller && spell.is_def(u, c, closure) => (d, call_once, args),
                _ => return false,
            };
            spell.are_args(u, &shim.args, args) && spell.is_def(u, d, def)
        }
        _ => false,
    }
}

/// A worker's encoder. It enters nothing into the receiving image.
struct Speller<'a> {
    recorder: &'a PoolRecorder,
    index: Option<&'a pool_identity::DefPathIndex>,
    bindings: &'a pool_bind::PrecompileBindings,
    types: &'a Spellings,
    crates: FxHashMap<u32, CrateLogicalId>,
    writes: Vec<TyTree>,
    spare: Vec<TyTree>,
    /// Those of the type being encoded.
    defs: Vec<DefId>,
    closures: Vec<(pool_bind::ClosureSite, bool)>,
}

impl Speller<'_> {
    fn logical(&mut self, u: &Unit, krate: u32) -> Option<CrateLogicalId> {
        Some(match self.crates.get(&krate) {
            Some(&known) => known,
            None => *self.crates.entry(krate).or_insert(self.recorder.logical(u, krate)?),
        })
    }

    fn path(&mut self, u: &Unit, d: DefId) -> Option<DefPathId> {
        let logical = self.logical(u, u.prog.def(d).krate)?;
        self.index?.path(&u.prog, logical, d).ok()
    }
}

impl IdentityEncoder for Speller<'_> {
    fn type_writes(&mut self) -> (&mut Vec<TyTree>, &mut Vec<TyTree>) { (&mut self.writes, &mut self.spare) }

    fn write_def(&mut self, u: &Unit, d: DefId, out: &mut E, _: &mut Vec<u32>) -> Option<()> {
        out.bytes(self.path(u, d)?.bytes());
        if !self.defs.contains(&d) { self.defs.push(d); }
        Some(())
    }

    fn closure_place(&mut self, u: &Unit, owner: Option<DefId>, file: u32, expr: u32) -> Option<ClosurePlace> {
        let coroutine = u.tcx.coroutines.contains(&(file, expr));
        let site = self.bindings.site(u, owner?, (file, expr))?;
        self.closures.push((site, coroutine));
        Some(ClosurePlace::Ordinal(site.place.0, site.place.1))
    }
}

impl Spell for Speller<'_> {
    fn krate(&mut self, u: &Unit, d: Option<DefId>) -> Option<Id> {
        self.logical(u, d.map_or(u.core_crate, |d| u.prog.def(d).krate)).map(|c| c.0)
    }

    fn is_def(&mut self, u: &Unit, d: DefId, def: &DefBytes) -> bool {
        self.path(u, d).is_some_and(|path| *path.bytes() == *def.0)
    }

    fn is_ty(&mut self, u: &Unit, ty: TyId, bytes: &TyBytes) -> bool {
        if ty.is_scratch() { return false; }
        if let Some(same) = self.types.with(&ty, |known| known.bytes == *bytes) { return same; }
        self.defs.clear();
        self.closures.clear();
        let mut out = E::default();
        if self.enc_ty(u, ty, &mut out, &mut Vec::new(), 0).is_none() { return false; }
        let own = Spelling { bytes: TyBytes(out.0.into()), defs: self.defs.clone(), closures: self.closures.clone() };
        self.types.insert_first(ty, Arc::new(own)).bytes == *bytes
    }
}

/// The owner's encoder. All that it meets enters the receiving image.
struct OwnSpeller<'a, 'b> {
    encoder: &'a mut TypeEncoder<'b>,
    checked: &'a mut Checked,
}

impl Spell for OwnSpeller<'_, '_> {
    fn krate(&mut self, u: &Unit, d: Option<DefId>) -> Option<Id> {
        match d {
            Some(d) => self.encoder.definition(u, d, self.checked).map(|known| known.0),
            None => self.encoder.recorder.logical(u, u.core_crate).map(|c| c.0),
        }
    }

    fn is_def(&mut self, u: &Unit, d: DefId, def: &DefBytes) -> bool {
        self.encoder.definition(u, d, self.checked).is_some_and(|(_, path)| *path == def.0)
    }

    fn is_ty(&mut self, u: &Unit, ty: TyId, bytes: &TyBytes) -> bool {
        match self.encoder.names.types.get(&ty) {
            Some(known) => known == bytes,
            None => self.encoder.ty(u, ty).as_ref() == Some(bytes),
        }
    }
}

impl TypeEncoder<'_> {
    /// Whether `key` encodes to leaf `r` of `arena`. `key` must be as its slot has it: normalization
    /// can turn what a leaf names into another type, instance or drop plan. `known` is the key a
    /// worker compared with the leaf, so that only what the owner has not met yet is left to check.
    fn names_leaf(&mut self, u: &Unit, arena: &SymArena, r: SymRef, key: &FnKey, known: Option<(&FnKey, &Spellings)>, checked: &mut Checked) -> bool {
        if known.is_some_and(|(known, types)| known == key && self.accept(u, key, types, checked)) { return true; }
        #[cfg(test)]
        checked.compared.push(arena.node(r).tag());
        names_leaf(&mut OwnSpeller { encoder: self, checked }, u, arena, r, key)
    }

    /// Take over what the workers found the types and definitions of `key` to encode to.
    fn accept(&mut self, u: &Unit, key: &FnKey, types: &Spellings, checked: &mut Checked) -> bool {
        let (own, args) = match key {
            FnKey::Inst(_, args) => (None, &args[..]),
            FnKey::Glue(_, t) => (Some(*t), &[][..]),
            FnKey::Shim(shim) => {
                use relax_types::instance::ShimKind::{FnPtr, FnPtrAsPtr, FnPtrFromPtr};
                (match shim.kind { FnPtr(_, t) | FnPtrAsPtr(_, t) | FnPtrFromPtr(_, t) => Some(t), _ => None }, &shim.args[..])
            }
            _ => return false,
        };
        own.iter().chain(args).all(|&t| self.accept_ty(u, t, types, checked))
            && leaf_defs(key).into_iter().flatten().all(|d| self.defines(u, d, checked))
    }

    fn accept_ty(&mut self, u: &Unit, ty: TyId, types: &Spellings, checked: &mut Checked) -> bool {
        if checked.spelled.has(ty.0) { return true; }
        if let Some(known) = checked.closures.get(&ty) {
            if known.is_current(u) { return true; }
            self.names.types.remove(&ty);
            return false;
        }
        types.with(&ty, |found| self.accept_spelling(u, ty, found, checked)).unwrap_or(false)
    }

    fn accept_spelling(&mut self, u: &Unit, ty: TyId, found: &Arc<Spelling>, checked: &mut Checked) -> bool {
        if !found.is_current(u) {
            self.names.types.remove(&ty);
            return false;
        }
        let non_coroutine = found.closures.iter().any(|&(_, coroutine)| !coroutine);
        match self.names.types.get(&ty) {
            Some(known) => if *known != found.bytes { return false; },
            None => {
                if !found.defs.iter().all(|&d| self.defines(u, d, checked)) { return false; }
                if !found.closures.iter().all(|(site, _)| self.names.ordinals.get(&(site.item, site.at.0, site.at.1)).is_none_or(|&p| p == site.place)) {
                    return false;
                }
                for (site, _) in &found.closures {
                    self.names.ordinals.entry((site.item, site.at.0, site.at.1)).or_insert(site.place);
                }
            }
        }
        // Only non-coroutine closures can change encoding mid-wave once their body is checked.
        if non_coroutine { checked.closures.insert(ty, found.clone()); } else { checked.spelled.insert(ty.0); }
        true
    }

    /// Enter `d` into the receiving dictionary, once in a pass.
    fn defines(&mut self, u: &Unit, d: DefId, checked: &mut Checked) -> bool {
        if d.is_body_local() { return self.definition(u, d, checked).is_some(); }
        if checked.defined.has(d.0) { return true; }
        let known = self.definition(u, d, checked).is_some();
        if known { checked.defined.insert(d.0); }
        known
    }

    /// The crate and canonical path of `d`.
    fn definition<'c>(&mut self, u: &Unit, d: DefId, checked: &'c mut Checked) -> Option<&'c (Id, Arc<[u8]>)> {
        // The receiver's index resolved `d` from this path, so no other definition of the sealed
        // program can claim it later: one look at the canonical path serves all that name it.
        Some(match checked.paths.entry(d) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let krate = self.recorder.logical(u, u.prog.def(d).krate)?;
                e.insert((krate.0, self.path(u, d)?.1.clone()))
            }
        })
    }

    /// Check the actual normalized key, then reuse the authenticated entry
    /// and the scope measured by the worker in the receiving graph.
    fn share_instance(&mut self, u: &Unit, arena: &SymArena, r: SymRef, scope: pool_dag::Scope,
        key: &FnKey, known: Option<(&FnKey, &Spellings)>, checked: &mut Checked) -> Result<SymRef, String> {
        if !self.names_leaf(u, arena, r, key, known, checked) { return Err("receiver instance identity changed".into()); }
        let local = self.names.arena.share_leaf(arena, r).map_err(|e| e.to_string())?;
        self.names.note_scope(local, scope);
        Ok(local)
    }

    /// The symbol of a slot, as `slot` gives it. `source` is the symbol of `arena` it should be,
    /// with the scope a worker measured: glue or a shim is shared, any other key encoded.
    fn share_slot(&mut self, u: &Unit, arena: &SymArena, slot: u32, source: Option<(SymRef, pool_dag::Scope)>,
        known: Option<(&FnKey, &Spellings)>, checked: &mut Checked) -> Option<SymRef> {
        let Some((source, scope)) = source else { return self.slot(u, slot) };
        if self.names.slots.get(&slot).is_some() || slot as usize >= u.fns.len() || u.fns[slot as usize].alias_of().is_some() {
            return self.slot(u, slot);
        }
        let key = u.fns[slot as usize].key();
        let r = if self.names_leaf(u, arena, source, key, known, checked) {
            self.names.arena.share_leaf(arena, source).ok()?
        } else {
            let r = self.key(u, key, slot)?;
            if self.names.arena.sym(r) != arena.sym(source) { return self.slot(u, slot); }
            r
        };
        if self.names.scopes.get(r.index()).is_none_or(Option::is_none) { self.names.note_scope(r, scope); }
        self.names.note_slot(slot, r);
        Some(r)
    }

    /// The symbol of a closure's slot, which should be `source` of `arena`. The entry there
    /// serves for a closure at the same place of the same owner.
    fn share_closure(&mut self, u: &Unit, arena: &SymArena, slot: u32, source: SymRef) -> Option<SymRef> {
        let shared = self.shared_closure(u, arena, slot, source);
        if shared.is_some() { shared } else { self.slot(u, slot) }
    }

    fn shared_closure(&mut self, u: &Unit, arena: &SymArena, slot: u32, source: SymRef) -> Option<SymRef> {
        if self.names.slots.get(&slot).is_some() || slot as usize >= u.fns.len() { return None; }
        let &FnKey::Closure(file, expr, parent) = u.fns[slot as usize].key() else { return None };
        let Node::Closure { place: pool_symbols::OwnerPlace::Ordinal { ordinal, fingerprint }, .. } = arena.node(source) else { return None };
        let (at, def) = closure_owner(u, parent)?;
        if u.tcx.coroutines.contains(&(file, expr)) || self.ordinal(u, def, file, expr)? != (*ordinal, *fingerprint) { return None; }
        let owner = self.slot(u, parent)?;
        let scope = self.names.scopes.get(owner.index())?.clone()?;
        let r = self.names.arena.share_closure(arena, source, owner).ok()?;
        self.names.label_closure(u, slot, at, *ordinal);
        if self.names.scopes.get(r.index()).is_none_or(Option::is_none) { self.names.share_scope(r, scope); }
        self.names.note_slot(slot, r);
        Some(r)
    }
}

/// The definitions a leaf names itself. The first is of its crate, and glue has none.
fn leaf_defs(key: &FnKey) -> [Option<DefId>; 2] {
    use relax_types::instance::ShimKind::*;
    match key {
        FnKey::Inst(d, _) => [Some(*d), None],
        FnKey::Shim(shim) => match shim.kind {
            VTable(d) | Reify(d, _) | FnPtr(d, _) | FnPtrAsPtr(d, _) | FnPtrFromPtr(d, _) => [Some(d), None],
            ClosureOnce { call_once, closure, .. } => [Some(call_once), Some(closure)],
            _ => [None; 2],
        },
        _ => [None; 2],
    }
}

impl Table {
    /// The receiving slot of a code edge. An optimization input (`proof`) only needs its identity.
    fn bind(&mut self, u: &Unit, names: &mut Names, recorder: &PoolRecorder, arena: &SymArena, scopes: &Scopes,
        bindings: &mut pool_bind::PrecompileBindings, number: u32, proof: bool) -> Result<Option<u32>, String> {
        if proof {
            let key = self.named(number).key;
            if names.scope(&key).is_none() {
                if let Some(slot) = self.share(u, names, recorder, arena, scopes, bindings, number, true)? { self.slots[number as usize] = slot; }
            }
            self.settle(number, Self::SCOPED);
            return Ok(None);
        }
        if self.slots[number as usize] == Self::UNBOUND {
            self.slots[number as usize] = self.share(u, names, recorder, arena, scopes, bindings, number, false)?.ok_or("unbound receiver slot")?;
        }
        Ok(Some(self.slots[number as usize]))
    }

    /// Enter a key into the receiving dictionary, and find its slot unless a proof input needs none.
    fn share(&mut self, u: &Unit, names: &mut Names, recorder: &PoolRecorder, arena: &SymArena, scopes: &Scopes,
        bindings: &mut pool_bind::PrecompileBindings, number: u32, proof: bool) -> Result<Option<u32>, String> {
        let (part, at) = self.at[number as usize];
        let Named { key, ref mut ready, .. } = self.named[part as usize][at as usize];
        if let Some(id) = bindings.confirmed(&key) { return Ok(Some(id)); }
        let mut encoder = TypeEncoder { front: false, names, recorder };
        let found = ready.as_ref().and_then(Ready::source);
        if proof {
            let (leaf, scope) = match ready {
                Some(Ready::Instance(leaf, scope)) => (Some(&*leaf), Some(*scope)),
                _ => (None, None),
            };
            let Some(scope) = scope.or_else(|| scopes.get(&key)) else { return Ok(None) };
            let r = found.or_else(|| arena.lookup(&key)).ok_or("unknown proof input")?;
            // The instance stays ready: an input can be called as well, later on.
            if let Some(key) = bindings.proof_instance(u, arena, r, leaf.map(|leaf| &leaf.key)) {
                let known = leaf.filter(|leaf| leaf.spelled).map(|leaf| (&leaf.key, &self.numbers.types));
                encoder.share_instance(u, arena, r, scope, &key, known, &mut self.checked)?;
                return Ok(None);
            }
        }
        let ready = ready.take_if(|r| !matches!(r, Ready::Data(_)));
        let id = if let Some(Ready::Instance(leaf, scope)) = ready {
            let known = leaf.spelled.then(|| leaf.key.clone());
            let id = bindings.candidate(u, key, leaf.key).ok_or("unresolved receiver slot")?;
            if id as usize >= u.fns.len() { return Err("invalid receiver slot".into()); }
            let f = &u.fns[id as usize];
            if !matches!(f.key(), FnKey::Inst(..)) { return Err("receiver identity changed".into()); }
            if f.alias_of().is_some() || encoder.names.slots.get(&id).is_some_and(|&old| encoder.names.arena.sym(old) != key) {
                return Err("receiver slot changed".into());
            }
            let known = known.as_ref().map(|key| (key, &self.numbers.types));
            let local = encoder.share_instance(u, arena, leaf.source, scope, f.key(), known, &mut self.checked)?;
            encoder.names.note_slot(id, local);
            id
        } else {
            let mut closure = None;
            let (prepared, source, known) = match ready {
                Some(Ready::Leaf(leaf, scope)) => {
                    let known = leaf.spelled.then(|| leaf.key.clone());
                    (Some(pool_bind::Prepared::Key(leaf.key)), scope.map(|scope| (leaf.source, scope)), known)
                }
                Some(Ready::Symbol(r, scope)) => (None, scope.map(|scope| (r, scope)), None),
                // The slot below comes after the one it belongs to. Bind that one first, by what a
                // worker knows of it. If it is refused, so is this one, with its own reason.
                Some(Ready::Closure(r, site, owner)) => {
                    if !u.tcx.coroutines.contains(&site.at) && self.named(owner).ready.is_some() {
                        let _ = self.bind(u, encoder.names, recorder, arena, scopes, bindings, owner, false);
                    }
                    encoder.names.ordinals.entry((site.item, site.at.0, site.at.1)).or_insert(site.place);
                    closure = Some(r);
                    (Some(pool_bind::Prepared::Closure(site)), None, None)
                }
                Some(Ready::Plain(base)) => {
                    if self.named(base).ready.is_some() {
                        let _ = self.bind(u, encoder.names, recorder, arena, scopes, bindings, base, false);
                    }
                    (None, None, None)
                }
                _ => (None, None, None),
            };
            // Glue and shims are compared field by field, a closure by its owner and place. The full
            // structural encoder checks all others, with each local child reference.
            let id = found.or_else(|| arena.lookup(&key)).and_then(|r| bindings.slot_of(u, arena, r, prepared)).ok_or("unresolved receiver slot")?;
            let known = known.as_ref().map(|key| (key, &self.numbers.types));
            let r = match closure {
                Some(source) => encoder.share_closure(u, arena, id, source),
                None => encoder.share_slot(u, arena, id, source, known, &mut self.checked),
            }.ok_or("unmeasured receiver slot")?;
            if encoder.names.arena.sym(r) != key { return Err("receiver identity changed".into()); }
            id
        };
        bindings.confirm(key, id);
        Ok(Some(id))
    }
}

/// Enter a verified body and all its edges into the receiving image. The inner
/// error rejects the body alone, before anything of it was installed.
fn commit(page: &mut Page, reader: &Reader, recorder: &PoolRecorder, u: &Unit, names: &mut Names, stream: &mut Stream, scopes: &Scopes,
    bindings: &mut pool_bind::PrecompileBindings, table: &mut Table, query: &Query, winner: Winner, listed: &[u32],
    edges: &mut Edges, direct: &mut Vec<(u32, Box<[u32]>)>, add: &mut dyn FnMut(u32)) -> Result<Result<(), String>, String> {
    let Winner { body, head, refs, inputs, calls, proofs } = winner;
    let attempt = || -> Result<_, String> {
        edges.follow(page, reader, recorder, names, u, bindings, &listed[refs], &listed[inputs], &stream.placed, table)?;
        let arena = page.source.arena()?;
        let aliased = !u.aliased_by.is_empty();
        for number in &mut edges.code {
            let id = table.bind(u, names, recorder, arena, scopes, bindings, *number, false)?.ok_or("unbound code edge")?;
            *number = if aliased { u.resolve_alias(id) } else { id };
        }
        for &number in &listed[proofs] {
            if table.settled[number as usize] & Table::SCOPED == 0 { table.bind(u, names, recorder, arena, scopes, bindings, number, true)?; }
        }
        let calls = listed[calls].iter().map(|&number| table.confirmed(number, bindings).ok_or("unbound direct call"))
            .collect::<Result<Box<[u32]>, _>>()?;
        Ok(calls)
    };
    let calls = match attempt() {
        Ok(edges) => edges,
        Err(why) => {
            edges.withdraw(table);
            *edges = Edges::default();
            return Ok(Err(why));
        }
    };
    edges.install(page, names, stream, table);
    stream.retain(query.slot, body, head)?;
    direct.push((query.slot, calls));
    for k in edges.code.drain(..) { add(k); }
    page.hits += 1;
    Ok(Ok(()))
}

impl Reuse {
    fn adopt(&mut self, recorder: &PoolRecorder, u: &Unit, names: &mut Names, stream: &mut Stream,
        ids: &mut Vec<u32>, direct: &mut Vec<(u32, Box<[u32]>)>, mut add: impl FnMut(u32)) -> Result<Vec<u32>, String> {
        let Some(bindings) = &mut self.bindings else { return Ok(Vec::new()) };
        if self.pages.is_empty() && self.prior.is_none() { return Ok(Vec::new()); }
        let _zone = crate::zone_alloc::slots();
        let start = std::time::Instant::now();
        let mut queries = Vec::with_capacity(ids.len());
        let mut accepted = vec![false; ids.len()];
        for (index, &slot) in ids.iter().enumerate() {
            let Some(r) = (TypeEncoder { front: false, names, recorder }).slot(u, slot) else { continue };
            let sym = names.arena.sym(r);
            bindings.confirm(sym, slot);
            let mode = names.arena.mode(r);
            let family = names.measured_family(u, slot, sym, mode, recorder.facts.abi)?;
            queries.push(Query { full: crate::jit::is_full(u, slot), index, slot, sym, family, mode, krate: names.arena.krate(r) });
        }
        self.times.families += start.elapsed();
        let mut i = 0;
        let mut edges = Edges::default();
        while !queries.is_empty() {
            if i == self.pages.len() {
                if self.prior.is_none() { break; }
                let root = recorder.logical(u, crate::layout::root_crate());
                if !self.pages.is_empty() && (queries.len() < 64 || !queries.iter().any(|q| Some(CrateLogicalId(q.krate)) == root)) {
                    break;
                }
                let Some(entry) = self.prior.take() else { break };
                let start = std::time::Instant::now();
                let page = Page::open_image(&self.reader.pin, &entry, recorder, u.session.options.verbose, None);
                self.times.open += start.elapsed();
                let Some(page) = page else { continue };
                self.pages.push(page);
            }
            let page = &mut self.pages[i];
            i += 1;
            let (wanted, before) = (queries.len(), page.hits);
            let start = std::time::Instant::now();
            if matches!(page.ahead, Ahead::Due) {
                let ahead = page.read_ahead(&self.reader, recorder, names, &self.scopes, bindings, &u.front)?;
                if let Ahead::Read { table, .. } = &ahead { table.reserve(page, names, stream, bindings); }
                page.ahead = ahead;
            }
            self.times.verify += start.elapsed();
            if let Ahead::Read { mut winners, at, mut table } = std::mem::replace(&mut page.ahead, Ahead::Off) {
                let start = std::time::Instant::now();
                for query in &queries {
                    let Some((winner, part)) = at.get(&query.sym).and_then(|(part, i)| Some((winners[part as usize].bodies[i as usize].take()?, part))) else { continue };
                    if winner.body.entry.fn_code_key != query.family || !query.takes(&winner.body.entry.verdict) { continue; }
                    match commit(page, &self.reader, recorder, u, names, stream, &self.scopes, bindings, &mut table, query, winner, &winners[part as usize].edges, &mut edges, direct, &mut add)? {
                        Ok(()) => {
                            *self.hits.entry(query.krate).or_default() += 1;
                            accepted[query.index] = true;
                        }
                        // The query below verifies it again and reports why.
                        Err(_) => {}
                    }
                }
                page.ahead = Ahead::Read { winners, at, table };
                queries.retain(|q| !accepted[q.index]);
                self.times.bind += start.elapsed();
            }
            if !queries.is_empty() {
                let start = std::time::Instant::now();
                let (parts, mut table) = page.check_wave(&self.reader, recorder, names, &self.scopes, &queries, bindings, &u.front)?;
                self.times.verify += start.elapsed();
                let start = std::time::Instant::now();
                let mut cursor = queries.iter();
                for part in parts {
                    if let Some(total) = &mut page.probes {
                        total.absent += part.probes.absent;
                        total.revised += part.probes.revised;
                        total.inactive += part.probes.inactive;
                    }
                    for result in part.results {
                        let query = cursor.next().ok_or("excess adoption results")?;
                        let done = match result {
                            Ok(None) => continue,
                            Ok(Some(winner)) if !query.takes(&winner.body.entry.verdict) => continue,
                            Ok(Some(winner)) => commit(page, &self.reader, recorder, u, names, stream, &self.scopes, bindings, &mut table, query, winner, &part.edges, &mut edges, direct, &mut add)?,
                            Err(why) => Err(why),
                        };
                        if let Err(why) = done { *self.rejected.entry(why).or_default() += 1; continue; }
                        *self.hits.entry(query.krate).or_default() += 1;
                        accepted[query.index] = true;
                    }
                }
                if cursor.next().is_some() { return Err("missing adoption results".into()); }
                queries.retain(|q| !accepted[q.index]);
                self.times.bind += start.elapsed();
            }
            if page.reads_ahead(wanted, before) { page.ahead = Ahead::Due; }
            page.note_wave(recorder.seal.key.app_id_digest, wanted, before);
        }
        // Edges and proofs have transferred to the receiver. Drop cold
        // dictionaries and their mappings after all readers have joined.
        self.pages.retain(|p| p.empty_waves < 2);
        let mut hits = Vec::new();
        let mut missing = 0;
        for (i, accepted) in accepted.into_iter().enumerate() {
            if accepted { hits.push(ids[i]); }
            else { ids[missing] = ids[i]; missing += 1; }
        }
        ids.truncate(missing);
        Ok(hits)
    }
}

#[cfg(all(test, unix))]
#[test]
fn reuse_adopt_does_not_expand_foreign_history_on_narrow_miss() {
    isolated_test!(reuse_adopt_does_not_expand_foreign_history_on_narrow_miss);
    use pool_pack::tests::d;
    let src = "#![no_std]\npub extern \"C\" fn main() -> u64 { 7 }";
    pool_runtime::with_precompiled_desktop(src, |_, boot| {
        let pin = &*boot.lease;
        let original = pin.desktop_pages(boot.seal.key.app_id_digest).unwrap()[0];
        let mut current = boot.seal;
        current.key.app_id_digest = d(1);
        let older = PageEntry { written: 1, ..original };
        let newest = PageEntry { written: 3, ..original };
        let sibling = |id, written| {
            let mut p = PageEntry { written, ..original };
            p.key.app_id_digest = d(id);
            p
        };
        let images = [newest, older, sibling(3, 5), sibling(3, 4), sibling(4, 2)];
        let (open, prior) = pool_source::candidates(images.into_iter().map(Ok), &current, false).unwrap();
        assert_eq!(open, [sibling(3, 5), newest]);
        assert!(prior.is_none());
        let (open, prior) = pool_source::candidates([newest, older].into_iter().map(Ok), &boot.seal, false).unwrap();
        assert_eq!(open, [newest]);
        assert_eq!(prior, Some(older));
        assert!(pool_source::candidates(std::iter::once(Ok(original)), &current, true).unwrap().0.is_empty());

        let source = pool_source::Source::open(pin, &original, &current).unwrap().unwrap();
        assert!(source.function(Id::ZERO, Id::ZERO, None).unwrap().is_none());
        assert!(!source.opened());
        source.directory().unwrap();
        let mut page = Page { source: Source::Image(Box::new(source)), key: original.key.app_id_digest,
            app: d(2), installed: Default::default(), hits: 0, empty_waves: 0, probes: None, ahead: Ahead::Off };
        page.note_wave(current.key.app_id_digest, 4, 0);
        page.note_wave(page.key, 256, 0);
        assert_eq!(page.empty_waves, 0);
        page.note_wave(current.key.app_id_digest, 256, 0);
        assert_eq!(page.empty_waves, 1);
        page.hits += 1;
        page.note_wave(current.key.app_id_digest, 1, 0);
        assert_eq!(page.empty_waves, 0);
        for _ in 0..2 { page.note_wave(current.key.app_id_digest, 256, 1); }
        assert_eq!(page.empty_waves, 2);
    });
}

impl PoolRecorder {
    /// The image app `key`'s next stream reads first. A pool that cannot be read is reported by
    /// the stream, which opens it again.
    pub(in crate::cache) fn find_first(publisher: Arc<PoolPublisher<DesktopPool>>, key: &AppKey) -> Option<FirstEntry> {
        FirstImage::find(publisher, key).ok().flatten()
    }

    /// `first` opened, for the stream this recorder begins.
    pub(in crate::cache) fn open_first(first: FirstEntry) -> impl FnOnce(&Self) {
        let first = FirstImage::open(first).ok().flatten();
        move |recorder: &Self| recorder.captured.lock().unwrap_or_else(|e| e.into_inner()).first = first
    }

    pub(in crate::cache) fn begin_stream(&self, publisher: Arc<PoolPublisher<DesktopPool>>,
        session: std::sync::Weak<pool_runtime::LivePoolSession>,
        u: &Unit, roots: &[u32], force: bool) -> Result<(), String> {
        let mut stream = Stream::new(&publisher, roots)?;
        let (ahead, first) = {
            let mut captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
            (captured.names.index.take(), captured.first.take())
        };
        // a forced walk adopts nothing
        let (ahead, first) = if force { (None, None) } else { (ahead, first) };
        let mut index = ahead.unwrap_or_else(|| pool_identity::DefPathIndex::new(&u.prog, &self.anchors));
        let mut resume_count = Some(0);
        let reuse = Reuse::open(publisher, self, u, force, &mut stream.placed.base, &mut resume_count, &mut index, first).unwrap_or_else(|e| {
            eprintln!("relax precompile: unable to open prior images: {e}");
            resume_count = None;
            None
        });
        let mut captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
        if captured.stream.is_some() { return Err("duplicate precompile stream".into()); }
        captured.journal = Some(Box::new(Checkpoints {
            session, saved: 0, attempted: 0, resume_count, journal: checkpoint::Journal::default(),
        }));
        captured.names.index = Some(index);
        captured.stream = Some(Box::new(stream));
        captured.reuse = reuse.map(Box::new);
        Ok(())
    }

    /// Take what the prior images have of `ids` out of it. `direct` gets the calls of each body
    /// taken, for the caller to publish once no worker reads the slots.
    pub(crate) fn adopt(&self, u: &Unit, ids: &mut Vec<u32>, direct: &mut Vec<(u32, Box<[u32]>)>, add: impl FnMut(u32)) -> Result<Vec<u32>, String> {
        let mut captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
        let Captures { names, stream, reuse, .. } = &mut *captured;
        let (Some(stream), Some(reuse)) = (stream, reuse) else { return Ok(Vec::new()) };
        reuse.adopt(self, u, names, stream, ids, direct, add)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::cache::{pool_runtime::{self, desktop::{DesktopWrite, GraphStart}, DesktopLaunch, LivePoolSession}, Cache, CacheCell, Mode, OpenFrom, PoolBackendMode};
    use crate::jit::{self, cache_target::DesktopWalk};
    use crate::owner::{call, Class};
    use crate::run::desktop_pool_tests::Checkout;

    #[test]
    fn a_hot_function_takes_only_a_build_in_full() {
        let query = |full| Query { full, index: 0, slot: 0, sym: Id::ZERO, family: Id::ZERO, mode: LoweringMode::Normal, krate: Id::ZERO };
        let took = |full, mode| TierRank::ALL.into_iter().filter(|&rank| query(full).takes(&TierVerdict { rank, mode,
            verified: true, counting_eligible: false, provisional: false, capped: false, profile_present: false, profile_gen: 0 })).collect::<Vec<_>>();
        assert_eq!(took(true, LoweringMode::Normal), [TierRank::O3Full, TierRank::O3Pgo]);
        assert_eq!(took(false, LoweringMode::Normal), TierRank::ALL);
        assert_eq!(took(true, LoweringMode::Plain), []);
    }

    /// All that adoption leaves in the receiver, in the order it was entered.
    #[derive(PartialEq, Debug, Default)]
    struct Adopted {
        hits: Vec<u32>,
        /// The most bodies one round adopted.
        widest: usize,
        /// Which images have their dictionary open.
        opened: Vec<bool>,
        missed: Vec<u32>,
        walk: Vec<u32>,
        rejected: BTreeMap<String, usize>,
        /// The kinds of symbol with a slot, and those the owner decoded itself.
        kinds: BTreeSet<u16>,
        decoded: BTreeSet<u16>,
        /// The leaf kinds the owner encoded, though the symbol is no part of a drop plan.
        encoded: BTreeSet<u16>,
        /// The leaf kinds of the app's own last image that the owner compared field by field.
        compared: BTreeSet<u16>,
        slots: Vec<(Option<(usize, Id)>, Box<[u32]>)>,
        scopes: Vec<Option<Id>>,
        first_slots: Vec<u32>,
        bodies: Vec<(u32, Id, Id, Vec<Id>)>,
        descriptors: BTreeMap<Id, Vec<u8>>,
        images: BTreeMap<Id, Vec<u8>>,
        defs: BTreeMap<Id, Arc<[u8]>>,
        files: BTreeMap<u32, Option<Id>>,
        data: BTreeMap<Id, Id>,
    }

    struct Bench {
        checkout: Checkout,
        live: bool,
        /// A function that no adopted body may call.
        refused: Option<&'static str>,
    }

    impl Bench {
        /// Enough bodies for several workers, in rounds of one body up to more than one
        /// worker's share, with statics, vtables, closures, glue and inlined copies.
        const NODES: usize = 300;

        fn new() -> Self {
            crate::borrowck::lazy::disable_gandalf();
            PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
            let bench = Self { checkout: Checkout::new(), live: true, refused: None };
            crate::dirs::set_workspace_dir(bench.checkout.path().into());
            bench.write("Cargo.toml", "[workspace]\n");
            bench.shared(0);
            for (app, value) in [("left.rs", 1), ("right.rs", 2)] {
                bench.write(app, &format!("#![no_std]
                    #[inline(never)] fn own(v: u64) -> u64 {{ shared::generic((v, {value}u8)).0 }}
                    pub extern \"C\" fn main() -> u64 {{ shared::n0(own({value})) }}"));
            }
            bench
        }

        fn shared(&self, edit: u64) {
            use std::fmt::Write;
            let mut text = String::from(r#"#![no_std]
                #[lang = "sized"] pub trait Sized: MetaSized {}
                #[lang = "meta_sized"] pub trait MetaSized: PointeeSized {}
                #[lang = "pointee_sized"] pub trait PointeeSized {}
                #[lang = "unsize"] pub trait Unsize<T: PointeeSized>: PointeeSized {}
                #[lang = "dispatch_from_dyn"] pub trait DispatchFromDyn<T>: Sized {}
                impl<'a, T: PointeeSized + Unsize<U>, U: PointeeSized> DispatchFromDyn<&'a U> for &'a T {}
                #[lang = "coerce_unsized"] pub trait CoerceUnsized<T: PointeeSized> {}
                impl<'a, 'b: 'a, T: PointeeSized + Unsize<U>, U: PointeeSized> CoerceUnsized<&'a U> for &'b T {}
                #[lang = "fn_once"] pub trait FnOnce<Args> { #[lang = "fn_once_output"] type Output; extern "rust-call" fn call_once(self, args: Args) -> Self::Output; }
                #[lang = "fn_mut"] pub trait FnMut<Args>: FnOnce<Args> { extern "rust-call" fn call_mut(&mut self, args: Args) -> Self::Output; }
                #[lang = "fn"] pub trait Fn<Args>: FnMut<Args> { extern "rust-call" fn call(&self, args: Args) -> Self::Output; }
                pub trait Handler { fn answer(&self) -> u64; }
                pub struct Value<T>(pub T, pub u64);
                impl<T> Handler for Value<T> { fn answer(&self) -> u64 { self.1 } }
                #[inline(never)] pub fn read(h: &dyn Handler) -> u64 { h.answer() }
                #[inline(never)] pub fn apply<F: Fn(u64) -> u64>(f: F, v: u64) -> u64 { f(v) }
                #[inline(never)] pub fn generic<T>(v: T) -> T { v }
                #[inline(always)] fn leaf(v: u64) -> u64 { v ^ 5 }
                static HOOK: fn(u64) -> u64 = hooked;
                #[inline(never)] fn hooked(v: u64) -> u64 { v ^ 9 }
                #[lang = "drop"] pub trait Drop { fn drop(&mut self); }
                #[lang = "clone"] pub trait Clone: Sized { #[lang = "clone_fn"] fn clone(&self) -> Self; }
                impl Clone for u64 { #[inline(never)] fn clone(&self) -> u64 { *self } }
                static mut DROPPED: u64 = 0;
                pub struct Token(u64);
                impl Drop for Token { #[inline(never)] fn drop(&mut self) { unsafe { DROPPED ^= self.0; } } }
                pub struct Wrap(pub u64);
                #[inline(never)] pub fn once<F: FnOnce(u64) -> u64>(f: F, v: u64) -> u64 { f(v) }
                #[inline(never)] pub fn map<T>(f: fn(u64) -> T, v: u64) -> T { f(v) }
                #[inline(never)] pub fn dup<T: Clone>(v: &T) -> T { v.clone() }
                #[inline(never)] pub fn ask(f: fn(&(dyn Handler + 'static)) -> u64, h: &(dyn Handler + 'static)) -> u64 { f(h) }
            "#);
            for i in 0..Self::NODES {
                let own = match i % 11 {
                    0 => format!("({{ static mut OWN: u64 = {i}; unsafe {{ OWN ^= v; OWN }} }})"),
                    1 => format!("read(&Value({}, v))", ["1u8", "2u16", "3u32", "4u64"][i / 11 % 4]),
                    2 => format!("apply(|n: u64| n ^ {i}, v)"),
                    3 => "HOOK(v)".into(),
                    4 => format!("read(&Value(Token({i}), v))"),
                    5 => format!("once(|n: u64| n ^ {i}, v) ^ map(|n: u64| n ^ {i}, v)"),
                    6 => "map(Wrap, v).0".into(),
                    7 => format!("dup(&(v, {i}u64)).0"),
                    8 => "ask(<dyn Handler>::answer, &Value(1u8, v))".into(),
                    9 => "apply(HOOK, v)".into(),
                    _ => format!("leaf(v) ^ generic({i}u64)"),
                };
                let edited = if i == 7 { edit } else { 0 };
                write!(text, "#[inline(never)] pub fn n{i}(v: u64) -> u64 {{ {own} ^ {edited}").unwrap();
                for child in [2 * i + 1, 2 * i + 2] { if child < Self::NODES { write!(text, " ^ n{child}(v)").unwrap(); } }
                text.push_str(" }\n");
            }
            self.write("shared.rs", &text);
        }

        fn write(&self, file: &str, text: &str) { std::fs::write(self.checkout.0.join(file), text).unwrap(); }

        fn open(&self, app: &str) -> (Box<Unit>, u32, Arc<LivePoolSession>, DesktopWrite) {
            let mut session = crate::Session::default();
            session.options.tier1 = true;
            session.options.live = self.live;
            session.options.tyck_ahead = false;
            let session = Arc::new(session);
            let mut prog = crate::program::Program::new(&session);
            let cfg = crate::cfg::CfgSet::host(&session, &[]);
            let mut root = 0;
            for (i, (name, file)) in [("shared", "shared.rs"), (app, &*format!("{app}.rs"))].into_iter().enumerate() {
                let deps = (i != 0).then(|| (prog.crates[root as usize].name, root)).into_iter().collect();
                root = prog.load_crate(name, self.checkout.0.join(file).to_str().unwrap(), 2021, cfg.clone(), deps).unwrap();
            }
            prog.resolve_imports();
            let mut tcx = crate::tcx::Tcx::new();
            tcx.collect(&prog);
            assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
            let entry = (0..prog.defs.len() as u32).map(DefId).find(|&d| prog.name(d) == "main").unwrap();
            let mut cache = Cache::open_pool_from(OpenFrom::from_boot(&prog, &tcx, &[], None), Mode::On, None).unwrap();
            let launch = DesktopLaunch { app, mode: "run", root, abi_flags: pool_runtime::host_abi_flags(&session.options) };
            let live = pool_runtime::attach_desktop(&mut cache, &self.checkout.0, &prog, &launch).unwrap().unwrap();
            call(Class::Program, || {
                let mut tables = Unit::alloc_tables(&prog, 0, &[]);
                tables.cache_target_only = true;
                let mut unit = Unit::assemble(prog, tcx, 0, vec![], tables, false);
                let facts = crate::codedb::GraphFacts { root, ..Default::default() };
                let writer = live.record_desktop(&mut cache, &mut unit, self.checkout.path(), &[], facts, entry, 0, &[],
                    GraphStart::new(std::time::SystemTime::now())).unwrap();
                unit.cache = Some(Box::new(CacheCell::new(cache)));
                let main = unit.fn_id(FnKey::Inst(entry, vec![]));
                (unit, main, live, writer)
            })
        }

        /// Install the app. Returns how many bodies it has and how many were adopted.
        fn install(&self, app: &str) -> (u64, u64) {
            let (mut unit, _, live, writer) = self.open(app);
            let (recorder, roots, recording) = writer.precompile(None).unwrap();
            recording.finish().unwrap();
            live.begin_precompile(&recorder, &unit, &roots, false).unwrap();
            let walk = DesktopWalk::new(&unit, &recorder);
            let up = &mut *unit as *mut Unit;
            // SAFETY: the unit is pinned until all workers join. No program code runs.
            let (built, _) = unsafe {
                jit::set_runtime_unit(up);
                let built = jit::try_precompile_o3_parallel_into(up, &roots, 2, &|| Ok(false), &|_| {}, Some(&walk));
                jit::clear_runtime_unit_for_test(up);
                built.unwrap()
            };
            let mut pending = call(Class::Program, || live.prepare_desktop(&unit).unwrap());
            assert!(pending.take_unbuilt().is_empty());
            pending.certify_precompile().unwrap()();
            live.publish_desktop(pending.finish().unwrap()).unwrap();
            unit.retired = true;
            (built.visited, built.linked_from_cache)
        }

        /// Adopt round by round what the pool holds, compiling nothing. The walk starts at the
        /// roots of the app, or at the function named `from`.
        fn adopt(&self, app: &str, from: Option<&str>, jobs: &str) -> Adopted {
            std::env::set_var("RELAX_JOBS", jobs);
            let (mut unit, _, live, writer) = self.open(app);
            let (recorder, roots, recording) = writer.precompile(None).unwrap();
            recording.finish().unwrap();
            live.begin_precompile(&recorder, &unit, &roots, false).unwrap();
            let mut out = Adopted::default();
            call(Class::Program, || {
                let slot_of = |name: &str| {
                    let def = (0..unit.prog.defs.len() as u32).map(DefId).find(|&d| unit.prog.name(d) == name).unwrap();
                    unit.fn_id(FnKey::Inst(def, vec![]))
                };
                if let Some(name) = self.refused {
                    let mut names = Names::default();
                    let r = TypeEncoder { front: false, names: &mut names, recorder: &recorder }.slot(&unit, slot_of(name)).unwrap();
                    recorder.captured.lock().unwrap().reuse.as_mut().unwrap().bindings.as_mut().unwrap().refuse(names.arena.sym(r));
                }
                let mut next = from.map_or_else(|| roots.clone(), |name| vec![slot_of(name)]);
                let mut seen = BTreeSet::from_iter(next.iter().copied());
                while !next.is_empty() {
                    let (mut found, mut direct) = (Vec::new(), Vec::new());
                    let hits = recorder.adopt(&unit, &mut next, &mut direct, |slot| {
                        out.walk.push(slot);
                        if seen.insert(slot) { found.push(slot); }
                    }).unwrap();
                    assert_eq!(direct.iter().map(|d| d.0).collect::<BTreeSet<_>>(), hits.iter().copied().collect(), "a body without its calls");
                    for (slot, calls) in direct { unit.fns[slot as usize].meta_mut().calls = calls; }
                    out.widest = out.widest.max(hits.len());
                    out.hits.extend(hits);
                    out.missed.append(&mut next);
                    next = found;
                }
                let captured = recorder.captured.lock().unwrap();
                let Captures { names, stream, reuse, .. } = &*captured;
                let (stream, reuse) = (stream.as_ref().unwrap(), reuse.as_ref().unwrap());
                // Also after a body that was refused brought some of them first.
                let mut edges = stream.placed.bodies.iter().flat_map(|(_, body)| body.refs());
                assert!(edges.all(|id| names.symbols.pending.contains_key(&id) || names.arena.lookup(&id).is_some()), "a body without its edges");
                let mut storage = names.symbols.pending.values().filter_map(Desc::storage);
                assert!(storage.all(|id| names.images.pending.contains_key(&id)), "a descriptor without its initializer");
                out.opened = reuse.pages.iter().map(|p| matches!(&p.source, Source::Image(source) if source.opened())).collect();
                out.rejected = reuse.rejected.clone();
                out.kinds = (0..unit.fns.len() as u32).filter_map(|i| names.slots.get(&i)).map(|&r| names.arena.node(r).tag() as u16).collect();
                out.decoded = reuse.bindings.as_ref().unwrap().decoded.iter().map(|&t| t as u16).collect();
                out.compared = reuse.pages.iter().filter_map(|p| match &p.ahead { Ahead::Read { table, .. } => Some(table), _ => None })
                    .flat_map(|table| table.checked.compared.iter().map(|&t| t as u16)).collect();
                let arena = &names.arena;
                let mut parts = BTreeSet::new();
                for r in (0..unit.fns.len() as u32).filter_map(|i| names.slots.get(&i)) {
                    if matches!(arena.node(*r), Node::DropPlan(_)) { parts.extend(arena.node(*r).children()); }
                }
                let taken = |r: SymRef| reuse.pages.iter().filter_map(|p| p.source.arena().ok())
                    .any(|a| a.lookup(&arena.sym(r)).is_some_and(|s| Arc::ptr_eq(&a.pin(s), &arena.pin(r))));
                out.encoded = (0..unit.fns.len() as u32).filter_map(|i| names.slots.get(&i).copied())
                    .filter(|&r| arena.node(r).tag().is_leaf() && !parts.contains(&r) && !taken(r)).map(|r| arena.node(r).tag() as u16).collect();
                out.slots = (0..unit.fns.len() as u32).map(|i| (names.slots.get(&i).map(|&r| (r.index(), names.arena.sym(r))), unit.fns[i as usize].meta_mut().calls.clone())).collect();
                out.scopes = names.scopes.iter().map(|s| s.as_ref().map(|s| s.env)).collect();
                out.first_slots = names.first_slot.clone();
                out.bodies = stream.placed.bodies.iter().map(|(slot, b)| (*slot, b.entry.object_id, b.entry.cert_digest, b.refs().chain(b.inputs()).collect())).collect();
                let encoded = |desc: &Desc| { let mut b = Vec::new(); desc.encode(&mut b).unwrap(); b };
                out.descriptors = names.symbols.pending.iter().map(|(&id, desc)| (id, encoded(desc))).collect();
                out.images = names.images.pending.iter().map(|(&id, image)| {
                    let mut bytes = image.bytes.clone();
                    image.meta.encode(&mut bytes).unwrap();
                    (id, bytes)
                }).collect();
                out.defs = names.defs.iter().map(|(&id, bytes)| (id, bytes.clone())).collect();
                out.files = names.files.iter().map(|(&file, &id)| (file, id)).collect();
                out.data = stream.placed.data.iter().map(|(&id, row)| (id, row.1)).collect();
            });
            unit.retired = true;
            out
        }

        /// Whether the image opened for `app` ahead of its recorder is the one its stream reads
        /// first: true for its own last one, false for that of another app.
        fn early(&self, app: &str) -> Option<bool> {
            let (mut unit, _, _live, writer) = self.open(app);
            let (recorder, _, recording) = writer.precompile(None).unwrap();
            recording.finish().unwrap();
            unit.retired = true;
            let own = recorder.seal;
            let publisher = crate::store::desktop_pool(&crate::run::desktop_pool_root(self.checkout.path(), false).unwrap()).unwrap();
            let open = || FirstImage::open(FirstImage::find(publisher.clone(), &own.key).unwrap()?).unwrap();
            let pin = Lease::pin(publisher.clone()).unwrap()?;
            let tuple = pin.selector().current;
            let root = pool_pack::read_root(&pin, &pin, tuple, &NeverCancel).unwrap();
            let catalog = Catalog::decode(&root, tuple, &pool_pack::WireSha).unwrap();
            let entries = pool_source::candidates(catalog.pages(), &own, false).unwrap().0;
            let entry = entries.iter().find(|e| e.kind == PageKind::Image).copied();
            assert_eq!(open().map(|first| first.entry), entry);
            let entry = entry?;
            assert!(recorder.captured.lock().unwrap().first.as_ref().is_some_and(|first| first.entry == entry));
            assert!(open()?.take(&pin, &entry, &own).is_some());
            let other = AppSeal { feature_flags: own.feature_flags ^ 1, ..own };
            assert!(open()?.take(&pin, &entry, &other).is_none(), "an image of another configuration");
            let newer = PageEntry { written: entry.written + 1, ..entry };
            assert!(open()?.take(&pin, &newer, &own).is_none(), "an image that is not the chosen one");
            Some(entry.key == own.key)
        }

        /// What one worker adopts, once several workers agree with it.
        fn same(&self, app: &str, from: Option<&str>) -> Adopted {
            let one = self.adopt(app, from, "1");
            assert!(one == self.adopt(app, from, "4"));
            one
        }
    }

    #[test]
    fn any_number_of_workers_adopts_the_same_image() {
        isolated_test!(any_number_of_workers_adopts_the_same_image);
        let bench = Bench::new();
        let (total, reused) = bench.install("left");
        assert!(total > Bench::NODES as u64 && reused == 0);
        assert_eq!((bench.early("left"), bench.early("right")), (Some(true), Some(false)));
        // The last image of the app itself, then that of a sibling.
        let own = bench.same("left", None);
        assert_eq!((own.hits.len() as u64, own.missed.len()), (total, 0));
        assert!(!own.images.is_empty() && !own.data.is_empty() && own.rejected.is_empty());
        use pool_symbols::SymTag as Tag;
        let mut absent = vec![Tag::Closure, Tag::DropGlue, Tag::CloneGlue, Tag::CtorGlue, Tag::ReifyShim, Tag::FnPtrShim, Tag::ClosureOnceShim];
        absent.retain(|&tag| !own.kinds.contains(&(tag as u16)));
        assert!(absent.is_empty(), "the bench lacks {absent:?}");
        assert!(own.decoded.is_subset(&[Tag::DropPlan as u16].into()), "left to the owner: {:?}", own.decoded);
        // A drop whose plan or field takes its place is no longer the leaf it was.
        assert!(own.compared.is_subset(&[Tag::DropGlue as u16].into()), "compared again: {:?}", own.compared);
        // The walk itself names its roots.
        assert!(own.encoded.is_subset(&[Tag::Instance as u16].into()), "encoded again: {:?}", own.encoded);
        // `n3` is refused for its call once it brought a static and what that points to. `n14`,
        // which comes later, brings them itself.
        let without = Bench { refused: Some("n7"), ..bench };
        let partial = without.same("left", None);
        assert_eq!((partial.missed.len(), partial.rejected.values().sum::<usize>()), (1, 1), "{:?}", partial.rejected);
        assert!(partial.hits.len() > Bench::NODES / 2);
        let bench = Bench { refused: None, ..without };
        let cold = bench.same("right", None);
        assert_eq!((cold.hits.len(), cold.missed.len()), (0, 1), "`main` is no body of the sibling");
        assert_eq!(cold.opened, [true], "without an image of its own the app reads the sibling whole");
        let sibling = bench.same("right", Some("n0"));
        assert!(sibling.hits.len() >= Bench::NODES && sibling.missed.is_empty() && !sibling.images.is_empty(),
            "{} {}", sibling.hits.len(), sibling.missed.len());
        assert_eq!(sibling.opened, [true]);
        assert!(sibling.widest > 64, "one worker checked every wave: {}", sibling.widest);
        // An edit that some bodies do not survive, with an image and a sibling to choose from.
        bench.install("right");
        let own = bench.same("right", None);
        assert!(own.missed.is_empty());
        assert_eq!(own.opened, [true, false], "a sibling without a hit stays closed");
        assert_eq!(bench.early("right"), Some(true));
        bench.shared(3);
        let mixed = bench.same("right", None);
        assert!(!mixed.missed.is_empty() && mixed.hits.len() > Bench::NODES / 2, "{} {}", mixed.hits.len(), mixed.missed.len());
        // The packs of the last install are gone: its bodies are refused, the others stay.
        let packs = || {
            let mut dirs = vec![bench.checkout.0.join("isolated")];
            let mut found = BTreeSet::new();
            while let Some(dir) = dirs.pop() {
                for path in std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()) {
                    if path.is_dir() { dirs.push(path); } else if path.extension().is_some_and(|e| e == "pack") { found.insert(path); }
                }
            }
            found
        };
        let before = packs();
        bench.install("right");
        for pack in packs().difference(&before) { std::fs::remove_file(pack).unwrap(); }
        let refused = bench.same("right", None);
        assert!(!refused.rejected.is_empty() && !refused.missed.is_empty() && !refused.hits.is_empty(), "{:?}", refused.rejected);
    }

    /// An app without an image of its own reads that of a sibling whole. Damage in it costs the
    /// app the bodies that it reaches and nothing else.
    #[test]
    fn a_damaged_sibling_does_not_fail_another_app() {
        isolated_test!(a_damaged_sibling_does_not_fail_another_app);
        use relax_pool_wire::{index::Section, page::PageTables, PoolFile, PoolFileKind};
        let bench = Bench::new();
        bench.install("left");
        {
            let root = crate::run::desktop_pool_root(bench.checkout.path(), false).unwrap();
            let pool = crate::cache::pool_desktop::DesktopPool::open(&root, Mode::On).unwrap();
            let layout = pool.layout();
            let publisher = crate::store::desktop_pool(&root).unwrap();
            let pin = Lease::pin(publisher).unwrap().unwrap();
            let root = pool_pack::read_root(&pin, &pin, pin.selector().current, &NeverCancel).unwrap();
            let catalog = Catalog::decode(&root, pin.selector().current, &pool_pack::WireSha).unwrap();
            let page = catalog.pages().map(|p| p.unwrap()).find(|p| p.kind == PageKind::Image).unwrap();
            let path = layout.file(PoolFile { kind: PoolFileKind::Index, id: page.file });
            let mut bytes = std::fs::read(&path).unwrap();
            let at = PageTables::open(&bytes, &page, &pool_pack::WireSha).unwrap().row(Section::FastColdIndex).unwrap().offset;
            bytes[at as usize] ^= 1;
            std::fs::write(&path, &bytes).unwrap();
        }
        assert_eq!(bench.early("right"), Some(false), "the damaged image is still the one it reads first");
        let damaged = bench.same("right", Some("n0"));
        assert!(!damaged.missed.is_empty() && damaged.rejected.keys().any(|why| why.contains("fast block sha256")), "{:?}", damaged.rejected);
        let (total, reused) = bench.install("right");
        assert!(total > Bench::NODES as u64 && reused < total, "{reused} of {total}");
        assert_eq!(bench.adopt("right", None, "4").hits.len() as u64, total);
    }

    #[test]
    fn a_leaf_is_shared_only_under_the_key_it_encodes() {
        isolated_test!(a_leaf_is_shared_only_under_the_key_it_encodes);
        use crate::jit::{ShimInstance, GLUE_CLONE, GLUE_CTOR, GLUE_DROP};
        use relax_types::instance::{ReifyReason, ShimKind};
        // A live session folds no type of the workspace.
        let bench = Bench { live: false, ..Bench::new() };
        let (mut unit, _, _live, writer) = bench.open("left");
        let (recorder, _, recording) = writer.precompile(None).unwrap();
        recording.finish().unwrap();
        call(Class::Program, || {
            let (u, tys) = (&*unit, &unit.tcx.tys);
            let def = |name: &str| (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == name).unwrap();
            let adt = |name, args: &[TyId]| tys.intern(TyKind::Adt(def(name), tys.mk_list(args), crate::types::RegionArgsId::EMPTY));
            let n = tys.prim(crate::program::Prim::U64);
            let token = adt("Token", &[]);
            let held = adt("Value", &[token]);
            let pair = tys.intern(TyKind::Tuple(tys.mk_list(&[token, token])));
            let pointer = |params: &[TyId]| tys.intern(TyKind::FnPtr(tys.mk_list(params), n, crate::types::FnHeader::RUST, 0));
            let pointers = [pointer(&[]), pointer(&[n])];
            let (a, b) = (def("generic"), def("apply"));
            let mut keys = vec![FnKey::Inst(a, vec![n]), FnKey::Inst(a, vec![token]), FnKey::Inst(b, vec![n])];
            keys.extend([n, token, held, pair].map(|t| FnKey::Glue(GLUE_DROP, t)));
            keys.extend([n, token].map(|t| FnKey::Glue(GLUE_CLONE, t)));
            for t in pointers { keys.extend([0, 1].map(|variant| FnKey::Glue(GLUE_CTOR + variant, t))); }
            for d in [a, b] {
                let mut kinds = vec![ShimKind::VTable(d)];
                kinds.extend([None, Some(ReifyReason::FnPtr), Some(ReifyReason::Vtable)].map(|why| ShimKind::Reify(d, why)));
                for t in pointers { kinds.extend([ShimKind::FnPtr(d, t), ShimKind::FnPtrAsPtr(d, t), ShimKind::FnPtrFromPtr(d, t)]); }
                for closure in [a, b] {
                    kinds.extend([false, true].map(|track_caller| ShimKind::ClosureOnce { call_once: d, closure, track_caller }));
                }
                for kind in kinds { keys.extend([n, token].map(|t| FnKey::Shim(ShimInstance { kind, args: vec![t] }))); }
            }
            let slots: Vec<_> = keys.iter().map(|key| u.direct_slot(key.clone())).collect();
            // What a page holds of these.
            let mut from = Names::default();
            let mut encoder = TypeEncoder { front: false, names: &mut from, recorder: &recorder };
            let leaves: Vec<_> = slots.iter().map(|&slot| encoder.slot(u, slot).unwrap()).collect();
            let scope = |from: &Names, r: SymRef| from.scope(&from.arena.sym(r)).unwrap();
            let mut names = Names::default();
            let mut encoder = TypeEncoder { front: false, names: &mut names, recorder: &recorder };
            let mut checked = Checked::default();
            let mut index = pool_identity::DefPathIndex::new(&u.prog, &recorder.anchors);
            let bindings = pool_bind::PrecompileBindings::new(u, &recorder.crates, &recorder.anchors, &mut index).unwrap();
            let types = Spellings::with_bits(8);
            let mut speller = Speller { recorder: &recorder, index: Some(&index), bindings: &bindings, types: &types,
                crates: Default::default(), writes: Vec::new(), spare: Vec::new(), defs: Vec::new(), closures: Vec::new() };
            for (i, key) in keys.iter().enumerate() {
                for (j, &r) in leaves.iter().enumerate() {
                    assert_eq!(encoder.names_leaf(u, &from.arena, r, key, None, &mut checked), i == j, "{key:?} {:?}", from.arena.node(r));
                    assert_eq!(names_leaf(&mut speller, u, &from.arena, r, key), i == j, "a worker differs: {key:?} {:?}", from.arena.node(r));
                }
                let r = encoder.share_slot(u, &from.arena, slots[i], Some((leaves[i], scope(&from, leaves[i]))), None, &mut checked).unwrap();
                assert!(Arc::ptr_eq(&encoder.names.arena.pin(r), &from.arena.pin(leaves[i])), "{key:?} was encoded");
                assert_eq!(encoder.names.slots.get(&slots[i]), Some(&r));
            }
            // The owner takes a worker's word for the key it compared, and for no other.
            let mut fresh = Names::default();
            let mut taker = TypeEncoder { front: false, names: &mut fresh, recorder: &recorder };
            let mut taken = Checked::default();
            for (i, key) in keys.iter().enumerate() {
                assert!(taker.names_leaf(u, &from.arena, leaves[i], key, Some((key, &types)), &mut taken), "{key:?}");
                assert!(taken.compared.is_empty(), "{key:?} was compared again");
            }
            let other = (keys.len() - 1, &keys[0]);
            assert!(!taker.names_leaf(u, &from.arena, leaves[0], &keys[other.0], Some((other.1, &types)), &mut taken));
            assert_eq!(taken.compared.len(), 1);
            for (&ty, bytes) in &encoder.names.types {
                assert!(taken.spelled.has(ty.0), "no worker's word for {ty:?}");
                assert_eq!(taker.ty(u, ty).as_ref(), Some(bytes));
            }
            assert_eq!(taker.names.defs, encoder.names.defs);
            // Bytes of another program, a block that became a coroutine, or a type no worker read.
            let bytes = |t: TyId| types.get(&t).unwrap().bytes.clone();
            for (expr, (bytes, coroutine, known, agreed)) in (1..).zip([(bytes(n), false, false, true), (bytes(n), true, false, false),
                (bytes(token), false, true, false), (bytes(n), false, true, true)]) {
                let site = pool_bind::ClosureSite { item: a, at: (u.prog.def(a).file, expr), place: (0, 7) };
                let stated = Spellings::with_bits(8);
                stated.insert(n, Arc::new(Spelling { bytes, defs: Vec::new(), closures: vec![(site, coroutine)] }));
                let mut fresh = Names::default();
                let mut taker = TypeEncoder { front: false, names: &mut fresh, recorder: &recorder };
                if known { taker.ty(u, n).unwrap(); }
                let mut taken = Checked::default();
                assert_eq!(taker.accept_ty(u, n, &stated, &mut taken), agreed, "{coroutine} {known}");
                // The block becomes a coroutine once its body is checked.
                u.tcx.coroutines.insert(site.at, ());
                assert_eq!(taker.accept_ty(u, n, &stated, &mut taken), !agreed && coroutine);
                assert!(!taker.accept_ty(u, token, &stated, &mut Checked::default()));
                assert!(!fresh.types.contains_key(&n), "kept what a worker or an earlier block stated");
            }
            // End-to-end: a real TyKind::Closure leaf accepted once via names_leaf is rejected once
            // its site becomes a coroutine mid-wave, and the owner re-encodes it as a coroutine.
            let owner = def("n2");
            let file = u.prog.def(owner).file;
            let expr = pool_closure_ords(u, file, u.prog.def(owner).item).unwrap()[0];
            let closure_ty = tys.intern(TyKind::Closure(file, expr, crate::types::ClosureArgs {
                parent_args: tys.intern(TyKind::FnDef(owner, crate::types::List::EMPTY, crate::types::RegionArgsId::EMPTY)),
                closure_kind_ty: tys.prim(crate::program::Prim::I8),
                closure_sig_as_fn_ptr_ty: pointer(&[n]),
                tupled_upvars_ty: tys.unit,
            }));
            let closure_key = FnKey::Inst(a, vec![closure_ty]);
            let closure_slot = u.direct_slot(closure_key.clone());
            let closure_leaf = TypeEncoder { front: false, names: &mut from, recorder: &recorder }.slot(u, closure_slot).unwrap();
            assert!(matches!(bindings.worker()(u, &from.arena, closure_leaf), Some(pool_bind::Prepared::Key(ref k)) if k == &closure_key));
            assert!(names_leaf(&mut speller, u, &from.arena, closure_leaf, &closure_key));
            let old_bytes = types.get(&closure_ty).unwrap().bytes.clone();
            let mut fresh = Names::default();
            let mut taker = TypeEncoder { front: false, names: &mut fresh, recorder: &recorder };
            let mut taken = Checked::default();
            // Even if owner encoded the non-coroutine closure earlier in the wave, it is not
            // pinned in names.types, and names_leaf accepts it while non-coroutine.
            assert_eq!(taker.ty(u, closure_ty).as_ref(), Some(&old_bytes));
            assert!(!taker.names.types.contains_key(&closure_ty));
            assert!(taker.names_leaf(u, &from.arena, closure_leaf, &closure_key, Some((&closure_key, &types)), &mut taken));
            u.tcx.coroutines.insert((file, expr), ());
            assert!(!taker.names_leaf(u, &from.arena, closure_leaf, &closure_key, Some((&closure_key, &types)), &mut taken));
            let new_bytes = taker.ty(u, closure_ty).unwrap();
            assert_ne!(new_bytes, old_bytes);
            assert_eq!(new_bytes.0.first().copied(), Some(30));
            // The same fields under another crate are another symbol.
            for (key, &r) in keys.iter().zip(&leaves) {
                let node = from.arena.node(r).clone();
                let foreign = from.arena.intern(Id([9; 32]), node).unwrap();
                assert!(!encoder.names_leaf(u, &from.arena, foreign, key, None, &mut checked), "{key:?}");
                assert!(!names_leaf(&mut speller, u, &from.arena, foreign, key), "a worker differs: {key:?}");
            }
            // Two fields to drop are a drop plan, a wrapper drops as its field and a number as `()`.
            for (ty, kept) in [(pair, None), (held, Some(token)), (n, Some(tys.unit))] {
                let raw = FnKey::Glue(GLUE_DROP, ty);
                let leaf = leaves[keys.iter().position(|key| *key == raw).unwrap()];
                let slot = u.fn_id(raw);
                match (u.fns[slot as usize].key(), kept) {
                    (key, Some(kept)) => assert_eq!(key, &FnKey::Glue(GLUE_DROP, kept)),
                    (key, None) => assert!(matches!(key, &FnKey::Glue(g, _) if crate::jit::is_drop_plan_glue(g)), "{key:?}"),
                }
                let mut names = Names::default();
                let mut encoder = TypeEncoder { front: false, names: &mut names, recorder: &recorder };
                assert!(!encoder.names_leaf(u, &from.arena, leaf, u.fns[slot as usize].key(), None, &mut checked));
                let r = encoder.share_slot(u, &from.arena, slot, Some((leaf, scope(&from, leaf))), None, &mut checked).unwrap();
                assert_eq!(matches!(names.arena.node(r), Node::DropPlan(_)), kept.is_none());
                assert_ne!(names.arena.sym(r), from.arena.sym(leaf));
                let mut fresh = Names::default();
                let whole = TypeEncoder { front: false, names: &mut fresh, recorder: &recorder }.slot(u, slot).unwrap();
                assert!((names.arena.sym(r), scope(&names, r)) == (fresh.arena.sym(whole), scope(&fresh, whole)));
            }
        });
        unit.retired = true;
    }
}
