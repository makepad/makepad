// SPDX-License-Identifier: MIT OR Apache-2.0
//! One app of a release archive ([`super::pool_archive`]) as the launch and the demand linker read it.
//!
//! An archive names functions, objects and descriptors by ordinal. This module turns them into the
//! app's own slots, which put the startup bodies first, and into the operands of
//! [`record::startup::Body`]. Digests exist only where the receiver compares them: a symbol is
//! hashed again from its identity, and what a page's certificate would prove follows from the
//! archive's root, its block hashes and the app's seal. A launch hashes the symbols of its roots
//! and of the cold functions they call: it links the startup functions under their authenticated
//! keys ([`ArchiveApp::launch_sym`]).
#![forbid(unsafe_code)]

use super::pool_archive::{app_seal, boot, domain};
use super::pool_cert::{self, CertRead, Fact, ReadKind};
use super::pool_data::PoolSymDesc;
use super::pool_index::MappedImage;
use super::pool_pack::{digest, PoolOpError, WireSha};
use super::pool_symbols::{archive_sym, archive_tag, SymArena, SymTag};
use crate::fxhash::HashMap;
use relax_backend::rir;
use relax_pool_wire::fast::{FastColdRow, FastTag};
use relax_pool_wire::image::{Alias, ColdDigest, DataHead, FastDataMap, FastDataReloc, ImageLaunch, LaunchHead, LaunchTables};
use relax_pool_wire::lines::FunctionLines;
use relax_pool_wire::recipe::AppSeal;
use relax_pool_wire::record::startup::{Body, Target};
use relax_pool_wire::record::{DataKind, TargetArch};
use relax_pool_wire::v3::{self, Archive, Block, Blocks, Cursor, EdgeFact, FnPlace, FnRow, Key, Ref, Section, Tier};
use relax_pool_wire::{Cancel, Digest32 as Id, MappedBytes, RelocField, RelocRole, TierRank, TierVerdict, WireError, WireReloc};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

type Result<T> = std::result::Result<T, WireError>;

fn invalid(field: &'static str) -> WireError { WireError::Invalid { field } }

fn to_len(n: u64) -> Result<usize> { usize::try_from(n).map_err(|_| WireError::Overflow { field: "object length" }) }

struct Mapped(Arc<dyn MappedBytes>);

impl AsRef<[u8]> for Mapped {
    fn as_ref(&self) -> &[u8] { self.0.as_ref().as_ref() }
}

/// The blocks demands read last, each section apart: reads of one do not push out another's.
#[derive(Default)]
struct Recent {
    held: RwLock<Held>,
    /// Counts reads. A hit marks its block under the read lock alone.
    clock: AtomicU64,
    decoding: Claims,
}

/// Lets one reader decode a block while the others that need it wait. Blocks share claims by
/// remainder. A decode reads no second block through a table, so no claim waits for another.
struct Claims([Mutex<()>; 64]);

impl Default for Claims {
    fn default() -> Self { Self([const { Mutex::new(()) }; 64]) }
}

impl Claims {
    fn take(&self, section: Section, block: u64) -> std::sync::MutexGuard<'_, ()> {
        let at = (block as usize).wrapping_add(section as usize * 11) % self.0.len();
        self.0[at].lock().unwrap_or_else(|e| e.into_inner())
    }

    fn decode(&self, blocks: &impl Blocks, section: Section, block: u64, decode: &mut dyn FnMut() -> Result<Arc<Block>>) -> Result<Arc<Block>> {
        if let Some(hit) = blocks.get(section, block) { return Ok(hit); }
        let _claim = self.take(section, block);
        if let Some(hit) = blocks.get(section, block) { return Ok(hit); }
        let bytes = decode()?;
        blocks.put(section, block, &bytes);
        Ok(bytes)
    }
}

#[derive(Default)]
struct Held {
    blocks: [HashMap<u64, RecentBlock>; v3::SECTIONS],
    launch: Weak<Launch>,
}

struct RecentBlock { bytes: Arc<Block>, used: AtomicU64 }

impl Recent {
    /// Identity nodes decode to about half a MiB a block, the other sections to 32..80 KiB. One
    /// identity spans 5..15 levels of nodes, each of them in any earlier block.
    const fn keep(section: Section) -> usize {
        match section { Section::Dict => 24, Section::Frames | Section::Fns => 192, _ => 32 }
    }

    fn tick(&self) -> u64 { self.clock.fetch_add(1, Ordering::Relaxed) }
}

impl Blocks for Recent {
    fn get(&self, section: Section, block: u64) -> Option<Arc<Block>> {
        let held = self.held.read().unwrap_or_else(|e| e.into_inner());
        let hit = held.blocks[section as usize].get(&block)?;
        hit.used.store(self.tick(), Ordering::Relaxed);
        Some(hit.bytes.clone())
    }

    fn put(&self, section: Section, block: u64, bytes: &Arc<Block>) {
        let _kept = crate::zone_alloc::kept();
        let mut held = self.held.write().unwrap_or_else(|e| e.into_inner());
        let blocks = &mut held.blocks[section as usize];
        blocks.insert(block, RecentBlock { bytes: bytes.clone(), used: self.tick().into() });
        if blocks.len() <= Self::keep(section) { return; }
        let oldest = blocks.iter().min_by_key(|(_, b)| b.used.load(Ordering::Relaxed)).map(|(&i, _)| i);
        if let Some(i) = oldest { blocks.remove(&i); }
    }

    fn get_or_decode(&self, section: Section, block: u64, decode: &mut dyn FnMut() -> Result<Arc<Block>>) -> Result<Arc<Block>> {
        self.decoding.decode(self, section, block, decode)
    }
}

/// Decoded blocks shared by the workers of a launch.
/// Bodies are read once and only the recent ones are kept.
struct Launch {
    blocks: Vec<Box<[OnceLock<Arc<Block>>]>>,
    recent: Arc<Recent>,
    decoding: Claims,
}

impl Launch {
    fn new(file: &ReleaseArchive) -> Self {
        let keep = |s| !matches!(s, Section::Frames | Section::Apps | Section::DataImage);
        let header = file.file.header();
        let blocks = |s: Section| if keep(s) { s.blocks(header.row(s).count) } else { 0 };
        Self { blocks: Section::ALL.iter().map(|&s| (0..blocks(s)).map(|_| OnceLock::new()).collect()).collect(), recent: file.recent.clone(), decoding: Claims::default() }
    }

    fn cell(&self, section: Section, block: u64) -> Option<&OnceLock<Arc<Block>>> { self.blocks.get(section as usize)?.get(block as usize) }

    /// Before starting workers, borrow just the blocks this launch must read from the previous
    /// launch of the same archive. Each launch still releases its own table independently.
    fn inherit(self: &Arc<Self>, startup: &[u32], data: &[u32]) {
        let previous = {
            let Ok(mut held) = self.recent.held.try_write() else { return };
            std::mem::replace(&mut held.launch, Arc::downgrade(self))
        };
        let Some(previous) = previous.upgrade() else { return };
        for (section, rows, per) in [(Section::Fns, startup, v3::FN_ROWS), (Section::Data, data, v3::GROUP)] {
            for group in rows.chunk_by(|&a, &b| a / per == b / per) {
                let i = u64::from(group[0] / per);
                let Some(cell) = self.cell(section, i) else { continue };
                if cell.get().is_some() { continue; }
                if let Some(block) = previous.get(section, i) { let _ = cell.set(block); }
            }
        }
    }
}

impl Blocks for Launch {
    fn get(&self, section: Section, block: u64) -> Option<Arc<Block>> {
        if section == Section::Frames { return self.recent.get(section, block); }
        self.cell(section, block)?.get().cloned()
    }

    fn put(&self, section: Section, block: u64, bytes: &Arc<Block>) {
        if section == Section::Frames { return self.recent.put(section, block, bytes); }
        if let Some(cell) = self.cell(section, block) { let _ = cell.set(bytes.clone()); }
    }

    fn get_or_decode(&self, section: Section, block: u64, decode: &mut dyn FnMut() -> Result<Arc<Block>>) -> Result<Arc<Block>> {
        if section == Section::Frames { return self.recent.get_or_decode(section, block, decode); }
        // Nobody waits for a block this table does not keep.
        if self.cell(section, block).is_none() { return decode(); }
        self.decoding.decode(self, section, block, decode)
    }
}

/// The blocks where one worker's part of a slab fill meets the next one's. Each worker keeps the
/// others to itself, one at a time.
struct Seams {
    blocks: HashMap<u64, OnceLock<Arc<Block>>>,
    decoding: Claims,
}

impl Blocks for Seams {
    fn get(&self, _: Section, block: u64) -> Option<Arc<Block>> { self.blocks.get(&block)?.get().cloned() }

    fn put(&self, _: Section, block: u64, bytes: &Arc<Block>) {
        if let Some(cell) = self.blocks.get(&block) { let _ = cell.set(bytes.clone()); }
    }

    fn get_or_decode(&self, section: Section, block: u64, decode: &mut dyn FnMut() -> Result<Arc<Block>>) -> Result<Arc<Block>> {
        if !self.blocks.contains_key(&block) { return decode(); }
        self.decoding.decode(self, section, block, decode)
    }
}

/// Reads what another table holds and adds nothing to it.
struct Peek(Arc<dyn Blocks>);

impl Blocks for Peek {
    fn get(&self, section: Section, block: u64) -> Option<Arc<Block>> { self.0.get(section, block) }

    fn put(&self, _: Section, _: u64, _: &Arc<Block>) {}
}

/// Keeps nothing and counts how often each block of identities was decoded.
#[cfg(test)]
#[derive(Default)]
struct Decodes(Mutex<HashMap<u64, u32>>);

#[cfg(test)]
impl Blocks for Decodes {
    fn get(&self, _: Section, _: u64) -> Option<Arc<Block>> { None }

    fn put(&self, section: Section, block: u64, _: &Arc<Block>) {
        if section == Section::Dict { *self.0.lock().unwrap().entry(block).or_default() += 1; }
    }
}

/// The function rows read last, by slot. A link reads its row several times over, and in the order
/// bodies are stored each row is in another block.
struct RowCache(Box<[Mutex<Option<(u32, FnRow)>>]>);

impl RowCache {
    const ROWS: usize = 2048;

    fn new() -> Self { Self((0..Self::ROWS).map(|_| Mutex::new(None)).collect()) }

    fn cell(&self, slot: u32) -> std::sync::MutexGuard<'_, Option<(u32, FnRow)>> {
        self.0[slot as usize % Self::ROWS].lock().unwrap_or_else(|e| e.into_inner())
    }

    fn get(&self, slot: u32) -> Option<FnRow> { (*self.cell(slot)).filter(|(s, _)| *s == slot).map(|(_, f)| f) }

    fn put(&self, slot: u32, f: FnRow) { *self.cell(slot) = Some((slot, f)); }
}

/// The symbols of identity nodes other nodes name: the crates, modules and types most cold
/// functions of an archive share. One cell per remainder bounds it.
struct NodeSyms(Box<[Mutex<Option<(u32, Id)>>]>);

impl NodeSyms {
    const NODES: usize = 8192;

    fn new() -> Self { Self((0..Self::NODES).map(|_| Mutex::new(None)).collect()) }

    fn cell(&self, n: u32) -> std::sync::MutexGuard<'_, Option<(u32, Id)>> {
        self.0[n as usize % Self::NODES].lock().unwrap_or_else(|e| e.into_inner())
    }

    fn get(&self, n: u32) -> Option<Id> { (*self.cell(n)).filter(|(at, _)| *at == n).map(|(_, id)| id) }

    fn put(&self, n: u32, id: Id) { *self.cell(n) = Some((n, id)); }
}

/// An open release archive. Its apps share the mapping, the checked blocks and those demands decode.
pub struct ReleaseArchive {
    file: Archive<Mapped, WireSha>,
    recent: Arc<Recent>,
    shared_nodes: NodeSyms,
    prefaulted: OnceLock<()>,
    #[cfg(test)]
    pub(crate) line_reads: std::sync::atomic::AtomicU32,
    /// Runs of stored bytes read ahead of the workers that decode them.
    #[cfg(test)]
    runs: std::sync::atomic::AtomicU32,
    /// Function symbols derived from their identity nodes.
    #[cfg(test)]
    pub(crate) derived: std::sync::atomic::AtomicU32,
}

impl ReleaseArchive {
    /// `trusted`: the root the receiver holds from elsewhere. Without one the archive only proves
    /// that it is intact.
    pub fn open(bytes: Arc<dyn MappedBytes>, trusted: Option<&Id>) -> Result<Arc<Self>> {
        let this = Self { file: Archive::open(Mapped(bytes), trusted, WireSha)?, recent: Arc::default(), shared_nodes: NodeSyms::new(), prefaulted: OnceLock::new(),
            #[cfg(test)]
            line_reads: Default::default(),
            #[cfg(test)]
            runs: Default::default(),
            #[cfg(test)]
            derived: Default::default() };
        // MakepadOS has no page cache behind a dropped page: the next launch reads it from storage.
        if cfg!(feature = "makepados") { this.keep_launch_sections(); }
        Ok(Arc::new(this))
    }

    /// Every app's launch reads nearly all of these sections: rows and keys lie in digest order,
    /// so any startup set touches each of their blocks. Their stored size bounds what stays.
    pub(super) fn keep_launch_sections(&self) {
        let at = |s| self.file.header().range(s);
        for range in [at(Section::Stamps).start..at(Section::DataImage).end, at(Section::Apps)] {
            self.file.bytes().0.keep_resident(range.start as usize..range.end as usize);
        }
    }

    /// The identities a startup reads lie before all others, shared by every app's launch: those up
    /// to the last block `launch` read stay too.
    fn keep_launch_identities(&self, launch: &Launch) -> Result<()> {
        let read = |i: &u64| launch.cell(Section::Dict, *i).is_some_and(|cell| cell.get().is_some());
        let blocks = Section::Dict.blocks(self.file.header().row(Section::Dict).count);
        let Some(last) = (0..blocks).rev().find(read) else { return Ok(()) };
        let range = self.file.stored_blocks(Section::Dict, 0..last + 1)?;
        self.file.bytes().0.keep_resident(self.file.header().range(Section::Dict).start as usize..range.end as usize);
        Ok(())
    }

    /// Reads the rows and keys every launch needs in one stream, before workers read them at
    /// random. The first launch does it for all.
    fn prefault_rows(&self) {
        self.prefaulted.get_or_init(|| {
            let header = self.file.header();
            self.prefault(header.range(Section::Stamps).start..header.range(Section::DataImage).start);
        });
    }

    fn prefault(&self, range: std::ops::Range<u64>) {
        MappedImage::prefault_range(&self.file.bytes().as_ref()[range.start as usize..range.end as usize]);
    }

    /// Reads the stored bytes of `blocks` of `section` in the order of the file, until `stop`.
    fn prefault_blocks(&self, section: Section, mut blocks: Vec<u64>, stop: &AtomicBool) -> Result<()> {
        // Reading over a gap this small costs less than starting a stream again.
        const GAP: u64 = 4;
        // What is read before `stop` is asked again: a few ms of a slow card.
        const RUN: usize = 64 << 10;
        blocks.sort_unstable();
        blocks.dedup();
        for run in blocks.chunk_by(|a, b| b - a <= GAP) {
            let range = self.file.stored_blocks(section, run[0]..run[run.len() - 1] + 1)?;
            for bytes in self.file.bytes().as_ref()[range.start as usize..range.end as usize].chunks(RUN) {
                if stop.load(Ordering::Relaxed) { return Ok(()); }
                #[cfg(test)]
                self.runs.fetch_add(1, Ordering::Relaxed);
                MappedImage::prefault_range(bytes);
            }
        }
        Ok(())
    }

    pub fn root(&self) -> Id { self.file.header().root }

    pub fn len(&self) -> u64 { self.file.header().file_len().expect("checked archive length") }

    /// The seal the app with this id digest states, if it does, and whether nothing of it is left
    /// to build at O3. None: the archive does not hold the app.
    pub fn app_state(&self, id: &Id) -> Result<Option<(Option<AppSeal>, bool)>> {
        let Some(app) = self.file.find_app(id, &mut Cursor::default())? else { return Ok(None) };
        Ok(Some((app.stated_seal(&WireSha)?, app.complete_o3())))
    }

    pub(crate) fn map(&self) -> Arc<dyn MappedBytes> { self.file.bytes().0.clone() }

    /// The symbol of identity node `n`: its bytes with every child's symbol in place.
    fn node_sym(&self, n: u32, cur: &mut Cursor, known: &mut HashMap<u32, Id>, depth: u32) -> Result<Id> {
        if let Some(&id) = known.get(&n) { return Ok(id); }
        if depth > 256 { return Err(invalid("identity depth")); }
        // Only what another node names is worth keeping: most functions' own nodes are read once.
        if depth != 0 {
            if let Some(id) = self.shared_nodes.get(n) {
                known.insert(n, id);
                return Ok(id);
            }
        }
        let node = self.file.node(n, cur)?;
        let children = node.children.iter().map(|&c| self.node_sym(c, cur, known, depth + 1)).collect::<Result<Vec<_>>>()?;
        let id = archive_sym(&node.bytes, &children).map_err(|_| invalid("identity node"))?;
        known.insert(n, id);
        if depth != 0 { self.shared_nodes.put(n, id); }
        Ok(id)
    }

    /// The symbol of archive row `row`, which names identity `node`.
    fn row_sym(&self, row: u32, node: u32, cur: &mut Cursor, known: &mut HashMap<u32, Id>) -> Result<Id> {
        #[cfg(test)]
        self.derived.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let sym = self.node_sym(node, cur, known, 0)?;
        self.check_key(row, &sym)?;
        Ok(sym)
    }

    /// Whether `sym` is the symbol of row `row`, by the row's authenticated key.
    fn check_key(&self, row: u32, sym: &Id) -> Result<()> {
        if Key::of(sym) != self.file.fn_key(row)? { return Err(invalid("function identity")); }
        Ok(())
    }

    /// Refuses two variants of one symbol among `rows`: both would answer to one name.
    fn check_names(&self, rows: &[u32]) -> Result<()> {
        // The variants of a symbol are neighbours.
        let mut rows = rows.to_vec();
        rows.sort_unstable();
        let mut last = None;
        for row in rows {
            let key = self.file.fn_key(row)?;
            if last.replace(key) == Some(key) { return Err(invalid("repeated startup symbol")); }
        }
        Ok(())
    }

    /// The functions of the archive rows `rows`. Read in the archive's order, a block of rows is
    /// decoded once, by one worker.
    fn read_rows(&self, blocks: &Arc<dyn Blocks>, rows: &[u32], workers: usize) -> Result<Vec<FnRow>> {
        let _kept = crate::zone_alloc::kept();
        let mut order: Vec<u32> = (0..rows.len() as u32).collect();
        order.sort_unstable_by_key(|&s| rows[s as usize]);
        let found = parallel(blocks, &order, workers, |&s, cur| self.file.row(rows[s as usize], &mut cur.meta))?;
        let mut out = found.clone();
        for (&s, f) in order.iter().zip(found) { out[s as usize] = f; }
        Ok(out)
    }
}

/// The boot plan with every reference as a slot, a data row or a full identity.
pub(super) struct Plan {
    pub launch: Box<[u8]>,
    pub aliases: Vec<Alias>,
    pub symbol_count: u32,
    pub traits: Vec<u8>,
    pub order: Vec<u32>,
    pub statics: Vec<Id>,
    pub declarations: Vec<(u16, Id, Box<[u8]>)>,
    pub imports: Vec<(Id, Box<[u8]>)>,
    pub vtables: Vec<(Id, String, Vec<u32>)>,
    pub files: Vec<(Id, Vec<u8>)>,
    pub complete_o3: bool,
}

/// The functions of a list of slots as the archive describes them.
pub(crate) struct Startup {
    /// By place in the list.
    pub rows: Vec<FnRow>,
    /// The places in the order the bodies are stored: read in it, a block is decoded once.
    pub order: Vec<u32>,
}

/// Where an object's initial bytes and its pointers are.
struct Placed { row: u32, image: Option<u64>, relocs: std::ops::Range<u32> }

/// The app's objects in its two slabs.
struct Slabs {
    head: DataHead,
    /// Ascending by identity, as the archive orders them.
    rows: Box<[FastDataMap]>,
    /// Ascending by address, read-only first.
    placed: Vec<Placed>,
    relocs: Vec<FastDataReloc>,
}

/// An object as the archive holds it, for a writer that places it on its own.
pub(super) struct Object {
    pub kind: DataKind,
    /// The initial bytes with every pointer zero, empty for one that starts as zeros.
    pub init: Vec<u8>,
    pub relocs: Vec<WireReloc>,
    /// By the relocations' locals.
    pub targets: Vec<Target>,
}

pub(crate) struct ArchiveApp {
    file: Arc<ReleaseArchive>,
    /// Where cursors share decoded blocks: this launch's table, later the archive's recent ones.
    blocks: RwLock<Arc<dyn Blocks>>,
    /// The first startup slots' rows, read beside the boot plan for the first link.
    ready: Mutex<Vec<FnRow>>,
    app: v3::App,
    inputs: Id,
    /// The archive row of each slot.
    rows: Box<[u32]>,
    /// One more than the slot of each archive row, 0 where the app has none.
    slots: Box<[u32]>,
    syms: Box<[OnceLock<Box<[OnceLock<(Id, bool)>]>>]>,
    /// By startup slot, which name `launch_sym` gave it: none yet, its handle or its symbol.
    named: Box<[AtomicU8]>,
    /// The part all handles share, behind the key.
    handles: Id,
    recent_rows: RowCache,
    /// Descriptor ordinals to their place in the boot plan's lists.
    imports: HashMap<u32, u32>,
    declared: HashMap<u32, u32>,
    /// A source file's identity node to its number.
    files: HashMap<u32, u32>,
    /// The app's objects, ascending: an object's place here is its data row.
    data: Box<[u32]>,
    /// One more than the data row of each archive object, 0 where the app has none.
    data_slots: Box<[u32]>,
    slabs: Slabs,
}

/// The digests of `row` in the archive `root`: distinct per row and use, never compared with
/// anything a page or a pack holds.
fn row_id(root: &Id, row: u32, part: u8) -> Id {
    let mut id = *root;
    id.0[24..28].copy_from_slice(&row.to_le_bytes());
    id.0[28..32].copy_from_slice(&[part, b'v', b'3', 1]);
    id
}

/// The blocks that hold `len` bytes of a stream at `at`.
fn stream_blocks(at: u64, len: u64) -> std::ops::Range<u64> {
    let size = u64::from(v3::BLOCK);
    at / size..if len == 0 { at / size } else { (at + len - 1) / size + 1 }
}

/// Whether a call of the function of row `f` runs code: its own or that of the one it stands for.
fn runs(f: &FnRow) -> bool { !matches!(f.place, FnPlace::Absent) }

/// The digest a leaf node holds. Any other node is an identity.
fn leaf(node: &v3::Node) -> Option<Id> {
    if !node.children.is_empty() { return None; }
    <[u8; 32]>::try_from(node.bytes.as_slice()).ok().map(Id)
}

/// An object's identity for this receiver. Its key orders it.
fn data_id(key: &Key) -> Id {
    let mut id = Id::ZERO;
    id.0[..16].copy_from_slice(&key.0);
    id
}

fn verdict(v: &v3::Verdict) -> Result<TierVerdict> {
    let rank = match v.tier {
        Tier::Base => TierRank::InternalBase,
        Tier::O1 => TierRank::O1,
        Tier::O2 => TierRank::O2,
        Tier::O3 => TierRank::O3Baseline,
        Tier::O3Full => TierRank::O3Full,
        Tier::O3Pgo => TierRank::O3Pgo,
        // No compiler here ranks it against the others yet.
        Tier::CompactOz => return Err(invalid("function tier")),
    };
    Ok(TierVerdict { rank, mode: v.mode, verified: v.verified, provisional: v.provisional, counting_eligible: v.counting, capped: v.capped,
        profile_present: v.tier == Tier::O3Pgo, profile_gen: v.profile_gen })
}

/// `work` over `items` cut into one run per worker, each with a reader of its own.
fn parallel<T: Sync, R: Send>(blocks: &Arc<dyn Blocks>, items: &[T], workers: usize, work: impl Fn(&T, &mut Reader) -> Result<R> + Sync) -> Result<Vec<R>> {
    parallel_runs(blocks, items, workers, 64, work)
}

/// As [`parallel`], with at least `least` items to a run.
fn parallel_runs<T: Sync, R: Send>(blocks: &Arc<dyn Blocks>, items: &[T], workers: usize, least: usize, work: impl Fn(&T, &mut Reader) -> Result<R> + Sync) -> Result<Vec<R>> {
    let per = items.len().div_ceil(workers.max(1)).max(least);
    let run = |part: &[T]| {
        let _kept = crate::zone_alloc::kept();
        let mut cur = Reader::sharing(blocks);
        part.iter().map(|item| work(item, &mut cur)).collect::<Result<Vec<_>>>()
    };
    if items.len() <= per { return run(items); }
    crate::pool::scope(|scope| {
        let run = &run;
        let jobs: Vec<_> = items[per..].chunks(per).map(|part| scope.spawn(move || run(part))).collect();
        let mut out = run(&items[..per])?;
        for job in jobs { out.extend(job.join().map_err(|_| invalid("archive worker"))??); }
        Ok(out)
    })
}

impl ArchiveApp {
    const GROUP: usize = 1024;
    const KEY: usize = size_of::<Key>();
    const HANDLE: u8 = 1;
    const SYMBOL: u8 = 2;

    /// The app `seal` names, None if the archive has none of that id. An app built from other
    /// inputs than the receiver's is refused.
    pub(super) fn open(file: &Arc<ReleaseArchive>, seal: &AppSeal, inputs: Id, workers: usize) -> std::result::Result<Option<(Self, Plan)>, PoolOpError> {
        // The app record owns its decoded tables. No worker rereads this scan.
        let Some(app) = file.file.find_app(&seal.key.app_id_digest, &mut Cursor::default())? else { return Ok(None) };
        if file.file.header().domain != domain(seal) || app.seal != app_seal(seal)? { return Err(invalid("archive app seal").into()); }
        let count = app.slots.len();
        // The startup bodies are the first slots, then every other function in archive order.
        let mut slots = vec![0u32; file.file.header().count(Section::Fns) as usize];
        let mut rows = Vec::with_capacity(count);
        for &row in &app.startup {
            let slot = slots.get_mut(row as usize).ok_or(invalid("startup function"))?;
            rows.push(row);
            if std::mem::replace(slot, rows.len() as u32) != 0 { return Err(invalid("repeated startup function").into()); }
        }
        for &row in &app.slots {
            let slot = slots.get_mut(row as usize).ok_or(invalid("app function"))?;
            if *slot == 0 {
                rows.push(row);
                *slot = rows.len() as u32;
            }
        }
        // More rows than slots: a startup body the app does not list.
        if rows.len() != count { return Err(invalid("startup function").into()); }
        // The app's list holds no object twice (`v3::App`'s own rules).
        let mut data = app.data.clone();
        data.sort_unstable();
        let mut data_slots = vec![0u32; file.file.header().count(Section::Data) as usize];
        for (i, &n) in data.iter().enumerate() { *data_slots.get_mut(n as usize).ok_or(invalid("app object"))? = i as u32 + 1; }
        let launch = Arc::new(Launch::new(file));
        launch.inherit(&app.startup, &data);
        let blocks: Arc<dyn Blocks> = launch.clone();
        let empty = Slabs { head: DataHead { ro_len: 0, rw_init_len: 0, rw_total_len: 0, align: 16, reloc_count: 0, data_map_count: 0 },
            rows: Box::default(), placed: Vec::new(), relocs: Vec::new() };
        let mut this = Self { file: file.clone(), blocks: blocks.clone().into(), ready: Mutex::default(), inputs, rows: rows.into(), slots: slots.into(), syms: (0..count.div_ceil(Self::GROUP)).map(|_| OnceLock::new()).collect(),
            named: app.startup.iter().map(|_| AtomicU8::new(0)).collect(), handles: pool_cert::key_of(b"relax-archive-handle-v1", &[&file.root().0]),
            recent_rows: RowCache::new(), imports: HashMap::default(), declared: HashMap::default(), files: HashMap::default(), data: data.into(), data_slots: data_slots.into(), slabs: empty, app };
        let rows = this.app.startup.clone();
        let mut cur = Cursor::sharing(blocks.clone());
        // The two run side by side and share the workers. What links after the entry is read then.
        let eager = crate::jit::pool_demand::pre_entry_slots(rows.len() as u32) as usize;
        let beside = if eager < rows.len() { (workers / 2).clamp(1, 2) } else { (workers / 2).max(1) };
        let (plan, ready) = crate::pool::scope(|scope| {
            scope.spawn(|| file.prefault_rows());
            let ready = scope.spawn(|| {
                file.check_names(&rows)?;
                file.read_rows(&blocks, &rows[..eager], beside)
            });
            let plan = this.plan(seal, workers.saturating_sub(beside).max(1), &mut cur);
            (plan, ready.join())
        });
        let (plan, ready) = (plan?, ready.map_err(|_| invalid("archive worker"))??);
        if cfg!(feature = "makepados") { file.keep_launch_identities(&launch)?; }
        this.ready = ready.into();
        this.learn_roots(&plan.aliases, workers)?;
        Ok(Some((this, plan)))
    }

    /// Hashes the symbols the launch states or compares: those of its roots, and those of the
    /// bodies it installs for `aliases` outside the startup set. In the order of their nodes, so
    /// that workers share few blocks.
    fn learn_roots(&self, aliases: &[Alias], workers: usize) -> Result<()> {
        let app = &self.app;
        let mut slots = [app.entry, app.main].iter().chain(&app.lang_item).chain(&app.ctors).chain(&app.callbacks)
            .map(|&row| self.exact(row).ok_or(invalid("launch function"))).collect::<Result<Vec<_>>>()?;
        slots.extend(aliases.iter().map(|a| a.target).filter(|&target| target >= self.startup()));
        slots.sort_unstable();
        slots.dedup();
        let blocks = self.blocks();
        let mut nodes = parallel(&blocks, &slots, workers, |&slot, cur| Ok((self.place_of(slot, &mut cur.meta)?.node, slot)))?;
        nodes.sort_unstable();
        parallel(&blocks, &nodes, workers, |&(_, slot), cur| self.callee(slot, &mut cur.meta, &mut cur.known).map(drop)).map(drop)
    }

    fn item<'a>(boot: &'a [v3::BootItem], tag: u8) -> impl Iterator<Item = &'a v3::BootItem> + 'a { boot.iter().filter(move |b| b.tag == tag) }

    fn plan(&mut self, seal: &AppSeal, workers: usize, cur: &mut Cursor) -> std::result::Result<Plan, PoolOpError> {
        use crate::jit::pool_link::dictionary;
        let items = std::mem::take(&mut self.app.boot);
        let count = self.rows.len();
        // Descriptors first: a pointer in the data names an import by its place.
        let mut names: HashMap<u32, Id> = HashMap::default();
        let mut definitions = Vec::new();
        let mut list = |tag, places: &mut HashMap<u32, u32>, cur: &mut Cursor| -> Result<Vec<(Id, Box<[u8]>)>> {
            let mut out = Vec::new();
            for r in Self::item(&items, tag).flat_map(|b| &b.refs) {
                let Ref::Desc(n) = *r else { return Err(invalid("boot descriptor")) };
                let row = self.file.file.desc(n, cur)?;
                let desc = PoolSymDesc::decode(&row.payload)?;
                let id = super::pool_capture::sym_desc_id(&desc)?;
                if Key::of(&id) != row.key || places.insert(n, out.len() as u32).is_some() { return Err(invalid("boot descriptor")); }
                let def = match (&desc, row.node) {
                    (PoolSymDesc::Foreign(i) | PoolSymDesc::Missing(i), Some(node)) => Some((i.def, node)),
                    (PoolSymDesc::ThreadLocal(t), Some(node)) => {
                        let Some(Ref::Data(init)) = row.target else { return Err(invalid("TLS initializer")) };
                        names.insert(init, t.initializer);
                        Some((t.def, node))
                    }
                    (PoolSymDesc::Rt { .. } | PoolSymDesc::Provided { .. }, None) => None,
                    _ => return Err(invalid("boot descriptor")),
                };
                if let Some((def, node)) = def {
                    let bytes = self.file.file.node(node, cur)?.bytes;
                    if digest(&bytes) != def { return Err(invalid("boot definition")); }
                    definitions.push((dictionary::DEF, def, bytes.into_boxed_slice()));
                }
                out.push((id, row.payload.into()));
            }
            Ok(out)
        };
        let (mut imported, mut declared) = (HashMap::default(), HashMap::default());
        let imports = list(boot::IMPORTS, &mut imported, cur)?;
        let symbols = list(boot::DECLARE, &mut declared, cur)?;
        (self.imports, self.declared) = (imported, declared);
        definitions.sort_unstable_by_key(|d| d.1);
        definitions.dedup();
        let mut declarations: Vec<_> = symbols.into_iter().map(|(id, bytes)| (dictionary::SYMBOL, id, bytes)).collect();

        let mut statics = Vec::new();
        for r in Self::item(&items, boot::STATICS).flat_map(|b| &b.refs) {
            let Ref::Data(n) = *r else { return Err(invalid("boot static").into()) };
            let item = self.file.file.data_item(n, cur)?.data;
            let def = self.file.file.node(item.node.ok_or(invalid("static definition"))?, cur)?.bytes;
            // The storage of a static belongs to one app: its identity commits to the app's inputs.
            let id = pool_cert::key_of(b"relax-target-static-v2", &[&digest(&def).0, &self.inputs.0]);
            if Key::of(&id) != item.key || names.insert(n, id).is_some() { return Err(invalid("static of another app").into()); }
            statics.push(id);
            definitions.push((dictionary::DEF, id, def.into()));
        }
        declarations.extend(definitions);
        let private: HashMap<u32, ()> = Self::item(&items, boot::PRIVATE).flat_map(|b| &b.refs).filter_map(|r| if let Ref::Data(n) = r { Some((*n, ())) } else { None }).collect();
        let (slabs, nodes) = self.place(&names, &private, workers)?;
        self.slabs = slabs;

        let slot = |r: &Ref| if let Ref::Fn(n) = r { self.slot_of(*n)?.ok_or(invalid("boot function")) } else { Err(invalid("boot function")) };
        let mut listed = Self::item(&items, boot::VTABLE).enumerate().map(|(i, b)| {
            let [Ref::Data(n), makers @ ..] = b.refs.as_slice() else { return Err(invalid("boot vtable")) };
            let row = self.data_row(*n)?;
            Ok((*nodes.get(&row).ok_or(invalid("vtable name"))?, i, row, makers))
        }).collect::<Result<Vec<_>>>()?;
        // The names are read in the order of their nodes, then go back to the plan's.
        listed.sort_unstable_by_key(|v| (v.0, v.1));
        let mut named = parallel(&self.blocks(), &listed, workers, |&(node, i, row, makers), cur| {
            let name = String::from_utf8(self.file.file.node(node, &mut cur.meta)?.bytes).map_err(|_| invalid("vtable name"))?;
            Ok((i, (self.slabs.rows[row as usize].data_id, name, makers.iter().map(slot).collect::<Result<_>>()?)))
        })?;
        named.sort_unstable_by_key(|v| v.0);
        let vtables = named.into_iter().map(|v| v.1).collect();

        let mut traits = vec![u8::MAX; count];
        let mut common = None;
        for b in Self::item(&items, boot::TRAITS) {
            let [t] = b.payload[..] else { return Err(invalid("slot traits").into()) };
            if b.refs.is_empty() && common.replace(t).is_some() { return Err(invalid("slot traits").into()); }
            for r in &b.refs {
                if std::mem::replace(&mut traits[slot(r)? as usize], t) != u8::MAX { return Err(invalid("slot traits").into()); }
            }
        }
        for t in &mut traits {
            if *t == u8::MAX { *t = common.ok_or(invalid("slot without traits"))?; }
        }
        let tier = |t: u8| t & (boot::PLACED | boot::MEASURED | relax_pool_wire::image::FastBootPlan::O3);
        const O3: u8 = relax_pool_wire::image::FastBootPlan::O3;
        let mapped = [boot::PLACED, boot::PLACED | O3, boot::PLACED | O3 | boot::MEASURED].map(|want| traits.iter().filter(|&&t| tier(t) == want).count() as u32);
        for t in &mut traits { *t &= !(boot::PLACED | boot::MEASURED); }

        let mut aliases = Vec::new();
        for r in Self::item(&items, boot::ALIASES).flat_map(|b| &b.refs) {
            let slot_id = slot(r)?;
            let FnPlace::Alias(target) = self.place_of(slot_id, cur)?.place else { return Err(invalid("alias row").into()) };
            aliases.push(Alias { slot_id, target: self.slot_of(target)?.ok_or(invalid("alias target"))? });
        }
        aliases.sort_unstable_by_key(|a| a.slot_id);
        let complete_o3 = Self::item(&items, boot::COMPLETE).next().is_some();
        let startup = self.app.startup.len() as u32;
        // A launch with a startup set links that and what calls ask for: only one without reads the order.
        let order = if startup != 0 { Vec::new() } else { Self::item(&items, boot::ORDER).flat_map(|b| &b.refs).map(slot).collect::<Result<_>>()? };

        let mut files = Vec::new();
        for r in Self::item(&items, boot::FILES).flat_map(|b| &b.refs) {
            let Ref::Desc(n) = *r else { return Err(invalid("source file site").into()) };
            let node = self.file.file.desc(n, cur)?.node.ok_or(invalid("source file site"))?;
            let bytes = self.file.file.node(node, cur)?.bytes;
            let (id, path) = bytes.split_first_chunk::<32>().ok_or(invalid("source file"))?;
            files.push((Id(*id), path.to_vec(), node));
        }
        files.sort_unstable();
        if files.windows(2).any(|f| f[0].0 == f[1].0) { return Err(invalid("repeated source file").into()); }
        self.files = files.iter().enumerate().map(|(i, f)| (f.2, i as u32)).collect();

        let row = |n: u32| self.exact(n).ok_or(invalid("launch function"));
        let roots = [self.app.entry, self.app.main].into_iter().chain(self.app.lang_item).map(row).collect::<Result<Vec<_>>>()?;
        let ctors = self.app.ctors.iter().map(|&n| row(n)).collect::<Result<Vec<_>>>()?;
        let callbacks = self.app.callbacks.iter().map(|&n| row(n)).collect::<Result<Vec<_>>>()?;
        let mut stamps = Vec::new();
        for stamp in self.stamps()? {
            if !stamps.contains(&stamp) { stamps.push(stamp); }
        }
        let main = self.file.file.node(self.place_of(roots[1], cur)?.node, cur)?;
        let head = LaunchHead { seal: *seal, sealed_inputs: self.inputs, root_crate: super::pool_symbols::archive_crate(&main.bytes, main.children.len()).map_err(|_| invalid("root identity"))?,
            ro_len: self.slabs.head.ro_len, rw_len: self.slabs.head.rw_total_len, exec_len: 0, mapped_o1: mapped[0], mapped_o3_baseline: mapped[1], mapped_o3_pgo: mapped[2],
            startup_slot_count: startup };
        let mut launch = Vec::new();
        ImageLaunch::encode(&head, &LaunchTables { roots: &roots, ctors: &ctors, callbacks: &callbacks, feature_stamps: &stamps, ..Default::default() }, &mut launch)?;
        Ok(Plan { launch: launch.into(), aliases, symbol_count: self.file.file.header().count(Section::Descs), traits, order, statics, declarations, imports, vtables,
            files: files.into_iter().map(|f| (f.0, f.1)).collect(), complete_o3 })
    }

    /// Lays the objects out in the app's order: constants, then writable ones, those that start as
    /// zeros last. A spare byte keeps a pointer to an object's end out of the next one. Beside the
    /// slabs, the identity nodes that name objects, by data row.
    fn place(&self, names: &HashMap<u32, Id>, private: &HashMap<u32, ()>, workers: usize) -> Result<(Slabs, HashMap<u32, u32>)> {
        /// Neighbouring objects, whose relocations share one list.
        struct Part { items: Vec<(v3::DataItem, std::ops::Range<usize>)>, relocs: Vec<v3::Reloc> }
        const PART: usize = v3::GROUP as usize;
        let lists: Vec<&[u32]> = self.data.chunks(PART).collect();
        let parts = parallel_runs(&self.blocks(), &lists, workers, 1, |list, cur| {
            let mut part = Part { items: Vec::with_capacity(list.len()), relocs: Vec::new() };
            for &n in *list {
                let first = part.relocs.len();
                let item = self.file.file.data_item_into(n, &mut cur.meta, &mut part.relocs)?;
                part.items.push((item, first..part.relocs.len()));
            }
            Ok(part)
        })?;
        let item = |row: u32| {
            let part = &parts[row as usize / PART];
            let (item, relocs) = &part.items[row as usize % PART];
            (item, &part.relocs[relocs.clone()])
        };
        let mut groups = [const { Vec::new() }; 3];
        for &n in &self.app.data {
            let row = self.data_row(n)?;
            let kind = item(row).0.data.kind;
            let group = if matches!(kind, DataKind::Rodata | DataKind::Vtable) && !private.contains_key(&n) { 0 } else { 1 + usize::from(kind.zero_filled()) };
            groups[group].push(row);
        }
        let mut nodes = HashMap::default();
        let mut rows = Vec::with_capacity(self.data.len());
        for (row, (item, n)) in parts.iter().flat_map(|p| &p.items).map(|(item, _)| &item.data).zip(&*self.data).enumerate() {
            if let Some(node) = item.node { nodes.insert(row as u32, node); }
            let id = names.get(n).copied().unwrap_or_else(|| data_id(&item.key));
            rows.push(FastDataMap { data_id: id, init_digest: id, slab: FastDataReloc::RO, offset: 0, size: item.size, align: item.align, provenance: 1 });
        }
        let (mut ends, mut init, mut align) = ([0u64; 2], 0, 16);
        for (group, row) in groups.iter().enumerate().flat_map(|(group, rows)| rows.iter().map(move |&row| (group, row))) {
            let r = &mut rows[row as usize];
            r.slab = if group == 0 { FastDataReloc::RO } else { FastDataReloc::RW };
            let end = &mut ends[r.slab as usize];
            let at = end.checked_next_multiple_of(r.align.into()).ok_or(invalid("data slab"))?;
            r.offset = u32::try_from(at).map_err(|_| WireError::Overflow { field: "data slab" })?;
            *end = at.checked_add(r.size).and_then(|v| v.checked_add(1)).ok_or(invalid("data slab"))?;
            if group == 1 { init = *end; }
            align = align.max(r.align);
        }
        let mut relocs = Vec::with_capacity(parts.iter().map(|p| p.relocs.len()).sum());
        let mut placed = Vec::with_capacity(rows.len());
        for &row in groups.iter().flatten() {
            let (at, (item, pointers)) = (rows[row as usize], item(row));
            let first = relocs.len() as u32;
            for p in pointers {
                let to = |row: u32| {
                    let to = &rows[row as usize];
                    let off = i64::from(to.offset).checked_add(p.addend).and_then(|v| u32::try_from(v).ok()).ok_or(invalid("data pointer"))?;
                    if off < to.offset || u64::from(off - to.offset) > to.size { return Err(invalid("data pointer")); }
                    Ok((to.slab, off))
                };
                let (target_kind, target_idx) = match p.target {
                    Some(Ref::Data(n)) => to(self.data_row(n)?)?,
                    Some(Ref::Own) => to(row)?,
                    Some(Ref::Fn(n)) if p.addend == 0 => (FastDataReloc::SLOT, self.slot_of(n)?.ok_or(invalid("data function"))?),
                    Some(Ref::Desc(n)) if p.addend == 0 => (FastDataReloc::IMPORT, *self.imports.get(&n).ok_or(invalid("data import"))?),
                    _ => return Err(invalid("data pointer")),
                };
                if p.field != RelocField::Pool64 { return Err(invalid("data pointer width")); }
                relocs.push(FastDataReloc { dst_slab: at.slab, dst_off: at.offset + p.off, target_kind, target_idx });
            }
            placed.push(Placed { row, image: item.image, relocs: first..relocs.len() as u32 });
        }
        let count = |n: usize| u32::try_from(n).map_err(|_| WireError::Overflow { field: "data count" });
        let head = DataHead { ro_len: ends[0], rw_init_len: init, rw_total_len: ends[1], align, reloc_count: count(relocs.len())?, data_map_count: count(rows.len())? };
        for r in &rows { r.validate(&head)?; }
        Ok((Slabs { head, rows: rows.into(), placed, relocs }, nodes))
    }

    /// Reads the initial images of the app's objects in one stream, before the workers of `fill`
    /// split them. Only a hint: a bad block fails when it is read.
    pub(super) fn prefault_data(&self) {
        let rows = &self.slabs.rows;
        let mut blocks: Vec<_> = self.slabs.placed.iter().filter_map(|p| Some(stream_blocks(p.image?, rows[p.row as usize].size))).flatten().collect();
        blocks.dedup();
        let _ = self.file.prefault_blocks(Section::DataImage, blocks, &AtomicBool::new(false));
    }

    /// The same for the bodies of the first `limit` startup slots and their edges, before they
    /// link. It ends soon after `stop`: nobody waits for the reads it leaves.
    pub(crate) fn prefault_startup(&self, limit: usize, stop: &AtomicBool) {
        let (mut edges, mut frames) = (Vec::new(), Vec::new());
        for f in self.ready.lock().unwrap_or_else(|e| e.into_inner()).iter().take(limit) {
            let FnPlace::Code { offset, record_len, .. } = f.place else { continue };
            edges.extend(stream_blocks(f.edge_off, f.edge_len.into()));
            frames.extend(stream_blocks(offset, record_len.into()));
        }
        // In the order of the file.
        for (section, blocks) in [(Section::Edges, edges), (Section::Frames, frames)] {
            let _ = self.file.prefault_blocks(section, blocks, stop);
        }
    }

    /// Fills both slabs, whose addresses are `bases`: initial bytes, then the pointers in them.
    /// The slabs hold zeros: the space between objects and the objects that start as zeros are not
    /// written, so their pages stay untouched.
    pub(super) fn fill(&self, ro: &mut [u8], rw: &mut [u8], bases: [u64; 2], callable: impl Fn(u32) -> u64 + Sync, imports: &[u64], workers: usize) -> Result<()> {
        let Slabs { head, rows, placed, relocs } = &self.slabs;
        if (ro.len() as u64, rw.len() as u64) != (head.ro_len, head.rw_total_len) { return Err(invalid("data slab length")); }
        debug_assert!(ro.iter().chain(&*rw).all(|&b| b == 0), "used slab");
        struct Object<'a> { at: &'a Placed, row: &'a FastDataMap, out: &'a mut [u8] }
        let mut objects = Vec::with_capacity(placed.len());
        let (mut rest, mut ends) = ([ro, rw], [0; 2]);
        for at in placed {
            let row = &rows[at.row as usize];
            let slab = row.slab as usize;
            let skip = (row.offset as usize).checked_sub(ends[slab]).ok_or(invalid("data slab order"))?;
            let (_, tail) = std::mem::take(&mut rest[slab]).split_at_mut_checked(skip).ok_or(invalid("data slab order"))?;
            let (out, tail) = tail.split_at_mut_checked(row.size as usize).ok_or(invalid("data slab order"))?;
            (rest[slab], ends[slab]) = (tail, row.offset as usize + row.size as usize);
            if at.image.is_some() || !at.relocs.is_empty() { objects.push(Object { at, row, out }); }
        }
        // The archive stores images in an order of its own. In that order each block is decoded
        // once, and only where two workers meet do both need one.
        objects.sort_unstable_by_key(|o| o.at.image.unwrap_or(u64::MAX));
        let weight = |o: &Object| o.out.len() + 16 * o.at.relocs.len();
        let per = objects.iter().map(weight).sum::<usize>().div_ceil(workers.max(1)).max(v3::BLOCK as usize);
        let (mut cuts, mut seams) = (Vec::new(), HashMap::default());
        let (mut taken, mut read) = (0, 0);
        for (i, o) in objects.iter().enumerate() {
            let blocks = o.at.image.map_or(0..0, |at| stream_blocks(at, o.row.size));
            if taken >= per {
                cuts.push(i);
                taken = 0;
                for block in blocks.start..blocks.end.min(read) { seams.insert(block, OnceLock::new()); }
            }
            taken += weight(o);
            read = read.max(blocks.end);
        }
        let seams: Arc<dyn Blocks> = Arc::new(Seams { blocks: seams, decoding: Claims::default() });
        let run = |objects: &mut [Object]| -> Result<()> {
            let mut cur = Cursor::sharing(seams.clone());
            for Object { at, row, out } in objects {
                if let Some(image) = at.image { self.file.file.copy_image(image, out, &mut cur)?; }
                for r in &relocs[at.relocs.start as usize..at.relocs.end as usize] {
                    r.validate(head, self.rows.len() as u32, imports.len() as u32)?;
                    let addr = match r.target_kind {
                        FastDataReloc::SLOT => callable(r.target_idx),
                        FastDataReloc::IMPORT => imports[r.target_idx as usize],
                        slab => bases[slab as usize].checked_add(r.target_idx.into()).ok_or(invalid("data address"))?,
                    };
                    let at = (r.dst_off - row.offset) as usize;
                    let word = out.get_mut(at..at + 8).ok_or(invalid("data pointer extent"))?;
                    if addr == 0 || word.iter().any(|&b| b != 0) { return Err(invalid("data pointer placeholder")); }
                    word.copy_from_slice(&addr.to_le_bytes());
                }
            }
            Ok(())
        };
        crate::pool::scope(|scope| {
            let run = &run;
            let (mut jobs, mut rest, mut first) = (Vec::new(), &mut objects[..], 0);
            for cut in cuts {
                let (part, tail) = std::mem::take(&mut rest).split_at_mut(cut - first);
                (rest, first) = (tail, cut);
                jobs.push(scope.spawn(move || run(part)));
            }
            let mut done = run(rest);
            for job in jobs { done = done.and(job.join().map_err(|_| invalid("data worker"))?); }
            done
        })
    }

    fn object(&self, row: u32, cur: &mut Reader) -> Result<Object> {
        let n = *self.data.get(row as usize).ok_or(invalid("object row"))?;
        let mut words = Vec::new();
        let item = self.file.file.data_item_into(n, &mut cur.meta, &mut words)?;
        let mut init = vec![0; if item.data.kind.zero_filled() { 0 } else { to_len(item.data.size)? }];
        if let Some(at) = item.image { self.file.file.copy_image(at, &mut init, &mut cur.frames)?; }
        let (mut relocs, mut targets) = (Vec::with_capacity(words.len()), Vec::with_capacity(words.len()));
        for p in &words {
            if p.field != RelocField::Pool64 { return Err(invalid("data pointer width")); }
            let r = p.target.ok_or(invalid("data pointer"))?;
            let role = if matches!(r, Ref::Fn(_)) { RelocRole::Thunk } else { RelocRole::Sym };
            relocs.push(WireReloc { off: p.off, field: p.field, role, local: targets.len() as u32, addend: p.addend });
            targets.push(match self.target(r, true, &mut cur.meta)? {
                t @ (Target::SelfOff | Target::DataRo(_) | Target::DataRw(_)) => t,
                t @ (Target::Callable(_) | Target::Import(_)) if p.addend == 0 => t,
                _ => return Err(invalid("data pointer")),
            });
        }
        Ok(Object { kind: item.data.kind, init, relocs, targets })
    }

    /// Every object of the app, by data row.
    pub(super) fn objects(&self, workers: usize) -> Result<Vec<Object>> {
        let rows: Vec<u32> = (0..self.data.len() as u32).collect();
        parallel(&self.blocks(), &rows, workers, |&row, cur| self.object(row, cur))
    }

    /// Hands `put` the final bytes of the objects `rows`, for a launch whose slabs hold the others.
    /// `at` is where that launch has an object.
    pub(crate) fn fill_rows(&self, rows: &[u32], at: impl Fn(u32) -> Option<u64>, callable: impl Fn(u32) -> u64, imports: &[u64],
        mut put: impl FnMut(u32, &[u8])) -> Result<()> {
        let mut cur = self.reader();
        for &row in rows {
            let mut o = self.object(row, &mut cur)?;
            for (r, t) in o.relocs.iter().zip(&o.targets) {
                let base = match *t {
                    Target::SelfOff => at(row),
                    Target::DataRo(to) | Target::DataRw(to) => at(to),
                    Target::Callable(slot) => Some(callable(slot)),
                    Target::Import(i) => imports.get(i as usize).copied(),
                    _ => None,
                };
                let to = base.filter(|&v| v != 0).and_then(|v| v.checked_add_signed(r.addend)).ok_or(invalid("data address"))?;
                o.init.get_mut(r.off as usize..r.off as usize + 8).ok_or(invalid("data pointer extent"))?.copy_from_slice(&to.to_le_bytes());
            }
            if !o.init.is_empty() { put(row, &o.init); }
        }
        Ok(())
    }

    /// What a slab's key has of an object: an archive is one build, and its root covers the bytes.
    pub(super) fn object_digest(&self, row: u32) -> Result<Id> {
        let n = *self.data.get(row as usize).ok_or(invalid("object row"))?;
        Ok(row_id(&self.root(), n, 6))
    }

    pub(crate) fn data_head(&self) -> DataHead { self.slabs.head }
    pub(crate) fn data_rows(&self) -> &[FastDataMap] { &self.slabs.rows }
    pub(crate) fn data_relocs(&self) -> &[FastDataReloc] { &self.slabs.relocs }
    pub(super) fn count(&self) -> u32 { self.rows.len() as u32 }
    pub(crate) fn startup(&self) -> u32 { self.app.startup.len() as u32 }
    pub(crate) fn root(&self) -> Id { self.file.root() }
    pub(super) fn arch(&self) -> TargetArch { self.file.file.header().arch }

    /// For a pass over all functions: what it decodes stays until `release`.
    pub(super) fn retain(&self) {
        *self.blocks.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(Launch::new(&self.file));
    }

    /// The launch is over: its decoded blocks go, and demands keep the recent ones.
    pub(super) fn release(&self) {
        let old = std::mem::replace(&mut *self.blocks.write().unwrap_or_else(|e| e.into_inner()), self.file.recent.clone());
        let unused = std::mem::take(&mut *self.ready.lock().unwrap_or_else(|e| e.into_inner()));
        drop((old, unused));
    }

    /// Before a pass over all functions: learn the symbol of each, then `release`. The pass
    /// reads no identity node after it, which are most of what the archive decodes to.
    /// False: `cancel` came first.
    pub(super) fn settle(&self, cancel: &dyn Cancel) -> Result<bool> {
        let done = self.learn_all(Arc::new(Peek(self.blocks())), cancel)?;
        if done { self.release(); }
        Ok(done)
    }

    /// Learns every symbol not known yet, reading through `blocks`. A node's children precede it
    /// and lie anywhere below it, so following them from each function decodes the same blocks
    /// over and over. Two passes over the nodes decode a block at most once each: downward to
    /// find the nodes the functions need, then upward to hash each with its children at hand.
    fn learn_all(&self, blocks: Arc<dyn Blocks>, cancel: &dyn Cancel) -> Result<bool> {
        let _kept = crate::zone_alloc::kept();
        const CHECK: usize = 256;
        let mut cur = Cursor::sharing(blocks);
        let mut order = Vec::new();
        for slot in 0..self.count() {
            if slot as usize % CHECK == 0 && cancel.cancelled() { return Ok(false); }
            if self.sym_cell(slot)?.get().is_some() { continue; }
            let f = self.file.file.row(self.rows[slot as usize], &mut cur)?;
            order.push((f.node, slot, runs(&f)));
        }
        order.sort_unstable();
        let Some(&(last, ..)) = order.last() else { return Ok(true) };
        // Per node: a function's own, and a child of a needed one.
        const OWN: u8 = 1;
        const CHILD: u8 = 2;
        let mut need = vec![0u8; last as usize + 1];
        for &(node, ..) in &order { need[node as usize] = OWN; }
        let mut steps = 0;
        let mut stopped = || { steps += 1; steps % CHECK == 0 && cancel.cancelled() };
        for n in (0..=last).rev() {
            if need[n as usize] == 0 { continue; }
            if stopped() { return Ok(false); }
            for c in self.file.file.node(n, &mut cur)?.children { need[c as usize] |= CHILD; }
        }
        // Only what a later node names stays: most nodes belong to one function.
        let mut known = HashMap::default();
        let mut functions = &order[..];
        for n in 0..=last {
            let kind = need[n as usize];
            if kind == 0 { continue; }
            if stopped() { return Ok(false); }
            let sym = self.file.node_sym(n, &mut cur, &mut known, 0)?;
            if kind & CHILD == 0 { known.remove(&n); }
            while let Some((&(_, slot, runs), rest)) = functions.split_first().filter(|(f, _)| f.0 == n) {
                functions = rest;
                #[cfg(test)]
                self.file.derived.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.file.check_key(self.rows[slot as usize], &sym)?;
                let _ = self.sym_cell(slot)?.set((sym, runs));
            }
        }
        Ok(true)
    }

    /// Bytes of decoded blocks this app's readers keep.
    #[cfg(test)]
    pub(crate) fn decoded_bytes(&self) -> usize {
        let blocks = self.blocks();
        let header = self.file.file.header();
        Section::ALL.iter().flat_map(|&s| (0..s.blocks(header.row(s).count)).map(move |i| (s, i)))
            .filter_map(|(s, i)| blocks.get(s, i)).map(|b| b.decoded_len()).sum()
    }

    /// Settling gives the launch's blocks back, and every symbol then answers without decoding.
    #[cfg(test)]
    pub(crate) fn check_settled(&self) {
        struct Stopped;
        impl Cancel for Stopped { fn cancelled(&self) -> bool { true } }
        let held = self.blocks();
        assert!(self.decoded_bytes() > 0, "the launch keeps what it decoded");
        for s in [Section::Apps, Section::DataImage] {
            let count = s.blocks(self.file.file.header().row(s).count);
            assert!((0..count).all(|i| held.get(s, i).is_none()), "scan and fill buffers outlived their workers");
        }
        assert!(!self.settle(&Stopped).unwrap());
        assert!(Arc::ptr_eq(&held, &self.blocks()), "a stopped pass leaves the launch's blocks");
        // With nothing decoded before, a block of identities decodes once downward and once upward.
        let fresh = Arc::new(Decodes::default());
        let derived = || self.file.derived.load(std::sync::atomic::Ordering::Relaxed);
        let (before, unknown) = (derived(), (0..self.count()).filter(|&s| self.sym_cell(s).unwrap().get().is_none()).count());
        assert!(self.learn_all(fresh.clone(), &relax_pool_wire::NeverCancel).unwrap());
        assert_eq!((derived() - before) as usize, unknown, "each unknown symbol derives once");
        let decodes = std::mem::take(&mut *fresh.0.lock().unwrap());
        assert!(unknown == 0 || !decodes.is_empty());
        assert!(decodes.values().all(|&n| n <= 2), "blocks decoded again: {decodes:?}");
        assert!(self.learn_all(fresh.clone(), &relax_pool_wire::NeverCancel).unwrap());
        assert!(fresh.0.lock().unwrap().is_empty(), "known symbols read no identity");
        assert!(self.settle(&relax_pool_wire::NeverCancel).unwrap());
        assert!(!Arc::ptr_eq(&held, &self.blocks()));
        self.retain();
        let frames = self.decoded_bytes();
        for slot in 0..self.count() { assert_ne!(self.sym(slot).unwrap(), Id::ZERO); }
        assert_eq!(self.decoded_bytes(), frames, "a symbol was decoded again");
        self.release();
    }

    fn blocks(&self) -> Arc<dyn Blocks> { self.blocks.read().unwrap_or_else(|e| e.into_inner()).clone() }

    fn cursor(&self) -> Cursor { Cursor::sharing(self.blocks()) }

    /// The feature stamp of each of the archive's stamps, so a body's index is good here.
    pub(crate) fn stamps(&self) -> Result<Vec<(TargetArch, relax_pool_wire::record::BodyFeatureStamp)>> {
        let header = self.file.file.header();
        (0..header.count(Section::Stamps)).map(|i| Ok((header.arch, self.file.file.stamp(i)?.features))).collect()
    }

    /// The slot this app runs for the symbol whose first row is `first`.
    fn slot_of(&self, first: u32) -> Result<Option<u32>> {
        if let Some(slot) = self.exact(first) { return Ok(Some(slot)); }
        // Another variant of the symbol, if the app has one (`Archive::pick`): they follow the first.
        let key = self.file.file.fn_key(first)?;
        for row in first + 1..self.slots.len() as u32 {
            if self.file.file.fn_key(row)? != key { break; }
            if let Some(slot) = self.exact(row) { return Ok(Some(slot)); }
        }
        Ok(None)
    }

    /// The slot of archive row `row` itself.
    fn exact(&self, row: u32) -> Option<u32> { self.slots.get(row as usize)?.checked_sub(1) }

    fn data_row(&self, n: u32) -> Result<u32> {
        self.data_slots.get(n as usize).and_then(|slot| slot.checked_sub(1)).ok_or(invalid("object of another app"))
    }

    fn place_of(&self, slot: u32, cur: &mut Cursor) -> Result<FnRow> {
        let row = *self.rows.get(slot as usize).ok_or(invalid("image slot"))?;
        if let Some(f) = self.recent_rows.get(slot) { return Ok(f); }
        let f = self.file.file.row(row, cur)?;
        self.recent_rows.put(slot, f);
        Ok(f)
    }

    /// The name the launch links `slot` under. A startup function has its handle, its
    /// authenticated key with a fixed rest, unless its symbol was known when it was first asked
    /// for: no identity is hashed for it, and the name stays for the life of this app. Any other
    /// function has its symbol. `slot` finds either, and `is_sym` tells whether a name is a slot's.
    pub(crate) fn launch_sym(&self, slot: u32) -> Result<Id> {
        match self.startup_name(slot)? { Some(name) => Ok(name), None => self.sym(slot) }
    }

    fn startup_name(&self, slot: u32) -> Result<Option<Id>> {
        let Some(named) = self.named.get(slot as usize) else { return Ok(None) };
        let as_ = if self.sym_cell(slot)?.get().is_some() { Self::SYMBOL } else { Self::HANDLE };
        let as_ = named.compare_exchange(0, as_, Ordering::AcqRel, Ordering::Acquire).map_or_else(|first| first, |_| as_);
        if as_ == Self::SYMBOL { self.sym(slot) } else { self.handle(slot) }.map(Some)
    }

    fn handle(&self, slot: u32) -> Result<Id> {
        let row = *self.rows.get(slot as usize).ok_or(invalid("image slot"))?;
        let mut id = self.handles;
        id.0[..Self::KEY].copy_from_slice(&self.file.file.fn_key(row)?.0);
        Ok(id)
    }

    fn is_handle(&self, sym: &Id) -> bool { sym.0[Self::KEY..] == self.handles.0[Self::KEY..] }

    /// Whether `sym` is the handle or the symbol of `slot`.
    pub(crate) fn is_sym(&self, slot: u32, sym: &Id) -> Result<bool> {
        Ok(*sym == self.handle(slot)? || !self.is_handle(sym) && self.has_key(slot, sym)? && self.sym(slot)? == *sym)
    }

    fn has_key(&self, slot: u32, sym: &Id) -> Result<bool> {
        let row = *self.rows.get(slot as usize).ok_or(invalid("image slot"))?;
        Ok(Key::of(sym) == self.file.file.fn_key(row)?)
    }

    /// Whether `slot` is an alias of `target`, which has code, and the app runs each of the two
    /// for its symbol. Rows alone tell.
    pub(super) fn stands_for(&self, slot: u32, target: u32) -> Result<bool> {
        let mut cur = self.cursor();
        let FnPlace::Alias(to) = self.place_of(slot, &mut cur)?.place else { return Ok(false) };
        if self.slot_of(to)? != Some(target) || !matches!(self.place_of(target, &mut cur)?.place, FnPlace::Code { .. }) { return Ok(false); }
        for slot in [slot, target] {
            let found = self.file.file.find_fn(&self.file.file.fn_key(self.rows[slot as usize])?)?;
            if self.slot_of(found.start)? != Some(slot) { return Ok(false); }
        }
        Ok(true)
    }

    /// The symbol of `slot`: one read once it is known, without the rest of its row.
    pub(crate) fn sym(&self, slot: u32) -> Result<Id> {
        if let Some(&(sym, _)) = self.sym_cell(slot)?.get() { return Ok(sym); }
        self.sym_with(slot, &mut self.cursor(), &mut HashMap::default())
    }

    /// The family `row` states for physical `slot`.
    pub(super) fn family(&self, slot: u32) -> Result<Id> {
        let row = *self.rows.get(slot as usize).ok_or(invalid("image slot"))?;
        Ok(row_id(&self.root(), row, 1))
    }

    /// `known`: the identities of nodes hashed before.
    fn sym_with(&self, slot: u32, cur: &mut Cursor, known: &mut HashMap<u32, Id>) -> Result<Id> { Ok(self.callee(slot, cur, known)?.0) }

    /// The symbol of `slot`, and whether a call of it runs code. Its row is read once.
    fn callee(&self, slot: u32, cur: &mut Cursor, known: &mut HashMap<u32, Id>) -> Result<(Id, bool)> {
        if let Some(&callee) = self.sym_cell(slot)?.get() { return Ok(callee); }
        let f = self.place_of(slot, cur)?;
        Ok((self.sym_at(slot, &f, cur, known)?, runs(&f)))
    }

    fn sym_cell(&self, slot: u32) -> Result<&OnceLock<(Id, bool)>> {
        let n = self.rows.len();
        if slot as usize >= n { return Err(invalid("image slot")); }
        let _kept = crate::zone_alloc::kept();
        let first = slot as usize / Self::GROUP * Self::GROUP;
        let group = self.syms[slot as usize / Self::GROUP].get_or_init(|| (first..n.min(first + Self::GROUP)).map(|_| OnceLock::new()).collect());
        Ok(&group[slot as usize - first])
    }

    /// The symbol of `slot`, whose row is `f`.
    fn sym_at(&self, slot: u32, f: &FnRow, cur: &mut Cursor, known: &mut HashMap<u32, Id>) -> Result<Id> {
        let cell = self.sym_cell(slot)?;
        if let Some(&(sym, _)) = cell.get() { return Ok(sym); }
        let sym = self.file.row_sym(self.rows[slot as usize], f.node, cur, known)?;
        Ok(cell.get_or_init(|| (sym, runs(f))).0)
    }

    /// The slot `sym` names, as its symbol or its handle.
    pub(super) fn slot(&self, sym: &Id) -> Result<Option<u32>> {
        let found = self.file.file.find_fn(&Key::of(sym))?;
        if found.is_empty() { return Ok(None); }
        let Some(slot) = self.slot_of(found.start)? else { return Ok(None) };
        Ok(self.is_sym(slot, sym)?.then_some(slot))
    }

    /// Takes `sym` as the symbol of `slot` without reading its identity, whose nodes lie all over
    /// the archive. The row's authenticated key must be `sym`'s. False: it is another function's,
    /// or a handle, which is no symbol.
    pub(super) fn learn(&self, slot: u32, sym: &Id) -> Result<bool> {
        if self.is_handle(sym) || !self.has_key(slot, sym)? { return Ok(false); }
        let f = self.place_of(slot, &mut self.cursor())?;
        Ok(self.sym_cell(slot)?.get_or_init(|| (*sym, runs(&f))).0 == *sym)
    }

    /// `slot`, for a symbol a launch of this app or an earlier build of it stated: `learn`s it.
    pub(super) fn slot_learned(&self, sym: &Id) -> Result<Option<u32>> {
        let found = self.file.file.find_fn(&Key::of(sym))?;
        if found.is_empty() { return Ok(None); }
        let Some(slot) = self.slot_of(found.start)? else { return Ok(None) };
        Ok(self.learn(slot, sym)?.then_some(slot))
    }

    pub(super) fn digest(&self, slot: u32) -> Result<ColdDigest> {
        let mut cur = self.cursor();
        let f = self.place_of(slot, &mut cur)?;
        self.digest_as(self.sym_at(slot, &f, &mut cur, &mut HashMap::default())?, slot, &f)
    }

    fn digest_as(&self, sym: Id, slot: u32, f: &FnRow) -> Result<ColdDigest> {
        let row = self.rows[slot as usize];
        let [mut family, mut object_id, mut cert_digest] = [1, 2, 3].map(|part| row_id(&self.root(), row, part));
        match f.place {
            FnPlace::Code { .. } => {}
            // An alias is prepared as its target.
            FnPlace::Alias(to) => {
                let to = self.slot_of(to)?.ok_or(invalid("alias target"))?;
                (family, object_id, cert_digest) = (row_id(&self.root(), self.rows[to as usize], 1), Id::ZERO, Id::ZERO);
            }
            FnPlace::Absent => (object_id, cert_digest) = (Id::ZERO, Id::ZERO),
        }
        Ok(ColdDigest { sym, family, object_id, cert_digest })
    }

    /// The slot's row as a page would state it. Its position is the archive row, so that equal
    /// bodies of two functions stay two objects. It names the function as the launch does.
    pub(super) fn row(&self, slot: u32) -> Result<FastColdRow> {
        let mut cur = self.cursor();
        self.row_with(slot, &self.place_of(slot, &mut cur)?, &mut cur, &mut HashMap::default())
    }

    fn row_with(&self, slot: u32, f: &FnRow, cur: &mut Cursor, known: &mut HashMap<u32, Id>) -> Result<FastColdRow> {
        let sym = match self.startup_name(slot)? { Some(name) => name, None => self.sym_at(slot, f, cur, known)? };
        let d = self.digest_as(sym, slot, f)?;
        let mut row = FastColdRow { sym: d.sym, family: d.family, object_id: d.object_id, cert_digest: d.cert_digest, flags: 1, alias_target: u32::MAX,
            name_off: f.name.into(), ..Default::default() };
        match f.place {
            FnPlace::Absent => {}
            FnPlace::Alias(to) => row.alias_target = self.slot_of(to)?.ok_or(invalid("alias target"))?,
            FnPlace::Code { verdict: v, align, offset, record_len, code_len, unwind_len, .. } => {
                row.set_verdict(verdict(&v)?)?;
                (row.frame_id, row.raw_off, row.raw_len) = ((offset / u64::from(v3::BLOCK)) as u32, (offset % u64::from(v3::BLOCK)) as u32, record_len.into());
                (row.code_len, row.unwind_len, row.code_align) = (code_len, unwind_len, align);
                // What a window needs at most. The body holds the count, and a site takes four bytes.
                row.reloc_count = record_len.saturating_sub(12 + code_len + unwind_len) / 4;
                row.dep_summary_digest = row_id(&self.root(), self.rows[slot as usize], 4);
            }
        }
        Ok(row)
    }

    pub(crate) fn name(&self, row: &FastColdRow, cur: &mut Reader) -> Result<String> {
        self.file.file.string(u32::try_from(row.name_off).map_err(|_| invalid("function name"))?, &mut cur.meta).map(String::from)
    }

    fn target(&self, r: Ref, pointer: bool, cur: &mut Cursor) -> Result<Target> {
        let slot = |n| self.slot_of(n)?.ok_or(invalid("body function"));
        let object = |r| if let Some(Ref::Data(n)) = r { self.data_row(n) } else { Err(invalid("descriptor object")) };
        Ok(match r {
            Ref::Own => Target::SelfOff,
            Ref::Fn(n) if pointer => Target::Callable(slot(n)?),
            Ref::Fn(n) => Target::Slot(slot(n)?),
            Ref::Data(n) => {
                let i = self.data_row(n)?;
                if self.slabs.rows[i as usize].slab == FastDataReloc::RO { Target::DataRo(i) } else { Target::DataRw(i) }
            }
            Ref::Desc(n) => {
                if let Some(&i) = self.imports.get(&n) { return Ok(Target::Import(i)); }
                let d = self.file.file.desc(n, cur)?;
                if d.tag == FastTag::TierRec as u8 {
                    let Some(Ref::Fn(f)) = d.target else { return Err(invalid("tier record")) };
                    return Ok(Target::TierRec(slot(f)?, u8::try_from(d.aux).map_err(|_| invalid("tier field"))?));
                }
                if let Some(&i) = self.declared.get(&n) {
                    return Ok(if matches!(d.target, Some(Ref::Data(_))) { Target::Tls(i) } else { Target::Runtime(u16::try_from(i).map_err(|_| invalid("runtime index"))?) });
                }
                match d.tag {
                    t if t == FastTag::StaticAddr as u8 => Target::StaticAddr(object(d.target)?),
                    t if t == FastTag::Made as u8 => Target::Made(object(d.target)?),
                    t if t == FastTag::Site as u8 => {
                        let file = *d.node.and_then(|n| self.files.get(&n)).ok_or(invalid("site file"))?;
                        let (head, msg) = d.payload.split_first_chunk::<12>().ok_or(invalid("site"))?;
                        let word = |i: usize| u32::from_le_bytes(std::array::from_fn(|b| head[i * 4 + b]));
                        let path = self.file.file.node(d.node.ok_or(invalid("site file"))?, cur)?.bytes.split_off(32);
                        Target::Site { file, path: String::from_utf8(path).map_err(|_| invalid("site path"))?, pos: word(0), line: word(1), col: word(2),
                            msg: String::from_utf8(msg.to_vec()).map_err(|_| invalid("site message"))? }
                    }
                    _ => match PoolSymDesc::decode(&d.payload)? {
                        PoolSymDesc::Note(note) => Target::Note(note),
                        _ => return Err(invalid("undeclared descriptor")),
                    },
                }
            }
        })
    }

    /// The functions of `slots`. The first link takes the rows the launch read ahead.
    pub(crate) fn rows_for_slots(&self, slots: &[u32], workers: usize) -> Result<Startup> {
        let _kept = crate::zone_alloc::kept();
        let ready = std::mem::take(&mut *self.ready.lock().unwrap_or_else(|e| e.into_inner()));
        let unread = slots.iter().filter(|&&s| s as usize >= ready.len())
            .map(|&s| self.rows.get(s as usize).copied().ok_or(invalid("image slot"))).collect::<Result<Vec<_>>>()?;
        let mut unread = self.file.read_rows(&self.blocks(), &unread, workers)?.into_iter();
        let rows = slots.iter().map(|&s| ready.get(s as usize).copied().or_else(|| unread.next()).ok_or(invalid("image slot"))).collect::<Result<Vec<_>>>()?;
        let mut order: Vec<u32> = (0..rows.len() as u32).collect();
        order.sort_unstable_by_key(|&i| if let FnPlace::Code { offset, .. } = rows[i as usize].place { offset } else { 0 });
        Ok(Startup { rows, order })
    }

    pub(crate) fn fn_row(&self, slot: u32, cur: &mut Reader) -> Result<FnRow> { self.place_of(slot, &mut cur.meta) }

    pub(crate) fn body(&self, slot: u32, cur: &mut Reader) -> Result<Option<Body>> { self.body_of(slot, &self.fn_row(slot, cur)?, cur) }

    /// The body of `slot`, whose row is `f`, with its operands as slots, data rows and places in
    /// the boot plan. None for a slot without code of its own. The name is left to who needs it.
    pub(crate) fn body_of(&self, slot: u32, f: &FnRow, cur: &mut Reader) -> Result<Option<Body>> {
        let FnPlace::Code { stamp, frame_size, entry, .. } = f.place else { return Ok(None) };
        let mut row = self.row_with(slot, f, &mut cur.meta, &mut cur.known)?;
        if entry != 0 { return Err(invalid("function entry")); }
        let abi = self.file.file.stamp(stamp)?.abi_flags;
        let (b, body_relocs) = self.file.file.body_parts(&f.place, &mut cur.frames)?;
        let mut code = Vec::with_capacity(b.code.len() + b.unwind.len() + b.part.map_or(0, |p| p.1.len() + 8));
        code.extend_from_slice(b.code);
        code.extend_from_slice(b.unwind);
        if let Some((off, unwind)) = b.part {
            if unwind.len() % 4 != 0 || unwind.len() / 4 > 0xff_ffff { return Err(invalid("part unwind")); }
            code.extend_from_slice(unwind);
            for w in rir::part_trailer_words(off, unwind.len() / 4) { code.extend_from_slice(&w.to_le_bytes()); }
        }
        row.unwind_len = (code.len() - b.code.len()) as u32;
        let part = b.part.map_or(0, |p| p.0);
        let (mut targets, mut relocs) = (Vec::new(), Vec::with_capacity(body_relocs.size_hint().1.unwrap_or(0)));
        cur.locals.clear();
        for r in body_relocs {
            let r = r?;
            let mut local = WireReloc::NO_LOCAL;
            if let Some(t) = r.target {
                // A function's address and its dispatch are two operands.
                let pointer = r.role == RelocRole::Sym;
                local = match cur.locals.get(&(t, pointer)) {
                    Some(&i) => i,
                    None => {
                        let i = u32::try_from(targets.len()).map_err(|_| invalid("body operands"))?;
                        targets.push(self.target(t, pointer, &mut cur.meta)?);
                        cur.locals.insert((t, pointer), i);
                        i
                    }
                };
                // The writer's mark for an operand no instruction names.
                if (r.field, r.role, r.off, r.addend) == (RelocField::Note, RelocRole::Sym, 0, 0) { continue; }
            }
            relocs.push(WireReloc { off: r.off, field: r.field, role: r.role, local, addend: r.addend });
        }
        row.reloc_count = relocs.len() as u32;
        let mut edges: [Vec<u32>; 5] = Default::default();
        self.file.file.each_edge(f, &mut cur.meta, |e| {
            let v3::Subject::Fn(n) = e.subject else { return Ok(()) };
            let list = match ReadKind::from_u8(e.kind)? {
                ReadKind::InlineCopy => 0,
                ReadKind::KeptCall => 1,
                ReadKind::Nounwind => 2,
                ReadKind::Nocapture => 3,
                ReadKind::AddressTaken if e.fact == EdgeFact::AddressTaken(true) => 4,
                _ => return Ok(()),
            };
            // A copied function needs no slot in this app.
            if let Some(slot) = self.slot_of(n)? { edges[list].push(slot); }
            Ok(())
        })?;
        for list in &mut edges {
            list.sort_unstable();
            list.dedup();
        }
        Ok(Some(Body { row, name: String::new(), stamp, abi, frame: frame_size, text_len: b.text_len, part, code, targets, relocs, edges }))
    }

    /// The identities of the app's functions, of what their bodies read and of everything those
    /// name. Nodes only other apps use are left out.
    pub(crate) fn arena(&self) -> Result<SymArena> {
        // Whoever has the identities asks for the symbols next.
        self.learn_all(Arc::new(Peek(self.blocks())), &relax_pool_wire::NeverCancel)?;
        let mut cur = self.cursor();
        let count = self.file.file.header().count(Section::Dict) as usize;
        let mut used = vec![false; count];
        let mut mark = |n: u32| used.get_mut(n as usize).map(|u| *u = true).ok_or(invalid("identity node"));
        for slot in 0..self.count() {
            let f = self.place_of(slot, &mut cur)?;
            mark(f.node)?;
            if !matches!(f.place, FnPlace::Code { .. }) { continue; }
            for e in self.file.file.edges(&f, &mut cur)? {
                match e.subject {
                    v3::Subject::Node(n) => mark(n)?,
                    v3::Subject::Fn(n) if self.exact(n).is_none() => mark(self.file.file.row(n, &mut cur)?.node)?,
                    _ => {}
                }
            }
        }
        // Children precede their users: backwards, each node is known to be used before it is read.
        let mut nodes = Vec::new();
        for n in (0..count).rev() {
            if !used[n] { continue; }
            let node = self.file.file.node(n as u32, &mut cur)?;
            if leaf(&node).is_some() { continue; }
            for &c in &node.children { used[c as usize] = true; }
            nodes.push((n, node));
        }
        let mut arena = SymArena::new();
        let mut refs = vec![None; count];
        for (n, node) in nodes.into_iter().rev() {
            let children = node.children.iter().map(|&c| refs[c as usize]).collect::<Option<Vec<_>>>().ok_or(invalid("identity node order"))?;
            refs[n] = Some(arena.intern_archived(&node.bytes, &children).map_err(|_| invalid("identity node"))?);
        }
        Ok(arena)
    }

    pub(crate) fn reader(&self) -> Reader { Reader::sharing(&self.blocks()) }

    pub(super) fn stamp_of(&self, slot: u32) -> Result<u32> {
        let FnPlace::Code { stamp, .. } = self.place_of(slot, &mut self.cursor())?.place else { return Err(invalid("function without a body")) };
        Ok(stamp)
    }

    /// What the body of `slot` was built from, for callbacks and reports. Facts stay with the
    /// producer: the archive proves the body, not each answer.
    pub(super) fn reads(&self, slot: u32) -> Result<(Vec<CertRead>, u32)> {
        let mut cur = self.cursor();
        let f = self.place_of(slot, &mut cur)?;
        let FnPlace::Code { stamp, .. } = f.place else { return Err(invalid("function without a body")) };
        let mut known = HashMap::default();
        let mut out = Vec::new();
        for e in self.file.file.edges(&f, &mut cur)? {
            let kind = ReadKind::from_u8(e.kind)?;
            let mut context = match e.context {
                Some(n) => self.key_of_node(n, &mut cur, &mut known)?,
                None => Id::ZERO,
            };
            let mut subject = match e.subject {
                v3::Subject::Own => pool_cert::Subject::SelfRef,
                v3::Subject::Node(n) => {
                    let node = self.file.file.node(n, &mut cur)?;
                    let id = self.key_of_node(n, &mut cur, &mut known)?;
                    if leaf(&node).is_some() { pool_cert::Subject::Key(id) }
                    else if archive_tag(&node.bytes, node.children.len()).map_err(|_| invalid("identity node"))? == SymTag::Symbolic { pool_cert::Subject::Symbolic(id) }
                    // A callee copied in or asked about, which the app has no slot of.
                    else if matches!(kind, ReadKind::InlineCopy | ReadKind::Nounwind | ReadKind::Nocapture | ReadKind::IpSummary | ReadKind::ConstReader) { pool_cert::Subject::InlineOnly(id) }
                    else { pool_cert::Subject::Key(id) }
                }
                // The app's own object, under the identity its image has here.
                v3::Subject::Data(n) => pool_cert::Subject::Key(match self.data_row(n) {
                    Ok(row) => self.slabs.rows.get(row as usize).ok_or(invalid("object row"))?.data_id,
                    Err(_) => data_id(&self.file.file.data_item(n, &mut cur)?.data.key),
                }),
                v3::Subject::Fn(n) => match self.slot_of(n)?.map(|s| self.callee(s, &mut cur, &mut known)).transpose()? {
                    Some((sym, true)) => pool_cert::Subject::Code(sym),
                    _ => {
                        let node = self.file.file.row(n, &mut cur)?.node;
                        pool_cert::Subject::InlineOnly(self.file.node_sym(node, &mut cur, &mut known, 0)?)
                    }
                },
            };
            match kind {
                ReadKind::VtableMaker => if let pool_cert::Subject::Key(id) = subject {
                    (subject, context) = (pool_cert::Subject::Code(self.sym_with(slot, &mut cur, &mut known)?), id);
                },
                ReadKind::InlineCopy => context = pool_cert::retained_context(),
                _ => {}
            }
            let fact = match e.fact {
                // Only a body whose every read is an edge has this one.
                EdgeFact::None if kind == ReadKind::OwnLowering => Fact::Digest(row_id(&self.root(), self.rows[slot as usize], 5)),
                EdgeFact::None => Fact::Absent,
                EdgeFact::AddressTaken(taken) => Fact::Bool(taken),
            };
            out.push(CertRead { kind, subject, context, fact });
        }
        Ok((out, stamp))
    }

    /// A leaf holds a digest; any other node is an identity.
    fn key_of_node(&self, n: u32, cur: &mut Cursor, known: &mut HashMap<u32, Id>) -> Result<Id> {
        match leaf(&self.file.file.node(n, cur)?) {
            Some(id) => Ok(id),
            None => self.file.node_sym(n, cur, known, 0),
        }
    }

    /// The line table of `slot`. Nothing else reads LINES.
    pub(crate) fn lines(&self, slot: u32) -> Result<FunctionLines> {
        #[cfg(test)]
        self.file.line_reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut cur = Cursor::default();
        let f = self.place_of(slot, &mut cur)?;
        let table = self.file.file.lines(&f, &mut cur)?;
        let used = std::cell::RefCell::new((Vec::new(), HashMap::default()));
        let lines = table.canonical(|s| {
            let (order, ids) = &mut *used.borrow_mut();
            *ids.entry(s).or_insert_with(|| { order.push(s); order.len() as u32 - 1 })
        });
        let strings = used.into_inner().0.into_iter().map(|s| self.file.file.string(s, &mut cur).map(String::from)).collect::<Result<_>>()?;
        Ok(FunctionLines { strings, lines })
    }
}

/// One worker's place in the archive while it decodes bodies.
pub(crate) struct Reader {
    meta: Cursor,
    frames: Cursor,
    locals: HashMap<(Ref, bool), u32>,
    known: HashMap<u32, Id>,
}

impl Reader {
    fn sharing(blocks: &Arc<dyn Blocks>) -> Self {
        Self { meta: Cursor::sharing(blocks.clone()), frames: Cursor::sharing(blocks.clone()), locals: HashMap::default(), known: HashMap::default() }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use super::super::{pool_pack::tests::seal, pool_symbols::tests::{crate_a, def}, pool_symbols::Node};
    use relax_pool_wire::record::BodyFeatureStamp;
    use relax_pool_wire::{v3::{App, Body, BootItem, Code, Data, Function, Model, Reloc, Stamp, Verdict}, LoweringMode};

    struct Held(Vec<u8>);
    impl AsRef<[u8]> for Held { fn as_ref(&self) -> &[u8] { &self.0 } }
    impl MappedBytes for Held {}

    /// The functions of [`sample`]: two startup bodies and an alias of the second, then a body, its
    /// alias and a function without code that only calls reach.
    pub(in super::super) const NAMES: [&str; 6] = ["app::main", "app::helper", "app::helper_alias", "app::cold", "app::cold_alias", "app::absent"];

    /// An archive of one app, with the symbols of [`NAMES`] and the app's objects.
    pub(in super::super) fn sample() -> (Arc<ReleaseArchive>, AppSeal, Vec<Id>, Vec<Data>) {
        let seal = seal(1);
        let mut arena = SymArena::new();
        let refs = NAMES.map(|n| arena.intern(crate_a(), Node::Instance { def: def(n), args: vec![] }).unwrap());
        let nodes = refs.iter().map(|&r| {
            let (bytes, children) = arena.archive_node(r);
            assert!(children.is_empty());
            v3::Node { bytes, children: vec![] }
        }).collect();
        let syms = refs.map(|r| arena.sym(r)).to_vec();
        let code = |n: u8| Body::Code(Code {
            verdict: Verdict { tier: Tier::O1, mode: LoweringMode::Normal, verified: true, provisional: false, counting: false, capped: false, profile_gen: 0 },
            stamp: 0, align: 4, frame_size: 0, entry: 0, text_len: 4, code: vec![n; 4], unwind: vec![], part: None, relocs: vec![] });
        let bodies = [code(1), code(2), Body::Alias(1), code(3), Body::Alias(3), Body::Absent];
        let functions = bodies.into_iter().enumerate().map(|(i, body)| Function { key: Key::of(&syms[i]), node: i as u32, name: i as u32, body, edges: vec![],
            lines: Default::default() }).collect();
        const OBJECTS: usize = 300;
        let data: Vec<_> = (0..OBJECTS).map(|i| {
            let kind = [DataKind::Rodata, DataKind::Data, DataKind::Vtable, DataKind::Data, DataKind::Bss][i % 5];
            let align = if i % 7 == 0 { 64 } else { 16 };
            // One object covers whole blocks.
            let size = if i == 11 { 3 * v3::BLOCK as usize + 64 } else { 64 * (1 + i * 37 % 40) };
            let mut init: Vec<u8> = (0..if kind.zero_filled() { 0 } else { size }).map(|at| (at * 31 + i) as u8 | 1).collect();
            let mut relocs = vec![];
            if i % 3 == 0 && !kind.zero_filled() {
                init[8..24].fill(0);
                let word = |off, target, addend| Reloc { off, field: RelocField::Pool64, role: RelocRole::Sym, target: Some(target), addend };
                // A constant points at constants alone.
                let to = i * 13 % OBJECTS;
                let to = if kind == DataKind::Data { to } else { to - to % 5 };
                relocs = vec![word(8, Ref::Fn((i % NAMES.len()) as u32), 0), word(16, Ref::Data(to as u32), 8)];
            }
            Data { key: Key::of(&digest(&i.to_le_bytes())), kind, align, size: size as u64, node: None, init, relocs }
        }).collect();
        let boot = |tag, refs: &[u32], payload: &[u8]| BootItem { tag, refs: refs.iter().map(|&n| Ref::Fn(n)).collect(), payload: payload.into() };
        let app = App { id: seal.key.app_id_digest, seal: app_seal(&seal).unwrap(), label: 0, entry: 0, main: 0, lang_item: None, ctors: vec![], callbacks: vec![],
            startup: vec![0, 1, 2], data: (0..OBJECTS as u32).map(|i| i * 7 % OBJECTS as u32).collect(),
            boot: vec![boot(boot::TRAITS, &[], &[0]), boot(boot::TRAITS, &[0, 1, 3], &[boot::PLACED]), boot(boot::ALIASES, &[2, 4], &[])],
            slots: (0..NAMES.len() as u32).collect() };
        let stamp = Stamp { abi_flags: 0, features: BodyFeatureStamp { ir_feature_mask: BodyFeatureStamp::CORE_ABI, feature_epoch: Id([5; 32]), core_abi: 1 } };
        let model = Model { arch: TargetArch::Aarch64, domain: domain(&seal), strings: NAMES.map(String::from).to_vec(), nodes, stamps: vec![stamp], functions,
            descs: vec![], data: data.clone(), apps: vec![app] };
        let bytes = model.encode(&WireSha, &|src, out| { out.extend_from_slice(src); Ok(()) }).unwrap();
        (ReleaseArchive::open(Arc::new(Held(bytes)), None).unwrap(), seal, syms, data)
    }

    fn launched(file: &Arc<ReleaseArchive>, seal: &AppSeal) -> ArchiveApp { ArchiveApp::open(file, seal, Id([6; 32]), 2).unwrap().unwrap().0 }

    #[test]
    fn a_launch_hashes_only_the_symbols_of_its_roots() {
        let (file, seal, syms, _) = sample();
        let derived = || file.derived.load(Ordering::Relaxed);
        let app = launched(&file, &seal);
        // main, and the body the launch installs for a cold alias
        assert_eq!(derived(), 2);
        let names = [0, 1, 2].map(|slot| app.launch_sym(slot).unwrap());
        assert_eq!(names[0], syms[0], "a root has its symbol");
        for slot in [1, 2] {
            let (name, sym) = (names[slot as usize], syms[slot as usize]);
            assert!(name != sym && name.0[..16] == sym.0[..16]);
            assert_eq!(app.row(slot).unwrap().sym, name);
            assert_eq!(app.slot(&name).unwrap(), Some(slot));
            assert!(!app.learn(slot, &name).unwrap(), "a handle is no symbol");
        }
        assert_eq!(derived(), 2, "naming a startup function reads no identity");
        // Either name finds a slot, and no other one does.
        for slot in [1, 2] {
            let (name, sym) = (names[slot as usize], syms[slot as usize]);
            assert_eq!(app.slot(&sym).unwrap(), Some(slot));
            let mut wrong = sym;
            wrong.0[31] ^= 1;
            assert_eq!(app.slot(&wrong).unwrap(), None);
            wrong = name;
            wrong.0[31] ^= 1;
            assert_eq!(app.slot(&wrong).unwrap(), None);
        }
        assert!(!app.is_sym(1, &names[2]).unwrap());
        // The symbols arrive later. What the launch linked keeps its name.
        assert!(app.settle(&relax_pool_wire::NeverCancel).unwrap());
        assert_eq!([0, 1, 2].map(|slot| app.launch_sym(slot).unwrap()), names);
        assert_eq!([0, 1, 2].map(|slot| app.sym(slot).unwrap()), syms[..3]);
        assert_eq!([0, 1, 2].map(|slot| app.digest(slot).unwrap().sym), syms[..3]);
        for sym in &syms[3..] {
            let slot = app.slot(sym).unwrap().unwrap();
            assert_eq!(app.launch_sym(slot).unwrap(), *sym, "a cold function has its symbol");
        }
        // A symbol known before the first link is the name from the start.
        let app = launched(&file, &seal);
        assert!(app.learn(1, &syms[1]).unwrap());
        assert_eq!(app.launch_sym(1).unwrap(), syms[1]);
    }

    #[test]
    fn rows_alone_tell_what_an_alias_stands_for() {
        let (file, seal, syms, _) = sample();
        let app = launched(&file, &seal);
        let derived = file.derived.load(Ordering::Relaxed);
        let slots: Vec<_> = syms.iter().map(|sym| app.slot_learned(sym).unwrap().unwrap()).collect();
        for (a, &slot) in slots.iter().enumerate() {
            for (b, &target) in slots.iter().enumerate() {
                assert_eq!(app.stands_for(slot, target).unwrap(), matches!((a, b), (2, 1) | (4, 3)), "{} for {}", NAMES[a], NAMES[b]);
            }
        }
        assert!(app.stands_for(NAMES.len() as u32, 0).is_err());
        assert_eq!(file.derived.load(Ordering::Relaxed), derived);
    }

    /// One symbol of several bodies has a row for each, and each app runs one of them or none.
    #[test]
    fn a_reference_finds_the_variant_its_app_runs() {
        let seal = seal(1);
        let mut arena = SymArena::new();
        let refs = NAMES.map(|n| arena.intern(crate_a(), Node::Instance { def: def(n), args: vec![] }).unwrap());
        let nodes = refs.iter().map(|&r| v3::Node { bytes: arena.archive_node(r).0, children: vec![] }).collect();
        let functions: Vec<_> = [1usize, 3, 2, 4, 1, 3].iter().enumerate().flat_map(|(sym, &variants)| (0..variants).map(move |v| (sym, v))).map(|(sym, v)| {
            let code = Code { verdict: Verdict { tier: Tier::O1, mode: LoweringMode::Normal, verified: true, provisional: false, counting: false, capped: false, profile_gen: 0 },
                stamp: 0, align: 4, frame_size: 0, entry: 0, text_len: 4, code: vec![v as u8 + 1; 4], unwind: vec![], part: None, relocs: vec![] };
            Function { key: Key::of(&arena.sym(refs[sym])), node: sym as u32, name: sym as u32, body: Body::Code(code), edges: vec![], lines: Default::default() }
        }).collect();
        let stamp = Stamp { abi_flags: 0, features: BodyFeatureStamp { ir_feature_mask: BodyFeatureStamp::CORE_ABI, feature_epoch: Id([5; 32]), core_abi: 1 } };
        // The functions' places in the model: 0, 1..4, 4..6, 6..10, 10, 11..14.
        for slots in [vec![0, 1, 5, 9, 11], vec![0, 3, 6, 10], vec![0, 2, 4, 8, 13], vec![0]] {
            let app = App { id: seal.key.app_id_digest, seal: app_seal(&seal).unwrap(), label: 0, entry: 0, main: 0, lang_item: None, ctors: vec![], callbacks: vec![],
                startup: vec![0], data: vec![], boot: vec![BootItem { tag: boot::TRAITS, refs: vec![], payload: vec![0] }], slots: slots.clone() };
            let model = Model { arch: TargetArch::Aarch64, domain: domain(&seal), strings: NAMES.map(String::from).to_vec(), nodes: Vec::clone(&nodes), stamps: vec![stamp],
                functions: functions.clone(), descs: vec![], data: vec![], apps: vec![app] };
            let bytes = model.encode(&WireSha, &|src, out| { out.extend_from_slice(src); Ok(()) }).unwrap();
            let app = launched(&ReleaseArchive::open(Arc::new(Held(bytes)), None).unwrap(), &seal);
            let mut found = 0;
            for row in 0..functions.len() as u32 {
                let picked = app.file.file.pick(&app.app, row).unwrap().and_then(|row| app.exact(row));
                assert_eq!(app.slot_of(row).unwrap(), picked, "row {row} for {slots:?}");
                found += usize::from(picked.is_some());
            }
            assert!(found >= slots.len());
        }
    }

    #[test]
    fn a_startup_read_ahead_ends_at_its_stop() {
        let (file, seal, ..) = sample();
        let app = launched(&file, &seal);
        let runs = || file.runs.load(Ordering::Relaxed);
        app.prefault_startup(usize::MAX, &AtomicBool::new(true));
        app.prefault_startup(0, &AtomicBool::new(false));
        assert_eq!(runs(), 0);
        app.prefault_startup(usize::MAX, &AtomicBool::new(false));
        assert!(runs() > 0);
    }

    #[test]
    fn rows_come_by_place_whether_or_not_the_launch_read_them() {
        let (file, seal, ..) = sample();
        let app = launched(&file, &seal);
        assert_eq!(app.ready.lock().unwrap().len(), 3);
        // The first link takes what the launch read, the next one reads.
        for slots in [[3, 0, 5, 1], [1, 4, 0, 2]] {
            let Startup { rows, mut order } = app.rows_for_slots(&slots, 2).unwrap();
            let want = slots.map(|s| file.file.row(app.rows[s as usize], &mut Cursor::default()).unwrap());
            assert_eq!(rows, want);
            let stored: Vec<_> = order.iter().filter_map(|&i| if let FnPlace::Code { offset, .. } = rows[i as usize].place { Some(offset) } else { None }).collect();
            assert!(stored.is_sorted());
            order.sort_unstable();
            assert_eq!(order, [0, 1, 2, 3]);
            assert!(app.ready.lock().unwrap().is_empty());
        }
        assert!(app.rows_for_slots(&[NAMES.len() as u32], 1).is_err());
    }

    #[test]
    fn a_fill_places_every_object_and_leaves_the_rest_zero() {
        let (file, seal, syms, data) = sample();
        let app = launched(&file, &seal);
        app.prefault_startup(usize::MAX, &AtomicBool::new(false));
        app.prefault_data();
        let bases = [0x10_0000, 0x90_0000u64];
        let callable = |slot: u32| 0x5000_0000 + u64::from(slot) * 16;
        let head = app.slabs.head;
        let rows: HashMap<Id, &FastDataMap> = app.data_rows().iter().map(|r| (r.data_id, r)).collect();
        let row = |d: &Data| rows[&data_id(&d.key)];
        let mut want = [vec![0u8; head.ro_len as usize], vec![0u8; head.rw_total_len as usize]];
        for d in &data {
            let at = row(d);
            let out = &mut want[at.slab as usize][at.offset as usize..][..d.size as usize];
            if !d.kind.zero_filled() { out.copy_from_slice(&d.init); }
            for r in &d.relocs {
                let value = match r.target.unwrap() {
                    Ref::Fn(n) => callable(app.slot(&syms[n as usize]).unwrap().unwrap()),
                    Ref::Data(n) => { let to = row(&data[n as usize]); bases[to.slab as usize] + u64::from(to.offset) + r.addend as u64 }
                    _ => unreachable!(),
                };
                out[r.off as usize..][..8].copy_from_slice(&value.to_le_bytes());
            }
        }
        for workers in [1, 2, 5, 64] {
            let mut slabs = [vec![0u8; want[0].len()], vec![0u8; want[1].len()]];
            let [ro, rw] = &mut slabs;
            app.fill(ro, rw, bases, callable, &[], workers).unwrap();
            assert!(slabs == want, "{workers} workers");
        }
        assert!(app.fill(&mut [], &mut [], bases, callable, &[], 1).is_err());
    }

    #[test]
    fn readers_that_meet_at_a_block_decode_it_once() {
        let table = launch(&Arc::default());
        for section in [Section::Data, Section::Frames] {
            let (decodes, gate) = (AtomicU64::new(0), std::sync::Barrier::new(8));
            // A failed decode answers its own reader alone.
            assert!(table.get_or_decode(section, 1, &mut || Err(invalid("block"))).is_err());
            let got: Vec<_> = std::thread::scope(|s| {
                let readers: Vec<_> = (0..8).map(|_| s.spawn(|| {
                    gate.wait();
                    table.get_or_decode(section, 1, &mut || {
                        decodes.fetch_add(1, Ordering::Relaxed);
                        Ok(Arc::default())
                    }).unwrap()
                })).collect();
                readers.into_iter().map(|r| r.join().unwrap()).collect()
            });
            assert_eq!(decodes.load(Ordering::Relaxed), 1);
            assert!(got.iter().all(|b| Arc::ptr_eq(b, &got[0])));
        }
    }

    fn launch(recent: &Arc<Recent>) -> Arc<Launch> {
        let blocks = Section::ALL.iter().map(|_| vec![OnceLock::new(); 2].into_boxed_slice()).collect();
        Arc::new(Launch { blocks, recent: recent.clone(), decoding: Claims::default() })
    }

    #[test]
    fn overlapping_launches_share_only_needed_function_and_data_blocks() {
        let recent = Arc::default();
        let first = launch(&recent);
        first.inherit(&[], &[]);
        for section in [Section::Fns, Section::Data, Section::Dict] {
            for i in 0..2 { first.put(section, i, &Arc::default()); }
        }
        let second = launch(&recent);
        second.inherit(&[v3::FN_ROWS, v3::FN_ROWS + 1], &[v3::GROUP, v3::GROUP + 1]);
        for section in [Section::Fns, Section::Data] {
            assert!(Arc::ptr_eq(&first.get(section, 1).unwrap(), &second.get(section, 1).unwrap()));
            assert!(second.get(section, 0).is_none());
        }
        assert!(second.get(Section::Dict, 1).is_none());
        let shared = Arc::downgrade(&first.get(Section::Fns, 1).unwrap());
        let private = Arc::downgrade(&first.get(Section::Fns, 0).unwrap());
        drop(first);
        assert!(private.upgrade().is_none());
        assert!(shared.upgrade().is_some());
        drop(second);
        assert!(shared.upgrade().is_none());
    }

    #[test]
    fn launch_sharing_skips_busy_and_unrelated_archives() {
        let recent = Arc::default();
        let first = launch(&recent);
        first.inherit(&[], &[]);
        first.put(Section::Data, 0, &Arc::default());
        let other = launch(&Arc::default());
        other.inherit(&[], &[0]);
        assert!(other.get(Section::Data, 0).is_none());
        let busy = launch(&recent);
        let held = recent.held.read().unwrap();
        busy.inherit(&[], &[0]);
        drop(held);
        assert!(busy.get(Section::Data, 0).is_none());
        let next = launch(&recent);
        next.inherit(&[0], &[0]);
        assert!(next.get(Section::Fns, 0).is_none());
        assert!(Arc::ptr_eq(&first.get(Section::Data, 0).unwrap(), &next.get(Section::Data, 0).unwrap()));
    }

    #[test]
    fn recent_blocks_stay_bounded_and_apart_by_section() {
        let recent = Recent::default();
        recent.put(Section::Fns, 7, &Arc::default());
        for i in 0..100 { recent.put(Section::Dict, i, &Arc::default()); }
        let held = |section| (0..100).filter(|&i| recent.get(section, i).is_some()).collect::<Vec<_>>();
        assert_eq!(held(Section::Dict), (76..100).collect::<Vec<_>>());
        assert_eq!(held(Section::Fns), [7]);
        let view = Peek(Arc::new(recent));
        view.put(Section::Dict, 5, &Arc::default());
        assert!(view.get(Section::Dict, 5).is_none() && view.get(Section::Dict, 99).is_some());
    }

    #[test]
    fn a_block_in_use_outlives_colder_ones() {
        let recent = Recent::default();
        let hot = Arc::default();
        recent.put(Section::Dict, 0, &hot);
        for i in 1..200 {
            recent.put(Section::Dict, i, &Arc::default());
            assert!(Arc::ptr_eq(&recent.get(Section::Dict, 0).expect("the block each walk reads"), &hot));
        }
        assert!(recent.get(Section::Dict, 1).is_none());
        assert_eq!(recent.held.read().unwrap().blocks[Section::Dict as usize].len(), Recent::keep(Section::Dict));
    }

    #[test]
    fn shared_nodes_answer_only_for_themselves() {
        let nodes = NodeSyms::new();
        let far = 7 + NodeSyms::NODES as u32;
        nodes.put(7, Id([1; 32]));
        assert_eq!((nodes.get(7), nodes.get(far)), (Some(Id([1; 32])), None));
        nodes.put(far, Id([2; 32]));
        assert_eq!((nodes.get(7), nodes.get(far)), (None, Some(Id([2; 32]))));
    }
}
