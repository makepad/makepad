//! A precompile store is an ordered journal of immutable metadata records. Its catalog
//! holds both the journal and the code packs. Code and its locators never move on save.
//! The journal opens with the seal and global compile digest it was written under, so a
//! build over edited sources can take it as a candidate source like any image.
use super::*;
use pool_pack::{IndexModel, NewPack, PackGoals, PoolOpError, WireSha};
use relax_pool_wire::{FileId16, NeverCancel, PoolFile, PoolFileKind, PoolReader, WireReader, WireWriter,
    frame::PackLayout, index::{DataEntry, FunctionEntry, LiveKind, PackEntry}, page::{BlockPack, PageEntry, PageKind},
    record::{DataRecord, DiagTail, Record, Table}};

const MAGIC: &[u8; 8] = b"RLXO3CP2";
const DICT: u8 = 1;
const PACK: u8 = 2;
const BODY: u8 = 3;
const SYMBOL: u8 = 4;
const DEF: u8 = 5;
const IMAGE: u8 = 6;
const SEAL: u8 = 7;

fn put(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn get<'a>(r: &mut WireReader<'a>) -> Result<&'a [u8], WireError> {
    let len = relax_pool_wire::to_usize(r.u64()?, "checkpoint field")?;
    r.take(len)
}

type PackedChunk = (PackEntry, DataEntry);
type StageChunk<'a> = dyn Fn(NewPack) -> Result<(), PoolOpError> + Sync + 'a;
type Receipt = Result<(IndexModel, pool_index::InstallBase), String>;

/// Once the dictionary closes, all remaining rows borrow immutable
/// placements. A pack worker can encode them directly in its own chunk.
enum Tail<'a> {
    Pack(&'a BlockPack),
    Body(&'a pool_stream::Packed, &'a [u8]),
}

// Each cut is forced by the first row of the next chunk. Even before its
// header, two consecutive chunks are therefore too large for a single pack.
// Hand off the closed buffer while the writer is still encoding later rows.
struct Chunks<'scope, 'env> {
    scope: &'scope crate::pool::Scope<'scope, 'env>,
    goals: &'scope PackGoals,
    stage: &'scope StageChunk<'scope>,
    workers: usize,
    next: u64,
    buffer: Vec<u8>,
    tail: Vec<Tail<'scope>>,
    tail_len: usize,
    pending: std::collections::VecDeque<crate::pool::ScopedJoinHandle<'scope, Result<PackedChunk, PoolOpError>>>,
    ready: Vec<PackedChunk>,
    // At most the last packing batch travels to the stream writer.
    // A single oversized row switches back to synchronous staging.
    deferred: bool,
    encoded: Vec<crate::pool::ScopedJoinHandle<'scope, Result<Vec<u8>, WireError>>>,
}

impl<'scope, 'env> Chunks<'scope, 'env> {
    fn new(scope: &'scope crate::pool::Scope<'scope, 'env>, goals: &'scope PackGoals, next: u64, workers: usize,
        stage: &'scope StageChunk<'scope>) -> Self {
        Self { scope, goals, stage, workers, next, buffer: Vec::new(), tail: Vec::new(), tail_len: 0,
            pending: Default::default(), ready: Vec::new(), deferred: false, encoded: Vec::new() }
    }

    fn goal(&self) -> usize { self.goals.pack_raw as usize - DataRecord::FIXED_LEN }

    fn cut(&mut self, size: usize) -> Result<(), PoolOpError> {
        if !self.buffer.is_empty() && (self.buffer.len() + self.tail_len).saturating_add(size) >= self.goal() {
            self.seal(false)?;
            self.buffer.reserve(self.goal());
        }
        if self.buffer.is_empty() {
            self.buffer.extend_from_slice(MAGIC);
            self.buffer.extend_from_slice(&self.next.to_le_bytes());
            self.next += 1;
        }
        Ok(())
    }

    fn row(&mut self, kind: u8, size: usize) -> Result<&mut Vec<u8>, PoolOpError> {
        if !self.tail.is_empty() { return Err(invalid("checkpoint row order").into()); }
        self.cut(size)?;
        self.buffer.push(kind);
        Ok(&mut self.buffer)
    }

    fn defer(&mut self, row: Tail<'scope>) -> Result<(), PoolOpError> {
        let size = match row {
            Tail::Pack(_) => BlockPack::LEN,
            Tail::Body(_, proof) => Id::LEN + FunctionEntry::LEN + 8 + proof.len(),
        };
        self.cut(size)?;
        self.tail_len += 1 + size;
        self.tail.push(row);
        Ok(())
    }

    fn fill(mut bytes: Vec<u8>, tail: Vec<Tail<'_>>) -> Result<Vec<u8>, WireError> {
        for row in tail {
            match row {
                Tail::Pack(head) => { bytes.push(PACK); head.encode(&mut bytes)?; }
                Tail::Body(f, proof) => {
                    bytes.push(BODY);
                    bytes.put(&f.shape.owner.0)?;
                    f.entry.encode(&mut bytes)?;
                    put(&mut bytes, proof);
                }
            }
        }
        Ok(bytes)
    }

    fn build(bytes: Vec<u8>, goals: &PackGoals, stage: &StageChunk<'_>) -> Result<PackedChunk, PoolOpError> {
        let data_id = pool_pack::digest(&bytes);
        let size = bytes.len() as u64;
        let record = Record::Data(DataRecord {
            data_id, kind: record::DataKind::Rodata, align: 1, size,
            init: &bytes, syms: Table::new(&[]), relocs: Table::new(&[]), diag: DiagTail::EMPTY,
        });
        let (packs, placed) = pool_pack::build_packs(&[record], goals, &pool_pack::FileIds::new())?;
        let [pack]: [NewPack; 1] = packs.try_into().map_err(|_| invalid("checkpoint pack count"))?;
        let entry = pack.entry;
        // A worker can retire the compressed bytes as soon as its claim
        // is durable. The catalog still takes receipts in journal order.
        stage(pack)?;
        Ok((entry, DataEntry { data_id, locator: placed[&data_id], size, align: 1,
            kind: relax_pool_wire::index::DataKind::Immutable }))
    }

    fn stage_batch(raw: Vec<Vec<u8>>, goals: &PackGoals, stage: &StageChunk<'_>) -> Result<Vec<PackedChunk>, PoolOpError> {
        let mut raw = raw.into_iter();
        let Some(first) = raw.next() else { return Ok(Vec::new()) };
        crate::pool::scope(|scope| {
            let jobs: Vec<_> = raw.map(|bytes| scope.spawn(move || Self::build(bytes, goals, stage))).collect();
            let mut ready = Vec::with_capacity(1 + jobs.len());
            ready.push(Self::build(first, goals, stage)?);
            for job in jobs {
                ready.push(job.join().map_err(|_| invalid("checkpoint pack worker"))??);
            }
            Ok(ready)
        })
    }

    fn encoded(&mut self) -> Result<Vec<Vec<u8>>, WireError> {
        self.encoded.drain(..).map(|job| job.join().map_err(|_| invalid("checkpoint row worker"))?).collect()
    }

    fn drain(&mut self, keep: usize) -> Result<(), PoolOpError> {
        while self.pending.len() > keep {
            let job = self.pending.pop_front().unwrap();
            self.ready.push(job.join().map_err(|_| invalid("checkpoint pack worker"))??);
        }
        Ok(())
    }

    fn seal(&mut self, last: bool) -> Result<(), PoolOpError> {
        // The caller fills one pack while workers own the rest of the
        // packing budget. Oversized initializers still run on their own.
        let goals = self.goals;
        let stage = self.stage;
        let mut bytes = std::mem::take(&mut self.buffer);
        let tail = std::mem::take(&mut self.tail);
        let tail_len = std::mem::take(&mut self.tail_len);
        let large = bytes.len() + tail_len > self.goal();
        let fill = move || {
            bytes.reserve_exact(tail_len);
            Self::fill(bytes, tail)
        };
        if self.deferred {
            if large || self.encoded.len() == self.workers {
                let raw = self.encoded()?;
                self.ready.extend(Self::stage_batch(raw, goals, stage)?);
            }
            if !large {
                self.encoded.push(self.scope.spawn(fill));
                return Ok(());
            }
            self.deferred = false;
        }
        let build = move || Self::build(fill()?, goals, stage);
        if self.workers > 1 && !last && !large {
            self.drain(self.workers - 2)?;
            self.pending.push_back(self.scope.spawn(build));
        } else {
            if large { self.drain(0)?; }
            let chunk = build()?;
            self.drain(0)?;
            self.ready.push(chunk);
        }
        Ok(())
    }

    fn pack(mut self, model: &mut IndexModel) -> Result<(u64, Vec<Vec<u8>>), PoolOpError> {
        if !self.buffer.is_empty() { self.seal(true)?; }
        let raw = self.encoded()?;
        Ok((Self::record(model, self.ready)?, raw))
    }

    fn record(model: &mut IndexModel, rows: Vec<PackedChunk>) -> Result<u64, PoolOpError> {
        let mut bytes = 0;
        for (pack, row) in rows {
            if model.packs.insert(pack.pack_id, pack).is_some() { return Err(invalid("checkpoint pack collision").into()); }
            if model.data.insert(row.data_id, row).is_some() { return Err(invalid("duplicate checkpoint chunk").into()); }
            let key = model.live.len() as u128;
            model.live.insert((key, row.data_id), pool_pack::LiveModel { kind: LiveKind::Data, tier: 0, age: 0, needs: vec![] });
            bytes += pack.file_len;
        }
        Ok(bytes)
    }
}

#[derive(Default)]
pub(super) struct Journal {
    model: IndexModel,
    pending: Option<std::sync::mpsc::Receiver<Receipt>>,
    nodes: usize,
    subset: Option<pool_symbols::DictSubset>,
    completed: usize,
    proofs: crate::pack::Scratch,
    descriptors: FxHashSet<Id>,
    defs: FxHashSet<Id>,
    images: FxHashSet<Id>,
}

impl Journal {
    pub(super) fn join(&mut self, stream: &mut pool_stream::Stream) -> Result<(), String> {
        if let Some(result) = self.pending.take() {
            (self.model, stream.placed.base) = result.recv().map_err(|_| "checkpoint writer exited")??;
        }
        Ok(())
    }

    pub(super) fn save(&mut self, names: &Names, stream: &mut pool_stream::Stream, seal: &AppSeal, global: Id,
        deferred: bool, start: Option<std::time::Instant>,
        publish: impl FnOnce(&IndexModel, &mut pool_index::InstallBase) -> Result<bool, String> + Send + 'static)
        -> Result<(), String> {
        let stage = stream.checkpoint_stage()?;
        let start_row = self.completed;
        let (bytes, raw) = self.append(names, &stream.placed.bodies, &stream.placed.heads, seal, global, &stage, deferred)
            .map_err(|e| e.to_string())?;
        let mut model = std::mem::take(&mut self.model);
        let mut base = stream.placed.base;
        let emitted = stream.emitted;
        let queued = !raw.is_empty();
        let finish = move || -> Receipt {
            let bytes = if queued {
                let ready = Chunks::stage_batch(raw, &pool_publish::desktop_goals(), &stage).map_err(|e| e.to_string())?;
                bytes + Chunks::record(&mut model, ready).map_err(|e| e.to_string())?
            } else { bytes };
            let published = publish(&model, &mut base)?;
            if let Some(start) = start.filter(|_| published) {
                eprintln!("relax precompile: checkpoint {emitted} bodies, {bytes} metadata bytes in {:.1} ms",
                    start.elapsed().as_secs_f64() * 1e3);
            }
            Ok((model, base))
        };
        if queued {
            let (send, receive) = std::sync::mpsc::sync_channel(1);
            stream.submit_checkpoint(move || { let _ = send.send(finish()); })?;
            self.pending = Some(receive);
            if let Some(start) = start { eprintln!("relax precompile: queued checkpoint in {:.1} ms", start.elapsed().as_secs_f64() * 1e3); }
        } else {
            (self.model, stream.placed.base) = finish()?;
        }
        if deferred && stream.placed.bodies[start_row..].iter()
            .map(|(_, f)| f.shape.certificate.len() as u64).sum::<u64>() >= PackGoals::PACK_RAW {
            if let Err(why) = stream.placed.spill_proofs(start_row, &mut self.proofs, &crate::dirs::cache_dir()) {
                eprintln!("relax precompile: retaining checkpoint proofs in memory: {why}");
            }
        }
        Ok(())
    }

    fn append(&mut self, names: &Names, completed: &[(u32, pool_stream::Packed)], heads: &BTreeMap<FileId16, BlockPack>,
        seal: &AppSeal, global: Id, stage: &StageChunk<'_>, deferred: bool) -> Result<(u64, Vec<Vec<u8>>), PoolOpError> {
        // A worker can hold the input, compression scratch and final pack at
        // once. Share the packing budget with the next wave of compilation.
        let goals = pool_publish::desktop_goals();
        let workers = pool_pack::pack_workers();
        let workers = if deferred { workers.div_ceil(2) } else { workers };
        crate::pool::scope(|scope| {
            let mut chunks = Chunks::new(scope, &goals, self.model.live.len() as u64, workers, stage);
            chunks.deferred = deferred;
            self.encode(&mut chunks, names, completed, heads, seal, global)?;
            chunks.pack(&mut self.model)
        })
    }

    fn encode<'s>(&mut self, chunks: &mut Chunks<'s, '_>, names: &Names, completed: &'s [(u32, pool_stream::Packed)],
        heads: &'s BTreeMap<FileId16, BlockPack>, seal: &AppSeal, global: Id) -> Result<(), PoolOpError> {
        if self.model.live.is_empty() {
            let out = chunks.row(SEAL, AppSeal::LEN + Id::LEN)?;
            seal.encode(out)?;
            out.put(&global.0)?;
        }
        let mut scratch = Vec::new();
        let delta = completed.get(self.completed..).ok_or(invalid("checkpoint cursor"))?;
        self.completed = completed.len();
        let pending = || delta.iter().map(|(_, f)| f).filter(|f| f.journaled());
        if self.nodes == 0 && delta.iter().any(|(_, f)| f.published) {
            self.subset = Some(Default::default());
        }
        let sparse = self.subset.is_some();
        let mut include = |id| -> Result<(), WireError> {
            if let Some(subset) = &mut self.subset {
                subset.add(&names.arena, names.arena.lookup(&id).ok_or(invalid("checkpoint dependency"))?);
            }
            Ok(())
        };
        if sparse {
            for f in pending() {
                include(f.shape.owner)?;
                for key in f.inputs() { include(key)?; }
                let proof = pool_cert::CertRecord::open(f.shape.proof()?, &f.entry.cert_digest)
                    .map_err(|_| invalid("checkpoint proof"))?;
                for key in proof.reads().iter().filter_map(pool_cert::CertRead::proof_input) { include(key)?; }
            }
        }
        // Only initializers reachable from finished, packed bodies belong in the journal.
        // Walk references in stack order without copying every body's
        // symbols. The stack only holds edges from the current initializer.
        let mut refs = pending().rev().flat_map(|f| f.refs().rev());
        let mut todo = Vec::new();
        while let Some(key) = todo.pop().or_else(|| refs.next()) {
            let Some(desc) = names.symbols.get(&key)? else {
                if names.arena.lookup(&key).is_none() { return Err(invalid("checkpoint symbol").into()); }
                include(key)?;
                continue;
            };
            if !self.descriptors.insert(key) { continue; }
            let desc = desc.as_ref();
            scratch.clear();
            desc.encode(&mut scratch)?;
            let out = chunks.row(SYMBOL, Id::LEN + 8 + scratch.len())?;
            out.put(&key.0)?;
            put(out, &scratch);
            let def = match desc {
                Desc::Thunk(s) | Desc::TierRec { slot: s, .. } => { include(*s)?; None }
                Desc::Static(id) | Desc::StaticAddr(id) => Some(*id),
                Desc::ThreadLocal(t) => Some(t.def),
                Desc::Foreign(i) | Desc::Missing(i) => Some(i.def),
                _ => None,
            };
            if let Some(id) = def.filter(|&d| self.defs.insert(d)) {
                let bytes = names.defs.get(&id).ok_or(invalid("checkpoint definition"))?;
                let out = chunks.row(DEF, Id::LEN + 8 + bytes.len())?;
                out.put(&id.0)?;
                put(out, bytes);
            }
            let Some(id) = stored_by(desc) else { continue };
            if !self.images.insert(id) { continue; }
            let image = names.images.get(&id)?.ok_or(invalid("missing checkpoint initializer"))?;
            let record = DataRecord::decode_hot(&image.bytes)?;
            todo.extend(record.syms.iter().filter(|s| *s != record::SELF_SYM));
            if let Some(vtable) = &image.meta.vtable { todo.push(vtable.made); }
            scratch.clear();
            image.meta.encode(&mut scratch)?;
            let out = chunks.row(IMAGE, 16 + image.bytes.len() + scratch.len())?;
            put(out, &image.bytes);
            put(out, &scratch);
        }
        let end = self.subset.as_mut().map_or(names.arena.len(), |s| s.order(self.nodes));
        while self.nodes < end {
            let start = self.nodes;
            scratch.clear();
            self.nodes = names.arena.append_dict_chunk(&mut scratch, start, chunks.goal() - MAGIC.len() - 8 - 1 - 16, self.subset.as_ref());
            let out = chunks.row(DICT, 16 + scratch.len())?;
            out.put_u64(start as u64)?;
            put(out, &scratch);
        }
        drop(scratch);
        let mut last_pack = None;
        for f in pending() {
            let pack = f.entry.locator.pack_id;
            if last_pack != Some(pack) {
                if let std::collections::btree_map::Entry::Vacant(e) = self.model.packs.entry(pack) {
                    let head = heads.get(&pack).ok_or(invalid("missing checkpoint pack"))?;
                    chunks.defer(Tail::Pack(head))?;
                    e.insert(head.entry);
                }
                last_pack = Some(pack);
            }
            chunks.defer(Tail::Body(f, f.shape.proof()?))?;
        }
        Ok(())
    }
}

pub(super) struct Resume {
    /// What the journal was written under: the caller decides whether its bodies are candidates.
    pub seal: AppSeal,
    pub global: Id,
    pub arena: SymArena,
    pub descriptors: FxHashMap<Id, Desc>,
    pub defs: FxHashMap<Id, Arc<[u8]>>,
    pub images: FxHashMap<Id, Image>,
    heads: FxHashMap<FileId16, BlockPack>,
    // Keep only offsets in the hash table. The authenticated row and its
    // variable-length proof stay together in one allocation per chunk.
    bodies: FxHashMap<Id, (usize, usize)>,
    rows: Vec<Box<[u8]>>,
}

impl Resume {
    /// None: `accept` refused the journal's seal.
    pub(super) fn open(pin: &pool_runtime::desktop::Lease, entry: &PageEntry, accept: impl FnOnce(&AppSeal, Id) -> bool)
        -> Result<Option<Self>, String> {
        let (pool, lease) = pin.backend();
        // Keep the generation pinned while reading one file at a time.
        // The general desktop reader retains every handle until unpin.
        Self::read(pin, pin, entry, accept, |file, len, take| {
            let handle = pool.pin_file(lease, file)?;
            let found = handle.metadata().map_err(pool_io::pool_error)?.len();
            if len != found || take > len { return Err(invalid("checkpoint length").into()); }
            pool_pack::read_whole(take, &NeverCancel, &mut |off, out|
                pool_io::read_exact_at(&handle, off, out).map_err(pool_io::pool_error))
        }).map_err(|e| e.to_string())
    }

    pub fn len(&self) -> usize { self.bodies.len() }

    pub fn function(&self, sym: Id) -> Option<(FunctionEntry, BlockPack, &[u8])> {
        let &(chunk, offset) = self.bodies.get(&sym)?;
        let mut r = WireReader::new(&self.rows[chunk][offset..]);
        let row = FunctionEntry::decode(&mut r).ok()?;
        Some((row, *self.heads.get(&row.locator.pack_id)?, get(&mut r).ok()?))
    }

    #[cfg(all(test, unix))]
    pub(super) fn entries(&self) -> Vec<FunctionEntry> {
        self.bodies.keys().map(|&sym| self.function(sym).unwrap().0).collect()
    }

    /// The first chunk names the seal, which the catalog row must name too. Nothing past it
    /// is read unless `accept` takes that seal and its global compile digest.
    fn read<B: PoolReader>(pool: &B, pin: &B::Lease, entry: &PageEntry, accept: impl FnOnce(&AppSeal, Id) -> bool,
        read_pack: impl Fn(PoolFile, u64, u64) -> Result<Vec<u8>, PoolOpError>) -> Result<Option<Self>, PoolOpError> {
        if entry.kind != PageKind::Store { return Err(invalid("checkpoint page kind").into()); }
        let page = pool_index::OpenPage::read(pool, pin, entry, &NeverCancel)?;
        let index = page.index()?;
        index.check(&WireSha, &NeverCancel)?;
        let model = IndexModel::decode(&index)?;
        if !model.apps.is_empty() || !model.functions.is_empty() || model.live.len() != model.data.len()
            || model.packs.len() as u64 != entry.ref_count {
            return Err(invalid("checkpoint tables").into());
        }
        let mut accept = Some(accept);
        let mut resume: Option<Self> = None;
        for (i, (&(key, id), live)) in model.live.iter().enumerate() {
            let row = &model.data[&id];
            if key != i as u128 || live.kind != LiveKind::Data || !live.needs.is_empty() ||
                row.kind != relax_pool_wire::index::DataKind::Immutable || row.align != 1 {
                return Err(invalid("checkpoint chunk").into());
            }
            let file = PoolFile { kind: PoolFileKind::Pack, id: row.locator.pack_id };
            let pack = &model.packs[&file.id];
            let bytes = read_pack(file, pack.file_len, pack.file_len)?;
            let pack = pool_pack::PackStream::open(&bytes, pack)?;
            let data = DataRecord::decode(pack.record(&row.locator, id)?)?;
            if data.kind != record::DataKind::Rodata || data.size != row.size || data.align != 1
                || !data.syms.is_empty() || !data.relocs.is_empty() || pool_pack::digest(data.init) != id {
                return Err(invalid("checkpoint record").into());
            }
            if resume.is_none() {
                let (seal, global) = origin(data.init)?;
                if entry.key != pool_index::checkpoint_key(seal.key) || entry.seal != pool_index::seal_id(&seal)? {
                    return Err(invalid("checkpoint seal").into());
                }
                if !accept.take().is_some_and(|accept| accept(&seal, global)) { return Ok(None); }
                resume = Some(Self { seal, global, arena: SymArena::default(), descriptors: FxHashMap::default(),
                    defs: FxHashMap::default(), images: FxHashMap::default(), heads: FxHashMap::default(),
                    bodies: FxHashMap::default(), rows: Vec::new() });
            }
            resume.as_mut().ok_or(invalid("checkpoint seal"))?.chunk(i as u64, data.init)?;
        }
        let resume = resume.ok_or(invalid("empty checkpoint"))?;
        for (&id, pack) in &resume.heads {
            let file = PoolFile { kind: PoolFileKind::Pack, id };
            if model.packs.get(&id) != Some(&pack.entry) { return Err(invalid("checkpoint code pack").into()); }
            let head = read_pack(file, pack.entry.file_len, PackLayout::HEAD_LEN as u64)?;
            if pool_pack::digest(&head) != pack.head_sha256 { return Err(invalid("checkpoint code digest").into()); }
            PackLayout::parse(&head, pack.entry.file_len)?;
        }
        Ok(Some(resume))
    }

    fn chunk(&mut self, index: u64, bytes: &[u8]) -> Result<(), WireError> {
        let mut r = WireReader::new(bytes);
        if r.take(MAGIC.len())? != MAGIC || r.u64()? != index { return Err(invalid("checkpoint order")); }
        let start = r.position();
        let mut rows = Vec::new();
        while r.remaining() != 0 {
            let first = index == 0 && r.position() == start;
            let duplicate = match r.u8()? {
                // origin() read it already. It is the first item of the journal and only there.
                SEAL => {
                    let seal = AppSeal::decode(&mut r)?;
                    if !first || seal != self.seal || Id(r.array()?) != self.global { return Err(invalid("checkpoint seal")); }
                    false
                }
                _ if first => return Err(invalid("checkpoint seal")),
                DICT => {
                    if r.u64()? != self.arena.len() as u64 { return Err(invalid("checkpoint dictionary order")); }
                    self.arena.extend_dict(get(&mut r)?).map_err(|_| invalid("checkpoint dictionary"))?;
                    false
                }
                PACK => {
                    let pack = BlockPack::decode(&mut r)?;
                    self.heads.insert(pack.entry.pack_id, pack).is_some()
                }
                BODY => {
                    let sym = Id(r.array()?);
                    let at = r.position();
                    let row = FunctionEntry::decode(&mut r)?;
                    if !pool_stream::resumable(&row) || self.arena.lookup(&sym).is_none() || !self.heads.contains_key(&row.locator.pack_id) {
                        return Err(invalid("checkpoint body"));
                    }
                    // The adopter authenticates the wrapped certificate and the exact code record together.
                    get(&mut r)?;
                    let offset = rows.len();
                    if rows.is_empty() { rows.reserve_exact(bytes.len() - at); }
                    rows.extend_from_slice(&bytes[at..r.position()]);
                    self.bodies.insert(sym, (self.rows.len(), offset)).is_some()
                }
                SYMBOL => {
                    let key = Id(r.array()?);
                    let desc = Desc::decode(get(&mut r)?)?;
                    if pool_capture::sym_desc_id(&desc)? != key { return Err(invalid("checkpoint descriptor")); }
                    self.descriptors.insert(key, desc).is_some()
                }
                DEF => {
                    let id = Id(r.array()?);
                    self.defs.insert(id, Arc::from(get(&mut r)?)).is_some()
                }
                IMAGE => {
                    let bytes = get(&mut r)?;
                    let record = DataRecord::decode(bytes)?;
                    let meta = pool_data::DataMeta::decode(get(&mut r)?, &record)?;
                    self.images.insert(record.data_id, Image { bytes: bytes.to_vec(), meta }).is_some()
                }
                _ => return Err(invalid("checkpoint item")),
            };
            if duplicate { return Err(invalid("duplicate checkpoint item")); }
        }
        if !rows.is_empty() { self.rows.push(rows.into_boxed_slice()); }
        Ok(())
    }
}

fn origin(bytes: &[u8]) -> Result<(AppSeal, Id), WireError> {
    let mut r = WireReader::new(bytes);
    if r.take(MAGIC.len())? != MAGIC || r.u64()? != 0 || r.u8()? != SEAL { return Err(invalid("checkpoint seal")); }
    Ok((AppSeal::decode(&mut r)?, Id(r.array()?)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pool_pack::tests::{committed, d, fn_record, seal, small_goals, verdict, writer, MemFile, MemPool};
    use relax_pool_wire::{PoolLease, SourceFence, TierRank, TierVerdict, page::Catalog, record::StampedFnRecord};

    #[test]
    fn queued_checkpoint_receipts_return_only_after_publication() {
        use crate::cache::{Mode, pool_desktop::DesktopPool};
        let root = std::env::temp_dir().join(format!("relax-journal-{}", crate::pack::nonce()));
        let pool = pool_publish::PoolPublisher::new(DesktopPool::open(&root, Mode::On).unwrap());
        let mut stream = pool_stream::Stream::new(&pool, &[]).unwrap();
        let caller = std::thread::current().id();
        let mut journal = Journal::default();
        journal.save(&Names::default(), &mut stream, &seal(1), d(7), true, None, move |model, base| {
            assert_ne!(std::thread::current().id(), caller);
            assert_eq!(model.live.len(), 1);
            base.checkpoint = Some(41);
            Ok(true)
        }).unwrap();
        assert!(journal.pending.is_some() && journal.model.live.is_empty());
        assert_eq!(stream.placed.base.checkpoint, None);
        journal.join(&mut stream).unwrap();
        assert_eq!(journal.model.live.len(), 1);
        assert_eq!(stream.placed.base.checkpoint, Some(41));
        let mut next = Journal::default();
        next.save(&Names::default(), &mut stream, &seal(1), d(7), true, None, |_, base| {
            base.checkpoint = Some(42);
            Err("moved source".into())
        }).unwrap();
        assert_eq!(next.join(&mut stream).unwrap_err(), "moved source");
        assert_eq!(stream.placed.base.checkpoint, Some(41));
        drop((stream, pool));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn streamed_checkpoint_chunks_match_batch_bytes_and_order() {
        let goals = small_goals();
        let full = goals.pack_raw as usize - DataRecord::FIXED_LEN - MAGIC.len() - 8 - 1;
        // Fill more chunks than there are workers, then force a single
        // oversized record and finish with several rows in a partial pack.
        let groups: &[&[usize]] = &[&[7, 3], &[full], &[full], &[full], &[full + 11], &[full], &[5, 1]];
        let payload = vec![37; full + 11];
        let raw: Vec<_> = groups.iter().enumerate().map(|(i, &sizes)| {
            let mut out = MAGIC.to_vec();
            out.extend_from_slice(&(i as u64).to_le_bytes());
            for &size in sizes { out.push(IMAGE); out.extend_from_slice(&payload[..size]); }
            out
        }).collect();
        let records = raw.iter().map(|bytes| Record::Data(DataRecord {
            data_id: pool_pack::digest(bytes), kind: record::DataKind::Rodata, align: 1, size: bytes.len() as u64,
            init: bytes, syms: Table::new(&[]), relocs: Table::new(&[]), diag: DiagTail::EMPTY,
        })).collect::<Vec<_>>();
        let (batch, placed) = pool_pack::build_packs(&records, &goals, &pool_pack::FileIds::seeded(71)).unwrap();
        assert_eq!(batch.len(), groups.len());
        for (workers, deferred) in [(1, false), (3, false), (3, true), (8, true)] {
            let mut model = IndexModel::default();
            let staged = std::sync::Mutex::new(BTreeMap::new());
            let stage = |pack: NewPack| {
                assert!(staged.lock().unwrap().insert(pack.entry.pack_id, pack).is_none());
                Ok(())
            };
            let (bytes, deferred_rows) = crate::pool::scope(|scope| {
                let mut chunks = Chunks::new(scope, &goals, 0, workers, &stage);
                chunks.deferred = deferred;
                for &size in groups.iter().copied().flatten() {
                    chunks.row(IMAGE, size).unwrap().extend_from_slice(&payload[..size]);
                }
                chunks.pack(&mut model).unwrap()
            });
            assert!(deferred_rows.is_empty(), "oversized rows must drain the batch");
            let packs = staged.into_inner().unwrap();
            assert_eq!(packs.len(), batch.len());
            assert_eq!(bytes, batch.iter().map(|p| p.entry.file_len).sum::<u64>());
            assert_eq!(model.live.len(), records.len());
            for (i, &(key, id)) in model.live.keys().enumerate() {
                let pack = &packs[&model.data[&id].locator.pack_id];
                assert_eq!((key, id), (i as u128, records[i].id()));
                assert_eq!(pack.bytes, batch[i].bytes);
                let locator = relax_pool_wire::FrameLocator { pack_id: pack.entry.pack_id, ..placed[&id] };
                assert_eq!(model.data[&id].locator, locator);
                assert_eq!(model.packs[&locator.pack_id], pack.entry);
            }
        }
        let mut model = IndexModel::default();
        let staged = std::sync::Mutex::new(BTreeMap::new());
        let stage = |pack: NewPack| {
            assert!(staged.lock().unwrap().insert(pack.entry.pack_id, pack).is_none());
            Ok(())
        };
        let (bytes, deferred_rows) = crate::pool::scope(|scope| {
            let mut chunks = Chunks::new(scope, &goals, 0, 3, &stage);
            chunks.deferred = true;
            for &size in groups[..3].iter().copied().flatten() {
                chunks.row(IMAGE, size).unwrap().extend_from_slice(&payload[..size]);
            }
            chunks.pack(&mut model).unwrap()
        });
        assert_eq!(bytes, 0);
        assert!(model.live.is_empty() && staged.lock().unwrap().is_empty());
        assert_eq!(deferred_rows, raw[..3]);
        let ready = Chunks::stage_batch(deferred_rows, &goals, &stage).unwrap();
        Chunks::record(&mut model, ready).unwrap();
        let packs = staged.into_inner().unwrap();
        for (i, &(_, id)) in model.live.keys().enumerate() {
            assert_eq!(id, records[i].id());
            assert_eq!(packs[&model.data[&id].locator.pack_id].bytes, batch[i].bytes);
        }
        // A full first batch can be staged while the writer still owns
        // the final partial batch. Both use a single ordinal space.
        let mut model = IndexModel::default();
        let staged = std::sync::Mutex::new(BTreeMap::new());
        let stage = |pack: NewPack| {
            assert!(staged.lock().unwrap().insert(pack.entry.pack_id, pack).is_none());
            Ok(())
        };
        let (prefix, rest) = crate::pool::scope(|scope| {
            let mut chunks = Chunks::new(scope, &goals, 0, 3, &stage);
            chunks.deferred = true;
            for &size in groups[..4].iter().copied().flatten() {
                chunks.row(IMAGE, size).unwrap().extend_from_slice(&payload[..size]);
            }
            chunks.pack(&mut model).unwrap()
        });
        assert_eq!(rest, raw[3..4]);
        assert_eq!(model.live.len(), 3);
        let suffix = Chunks::record(&mut model, Chunks::stage_batch(rest, &goals, &stage).unwrap()).unwrap();
        assert_eq!(prefix + suffix, batch[..4].iter().map(|p| p.entry.file_len).sum::<u64>());
        assert_eq!(model.live.len(), 4);
        for (i, &(_, id)) in model.live.keys().enumerate() { assert_eq!(id, records[i].id()); }
        let mut model = IndexModel::default();
        let fail = |_: NewPack| Err(relax_pool_wire::PoolError::Io.into());
        let result = crate::pool::scope(|scope| {
            let mut chunks = Chunks::new(scope, &goals, 0, 3, &fail);
            for _ in 0..3 {
                chunks.row(IMAGE, full)?.extend_from_slice(&payload[..full]);
            }
            chunks.pack(&mut model)
        });
        assert!(matches!(result, Err(PoolOpError::Pool(relax_pool_wire::PoolError::Io))));
        assert!(model.packs.is_empty() && model.live.is_empty() && model.data.is_empty());
    }

    #[test]
    fn incremental_store_restores_exact_placements_and_rejects_stale_or_damaged_inputs() {
        let seal = seal(1);
        let app = TargetFacts::new(&seal, seal.abi).unwrap();
        let mut names = Names::default();
        let base = names.arena.intern(d(1), Node::Instance { def: DefBytes(vec![1].into()), args: vec![] }).unwrap();
        let id = d(5);
        let desc = Desc::Static(id);
        let key = pool_capture::sym_desc_id(&desc).unwrap();
        names.symbols.pending.insert(key, desc.clone());
        names.defs.insert(id, Arc::from(&b"static"[..]));
        let meta = pool_data::DataMeta { data_id: id, layout: d(6), owner: pool_data::Owner::Static, name: None,
            provenance: pool_data::Provenance::Bytes, initialized: vec![0..8], vtable: None };
        let bytes = pool_data::encode_initializer(&meta, record::DataKind::Data, 8, 8, &[7; 8], Some(&[])).unwrap();
        names.store_image(id, Image { bytes: bytes.clone(), meta: meta.clone() }).unwrap();
        let dir = std::env::temp_dir().join(format!("relax-images-{}", crate::pack::nonce()));
        std::fs::write(&dir, []).unwrap();
        assert!(names.symbols.spill(&dir).is_err());
        assert_eq!(names.symbols.get(&key).unwrap().as_deref(), Some(&desc));
        assert!(names.images.spill(&dir).is_err());
        assert_eq!(names.images.bytes(&id), Some(bytes.as_slice()));
        std::fs::remove_file(&dir).unwrap();
        names.symbols.spill(&dir).unwrap();
        assert!(names.symbols.pending.is_empty());
        assert_eq!(names.symbols.get(&key).unwrap().as_deref(), Some(&desc));
        names.images.spill(&dir).unwrap();
        assert!(names.images.pending.is_empty());
        assert_eq!(names.images.get(&id).unwrap().unwrap().meta, meta);
        let mut journal = Journal::default();
        let mut heads = BTreeMap::new();
        let mut completed = Vec::new();
        let mut packs = Vec::new();
        let ids = pool_pack::FileIds::seeded(500);
        for n in 0..2 {
            let r = if n == 0 { base } else { names.arena.intern(d(1), Node::Plain { base }).unwrap() };
            let sym = names.arena.sym(r);
            let mut cert = pool_cert::CertBuilder::new().seal(Some(d(4))).unwrap();
            let stamp = cert.stamp(record::TargetArch::X86_64, 0).unwrap();
            cert.project(sym, d(4), app.environment).unwrap();
            let mut tier = verdict(TierRank::O3Baseline);
            tier.mode = names.arena.mode(r);
            let mut rec = StampedFnRecord { body: fn_record(&[1; 16], d(10 + n), cert.digest(), tier), stamp };
            let syms = [key];
            rec.body.syms = Table::new(&syms);
            rec.body.object_id = rec.digest(&WireSha).unwrap();
            let (code, locators) = pool_pack::build_packs(&[rec], &small_goals(), &ids).unwrap();
            let head = code[0].block_entry().unwrap();
            heads.insert(head.entry.pack_id, head);
            packs.extend(code);
            let packed = || pool_stream::Packed::new(sym, &rec.body, &cert, locators[&rec.body.object_id]).unwrap();
            let mut installed = packed();
            installed.published = true;
            let mut delta_only = Journal::default();
            let borrowed = names.arena.intern(d(2), Node::Instance { def: DefBytes(vec![2].into()), args: vec![] }).unwrap();
            installed.shape.owner = names.arena.sym(borrowed);
            delta_only.append(&names, &[(10, installed), (11, packed())], &heads, &seal, d(7), &|_| Ok(()), false).unwrap();
            assert_eq!(delta_only.nodes, n as usize + 1, "only new code and its structural parents");
            completed.push((u32::from(n), packed()));
            let mut lower = packed();
            lower.entry.verdict.rank = TierRank::O1;
            // Neither capped normal code nor the uncapped Plain twin is a cold baseline.
            lower.entry.verdict.capped = n == 0;
            assert!(!pool_stream::resumable(&lower.entry));
            let cold = verdict(TierRank::O1);
            for bad in [TierVerdict { verified: false, ..cold }, TierVerdict { provisional: true, ..cold },
                verdict(TierRank::O2), verdict(TierRank::O3Pgo)] {
                assert!(!pool_stream::resumable(&FunctionEntry { verdict: bad, ..lower.entry }));
            }
            completed.push((u32::from(n) + 10, lower));
            let prior = journal.model.data.clone();
            let staged = std::sync::Mutex::new(Vec::new());
            let (bytes, raw) = journal.append(&names, &completed, &heads, &seal, d(7), &|pack| {
                staged.lock().unwrap().push(pack);
                Ok(())
            }, false).unwrap();
            assert!(raw.is_empty());
            let delta = staged.into_inner().unwrap();
            assert_eq!(delta.len(), 1);
            assert_eq!(bytes, delta[0].entry.file_len);
            packs.extend(delta);
            for (id, row) in prior { assert_eq!(journal.model.data[&id], row); }
            assert_eq!(journal.append(&names, &completed, &heads, &seal, d(7), &|_| panic!("duplicate pack"), false).unwrap().0, 0);
        }
        assert_eq!(journal.model.live.len(), 2);
        let pool = MemPool::default();
        pool.lock().paged = true;
        let gate = pool_pack::MutationGate::new();
        let fence = SourceFence::default;
        let writer = writer(&gate, &ids, &fence);
        let store = Some((pool_index::checkpoint_key(seal.key), pool_index::seal_id(&seal).unwrap()));
        let edit = pool_pack::PageEdit { model: journal.model, store, replaces: None, written: None };
        let plan = pool_pack::PagedPlan { base: None, catalog: Default::default(), pages: vec![edit], packs,
            advertise_previous: true, report: Default::default() };
        committed(pool_pack::publish_rebased(&pool, &writer, |_| Ok(Some(plan.clone()))).unwrap().unwrap());
        assert!(pool_gc::compact_packs(&pool, &writer, &pool_gc::CompactPolicy::default()).unwrap().is_none());
        let pin = pool.pin_generation().unwrap().unwrap();
        let tuple = pin.selector().current;
        let root = pool_pack::read_root(&pool, &pin, tuple, &NeverCancel).unwrap();
        let catalog = Catalog::decode(&root, tuple, &WireSha).unwrap();
        let entry = catalog.pages().next().unwrap().unwrap();
        let read_entry = |entry: &PageEntry, current: AppSeal, global: Id| Resume::read(&pool, &pin, entry, |s: &AppSeal, g|
            s.key == current.key && pool_source::compatible(s, &current) && g == global, |file, len, take| {
            if pool.file_len(&pin, file)? != len { return Err(invalid("checkpoint length").into()); }
            pool_pack::read_whole(take, &NeverCancel, &mut |off, out| pool.read_at(&pin, file, off, out))
        });
        let read = |current| read_entry(&entry, current, d(7));
        let restored = read(seal).unwrap().unwrap();
        assert_eq!((restored.seal, restored.global), (seal, d(7)));
        assert_eq!(restored.arena.encode_dict(), names.arena.encode_dict());
        assert_eq!(restored.descriptors[&key], desc);
        assert_eq!(restored.defs[&id], names.defs[&id]);
        assert_eq!(restored.images[&id].bytes, bytes);
        names.store_image(id, Image { bytes: bytes.clone(), meta }).unwrap();
        assert_eq!(names.images.pending[&id].bytes, bytes);
        assert!(names.images.mapped.is_empty());
        std::fs::remove_dir(&dir).unwrap();
        assert_eq!(restored.bodies.len(), 2);
        for (_, f) in completed.iter().step_by(2) {
            let (row, pack, proof) = restored.function(f.shape.owner).unwrap();
            assert_eq!((row, pack, proof), (f.entry, heads[&row.locator.pack_id], f.shape.proof().unwrap()));
            let mut cert = pool_cert::CertRecord::open(proof, &row.cert_digest).unwrap();
            cert.unproject(f.shape.owner, d(4), app.environment).unwrap();
        }
        // A build over edited sources reads the journal under the seal it was written with.
        let edited = read(AppSeal { source_seal: d(95), ..seal }).unwrap().unwrap();
        assert_eq!((edited.seal, edited.len()), (seal, 2));
        for other in [AppSeal { codegen_id: d(96), ..seal }, AppSeal { feature_flags: seal.feature_flags ^ 1, ..seal }] {
            assert!(read(other).unwrap().is_none());
        }
        assert!(read_entry(&entry, seal, d(8)).unwrap().is_none(), "another global compile digest");
        let forged = PageEntry { seal: pool_index::seal_id(&AppSeal { source_seal: d(95), ..seal }).unwrap(), ..entry };
        assert!(read_entry(&forged, seal, d(7)).is_err(), "the catalog row must name the journal's seal");
        let file = PoolFile { kind: PoolFileKind::Pack, id: completed[0].1.entry.locator.pack_id };
        let MemFile::Bytes(bytes) = pool.lock().files[&file].clone() else { unreachable!() };
        let mut bad = (*bytes).clone();
        bad[0] ^= 1;
        pool.lock().files.insert(file, MemFile::Bytes(Arc::new(bad)));
        assert!(read(seal).is_err());
    }
}
