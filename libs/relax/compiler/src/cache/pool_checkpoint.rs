//! A precompile store is an ordered journal of immutable metadata records. Its catalog
//! holds both the journal and the code packs. Code and its locators never move on save.
//! The journal opens with the seal and global compile digest it was written under, so a
//! build over edited sources can take it as a candidate source like any image.
use super::*;
use std::borrow::Cow;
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

/// The rows after the seal borrow the draft and immutable placements.
/// A pack worker can encode them directly in its own chunk.
enum Tail<'a> {
    Keyed(u8, Id, Cow<'a, [u8]>),
    Image(Cow<'a, [u8]>, Cow<'a, [u8]>),
    Dict(usize, Vec<u8>),
    Pack(&'a BlockPack),
    Body(&'a pool_stream::Election, &'a [u8]),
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
}

impl<'scope, 'env> Chunks<'scope, 'env> {
    fn new(scope: &'scope crate::pool::Scope<'scope, 'env>, goals: &'scope PackGoals, next: u64, workers: usize,
        stage: &'scope StageChunk<'scope>) -> Self {
        Self { scope, goals, stage, workers, next, buffer: Vec::new(), tail: Vec::new(), tail_len: 0,
            pending: Default::default(), ready: Vec::new() }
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
        let size = match &row {
            Tail::Keyed(_, _, bytes) => Id::LEN + 8 + bytes.len(),
            Tail::Image(bytes, meta) => 16 + bytes.len() + meta.len(),
            Tail::Dict(_, bytes) => 16 + bytes.len(),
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
                Tail::Keyed(kind, id, row) => {
                    bytes.push(kind);
                    bytes.put(&id.0)?;
                    put(&mut bytes, &row);
                }
                Tail::Image(image, meta) => {
                    bytes.push(IMAGE);
                    put(&mut bytes, &image);
                    put(&mut bytes, &meta);
                }
                Tail::Dict(start, rows) => {
                    bytes.push(DICT);
                    bytes.put_u64(start as u64)?;
                    put(&mut bytes, &rows);
                }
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
        let build = move || {
            bytes.reserve_exact(tail_len);
            Self::build(Self::fill(bytes, tail)?, goals, stage)
        };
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

    fn bodies(&mut self, model: &mut IndexModel, heads: &'scope BTreeMap<FileId16, BlockPack>,
        rows: impl Iterator<Item = &'scope pool_stream::Election>) -> Result<(), PoolOpError> {
        let mut last_pack = None;
        for f in rows {
            let pack = f.entry.locator.pack_id;
            if last_pack != Some(pack) {
                if let std::collections::btree_map::Entry::Vacant(e) = model.packs.entry(pack) {
                    let head = heads.get(&pack).ok_or(invalid("missing checkpoint pack"))?;
                    self.defer(Tail::Pack(head))?;
                    e.insert(head.entry);
                }
                last_pack = Some(pack);
            }
            self.defer(Tail::Body(f, f.shape.proof()?))?;
        }
        Ok(())
    }

    fn pack(mut self, model: &mut IndexModel) -> Result<u64, PoolOpError> {
        if !self.buffer.is_empty() { self.seal(true)?; }
        self.drain(0)?;
        Self::record(model, self.ready)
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

/// The initializers, descriptors and definitions the journal already holds.
#[derive(Default)]
struct Seen {
    descriptors: FxHashSet<Id>,
    defs: FxHashSet<Id>,
    images: FxHashSet<Id>,
}

#[derive(Clone, Copy)]
enum Item { Symbol(Id), Def(Id), Image(Id) }

impl Seen {
    /// The new rows that `delta` reaches, in journal order. `link` gets the keys that name code.
    /// Only initializers reachable from finished, packed bodies belong in the journal.
    fn walk(&mut self, delta: &[(u32, pool_stream::Packed)], from: &SharedNames,
        mut link: impl FnMut(Id) -> Result<(), WireError>) -> Result<Vec<Item>, WireError> {
        let mut found = Vec::new();
        // Walk references in stack order without copying every body's
        // symbols. The stack only holds edges from the current initializer.
        let mut refs = delta.iter().rev().filter(|(_, f)| f.journaled()).flat_map(|(_, f)| f.refs().rev());
        let mut todo = Vec::new();
        while let Some(key) = todo.pop().or_else(|| refs.next()) {
            let Some(desc) = from.symbols.get(&key)? else { link(key)?; continue };
            if !self.descriptors.insert(key) { continue; }
            found.push(Item::Symbol(key));
            let def = match desc.as_ref() {
                Desc::Thunk(s) | Desc::TierRec { slot: s, .. } => { link(*s)?; None }
                Desc::Static(id) | Desc::StaticAddr(id) => Some(*id),
                Desc::ThreadLocal(t) => Some(t.def),
                Desc::Foreign(i) | Desc::Missing(i) => Some(i.def),
                _ => None,
            };
            if let Some(id) = def.filter(|&d| self.defs.insert(d)) { found.push(Item::Def(id)); }
            let Some(id) = desc.storage() else { continue };
            if !self.images.insert(id) { continue; }
            found.push(Item::Image(id));
            let (bytes, meta) = from.images.encoded(&id)?.ok_or(invalid("missing checkpoint initializer"))?;
            let record = DataRecord::decode_hot(bytes)?;
            todo.extend(record.syms.iter().filter(|s| *s != record::SELF_SYM));
            if let Some(vtable) = &pool_data::DataMeta::decode(&meta, &record)?.vtable { todo.push(vtable.made); }
        }
        Ok(found)
    }
}

/// One save, taken from the recorder so that the next wave can go on beside the writer.
struct Draft {
    model: IndexModel,
    seen: Seen,
    seal: AppSeal,
    global: Id,
    from: SharedNames,
    /// Found on the recorder's side already when the dictionary depends on it.
    items: Option<Vec<Item>>,
    nodes: Vec<(usize, Vec<u8>)>,
    /// Every symbol of the journal's dictionary once `nodes` are in it. Empty with `items`,
    /// whose walk put what it links to in the dictionary.
    dictionary: Vec<Id>,
}

/// Whether each key that names code is in the dictionary, which names no symbol twice.
fn resolves(links: &FxHashSet<Id>, dictionary: &[Id], workers: usize) -> Result<bool, WireError> {
    let per = dictionary.len().div_ceil(workers.max(1)).max(4096);
    let count = |part: &[Id]| part.iter().filter(|id| links.contains(id)).count();
    crate::pool::scope(|scope| {
        let count = &count;
        let mut parts = dictionary.chunks(per);
        let first = parts.next().unwrap_or_default();
        let jobs: Vec<_> = parts.map(|part| scope.spawn(move || count(part))).collect();
        let mut found = count(first);
        for job in jobs { found += job.join().map_err(|_| invalid("checkpoint symbol worker"))?; }
        Ok(found == links.len())
    })
}

impl Draft {
    /// Append the rows to the journal. Returns the bytes staged. Nothing is staged when a body
    /// links to code outside the dictionary, which may since have been named for a later save.
    fn write(&mut self, delta: &[(u32, pool_stream::Packed)], heads: &BTreeMap<FileId16, BlockPack>, goals: &PackGoals,
        workers: usize, stage: &StageChunk<'_>) -> Result<u64, PoolOpError> {
        let items = match self.items.take() {
            Some(items) => items,
            None => {
                let mut links = FxHashSet::default();
                let items = self.seen.walk(delta, &self.from, |id| { links.insert(id); Ok(()) })?;
                if !resolves(&links, &std::mem::take(&mut self.dictionary), workers)? { return Err(invalid("checkpoint symbol").into()); }
                items
            }
        };
        let from = &self.from;
        crate::pool::scope(|scope| {
            let mut chunks = Chunks::new(scope, goals, self.model.live.len() as u64, workers, stage);
            if self.model.live.is_empty() {
                let out = chunks.row(SEAL, AppSeal::LEN + Id::LEN)?;
                self.seal.encode(out)?;
                out.put(&self.global.0)?;
            }
            for item in items {
                chunks.defer(match item {
                    Item::Symbol(key) => Tail::Keyed(SYMBOL, key, match from.symbols.spilled(&key) {
                        Some(row) => Cow::Borrowed(row),
                        None => {
                            let mut row = Vec::new();
                            from.symbols.get(&key)?.ok_or(invalid("checkpoint symbol"))?.encode(&mut row)?;
                            Cow::Owned(row)
                        }
                    }),
                    Item::Def(id) => Tail::Keyed(DEF, id, Cow::Borrowed(&from.defs.get(&id).ok_or(invalid("checkpoint definition"))?[..])),
                    Item::Image(id) => {
                        let (bytes, meta) = from.images.encoded(&id)?.ok_or(invalid("missing checkpoint initializer"))?;
                        Tail::Image(Cow::Borrowed(bytes), meta)
                    }
                })?;
            }
            for (start, rows) in std::mem::take(&mut self.nodes) { chunks.defer(Tail::Dict(start, rows))?; }
            chunks.bodies(&mut self.model, heads, delta.iter().map(|(_, f)| f).filter(|f| f.journaled()).map(|f| &**f))?;
            chunks.pack(&mut self.model)
        })
    }
}

/// Encode a range of dictionary nodes in parts of a fixed size, so the rows never depend on the
/// number of workers.
fn encode_nodes(arena: &SymArena, subset: Option<&pool_symbols::DictSubset>, nodes: std::ops::Range<usize>) -> Result<Vec<(usize, Vec<u8>)>, WireError> {
    const PART: usize = if cfg!(test) { 3 } else { 1 << 15 };
    let next = std::sync::atomic::AtomicUsize::new(0);
    let parts = nodes.len().div_ceil(PART);
    let work = || {
        let mut done = Vec::new();
        loop {
            let part = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if part >= parts { return done; }
            let mut start = nodes.start + part * PART;
            let end = nodes.end.min(start + PART);
            let mut goal = 256 << 10;
            while start < end {
                let mut rows = Vec::new();
                let next = arena.append_dict_chunk(&mut rows, start, goal, subset);
                // Rows end by size alone. Halve the goal until they stop at the part's end:
                // a goal of nothing still takes one node.
                if next > end { goal /= 2; continue; }
                done.push((start, rows));
                start = next;
            }
        }
    };
    let mut rows = crate::pool::scope(|scope| {
        let work = &work;
        let jobs: Vec<_> = (1..pool_pack::pack_workers().min(parts)).map(|_| scope.spawn(work)).collect();
        let mut rows = work();
        for job in jobs { rows.extend(job.join().map_err(|_| invalid("checkpoint dictionary worker"))?); }
        Ok::<_, WireError>(rows)
    })?;
    rows.sort_unstable_by_key(|&(start, _)| start);
    Ok(rows)
}

/// What the writer hands back once a save is durable.
struct Saved {
    model: IndexModel,
    base: pool_index::InstallBase,
    seen: Seen,
    proofs: crate::pack::Scratch,
    /// The bodies the save covered, moved to private mappings.
    spill: Option<pool_stream::Spill>,
}

struct Since(std::time::Instant);

impl Default for Since {
    fn default() -> Self { Self(std::time::Instant::now()) }
}

#[derive(Default)]
pub(super) struct Journal {
    model: IndexModel,
    pending: Option<(std::sync::mpsc::Receiver<Result<Saved, String>>, std::ops::Range<usize>)>,
    #[cfg(test)]
    pub(super) fail_stage: bool,
    /// Lose the end of the next spill, and set this once that spill was refused.
    #[cfg(test)]
    pub(super) tear_spill: Option<Arc<std::sync::atomic::AtomicBool>>,
    nodes: usize,
    subset: Option<pool_symbols::DictSubset>,
    completed: usize,
    proofs: crate::pack::Scratch,
    seen: Seen,
    /// The last save, or the start of the walk.
    since: Since,
}

fn automatic_save(age: std::time::Duration, defer_first: bool, fresh: usize, last: bool) -> bool {
    if defer_first && age < std::time::Duration::from_secs(90) { return false; }
    last || fresh >= CHECKPOINT_BODIES || fresh != 0 && age >= CHECKPOINT_AGE
}

impl Journal {
    /// Short walks publish their image directly. Once a walk has saved, keep
    /// protecting subsequent work at the usual cadence. Explicit saves bypass this.
    pub(super) fn automatic(&self, first: bool, fresh: usize, last: bool) -> bool {
        static EARLY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let early = cfg!(test) || *EARLY.get_or_init(|| std::env::var_os("RELAX_POOL_CHECKPOINT").is_some_and(|v| v == "1"));
        automatic_save(self.since.0.elapsed(), first && !early, fresh, last)
    }

    /// Wait for the save in flight and take its result back. Whether there was one.
    /// After an error the journal starts over: a failed save keeps no part of the state it took.
    pub(super) fn join(&mut self, stream: &mut pool_stream::Stream) -> Result<bool, String> {
        let Some((result, rows)) = self.pending.take() else { return Ok(false) };
        let saved = {
            let _budget = crate::pool::suspend();
            result.recv().unwrap_or_else(|_| Err("checkpoint writer exited".into()))
        };
        let done = saved.and_then(|saved| self.accept(saved, rows, stream));
        if done.is_err() { *self = Self::default(); }
        done.map(|()| true)
    }

    fn accept(&mut self, saved: Saved, rows: std::ops::Range<usize>, stream: &mut pool_stream::Stream) -> Result<(), String> {
        let Saved { model, base, seen, proofs, spill } = saved;
        stream.placed.base = base;
        if let Some(spill) = spill { spill.install(stream.placed.bodies.get_mut(rows).ok_or("checkpoint rows")?); }
        (self.model, self.seen, self.proofs) = (model, seen, proofs);
        Ok(())
    }

    /// Only what the next wave can change is read here. The rest runs on the writer when deferred.
    /// `spill` moves the proofs of a deferred save out of memory, for a walk that goes on.
    /// After an error the journal starts over, as after a failed `join`.
    pub(super) fn save(&mut self, names: &Names, stream: &mut pool_stream::Stream, seal: &AppSeal, global: Id,
        deferred: bool, spill: bool, start: Option<std::time::Instant>,
        publish: impl FnOnce(&IndexModel, &mut pool_index::InstallBase) -> Result<bool, String> + Send + 'static)
        -> Result<(), String> {
        let done = self.start(names, stream, seal, global, deferred, spill, start, publish);
        if done.is_err() { *self = Self::default(); }
        done
    }

    fn start(&mut self, names: &Names, stream: &mut pool_stream::Stream, seal: &AppSeal, global: Id,
        deferred: bool, spill: bool, start: Option<std::time::Instant>,
        publish: impl FnOnce(&IndexModel, &mut pool_index::InstallBase) -> Result<bool, String> + Send + 'static)
        -> Result<(), String> {
        let stage = stream.checkpoint_stage()?;
        #[cfg(test)]
        if std::mem::take(&mut self.fail_stage) { return Err("checkpoint staging failed".into()); }
        let rows = self.completed..stream.placed.bodies.len();
        let delta = stream.placed.bodies.get(rows.clone()).ok_or("checkpoint cursor")?.to_vec();
        let mut draft = self.draft(names, &delta, seal, global).map_err(|e| e.to_string())?;
        let heads = stream.placed.heads.clone();
        let workers = pool_pack::pack_workers();
        let workers = if deferred { workers.div_ceil(2) } else { workers };
        const SPILL: u64 = if cfg!(test) { 1 } else { PackGoals::PACK_RAW };
        let spill = spill && deferred && delta.iter().map(|(_, f)| f.shape.certificate.len() as u64).sum::<u64>() >= SPILL;
        let mut proofs = std::mem::take(&mut self.proofs);
        #[cfg(test)]
        let torn = self.tear_spill.take_if(|_| spill);
        #[cfg(test)]
        { proofs.tear = torn.is_some(); }
        let mut base = stream.placed.base;
        let emitted = stream.emitted;
        let dir = crate::dirs::cache_dir();
        let finish = move || -> Result<Saved, String> {
            let (bytes, spill) = crate::pool::scope(|scope| {
                let job = spill.then(|| scope.spawn(|| pool_stream::Placements::spill_proofs(&delta, &mut proofs, &dir)));
                let bytes = draft.write(&delta, &heads, &pool_publish::desktop_goals(), workers, &stage)?;
                let spill = match job.map(|job| job.join().map_err(|_| invalid("checkpoint spill worker"))).transpose()? {
                    Some(Ok(spill)) => Some(spill),
                    Some(Err(why)) => {
                        eprintln!("relax precompile: retaining checkpoint proofs in memory: {why}");
                        None
                    }
                    None => None,
                };
                Ok::<_, PoolOpError>((bytes, spill))
            }).map_err(|e| e.to_string())?;
            #[cfg(test)]
            if let Some(torn) = torn { torn.store(spill.is_none() && !proofs.tear, std::sync::atomic::Ordering::Release); }
            let published = publish(&draft.model, &mut base)?;
            if let Some(start) = start.filter(|_| published) {
                eprintln!("relax precompile: checkpoint {emitted} bodies, {bytes} metadata bytes in {:.1} ms",
                    start.elapsed().as_secs_f64() * 1e3);
            }
            let Draft { model, seen, .. } = draft;
            Ok(Saved { model, base, seen, proofs, spill })
        };
        self.since = Since::default();
        if !deferred { return self.accept(finish()?, rows, stream); }
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        stream.submit_checkpoint(move || { let _ = send.send(finish()); })?;
        self.pending = Some((receive, rows));
        if let Some(start) = start { eprintln!("relax precompile: queued checkpoint in {:.1} ms", start.elapsed().as_secs_f64() * 1e3); }
        Ok(())
    }

    fn draft(&mut self, names: &Names, delta: &[(u32, pool_stream::Packed)], seal: &AppSeal, global: Id) -> Result<Draft, PoolOpError> {
        let mut subset = self.subset.take();
        if self.nodes == 0 && delta.iter().any(|(_, f)| f.published) { subset = Some(Default::default()); }
        let from = names.share();
        let mut seen = std::mem::take(&mut self.seen);
        let items = if let Some(subset) = &mut subset {
            let mut include = |id| -> Result<(), WireError> {
                subset.add(&names.arena, names.arena.lookup(&id).ok_or(invalid("checkpoint dependency"))?);
                Ok(())
            };
            for (_, f) in delta.iter().filter(|(_, f)| f.journaled()) {
                include(f.shape.owner)?;
                for key in f.inputs() { include(key)?; }
                let proof = pool_cert::CertRecord::open(f.shape.proof()?, &f.entry.cert_digest)
                    .map_err(|_| invalid("checkpoint proof"))?;
                for key in proof.reads().iter().filter_map(pool_cert::CertRead::proof_input) { include(key)?; }
            }
            Some(seen.walk(delta, &from, include)?)
        } else { None };
        let first = self.nodes;
        let end = subset.as_mut().map_or(names.arena.len(), |s| s.order(first));
        let nodes = encode_nodes(&names.arena, subset.as_ref(), first..end)?;
        let dictionary = if items.is_none() { names.arena.syms(end) } else { Vec::new() };
        // Nothing below fails.
        (self.nodes, self.subset) = (end, subset);
        self.completed += delta.len();
        Ok(Draft { model: std::mem::take(&mut self.model), seen, seal: *seal, global, from, items, nodes, dictionary })
    }

    #[cfg(test)]
    fn append(&mut self, names: &Names, completed: &[(u32, pool_stream::Packed)], heads: &BTreeMap<FileId16, BlockPack>,
        seal: &AppSeal, global: Id, goals: &PackGoals, workers: usize, stage: &StageChunk<'_>) -> Result<u64, PoolOpError> {
        let delta = &completed[self.completed..];
        let mut draft = self.draft(names, delta, seal, global)?;
        let bytes = draft.write(delta, heads, goals, workers, stage)?;
        (self.model, self.seen) = (draft.model, draft.seen);
        Ok(bytes)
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
    fn short_walk_skips_both_the_body_threshold_and_the_last_save() {
        use std::time::Duration;
        let short = Duration::from_secs(89);
        assert!(!automatic_save(short, true, CHECKPOINT_BODIES, false));
        assert!(!automatic_save(short, true, 0, true));
        assert!(automatic_save(Duration::from_secs(90), true, 1, false));
        assert!(automatic_save(Duration::from_secs(90), true, 0, true));
        assert!(!automatic_save(Duration::from_secs(90), true, 0, false));
        assert!(automatic_save(CHECKPOINT_AGE, false, 1, false));
        assert!(automatic_save(Duration::ZERO, false, CHECKPOINT_BODIES, false));
        assert!(automatic_save(Duration::ZERO, false, 0, true));
    }

    #[test]
    fn queued_checkpoint_receipts_return_only_after_publication() {
        use crate::cache::{Mode, pool_desktop::DesktopPool};
        let root = std::env::temp_dir().join(format!("relax-journal-{}", crate::pack::nonce()));
        let pool = pool_publish::PoolPublisher::new(DesktopPool::open(&root, Mode::On).unwrap());
        let mut stream = pool_stream::Stream::new(&pool, &[]).unwrap();
        let caller = std::thread::current().id();
        let mut journal = Journal::default();
        journal.save(&Names::default(), &mut stream, &seal(1), d(7), true, true, None, move |model, base| {
            assert_ne!(std::thread::current().id(), caller);
            assert_eq!(model.live.len(), 1);
            base.checkpoint = Some(41);
            Ok(true)
        }).unwrap();
        assert!(journal.pending.is_some() && journal.model.live.is_empty());
        assert_eq!(stream.placed.base.checkpoint, None);
        assert!(journal.join(&mut stream).unwrap());
        assert_eq!(journal.model.live.len(), 1);
        assert_eq!(stream.placed.base.checkpoint, Some(41));
        let mut next = Journal::default();
        next.save(&Names::default(), &mut stream, &seal(1), d(7), true, true, None, |_, base| {
            base.checkpoint = Some(42);
            Err("moved source".into())
        }).unwrap();
        assert_eq!(next.join(&mut stream).unwrap_err(), "moved source");
        assert_eq!(stream.placed.base.checkpoint, Some(41));
        drop((stream, pool));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Saves run beside a walk that goes on naming and placing. The store on disk always holds the
    /// last whole save: a link the dictionary of its own save lacks never reaches publication.
    #[test]
    fn deferred_checkpoints_reopen_beside_a_growing_walk_and_refuse_foreign_links() {
        use crate::cache::{Mode, pool_desktop::DesktopPool, pool_runtime::desktop::Lease};
        use std::sync::atomic::{AtomicBool, Ordering};
        let seal = seal(1);
        let app = TargetFacts::new(&seal, seal.abi).unwrap();
        let root = std::env::temp_dir().join(format!("relax-journal-{}", crate::pack::nonce()));
        let pool = Arc::new(pool_publish::PoolPublisher::new(DesktopPool::open(&root, Mode::On).unwrap()));
        let mut stream = pool_stream::Stream::new(&pool, &[]).unwrap();
        let mut names = Names::default();
        let name = |names: &mut Names, n: u8| {
            let r = names.arena.intern(d(1), Node::Instance { def: DefBytes(vec![n].into()), args: vec![] }).unwrap();
            names.arena.sym(r)
        };
        // Body `n` calls the code that `link` names.
        let place = |stream: &mut pool_stream::Stream, n: u32, sym: Id, link: Id| {
            let mut cert = pool_cert::CertBuilder::new().seal(Some(d(4))).unwrap();
            let stamp = cert.stamp(record::TargetArch::X86_64, 0).unwrap();
            cert.project(sym, d(4), app.environment).unwrap();
            let syms = [link];
            let mut rec = StampedFnRecord { body: fn_record(&[1; 16], d(10 + n), cert.digest(), verdict(TierRank::O3Baseline)), stamp };
            rec.body.syms = Table::new(&syms);
            rec.body.object_id = rec.digest(&WireSha).unwrap();
            let (code, locators) = pool_pack::build_packs(&[rec], &small_goals(), &pool_pack::FileIds::new()).unwrap();
            let head = code[0].block_entry().unwrap();
            for pack in code { stream.checkpoint_stage().unwrap()(pack).unwrap(); }
            stream.retain(n, pool_stream::Packed::new(sym, &rec.body, &cert, locators[&rec.body.object_id]).unwrap(), head).unwrap();
        };
        let publish = || {
            let (pool, called) = (pool.clone(), Arc::new(AtomicBool::new(false)));
            let seen = called.clone();
            let source = SourceFence { sequence: pool.source_sequence(), seal: seal.source_seal };
            (called, move |model: &IndexModel, base: &mut pool_index::InstallBase| {
                seen.store(true, Ordering::Release);
                pool.checkpoint(pool_publish::PublishRequest { source, overlay_gen: 0, attempts: 1, cancel: &NeverCancel }, &seal, model, base)
            })
        };
        // The bodies and symbols a later build finds.
        let reopen = || {
            let pin = Lease::pin(pool.clone()).unwrap().unwrap();
            let tuple = pin.selector().current;
            let root = pool_pack::read_root(&pin, &pin, tuple, &NeverCancel).unwrap();
            let catalog = Catalog::decode(&root, tuple, &WireSha).unwrap();
            let pages: Vec<_> = catalog.pages().map(|p| p.unwrap()).collect();
            let [entry] = &pages[..] else { panic!("expected one store") };
            let store = Resume::open(&pin, entry, |s, global| *s == seal && global == d(7)).unwrap().unwrap();
            (store.len(), store.arena.len())
        };
        let mut journal = Journal::default();

        let first = name(&mut names, 1);
        place(&mut stream, 0, first, first);
        let (called, save) = publish();
        journal.save(&names, &mut stream, &seal, d(7), true, true, None, save).unwrap();
        let second = name(&mut names, 2);
        place(&mut stream, 1, second, first);
        assert!(journal.join(&mut stream).unwrap() && called.load(Ordering::Acquire));
        assert!(stream.placed.bodies[0].1.mapped() && !stream.placed.bodies[1].1.mapped());
        assert_eq!((journal.completed, journal.nodes, reopen()), (1, 1, (1, 1)));

        // The last save of a walk leaves its proofs to the image.
        let (_, save) = publish();
        journal.save(&names, &mut stream, &seal, d(7), true, false, None, save).unwrap();
        name(&mut names, 3);
        assert!(journal.join(&mut stream).unwrap());
        assert!(!stream.placed.bodies[1].1.mapped());
        assert_eq!((journal.completed, journal.nodes, reopen()), (2, 2, (2, 2)));

        // A link nothing names, then one that the next wave names while the save is in flight.
        let late = name(&mut Names::default(), 4);
        let saved = stream.placed.base.checkpoint;
        place(&mut stream, 2, name(&mut names, 3), late);
        for named in [false, true] {
            let (called, save) = publish();
            journal.save(&names, &mut stream, &seal, d(7), true, true, None, save).unwrap();
            if named { assert_eq!(name(&mut names, 4), late); }
            assert!(journal.join(&mut stream).unwrap_err().contains("checkpoint symbol"));
            assert!(!called.load(Ordering::Acquire), "published a link outside the dictionary");
            assert_eq!((journal.completed, journal.nodes, journal.model.live.len()), (0, 0, 0));
            assert_eq!((stream.placed.base.checkpoint, reopen()), (saved, (2, 2)));
        }
        let (_, save) = publish();
        journal.save(&names, &mut stream, &seal, d(7), false, false, None, save).unwrap();
        assert_eq!((journal.completed, reopen()), (3, (3, 4)));
        drop((journal, stream, pool));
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
        for workers in [1, 3, 8] {
            let mut model = IndexModel::default();
            let staged = std::sync::Mutex::new(BTreeMap::new());
            let stage = |pack: NewPack| {
                assert!(staged.lock().unwrap().insert(pack.entry.pack_id, pack).is_none());
                Ok(())
            };
            let bytes = crate::pool::scope(|scope| {
                let mut chunks = Chunks::new(scope, &goals, 0, workers, &stage);
                for &size in groups.iter().copied().flatten() {
                    chunks.row(IMAGE, size).unwrap().extend_from_slice(&payload[..size]);
                }
                chunks.pack(&mut model).unwrap()
            });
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
    fn mixed_checkpoint_rows_reopen_in_serial_order_across_pack_batches() {
        let seal = seal(1);
        let app = TargetFacts::new(&seal, seal.abi).unwrap();
        let goals = small_goals();
        let dir = std::env::temp_dir().join(format!("relax-checkpoint-{}", crate::pack::nonce()));
        let mut names = Names::default();
        let mut rows = [d(70), d(71), d(72)].map(|id| (pool_capture::sym_desc_id(&Desc::Static(id)).unwrap(), id));
        rows.sort_unstable_by_key(|&(key, _)| key);
        let syms = rows.map(|(key, _)| key);
        for (i, ((key, id), size)) in rows.into_iter().zip([8, 96 << 10, 8]).enumerate() {
            names.symbols.pending.insert(key, Desc::Static(id));
            names.defs.insert(id, Arc::from(vec![i as u8; 8]));
            let meta = pool_data::DataMeta { data_id: id, layout: d(6), owner: pool_data::Owner::Static, name: None,
                provenance: pool_data::Provenance::Bytes, initialized: vec![0..size], vtable: None };
            let bytes = pool_data::encode_initializer(&meta, record::DataKind::Data, 8, size, &vec![7; size as usize], Some(&[])).unwrap();
            names.store_image(id, Image { bytes, meta }).unwrap();
            if i == 0 {
                names.symbols.spill(&dir).unwrap();
                names.images.spill(&dir).unwrap();
            }
        }
        let owner = names.arena.intern(d(1), Node::Instance { def: DefBytes(vec![1].into()), args: vec![] }).unwrap();
        let sym = names.arena.sym(owner);
        let unused = names.arena.intern(d(1), Node::Instance { def: DefBytes(vec![2].into()), args: vec![] }).unwrap();
        let mut cert = pool_cert::CertBuilder::new().seal(Some(d(4))).unwrap();
        let stamp = cert.stamp(record::TargetArch::X86_64, 0).unwrap();
        cert.project(sym, d(4), app.environment).unwrap();
        let mut rec = StampedFnRecord { body: fn_record(&[1; 16], d(10), cert.digest(), verdict(TierRank::O3Baseline)), stamp };
        rec.body.syms = Table::new(&syms);
        rec.body.object_id = rec.digest(&WireSha).unwrap();
        let ids = pool_pack::FileIds::seeded(500);
        let (code, locators) = pool_pack::build_packs(&[rec], &goals, &ids).unwrap();
        let head = code[0].block_entry().unwrap();
        let heads = BTreeMap::from([(head.entry.pack_id, head)]);
        let packed = || pool_stream::Packed::new(sym, &rec.body, &cert, locators[&rec.body.object_id]).unwrap();
        for sparse in [false, true] {
            let mut rows = vec![(0, packed())];
            if sparse {
                let mut prior = packed();
                prior.published = true;
                prior.shape.owner = names.arena.sym(unused);
                rows.push((1, prior));
            }
            let mut expected = None;
            for workers in [1, 3, 8] {
                let mut journal = Journal::default();
                let staged = Mutex::new(BTreeMap::new());
                let stage = |p: NewPack| { staged.lock().unwrap().insert(p.entry.pack_id, p); Ok(()) };
                journal.append(&names, &rows, &heads, &seal, d(7), &goals, workers, &stage).unwrap();
                let packs = staged.into_inner().unwrap();
                let ordered: Vec<_> = journal.model.live.keys().map(|&(_, id)| packs[&journal.model.data[&id].locator.pack_id].bytes.clone()).collect();
                assert!(ordered.len() >= 3);
                assert_eq!(&ordered, expected.get_or_insert_with(|| ordered.clone()));
                let mut restored = Resume { seal, global: d(7), arena: Default::default(), descriptors: Default::default(),
                    defs: Default::default(), images: Default::default(), heads: Default::default(), bodies: Default::default(), rows: Vec::new() };
                for &(i, id) in journal.model.live.keys() {
                    let loc = &journal.model.data[&id].locator;
                    let p = &packs[&loc.pack_id];
                    let stream = pool_pack::PackStream::open(&p.bytes, &p.entry).unwrap();
                    let bytes = stream.record(loc, id).unwrap();
                    restored.chunk(i as u64, DataRecord::decode(bytes).unwrap().init).unwrap();
                }
                assert_eq!(restored.arena.len(), if sparse { 1 } else { 2 });
                assert_eq!(restored.function(sym).unwrap(), (rows[0].1.entry, head, rows[0].1.shape.proof().unwrap()));
                assert_eq!((restored.images.len(), restored.descriptors.len(), restored.defs.len()), (3, 3, 3));
            }
        }
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn dictionary_parts_join_into_the_whole_dictionary() {
        let mut arena = SymArena::default();
        for i in 0..20u8 {
            let base = arena.intern(d(1), Node::Instance { def: DefBytes(vec![i; 1 + usize::from(i) * 40].into()), args: vec![] }).unwrap();
            if i % 3 == 0 { arena.intern(d(1), Node::Plain { base }).unwrap(); }
        }
        for first in [0, 5] {
            let rows = encode_nodes(&arena, None, first..arena.len()).unwrap();
            assert!(rows.len() > 1 && rows[0].0 == first);
            let mut restored = SymArena::default();
            let mut prefix = Vec::new();
            let mut at = 0;
            while at < first {
                prefix.clear();
                at = arena.append_dict_chunk(&mut prefix, at, 0, None);
                restored.extend_dict(&prefix).unwrap();
            }
            for (start, bytes) in rows {
                assert_eq!(start, restored.len());
                restored.extend_dict(&bytes).unwrap();
            }
            assert_eq!(restored.encode_dict(), arena.encode_dict());
        }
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
            delta_only.append(&names, &[(10, installed), (11, packed())], &heads, &seal, d(7), &pool_publish::desktop_goals(), 2, &|_| Ok(())).unwrap();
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
            let bytes = journal.append(&names, &completed, &heads, &seal, d(7), &pool_publish::desktop_goals(), 2, &|pack| {
                staged.lock().unwrap().push(pack);
                Ok(())
            }).unwrap();
            let delta = staged.into_inner().unwrap();
            assert_eq!(delta.len(), 1);
            assert_eq!(bytes, delta[0].entry.file_len);
            packs.extend(delta);
            for (id, row) in prior { assert_eq!(journal.model.data[&id], row); }
            assert_eq!(journal.append(&names, &completed, &heads, &seal, d(7), &pool_publish::desktop_goals(), 2, &|_| panic!("duplicate pack")).unwrap(), 0);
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
