//! Offline desktop installations. A writer owns the staging claims from
//! the first completed pack through publication. Only locators, projected
//! proofs and the information needed to walk the graph come back.
use super::{pool_cert, pool_pack, pool_publish, FxHashMap, FxHashSet};
use super::pool_capture::CapturedFn;
use super::pool_desktop::{DesktopPool, DesktopStage};
use super::pool_pack::{FileIds, NewPack, PackGoals, PoolOpError};
use relax_pool_wire::{Digest32 as Id, FileId16, FrameLocator, NeverCancel, PoolError, PoolFile, PoolFileKind,
    StageOutcome, TierRank, TierVerdict, WireError, index::{DataEntry, FunctionEntry, Identity}, page::BlockPack, recipe::AppSeal,
    frame::EncodedFunction, record::{BodyFeatureStamp, FnRecord, TargetArch}};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, mpsc};

/// The desktop walk only uses fast emission for normal, uncapped bodies.
/// Shims and glue can be cold too, but have no call counter.
pub(super) fn cold_o1(v: TierVerdict) -> bool {
    v.rank == TierRank::O1 && v.mode == relax_pool_wire::LoweringMode::Normal && !v.capped
}

/// Only a desktop stream can vouch for the cold classification of an O1 body.
pub(super) fn baseline_tier(v: TierVerdict) -> bool {
    v.rank == TierRank::O3Baseline || cold_o1(v)
}

/// Count exactly the rows that can extend the checkpoint on disk.
pub(super) fn resumable(row: &FunctionEntry) -> bool {
    baseline_tier(row.verdict) && row.verdict.eligible() && !row.verdict.provisional
        && row.cert_locator.is_none() && row.locator.raw_len != 0
}

/// Retain the immutable certificate row checked at capture or adoption.
/// The final projection can compare its exact bytes and owner in place.
#[derive(Clone)]
pub(super) struct Shape {
    pub owner: Id,
    pub features: (TargetArch, BodyFeatureStamp),
    pub certificate: pool_pack::BindingBytes,
    pub code_len: u32,
    pub unwind_len: u32,
    pub code_align: u32,
    pub reloc_count: u32,
}

impl Shape {
    pub fn proof(&self) -> Result<&[u8], WireError> {
        Ok(Identity::decode(&self.certificate)?.payload)
    }
}

/// Keep the election rows off the compiler heap between the journal and
/// publication. A retry or the publisher reads them in completion order.
/// The immutable spill is private to this stream, written by the same codec.
#[derive(Clone)]
pub(super) struct Election {
    pub entry: FunctionEntry,
    pub shape: Shape,
}

impl Election {
    fn encode(&self, bytes: &mut Vec<u8>) -> Result<(), WireError> {
        self.entry.encode(bytes)?;
        let s = &self.shape;
        bytes.extend_from_slice(&s.owner.0);
        bytes.extend_from_slice(&(s.features.0 as u16).to_le_bytes());
        s.features.1.encode(bytes)?;
        for n in [s.code_len, s.unwind_len, s.code_align, s.reloc_count] { bytes.extend_from_slice(&n.to_le_bytes()); }
        bytes.extend_from_slice(&(s.certificate.len() as u64).to_le_bytes());
        Ok(())
    }
}

struct Elections {
    // Index and discovery data stay separate from the encoded elections.
    // A family lookup or a graph walk need not materialize the proof rows.
    discovery: crate::pack::Bytes,
    count: usize,
    rows: crate::pack::Bytes,
    proofs: Arc<crate::pack::Bytes>,
    decoded: std::sync::OnceLock<Box<[Election]>>,
}

impl Elections {
    // Three end offsets per row, then (owner, family) pairs and the
    // concatenated reference, input and maker lists in completion order.
    fn ids(&self) -> &[[u8; Id::LEN]] {
        self.discovery[self.count * 3 * 8..].as_chunks::<{ Id::LEN }>().0
    }

    fn edges(&self, index: usize, column: usize) -> &[[u8; Id::LEN]] {
        let end = |i: usize| u64::from_le_bytes(self.discovery[i * 8..][..8].try_into().unwrap()) as usize;
        let ids = &self.ids()[self.count * 2..];
        let i = index * 3 + column;
        let start = if i == 0 { 0 } else { end(i - 1) };
        &ids[start..end(i)]
    }

    fn decode(&self) -> Result<Box<[Election]>, WireError> {
        let mut r = relax_pool_wire::WireReader::new(&self.rows);
        let mut rows = Vec::with_capacity(self.count);
        let mut start = 0;
        while r.remaining() != 0 {
            let entry = FunctionEntry::decode(&mut r)?;
            let owner = Id(r.array()?);
            let features = (TargetArch::from_u16(r.u16()?)?, BodyFeatureStamp::decode(&mut r)?);
            let (code_len, unwind_len, code_align, reloc_count) = (r.u32()?, r.u32()?, r.u32()?, r.u32()?);
            let end = start + relax_pool_wire::to_usize(r.u64()?, "private certificate")?;
            let certificate = pool_pack::BindingBytes::Mapped(self.proofs.clone(), start..end);
            rows.push(Election { entry, shape: Shape { owner, features, certificate, code_len, unwind_len, code_align, reloc_count } });
            start = end;
        }
        debug_assert_eq!(start, self.proofs.len());
        self.rows.release_wave();
        Ok(rows.into())
    }
}

#[derive(Default)]
struct Edges {
    refs: Box<[Id]>,
    inputs: Box<[Id]>,
    makers: Box<[Id]>,
}

struct Pending {
    row: Election,
    edges: Edges,
}

enum Location {
    Pending(Box<Pending>),
    Journaled { batch: Arc<Elections>, index: usize },
}

pub(super) struct Packed {
    /// An installed image already protects this placement. Only newly
    /// emitted and resumed checkpoint records need another journal entry.
    pub published: bool,
    location: Location,
}

impl std::ops::Deref for Packed {
    type Target = Election;
    fn deref(&self) -> &Election {
        match &self.location {
            Location::Pending(p) => &p.row,
            Location::Journaled { batch, index } =>
                &batch.decoded.get_or_init(|| batch.decode().expect("private election rows"))[*index],
        }
    }
}

impl std::ops::DerefMut for Packed {
    fn deref_mut(&mut self) -> &mut Election {
        if matches!(self.location, Location::Journaled { .. }) {
            let edges = Edges { refs: self.refs().collect(), inputs: self.inputs().collect(), makers: self.makers().collect() };
            self.location = Location::Pending(Box::new(Pending { row: (**self).clone(), edges }));
        }
        let Location::Pending(p) = &mut self.location else { unreachable!() };
        &mut p.row
    }
}

impl Packed {
    fn list(&self, column: usize) -> impl DoubleEndedIterator<Item = Id> + '_ {
        let (heap, mapped): (&[Id], &[[u8; Id::LEN]]) = match &self.location {
            Location::Pending(p) => ([&*p.edges.refs, &*p.edges.inputs, &*p.edges.makers][column], &[]),
            Location::Journaled { batch, index } => (&[], batch.edges(*index, column)),
        };
        heap.iter().copied().chain(mapped.iter().copied().map(Id))
    }

    pub fn refs(&self) -> impl DoubleEndedIterator<Item = Id> + '_ { self.list(0) }
    pub fn inputs(&self) -> impl DoubleEndedIterator<Item = Id> + '_ { self.list(1) }
    pub fn makers(&self) -> impl DoubleEndedIterator<Item = Id> + '_ { self.list(2) }

    pub fn retire_edges(&mut self) {
        if let Location::Pending(p) = &mut self.location { p.edges = Edges::default(); }
    }

    pub fn mapped(&self) -> bool {
        matches!(self.location, Location::Journaled { .. }) || matches!(self.shape.certificate, pool_pack::BindingBytes::Mapped(..))
    }

    pub fn owner(&self) -> &[u8; Id::LEN] {
        match &self.location {
            Location::Pending(p) => &p.row.shape.owner.0,
            Location::Journaled { batch, index } => &batch.ids()[index * 2],
        }
    }

    pub fn family(&self) -> &[u8; Id::LEN] {
        match &self.location {
            Location::Pending(p) => &p.row.entry.fn_code_key.0,
            Location::Journaled { batch, index } => &batch.ids()[index * 2 + 1],
        }
    }

    pub fn journaled(&self) -> bool { !self.published && resumable(&self.entry) }

    pub fn new(sym: Id, record: &FnRecord<'_>, cert: &pool_cert::Cert, locator: FrameLocator) -> Result<Self, WireError> {
        Self::with_proof(sym, record, cert, &cert.encode(), locator)
    }

    pub fn adopted(sym: Id, record: &FnRecord<'_>, proof: &pool_cert::StoredProof<'_>, locator: FrameLocator) -> Result<Self, WireError> {
        Self::with_proof(sym, record, proof.cert(), &proof.encode(), locator)
    }

    fn with_proof(sym: Id, record: &FnRecord<'_>, cert: &pool_cert::Cert, proof: &[u8], locator: FrameLocator) -> Result<Self, WireError> {
        use pool_cert::{ReadKind, Subject};
        let count = |n: usize| u32::try_from(n).map_err(|_| WireError::Overflow { field: "packed body" });
        let mut inputs = Vec::new();
        let mut makers = Vec::new();
        for r in cert.reads() {
            if let Subject::Code(s) | Subject::InlineOnly(s) = r.subject {
                if r.kind == ReadKind::VtableMaker {
                    if s != sym { return Err(WireError::Invalid { field: "vtable maker" }); }
                    makers.push(r.context);
                }
                if s != sym && r.proof_input().is_none() { inputs.push(s); }
            }
        }
        inputs.sort_unstable();
        inputs.dedup();
        let entry = FunctionEntry { fn_code_key: record.fn_code_key, cert_digest: record.cert_digest,
            object_id: record.object_id, verdict: record.verdict, locator, cert_locator: None, dep_summary_digest: cert.summary_digest() };
        let features = cert.features().ok_or(WireError::Invalid { field: "packed features" })?;
        let row = Identity { namespace: entry.cert_digest, tag: crate::jit::pool_link::dictionary::CERT, payload: proof };
        let mut bytes = Vec::with_capacity(row.encoded_len());
        row.encode(&mut bytes)?;
        let shape = Shape { owner: sym, features, certificate: bytes.into(), code_len: count(record.code.len())?, unwind_len: count(record.unwind.len())?,
            code_align: u32::from(record.code_align), reloc_count: count(record.relocs.len())? };
        let edges = Edges { refs: record.syms.iter().collect(), inputs: inputs.into(), makers: makers.into() };
        Ok(Self { published: false, location: Location::Pending(Box::new(Pending { row: Election { entry, shape }, edges })) })
    }
}

/// A specific immutable placement, retained across selector rebases.
#[derive(Default)]
pub(super) struct Placements {
    pub base: super::pool_index::InstallBase,
    pub seal: Option<AppSeal>,
    /// The journal cursor and frozen image both visit the same dense
    /// completion order. No repacking or sorting by slot at freeze.
    pub bodies: Vec<(u32, Packed)>,
    by_family: super::pool_symbols::DigestIndex<usize>,
    pub unpublished: usize,
    pub data: FxHashMap<Id, (DataEntry, Id)>,
    pub heads: BTreeMap<FileId16, BlockPack>,
    pub report: pool_pack::MergeReport,
}

impl Placements {
    pub fn function(&self, family: &Id) -> Option<(usize, &Packed)> {
        let i = self.by_family.get(family, |i| Id(*self.bodies[i].1.family()))?;
        Some((i, &self.bodies.get(i)?.1))
    }

    fn record(&mut self, slot: u32, body: Packed) -> Result<(), String> {
        if self.by_family.insert(Id(*body.family()), self.bodies.len(), |i| Id(*self.bodies[i].1.family())).is_some() {
            return Err("duplicate packed family".into());
        }
        self.unpublished += usize::from(body.journaled());
        self.bodies.push((slot, body));
        Ok(())
    }

    /// Once the journal has encoded this prefix, the next reader of the
    /// proofs is normally the final dictionary. Let the OS reclaim them
    /// between waves. Keep the originals until the whole mapping succeeds.
    pub fn spill_proofs(&mut self, start: usize, scratch: &mut crate::pack::Scratch, dir: &std::path::Path) -> std::io::Result<()> {
        let rows = &mut self.bodies[start..];
        let per = rows.len().div_ceil(super::image_workers().max(1)).max(2048);
        let mut parts = rows.chunks(per);
        let Some(first) = parts.next() else { return Ok(()) };
        let batches = crate::pool::scope(|scope| {
            let jobs: Vec<_> = parts.map(|part| scope.spawn(move || {
                Self::spill_rows(part, &mut crate::pack::Scratch::default(), dir)
            })).collect();
            let mut batches = vec![Self::spill_rows(first, scratch, dir)?];
            for job in jobs {
                batches.push(job.join().expect("placement spill worker")?);
            }
            Ok::<_, std::io::Error>(batches)
        })?;
        for (part, batch) in rows.chunks_mut(per).zip(batches) {
            for (index, (_, f)) in part.iter_mut().enumerate() {
                f.location = Location::Journaled { batch: batch.clone(), index };
            }
        }
        Ok(())
    }

    fn spill_rows(rows: &[(u32, Packed)], scratch: &mut crate::pack::Scratch, dir: &std::path::Path) -> std::io::Result<Arc<Elections>> {
        let file = Arc::new(scratch.append(dir, |out| {
            for (_, f) in rows.iter() { out.write_all(&f.shape.certificate)?; }
            Ok(())
        })?);
        let elections = scratch.append(dir, |out| {
            let mut bytes = Vec::with_capacity(FunctionEntry::LEN);
            for (_, f) in rows.iter() {
                bytes.clear();
                f.encode(&mut bytes).map_err(|e| std::io::Error::other(e.to_string()))?;
                out.write_all(&bytes)?;
            }
            Ok(())
        })?;
        let discovery = scratch.append(dir, |out| {
            let mut end = 0u64;
            for (_, f) in rows {
                for column in 0..3 {
                    end += f.list(column).count() as u64;
                    out.write_all(&end.to_le_bytes())?;
                }
            }
            for (_, f) in rows {
                out.write_all(f.owner())?;
                out.write_all(f.family())?;
            }
            for (_, f) in rows {
                for id in f.refs().chain(f.inputs()).chain(f.makers()) { out.write_all(&id.0)?; }
            }
            Ok(())
        })?;
        Ok(Arc::new(Elections { discovery, count: rows.len(), rows: elections, proofs: file, decoded: Default::default() }))
    }
}

/// After adoption the only consumers of these edges are the journal and
/// the complete graph. Keep their unions separately, in traversal order:
/// journal inputs run forward, initializer references run backward.
/// A vtable maker, in contrast, must stay with its particular owner.
fn compact_edges(rows: &mut [(u32, Packed)]) {
    let mut seen = [FxHashSet::default(), FxHashSet::default()];
    for (_, body) in rows.iter_mut() {
        let inputs = &mut seen[usize::from(body.journaled())];
        let Location::Pending(p) = &mut body.location else { unreachable!() };
        let edges = &mut p.edges;
        let mut ids = std::mem::take(&mut edges.inputs).into_vec();
        ids.retain(|id| inputs.insert(*id));
        edges.inputs = ids.into_boxed_slice();
    }
    for set in &mut seen { set.clear(); }
    for (_, body) in rows.iter_mut().rev() {
        let refs = &mut seen[usize::from(body.journaled())];
        let Location::Pending(p) = &mut body.location else { unreachable!() };
        let edges = &mut p.edges;
        let mut ids = std::mem::take(&mut edges.refs).into_vec();
        ids.retain(|id| refs.insert(*id));
        edges.refs = ids.into_boxed_slice();
    }
}

type Batch = Vec<(u32, Arc<CapturedFn>)>;

#[test]
fn precompile_compact_edges_keeps_checkpoint_references_and_individual_makers() {
    use pool_pack::tests::{d, fn_record, verdict};
    let make = |slot, published| {
        let mut cert = pool_cert::CertBuilder::new().seal(Some(d(4))).unwrap();
        cert.stamp(TargetArch::X86_64, 0).unwrap();
        let rec = fn_record(&[1; 16], d(10 + slot), cert.digest(), verdict(TierRank::O3Baseline));
        let mut body = Packed::new(d(slot), &rec, &cert, FrameLocator { raw_len: 1, ..Default::default() }).unwrap();
        body.published = published;
        let Location::Pending(p) = &mut body.location else { unreachable!() };
        let edges = &mut p.edges;
        edges.refs = vec![d(5), d(6)].into();
        edges.inputs = vec![d(7)].into();
        edges.makers = vec![d(8)].into();
        (slot, body)
    };
    let mut placed = Placements::default();
    placed.bodies = vec![make(1, false), make(2, true), make(3, false)];
    let rows = &mut placed.bodies;
    compact_edges(rows);
    let check_edges = |rows: &[(u32, Packed)]| {
        assert!(rows[0].1.refs().next().is_none() && rows[2].1.inputs().next().is_none());
        assert!(rows[2].1.refs().eq([d(5), d(6)]));
        assert!(rows[0].1.inputs().eq([d(7)]));
        assert!(rows[1].1.refs().rev().eq([d(6), d(5)]));
        assert!(rows[1].1.inputs().eq([d(7)]));
        assert!(rows.iter().all(|(_, body)| body.makers().eq([d(8)])));
    };
    check_edges(rows);

    let elections: Vec<_> = rows.iter().map(|(_, f)| f.entry).collect();
    let shapes: Vec<_> = rows.iter().map(|(_, f)| f.shape.clone()).collect();
    let proofs: Vec<_> = rows.iter().map(|(_, f)| f.shape.proof().unwrap().to_vec()).collect();
    let dir = std::env::temp_dir().join(format!("relax-proofs-{}", crate::pack::nonce()));
    placed.spill_proofs(1, &mut crate::pack::Scratch::default(), &dir).unwrap();
    let Location::Journaled { batch, .. } = &placed.bodies[1].1.location else { panic!() };
    check_edges(&placed.bodies);
    assert!(placed.bodies[1].1.mapped());
    assert_eq!(Id(*placed.bodies[1].1.owner()), shapes[1].owner);
    assert!(batch.decoded.get().is_none());
    for (i, (_, f)) in placed.bodies.iter().enumerate() {
        let s = &shapes[i];
        assert_eq!(Id(*f.family()), elections[i].fn_code_key);
        assert_eq!(Id(*f.owner()), shapes[i].owner);
        assert_eq!(matches!(f.location, Location::Journaled { .. }), i > 0);
        assert_eq!(f.entry, elections[i]);
        assert_eq!(f.shape.owner, s.owner);
        assert_eq!(f.shape.features, s.features);
        assert_eq!((f.shape.code_len, f.shape.unwind_len, f.shape.code_align, f.shape.reloc_count),
            (s.code_len, s.unwind_len, s.code_align, s.reloc_count));
        assert_eq!(matches!(f.shape.certificate, pool_pack::BindingBytes::Mapped(..)), i > 0);
        assert_eq!(f.shape.proof().unwrap(), proofs[i]);
    }
    placed.bodies[1].1.shape.code_len += 1;
    check_edges(&placed.bodies);
    drop(placed);
    std::fs::remove_dir(&dir).unwrap();
}

/// The immutable claim directory outlives every pack worker. Each claim
/// has its own file and lock registration, including journal packs.
struct Staging {
    pool: Arc<DesktopPool>,
    stage: DesktopStage,
    ids: FileIds,
}

impl Staging {
    fn write(&self, id: FileId16, pack: &NewPack) -> Result<StageOutcome, PoolError> {
        let file = PoolFile { kind: PoolFileKind::Pack, id };
        self.pool.finish_parts(&self.stage, file, &[&pack.bytes], None, &NeverCancel)
    }
}

struct Receipt {
    heads: Vec<BlockPack>,
    bodies: Vec<(u32, Packed)>,
}

enum Submission {
    Bodies(Batch),
    Checkpoint(Box<dyn FnOnce() + Send>),
}

struct Writer {
    staging: Arc<Staging>,
    send: Option<mpsc::SyncSender<Submission>>,
    receive: mpsc::Receiver<Result<Receipt, String>>,
    join: Option<std::thread::JoinHandle<()>>,
    pending: usize,
}

impl Writer {
    fn new(pool: Arc<DesktopPool>, stage: DesktopStage) -> Result<Self, String> {
        // One batch being staged, one queued and one filling. Backpressure
        // is on the offline compiler between waves, never on a UI thread.
        let (send, input) = mpsc::sync_channel::<Submission>(1);
        let (out, receive) = mpsc::channel();
        let staging = Arc::new(Staging { pool, stage, ids: FileIds::new() });
        let worker = staging.clone();
        let join = crate::run_threads::spawn("pool-pack", move || {
            let mut staged = 0;
            let workers = pool_pack::pack_workers();
            for task in input {
                match task {
                    Submission::Checkpoint(save) => save(),
                    Submission::Bodies(batch) => {
                        let result = write_pack(&worker, &batch).map_err(|e| e.to_string());
                        drop(batch);
                        if let Ok(receipt) = &result { staged += receipt.heads.len(); }
                        if out.send(result).is_err() { break; }
                        // The immutable inputs can fault back in on a later
                        // read. Return scratch between packs, outside the
                        // capture lock, and trim long-lived heaps per batch.
                        crate::pack::release_scratch();
                        if staged >= workers {
                            staged = 0;
                            crate::memstat::release_unused_heap_pages();
                        } else {
                            crate::zone_alloc::burst_trim();
                        }
                    }
                }
            }
        }).map_err(|e| e.to_string())?;
        Ok(Self { staging, send: Some(send), receive, join: Some(join), pending: 0 })
    }

    fn send(&mut self, batch: &mut Batch, wait: bool) -> Result<bool, String> {
        if batch.is_empty() { return Ok(true); }
        let queue = self.send.as_ref().ok_or("closed pool writer")?;
        let ready = Submission::Bodies(std::mem::take(batch));
        if wait {
            queue.send(ready).map_err(|_| "pool writer exited")?;
        } else {
            match queue.try_send(ready) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(Submission::Bodies(ready))) => { *batch = ready; return Ok(false); }
                Err(mpsc::TrySendError::Full(Submission::Checkpoint(_))) => unreachable!(),
                Err(mpsc::TrySendError::Disconnected(_)) => return Err("pool writer exited".into()),
            }
        }
        self.pending += 1;
        Ok(true)
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.send.take();
        if let Some(join) = self.join.take() { let _ = join.join(); }
    }
}

fn write_pack(staging: &Staging, batch: &Batch) -> Result<Receipt, PoolOpError> {
    let records = batch.iter().map(|(_, f)| EncodedFunction::decode(&f.bytes)).collect::<Result<Vec<_>, _>>()?;
    let (packs, mut placed) = pool_pack::pack_stream(&records, &pool_publish::desktop_goals(), &staging.ids)?;
    let write = |pack: NewPack| {
        let mut head = pack.block_entry()?;
        loop {
            match staging.write(head.entry.pack_id, &pack) {
                Ok(StageOutcome::Written) => return Ok::<_, PoolOpError>((pack.entry.pack_id, head)),
                Ok(StageOutcome::Present) | Err(PoolError::Exists) => head.entry.pack_id = staging.ids.next(),
                Err(e) => return Err(e.into()),
            }
        }
    };
    let workers = packs.len().min(pool_pack::pack_workers());
    let mut heads = Vec::with_capacity(packs.len());
    let mut accept = |(old, head): (FileId16, BlockPack)| {
        if old != head.entry.pack_id {
            for loc in placed.values_mut() {
                if loc.pack_id == old { loc.pack_id = head.entry.pack_id; }
            }
        }
        heads.push(head);
    };
    // Independent immutable claims may flush concurrently. Reconcile
    // retries in input order before exposing locators to the projection.
    let mut packs = packs.into_iter();
    while let Some(first) = packs.next() {
        crate::pool::scope(|scope| {
            let jobs: Vec<_> = packs.by_ref().take(workers - 1).map(|pack| scope.spawn(move || write(pack))).collect();
            accept(write(first)?);
            for job in jobs {
                accept(job.join().map_err(|_| WireError::Invalid { field: "claim worker" })??);
            }
            Ok::<_, PoolOpError>(())
        })?;
    }
    // build_packs checked unique identities. Keep the same order while
    // projecting the independent proof rows, after any pack-id retries.
    let project = |start: usize, rows: &[(u32, Arc<CapturedFn>)]| {
        let mut bodies = Vec::with_capacity(rows.len());
        for ((slot, f), rec) in rows.iter().zip(&records[start..]) {
            let rec = rec.record();
            if rec.body.object_id != f.object_id { return Err(WireError::Invalid { field: "packed body identity" }); }
            let loc = *placed.get(&f.object_id).ok_or(WireError::Invalid { field: "pack locator" })?;
            let cert = f.certificate()?;
            bodies.push((*slot, Packed::new(f.sym, &rec.body, &cert, loc)?));
        }
        Ok::<_, WireError>(bodies)
    };
    let bodies = if workers <= 1 {
        project(0, batch)?
    } else {
        let width = batch.len().div_ceil(workers);
        crate::pool::scope(|scope| {
            let jobs: Vec<_> = batch.chunks(width).enumerate().skip(1)
                .map(|(i, rows)| scope.spawn(move || project(i * width, rows))).collect();
            let mut bodies = project(0, &batch[..width])?;
            bodies.reserve(batch.len() - bodies.len());
            for job in jobs {
                bodies.extend(job.join().map_err(|_| WireError::Invalid { field: "pack worker" })??);
            }
            Ok::<_, WireError>(bodies)
        })?
    };
    Ok(Receipt { heads, bodies })
}

// Only the first fresh bodies wait for a breadth-first packing order.
// Subsequent bodies from the same wave can already fill ordinary packs.
const STARTUP_BODIES: usize = 4096;

pub(super) struct Stream {
    writer: Writer,
    startup: Batch,
    roots: Vec<u32>,
    cold: Batch,
    cold_bytes: u64,
    batch_bytes: u64,
    compacted: usize,
    pub emitted: usize,
    pub staged_prefix: usize,
    pub placed: Placements,
}

impl Stream {
    pub fn checkpoint_stage(&self) -> Result<impl Fn(NewPack) -> Result<(), PoolOpError> + Send + Sync + 'static, String> {
        if self.writer.pending != 0 { return Err("unflushed checkpoint".into()); }
        let staging = self.writer.staging.clone();
        Ok(move |pack: NewPack| match staging.write(pack.entry.pack_id, &pack)? {
            StageOutcome::Written => Ok(()),
            StageOutcome::Present => Err(PoolError::Exists.into()),
        })
    }

    /// Ordered after the flushed body prefix and before any pack of the
    /// next wave. The writer owns the stage claims through its final join.
    pub fn submit_checkpoint(&self, save: impl FnOnce() + Send + 'static) -> Result<(), String> {
        self.writer.send.as_ref().ok_or("closed pool writer")?
            .send(Submission::Checkpoint(Box::new(save))).map_err(|_| "pool writer exited".into())
    }

    pub fn new(publisher: &pool_publish::PoolPublisher<DesktopPool>, roots: &[u32]) -> Result<Self, String> {
        let (pool, stage) = publisher.begin_install()?;
        Ok(Self { writer: Writer::new(pool, stage)?, startup: Vec::new(), roots: roots.to_vec(), cold: Vec::new(),
            cold_bytes: 0, batch_bytes: PackGoals::batch_bytes(pool_pack::pack_workers()),
            compacted: 0, emitted: 0, staged_prefix: 0, placed: Placements::default() })
    }

    pub fn retain(&mut self, slot: u32, body: Packed, head: BlockPack) -> Result<(), String> {
        self.placed.heads.insert(head.entry.pack_id, head);
        self.placed.report.records_reused += 1;
        self.placed.record(slot, body)
    }

    pub fn push(&mut self, id: u32, body: Arc<CapturedFn>, wait: bool) -> Result<bool, String> {
        if !self.roots.is_empty() && self.startup.len() < STARTUP_BODIES {
            self.startup.push((id, body));
            self.emitted += 1;
            return Ok(true);
        }
        let len = body.bytes.len() as u64;
        // While the team is compiling, the writer can build one full
        // pack independently. At the join it can use all the workers.
        let goal = if wait { self.batch_bytes } else { PackGoals::PACK_RAW };
        if self.cold_bytes.saturating_add(len) > goal {
            if !self.writer.send(&mut self.cold, wait)? { return Ok(false); }
            self.cold_bytes = 0;
        }
        self.cold_bytes += len;
        self.cold.push((id, body));
        self.emitted += 1;
        Ok(true)
    }

    /// This cohort is a locality hint only. Walk direct callers in BFS
    /// order, then put address-taken roots at the end.
    pub fn finish_wave(&mut self, u: &crate::jit::Unit, flush: bool) -> Result<(), String> {
        if !self.roots.is_empty() && (flush || self.startup.len() == STARTUP_BODIES) {
            let mut queue: VecDeque<_> = std::mem::take(&mut self.roots).into();
            let mut ranks: FxHashMap<_, _> = self.startup.iter().map(|(id, _)| (*id, usize::MAX)).collect();
            // An incremental walk can have many adopted callers and very
            // few fresh bodies. Only the latter need a sorting key.
            let mut seen = vec![false; u.fns.len()];
            let mut rank = 0;
            while rank < ranks.len() {
                let Some(id) = queue.pop_front() else { break };
                let id = u.resolve_alias(id);
                if std::mem::replace(&mut seen[id as usize], true) { continue; }
                if let Some(position) = ranks.get_mut(&id) {
                    *position = rank;
                    rank += 1;
                }
                queue.extend(u.fns[id as usize].meta().calls.iter().copied());
            }
            self.startup.sort_by_key(|(id, _)| ranks[id]);
            self.writer.send(&mut self.startup, true)?;
        }
        if flush || self.cold_bytes >= PackGoals::PACK_RAW {
            self.writer.send(&mut self.cold, true)?;
            self.cold_bytes = 0;
        }
        while self.writer.pending != 0 {
            let receipt = if flush {
                self.writer.receive.recv().map_err(|_| "pool writer exited")??
            } else {
                match self.writer.receive.try_recv() {
                    Ok(receipt) => receipt?,
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => return Err("pool writer exited".into()),
                }
            };
            self.writer.pending -= 1;
            for head in receipt.heads {
                self.placed.report.bytes_written += head.entry.file_len;
                self.placed.report.packs_written += 1;
                self.placed.heads.insert(head.entry.pack_id, head);
            }
            self.placed.report.records_written += receipt.bodies.len() as u64;
            self.placed.bodies.reserve(receipt.bodies.len());
            for (slot, body) in receipt.bodies { self.placed.record(slot, body)?; }
        }
        compact_edges(&mut self.placed.bodies[self.compacted..]);
        self.compacted = self.placed.bodies.len();
        Ok(())
    }
}
