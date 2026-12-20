//! Offline discovery is separate from launch. A catalog hit is only a
//! candidate until its structural identity, measured closure, proof,
//! machine record and reachable initializer graph have all checked out.
use super::*;
use pool_desktop::DesktopPool;
use pool_publish::PoolPublisher;
use pool_runtime::desktop::Lease;
use pool_stream::{Packed, Stream};
use relax_pool_wire::{FileId16, NeverCancel, PoolFile, PoolFileKind, PoolLease, RelocRole,
    index::{DataEntry, FunctionEntry}, page::{BlockPack, Catalog, PageEntry, PageKind}, record::RecordKind};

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

    fn function(&self, sym: Id, family: Id, probes: Option<&mut pool_source::Probes>) -> Result<Option<(FunctionEntry, BlockPack, &[u8])>, String> {
        match self {
            Self::Image(page) => page.function(sym, family, probes),
            Self::Store(store) => Ok(store.function(sym)),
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
}

struct Query {
    index: usize,
    slot: u32,
    sym: Id,
    family: Id,
    mode: LoweringMode,
    krate: Id,
}

struct Winner {
    body: Packed,
    head: BlockPack,
    calls: Vec<Id>,
    proof_inputs: Vec<(Id, pool_dag::Scope)>,
}

type OpenPack = std::sync::OnceLock<Result<(BlockPack, pool_pack::DetachedPack), String>>;

struct Reader {
    pin: Lease,
    packs: FxHashMap<FileId16, OpenPack>,
}

impl Reader {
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

pub(super) struct Reuse {
    times: Times,
    reader: Reader,
    pages: Vec<Page>,
    prior: Option<PageEntry>,
    // A forced build compiles every body and can retain only byte-identical output.
    bindings: Option<pool_bind::PrecompileBindings>,
    hits: FxHashMap<Id, usize>,
    rejected: BTreeMap<String, usize>,
}

impl Reuse {
    fn open(publisher: Arc<PoolPublisher<DesktopPool>>, recorder: &PoolRecorder, u: &Unit, force: bool,
        base: &mut pool_index::InstallBase, index: &mut pool_identity::DefPathIndex) -> Result<Option<Self>, String> {
        let start = std::time::Instant::now();
        let Some(pin) = Lease::pin(publisher).map_err(|e| e.to_string())? else { return Ok(None) };
        let tuple = pin.selector().current;
        base.generation = tuple.generation;
        let root = pool_pack::read_root(&pin, &pin, tuple, &NeverCancel).map_err(|e| e.to_string())?;
        if !pool_index::is_paged(&root) { return Ok(None); }
        let catalog = Catalog::decode(&root, tuple, &pool_pack::WireSha).map_err(|e| e.to_string())?;
        let current = &recorder.seal;
        let (entries, mut prior) = pool_source::candidates(catalog.pages(), current, force).map_err(|e| e.to_string())?;
        if entries.is_empty() { return Ok(None); }
        let verbose = u.session.options.verbose;
        let open = |entry: &PageEntry| -> Result<Option<Page>, String> {
            let _slot = crate::zone_alloc::slots();
            if entry.kind == PageKind::Image { return Ok(Page::open_image(&pin, entry, recorder, verbose)); }
            let Some(graph) = &recorder.graph else { return Ok(None) };
            let accept = |seal: &AppSeal, journaled: Id|
                seal.key == current.key && pool_source::compatible(seal, current) && journaled == graph.global;
            match checkpoint::Resume::open(&pin, entry, accept) {
                Ok(Some(store)) => {
                    let app = TargetFacts::new(&store.seal, store.seal.abi)?.environment;
                    Ok(Some(Page { source: Source::Store(Box::new(store)), key: entry.key.app_id_digest,
                        app, installed: FxHashSet::default(), hits: 0, empty_waves: 0, probes: None }))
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
            let jobs: Vec<_> = entries.iter().map(|entry| scope.spawn(move || open(entry))).collect();
            let bindings = if force { None } else {
                Some(pool_bind::PrecompileBindings::new(u, &recorder.crates, &recorder.anchors, index)?)
            };
            let mut pages = Vec::new();
            for job in jobs {
                if let Some(page) = job.join().map_err(|_| "adoption catalog worker failed")?? { pages.push(page); }
            }
            Ok::<_, String>((pages, bindings))
        })?;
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
        Ok(Some(Self { times, reader: Reader { pin, packs }, pages, prior, bindings,
            hits: FxHashMap::default(), rejected: BTreeMap::new() }))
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
        if bytes[..] != body.bytes[..] { return None; }
        let record = record::StampedFnRecord::decode_verified_parts(&bytes, entry.object_id, pool_cert::sha).ok()?;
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

struct Initializer {
    image: Image,
    refs: Vec<Id>,
    entry: DataEntry,
    pack: BlockPack,
    digest: Id,
}

impl Initializer {
    fn read(source: &pool_source::Source, reader: &Reader, id: Id) -> Result<Self, String> {
        let (entry, pack, digest, metadata) = source.data(id)?.ok_or("missing adopted initializer")?;
        let bytes = reader.open(pack)?.bytes(&entry.locator, id, RecordKind::Data, &NeverCancel).map_err(|e| e.to_string())?;
        let record = record::DataRecord::decode_verified_parts(&bytes, digest, pool_cert::sha).map_err(|e| e.to_string())?;
        let meta = pool_data::DataMeta::decode(metadata, &record).map_err(|e| e.to_string())?;
        let kind = pool_pack::index_data_kind(record.kind, meta.owner == pool_data::Owner::Static).map_err(|e| e.to_string())?;
        if (record.data_id, record.size, u64::from(record.align), kind) != (id, entry.size, entry.align, entry.kind) {
            return Err("adopted data layout".into());
        }
        let refs = record.syms.iter().filter(|s| *s != record::SELF_SYM).collect();
        Ok(Self { image: Image { bytes, meta }, refs, entry, pack, digest })
    }
}

/// One verification worker's results. Keep only the direct targets of
/// verified bodies, and only until their owner has committed this chunk.
#[derive(Default)]
struct Part {
    results: Vec<Result<Option<Winner>, String>>,
    probes: pool_source::Probes,
    instances: FxHashMap<Id, (SymRef, FnKey, pool_dag::Scope)>,
    data: FxHashMap<Id, Result<Initializer, String>>,
}

impl Part {
    fn prepare(&mut self, page: &Page, reader: &Reader, graph: &pool_dag::Graph, names: &Names,
        measured: &FxHashMap<Id, pool_dag::Scope>, bindings: &pool_bind::PrecompileBindings, front: &crate::jit::FrontShared) {
        let Ok(arena) = page.source.arena() else { return };
        let descriptors = match &page.source {
            Source::Image(image) => {
                let Ok(directory) = image.directory() else { return };
                &directory.descriptors
            }
            Source::Store(store) => &store.descriptors,
        };
        let read = crate::jit::front_read("precompile binding");
        let Some(_) = read.live(front) else { return };
        let u = read.unit_of(front);
        let mut decode = bindings.worker();
        for winner in self.results.iter().filter_map(|r| r.as_ref().ok()?.as_ref()) {
            let keys = winner.body.refs().chain(winner.body.inputs()).map(|id| (id, None))
                .chain(winner.proof_inputs.iter().map(|&(id, scope)| (id, Some(scope))));
            for (key, proof) in keys {
                if proof.is_some() && names.scope(&key).is_some() || bindings.confirmed(&key).is_some() { continue; }
                if let Some(desc) = descriptors.get(&key) {
                    if let (Source::Image(source), Some(id)) = (&page.source, stored_by(desc)) {
                        if !page.installed.contains(&key) {
                            self.data.entry(id).or_insert_with(|| Initializer::read(source, reader, id));
                        }
                    }
                    continue;
                }
                let std::collections::hash_map::Entry::Vacant(e) = self.instances.entry(key) else { continue };
                let Some(r) = arena.lookup(&key) else { continue };
                let Some(instance) = decode(u, arena, r) else { continue };
                let Some(scope) = proof.or_else(|| measured.get(&key).copied().or_else(|| names.scope(&key)))
                    .or_else(|| graph.symbol(arena, r)) else { continue };
                e.insert((r, instance, scope));
            }
        }
    }
}

/// All changes to the receiving image are committed together after checking
/// the record and walking the transitive data graph. A bad pack is a miss.
#[derive(Default)]
struct Edges {
    symbols: FxHashMap<Id, Desc>,
    defs: FxHashMap<Id, Arc<[u8]>>,
    files: Vec<(u32, Id)>,
    images: FxHashMap<Id, Image>,
    data: Vec<(DataEntry, Id, BlockPack)>,
    code: Vec<Id>,
}

impl Edges {
    fn follow(&mut self, page: &Page, reader: &Reader, recorder: &PoolRecorder, names: &Names,
        u: &Unit, bindings: &pool_bind::PrecompileBindings, body: &Packed,
        placed: &pool_stream::Placements, part: &mut Part) -> Result<(), String> {
        let source = &page.source;
        let (descriptors, defs) = match source {
            Source::Image(image) => {
                let dir = image.directory()?;
                (&dir.descriptors, &dir.defs)
            }
            Source::Store(store) => (&store.descriptors, &store.defs),
        };
        let mut direct = body.refs().rev();
        let mut todo = Vec::new();
        self.code.reserve(direct.size_hint().0 + body.inputs().size_hint().0);
        self.code.extend(body.inputs());
        while let Some(key) = todo.pop().or_else(|| direct.next()) {
            let Some(desc) = descriptors.get(&key) else {
                self.code.push(key);
                continue;
            };
            if page.installed.contains(&key) || self.symbols.contains_key(&key) { continue; }
            if let Some(old) = names.symbols.get(&key).map_err(|e| e.to_string())?.as_deref() {
                if old != desc { return Err("symbol changed".into()); }
            }
            self.symbols.insert(key, desc.clone());
            let definition = match desc {
                Desc::Thunk(s) | Desc::TierRec { slot: s, .. } => { self.code.push(*s); None }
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
                Desc::Site { file, .. } => {
                    self.files.push((bindings.site_file(*file).ok_or("source site moved")?, *file));
                    None
                }
                _ => None,
            };
            if let Some(d) = definition {
                let bytes = defs.get(&d).ok_or("missing source definition")?;
                if names.defs.get(&d).is_some_and(|b| b != bytes) { return Err("source definition changed".into()); }
                if matches!(desc, Desc::ThreadLocal(_) | Desc::Static(_) | Desc::StaticAddr(_)) {
                    let logical = DefPathId::namespace(bytes).ok_or("missing static namespace")?;
                    let scope = recorder.graph.as_ref().and_then(|g| g.definition(logical)).ok_or("missing static inputs")?;
                    let (domain, def, storage): (&[u8], _, _) = match desc {
                        Desc::ThreadLocal(t) => (b"relax-target-tls-v2", t.def, t.initializer),
                        _ => (b"relax-target-static-v2", pool_pack::digest(bytes), d),
                    };
                    if pool_cert::key_of(domain, &[&def.0, &scope.env.0]) != storage {
                        return Err("static initializer changed".into());
                    }
                }
                self.defs.insert(d, bytes.clone());
            }
            let Some(id) = stored_by(desc) else { continue };
            if self.images.contains_key(&id) { continue; }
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
                    vtable.makers.clear();
                    todo.push(vtable.made);
                }
                todo.extend(r.syms.iter().filter(|s| *s != record::SELF_SYM));
                self.images.insert(id, image);
                continue;
            };
            if let Some((_, prior)) = placed.data.get(&id) {
                let (_, _, digest, _) = source.data(id)?.ok_or("missing adopted initializer")?;
                if *prior != digest { return Err("conflicting initializer digest".into()); }
                continue;
            }
            let Initializer { image: Image { bytes, mut meta }, refs, entry, pack, digest } =
                part.data.remove(&id).unwrap_or_else(|| Initializer::read(source, reader, id))?;
            // The compiler or a checkpoint can reach this initializer
            // first. Retain the proven location in either discovery order.
            if let Some(old) = names.images.get(&id).map_err(|e| e.to_string())? {
                if old.bytes != bytes || old.meta.layout != meta.layout { return Err("conflicting initializer".into()); }
                self.data.push((entry, digest, pack));
                continue;
            }
            if let Some(vtable) = &mut meta.vtable {
                // A maker is a reverse edge in this app's image only.
                vtable.makers.clear();
                todo.push(vtable.made);
            }
            todo.extend(refs);
            self.images.insert(id, Image { bytes, meta });
            self.data.push((entry, digest, pack));
        }
        Ok(())
    }

    fn install(self, page: &mut Page, names: &mut Names, stream: &mut Stream) {
        if self.symbols.is_empty() { return; }
        page.installed.extend(self.symbols.keys().copied());
        names.symbols.pending.extend(self.symbols);
        names.defs.extend(self.defs);
        names.files.extend(self.files.into_iter().map(|(file, id)| (file, Some(id))));
        names.images.pending.extend(self.images);
        for (row, digest, pack) in self.data {
            stream.placed.heads.insert(pack.entry.pack_id, pack);
            stream.placed.data.insert(row.data_id, (row, digest));
        }
    }
}

impl Page {
    fn note_wave(&mut self, current: Id, queries: usize, before: usize) {
        if self.key == current { return; }
        if self.hits != before { self.empty_waves = 0; }
        else if queries >= 256 { self.empty_waves += 1; }
    }

    fn open_image(pin: &Lease, entry: &PageEntry, recorder: &PoolRecorder, verbose: bool) -> Option<Self> {
        let source = match pool_source::Source::open(pin, entry, &recorder.seal) {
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
            installed: FxHashSet::default(), hits: 0, empty_waves: 0, probes: verbose.then(Default::default) })
    }

    /// Workers check immutable bytes. Only the owner assigns new runtime
    /// slots and extends the walk, always in the original discovery order.
    fn check_wave(&self, reader: &Reader, recorder: &PoolRecorder, names: &Names,
        queries: &[Query], bindings: &pool_bind::PrecompileBindings, front: &crate::jit::FrontShared) -> Result<Vec<Part>, String> {
        // The first hit opens and verifies the dictionary in parallel.
        // Leave the workers free for it instead of blocking them on OnceLock.
        let mut out = Vec::new();
        let mut first = Part::default();
        if let Source::Image(page) = &self.source {
            let mut measured = FxHashMap::default();
            for q in queries {
                if page.opened() { break; }
                let probes = self.probes.as_ref().map(|_| &mut first.probes);
                first.results.push(self.checked(reader, recorder, names, &mut measured, q, probes));
            }
        }
        let queries = &queries[first.results.len()..];
        if !first.results.is_empty() { out.push(first); }
        let n = queries.len();
        if n == 0 { return Ok(out); }
        let workers = crate::cache::image_workers().min(n.div_ceil(64)).max(1);
        let per = n.div_ceil(workers);
        let check = |part: &[Query]| {
            let _slot = crate::zone_alloc::slots();
            let mut probes = pool_source::Probes::default();
            let mut measured = FxHashMap::default();
            let results = part.iter().map(|q| self.checked(reader, recorder, names, &mut measured, q,
                self.probes.as_ref().map(|_| &mut probes))).collect();
            let mut chunk = Part { results, probes, ..Default::default() };
            if workers > 1 && chunk.results.iter().any(|r| matches!(r, Ok(Some(_)))) {
                if let Some(graph) = &recorder.graph {
                    chunk.prepare(self, reader, graph, names, &measured, bindings, front);
                }
            }
            chunk
        };
        if workers == 1 { out.push(check(queries)); return Ok(out); }
        crate::pool::scope(|scope| {
            let check = &check;
            let jobs: Vec<_> = queries[per..].chunks(per).map(|part| scope.spawn(move || check(part))).collect();
            out.push(check(&queries[..per]));
            for job in jobs { out.push(job.join().map_err(|_| "adoption worker failed")?); }
            Ok(out)
        })
    }

    fn checked(&self, reader: &Reader, recorder: &PoolRecorder, names: &Names,
        measured: &mut FxHashMap<Id, pool_dag::Scope>, query: &Query,
        probes: Option<&mut pool_source::Probes>) -> Result<Option<Winner>, String> {
        let Query { sym, family, mode, .. } = *query;
        let Some((entry, pack, proof)) = self.source.function(sym, family, probes)? else { return Ok(None) };
        if entry.fn_code_key != family || entry.verdict.mode != mode { return Ok(None); }
        let proof = pool_cert::StoredProof::open(proof, &entry.cert_digest).map_err(|_| "invalid adoption proof")?;
        let cert = proof.cert();
        if cert.summary_digest() != entry.dep_summary_digest { return Err("adoption summary changed".into()); }
        let graph = recorder.graph.as_ref().ok_or("unmeasured pool graph")?;
        let arena = self.source.arena()?;
        let (arch, stamp) = cert.features().ok_or("missing adoption features")?;
        // Each worker measures an instance's substitutions once across
        // all reads, retained-input proofs and direct edges in its chunk.
        let scope = graph.body(sym, cert.reads(), stamp.ir_feature_mask, |key| {
            if let Some(known) = names.scope(&key) { return Some(known); }
            Some(*match measured.entry(key) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => e.insert(graph.symbol(arena, arena.lookup(&key)?)?),
            })
        }).ok_or("missing input crate")?;
        let proof = proof.reproject(sym, scope, self.app, &recorder.facts).map_err(|_| "stale adoption proof")?;
        let cert = proof.cert();
        let bytes = reader.open(pack)?.bytes(&entry.locator, entry.object_id, RecordKind::Fn, &NeverCancel).map_err(|e| e.to_string())?;
        let stamped = record::StampedFnRecord::decode_verified_parts(&bytes, entry.object_id, pool_cert::sha).map_err(|e| e.to_string())?;
        let r = stamped.body;
        if r.verdict != entry.verdict || !pool_stream::baseline_tier(r.verdict) || !r.verdict.eligible() || r.verdict.provisional
            || r.object_id != entry.object_id || r.fn_code_key != family || r.cert_digest != entry.cert_digest
            || (arch, stamp) != (r.target_arch, stamped.stamp) || !cert.matches_profile(&r)
            || !pool_runtime::host_features_current(r.target_arch, stamped.stamp)
            || (u64::from(r.abi_flags) & !recorder.seal.feature_flags) != 0
            || !r.reload_deps().map_err(|e| e.to_string())?.0.iter().eq(cert.reload_deps(sym)) {
            return Err("stale adoption record".into());
        }
        let calls = r.relocs.iter().filter(|r| matches!(r.role, RelocRole::Call | RelocRole::Body | RelocRole::Slot))
            .map(|w| r.syms.get(w.local as usize).ok_or("direct call target")).collect::<Result<Vec<_>, _>>()?;
        let proof_inputs = cert.reads().iter().filter_map(pool_cert::CertRead::proof_input)
            .filter_map(|key| measured.get(&key).map(|&scope| (key, scope))).collect();
        let mut body = Packed::adopted(sym, &r, &proof, entry.locator).map_err(|e| e.to_string())?;
        body.published = matches!(self.source, Source::Image(_));
        Ok(Some(Winner { body, head: pack, calls, proof_inputs }))
    }
}

impl TypeEncoder<'_> {
    /// A leaf has no page-local child references. Check the actual
    /// normalized key byte for byte, then reuse the authenticated entry
    /// and the scope measured by the worker in the receiving graph.
    fn share_instance(&mut self, u: &Unit, arena: &SymArena, r: SymRef, scope: pool_dag::Scope,
        d: DefId, types: &[TyId]) -> Result<SymRef, String> {
        let Node::Instance { def, args } = arena.node(r) else { return Err("expected receiver instance".into()) };
        if self.recorder.logical(u, u.prog.def(d).krate).map(|id| id.0) != Some(arena.krate(r))
            || self.path(u, d).map(|(_, path)| path) != Some(&def.0) || args.len() != types.len()
            || !args.iter().zip(types).all(|(arg, &ty)| match arg {
                Arg::Ty(t) => match self.names.types.get(&ty) {
                    Some(bytes) => bytes == t,
                    None => self.ty(u, ty).as_ref() == Some(t),
                },
                Arg::Const { .. } => false,
            }) {
            return Err("receiver instance identity changed".into());
        }
        let local = self.names.arena.share_instance(arena, r).map_err(|e| e.to_string())?;
        self.names.note_scope(local, scope);
        Ok(local)
    }
}

impl Part {
    fn bind(&mut self, u: &Unit, names: &mut Names, recorder: &PoolRecorder, arena: &SymArena,
        bindings: &mut pool_bind::PrecompileBindings, key: Id, proof: Option<pool_dag::Scope>) -> Result<Option<u32>, String> {
        if proof.is_some() && names.scope(&key).is_some() { return Ok(None); }
        if let Some(id) = bindings.confirmed(&key) { return Ok(proof.is_none().then_some(id)); }
        let mut prepared = self.instances.remove(&key);
        let mut encoder = TypeEncoder { front: false, names, recorder };
        if let Some(scope) = proof {
            let r = arena.lookup(&key).ok_or("unknown proof input")?;
            if let Some((d, types)) = bindings.proof_instance(u, arena, r, prepared.take().map(|(_, key, _)| key)) {
                encoder.share_instance(u, arena, r, scope, d, &types)?;
                return Ok(None);
            }
        }
        let id = if let Some((r, instance, scope)) = prepared {
            let id = bindings.candidate(u, key, instance).ok_or("unresolved receiver slot")?;
            if id as usize >= u.fns.len() { return Err("invalid receiver slot".into()); }
            let f = &u.fns[id as usize];
            let FnKey::Inst(d, types) = f.key() else { return Err("receiver identity changed".into()) };
            if f.alias_of().is_some() || encoder.names.slots.get(&id).is_some_and(|&old| encoder.names.arena.sym(old) != key) {
                return Err("receiver slot changed".into());
            }
            let local = encoder.share_instance(u, arena, r, scope, *d, types)?;
            encoder.names.note_slot(id, local);
            id
        } else {
            // Alias pairs, coroutine owners and drop plans use the full
            // structural encoder, including every local child reference.
            let id = bindings.slot(u, arena, key).ok_or("unresolved receiver slot")?;
            let r = encoder.slot(u, id).ok_or("unmeasured receiver slot")?;
            if encoder.names.arena.sym(r) != key { return Err("receiver identity changed".into()); }
            id
        };
        bindings.confirm(key, id);
        Ok(proof.is_none().then_some(id))
    }
}

impl Reuse {
    fn adopt(&mut self, recorder: &PoolRecorder, u: &mut Unit, names: &mut Names, stream: &mut Stream,
        ids: &mut Vec<u32>, mut add: impl FnMut(u32)) -> Result<Vec<u32>, String> {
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
            queries.push(Query { index, slot, sym, family, mode, krate: names.arena.krate(r) });
        }
        self.times.families += start.elapsed();
        let mut i = 0;
        while !queries.is_empty() {
            if i == self.pages.len() {
                if self.prior.is_none() { break; }
                let root = recorder.logical(u, crate::layout::root_crate());
                if !self.pages.is_empty() && (queries.len() < 64 || !queries.iter().any(|q| Some(CrateLogicalId(q.krate)) == root)) {
                    break;
                }
                let Some(entry) = self.prior.take() else { break };
                let start = std::time::Instant::now();
                let page = Page::open_image(&self.reader.pin, &entry, recorder, u.session.options.verbose);
                self.times.open += start.elapsed();
                let Some(page) = page else { continue };
                self.pages.push(page);
            }
            let page = &mut self.pages[i];
            i += 1;
            let start = std::time::Instant::now();
            let before = page.hits;
            let parts = page.check_wave(&self.reader, recorder, names, &queries, bindings, &u.front)?;
            self.times.verify += start.elapsed();
            let start = std::time::Instant::now();
            let mut cursor = queries.iter();
            for mut part in parts {
                if let Some(total) = &mut page.probes {
                    total.absent += part.probes.absent;
                    total.revised += part.probes.revised;
                    total.inactive += part.probes.inactive;
                }
                for result in std::mem::take(&mut part.results) {
                    let query = cursor.next().ok_or("excess adoption results")?;
                    let attempt = || -> Result<Option<_>, String> {
                        let Some(Winner { body, head, calls, proof_inputs }) = result? else { return Ok(None) };
                        let mut edges = Edges::default();
                        edges.follow(page, &self.reader, recorder, names, u, bindings, &body, &stream.placed, &mut part)?;
                        let arena = page.source.arena()?;
                        let mut follow = Vec::with_capacity(edges.code.len());
                        for (key, proof) in edges.code.iter().map(|&s| (s, None)).chain(proof_inputs.into_iter().map(|(s, scope)| (s, Some(scope)))) {
                            if let Some(id) = part.bind(u, names, recorder, arena, bindings, key, proof)? {
                                follow.push(u.resolve_alias(id));
                            }
                        }
                        let calls = calls.into_iter().map(|key| bindings.confirmed(&key).ok_or("unbound direct call"))
                            .collect::<Result<Vec<_>, _>>()?;
                        Ok(Some((body, head, edges, calls, follow)))
                    };
                    let (body, head, edges, calls, follow) = match attempt() {
                        Ok(Some(hit)) => hit,
                        Ok(None) => continue,
                        Err(why) => { *self.rejected.entry(why).or_default() += 1; continue; }
                    };
                    edges.install(page, names, stream);
                    stream.retain(query.slot, body, head)?;
                    u.fns[query.slot as usize].meta_mut().calls = calls.into_boxed_slice();
                    for k in follow { add(k); }
                    *self.hits.entry(query.krate).or_default() += 1;
                    page.hits += 1;
                    accepted[query.index] = true;
                }
            }
            if cursor.next().is_some() { return Err("missing adoption results".into()); }
            page.note_wave(recorder.seal.key.app_id_digest, queries.len(), before);
            queries.retain(|q| !accepted[q.index]);
            self.times.bind += start.elapsed();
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
            app: d(2), installed: Default::default(), hits: 0, empty_waves: 0, probes: None };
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
    pub(in crate::cache) fn begin_stream(&self, publisher: Arc<PoolPublisher<DesktopPool>>,
        session: std::sync::Weak<pool_runtime::LivePoolSession>,
        u: &Unit, roots: &[u32], force: bool) -> Result<(), String> {
        let mut stream = Stream::new(&publisher, roots)?;
        let mut index = pool_identity::DefPathIndex::new(&u.prog, &self.anchors);
        let reuse = Reuse::open(publisher, self, u, force, &mut stream.placed.base, &mut index).unwrap_or_else(|e| {
            eprintln!("relax precompile: unable to open prior images: {e}");
            None
        });
        // Only the journal of this seal can be replaced by a shorter one.
        let resume_count = reuse.as_ref().and_then(|r| r.pages.iter().find_map(|p| match &p.source {
            Source::Store(store) if store.seal == self.seal => Some(store.len()),
            _ => None,
        })).unwrap_or(0);
        let mut captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
        if captured.stream.is_some() { return Err("duplicate precompile stream".into()); }
        captured.journal = Some(Box::new(Checkpoints {
            session, saved: 0, resume_count, journal: checkpoint::Journal::default(),
        }));
        captured.names.index = Some(index);
        captured.stream = Some(Box::new(stream));
        captured.reuse = reuse.map(Box::new);
        Ok(())
    }

    pub(crate) fn adopt(&self, u: &mut Unit, ids: &mut Vec<u32>, add: impl FnMut(u32)) -> Result<Vec<u32>, String> {
        let mut captured = self.captured.lock().unwrap_or_else(|e| e.into_inner());
        let Captures { names, stream, reuse, .. } = &mut *captured;
        let (Some(stream), Some(reuse)) = (stream, reuse) else { return Ok(Vec::new()) };
        reuse.adopt(self, u, names, stream, ids, add)
    }
}
