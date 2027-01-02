//! A collected Program/Tcx above the immutable per-crate front images. Its certificate
//! covers the ordered unit graph, all authored inputs, module probes and late inputs; each
//! crate's fingerprint certifies that crate, for a restore of the prefix of crates it still holds.
use super::*;
use crate::crate_image::{Codec, CrateImages, GraphRecipe};
use crate::program::Program;
use crate::tcx::Tcx;
use std::sync::{atomic::{AtomicBool, Ordering}, Arc};

const KIND_COLLECTED: u32 = 24;

/// Proof passed from a boot certificate to Cache::open. Fingerprints cover the cache's crates.
pub struct CollectedCache {
    /// Full-text and dependency matches against the collected image, in the new load's order.
    pub(super) image_clean: Vec<bool>,
    pub(super) indexes: Option<MappedIndexes>,
    /// Front stores already opened while restoring `collected_graph` (truncated to the retained
    /// prefix on a partial restore), so boot-time per-crate metadata lookups (`KIND_LINK_META`)
    /// read straight from the mapped store with zero extra opens or AST scans.
    pub(super) stores: Vec<Arc<Store>>,
    pub(super) definitions: &'static [u8],
    pub(super) fps: Vec<u128>,
    /// the crates' interface fingerprints the recording run's code was keyed with (its inputs
    /// are the certified ones): the cache opens with them instead of digesting every file
    pub(super) ifaces: Vec<u128>,
    pub(super) defs: usize,
    pub(super) files: usize,
    /// a partial restore (an edited start): the crates and definitions it kept of the image --
    /// only their definition tables (`definitions`, of `defs` definitions and `fps.len()`
    /// crates) hold for this program
    pub(super) kept: Option<(usize, usize)>,
    /// the late inputs (include!/env!) the restore hashed checking the front ledgers, by (kind,
    /// crate, name): the cache's open takes these hashes instead of reading the inputs again
    pub(super) late_hashes: Arc<HashMap<(u8, String, String), u128>>,
    /// per crate: the restore checked its front store's ledger and replayed it (the crates it
    /// kept); the cache's open does not again for that store
    pub(super) front_ledgers_verified: Vec<bool>,
}

impl CollectedCache {
    /// The cache opens for the first `n` crates only: the ones a boot loaded (crates added at run
    /// time have no fingerprint in the cache, so nothing of theirs is cached; their front entries
    /// are not in its index).
    pub(crate) fn boot_crates(&mut self, n: usize) {
        self.image_clean.truncate(n);
        self.fps.truncate(n);
        self.ifaces.truncate(n);
        self.stores.truncate(n);
        self.front_ledgers_verified.truncate(n);
        if let Some(ix) = &mut self.indexes { ix.stores.truncate(n); }
    }

    /// Whether this crate and its dependencies match the clean collected image.
    pub(crate) fn crate_clean(&self, ci: usize) -> bool {
        self.image_clean.get(ci).copied().unwrap_or(false)
    }

    /// Already-opened front store for crate `ci`, if certified and retained by this restore.
    pub(crate) fn front_store(&self, ci: usize) -> Option<&Arc<Store>> {
        self.stores.get(ci)
    }
}

/// A collected restore's files go one by one below this many, and from it on in chunks of
/// `FILE_CHUNK` on the pool's threads.
const PARALLEL_FILES: usize = 128;
const FILE_CHUNK: usize = 64;

/// What restores the files of a collected image: the crates' front stores, the certified index
/// snapshot that locates each file's entries in them, and the folder of the run stores.
struct FileRestore<'a> {
    certified_roots: &'a [PathBuf],
    stores: &'a [Arc<Store>],
    indexes: Option<&'a MappedIndexes>,
    defer_parts: bool,
    /// the sink the restored files report to
    sink: Option<Arc<dyn crate::parser::ImageSink>>,
    dir: &'a std::path::Path,
    timed: bool,
}

/// The files `FileRestore::all` restored, in file order (None: one did not restore -- `failed`
/// names the first such file), and (trace) the time of their lookups, restores and parts.
#[derive(Default)]
struct RestoredFiles {
    files: Option<Vec<Arc<crate::parser::ParsedFile>>>,
    failed: Option<String>,
    times: [std::time::Duration; 3],
}

/// What one restoring thread gives: its chunks by number, the first file of its that did not
/// restore, and its times.
type RestoredPart = (Vec<(usize, Vec<Arc<crate::parser::ParsedFile>>)>, Option<(usize, String)>, [std::time::Duration; 3]);

impl FileRestore<'_> {
    /// File `f` of crate `k`, from its image (and its part's) in the crate's front store.
    fn one(&self, batch: &mut front_run::ResolveBatch, f: usize, k: u32, cfg: &crate::cfg::CfgSet, meta: &mut crate::crate_image::FileMeta, times: &mut [std::time::Duration; 3]) -> Option<crate::parser::ParsedFile> {
        let mut at = self.timed.then(std::time::Instant::now);
        let mut lap = |slot: usize| if let Some(t) = &mut at {
            let now = std::time::Instant::now();
            times[slot] += now - *t;
            *t = now;
        };
        let store = self.stores.get(k as usize)?;
        // The certified index snapshot locates every file's entries, recorded with the
        // graph; without it (a store changed since), search by key.
        let (main, part) = match self.indexes.and_then(|ix| ix.files.get(f)) {
            Some(loc) => (loc.main as usize, (loc.part != u32::MAX).then_some(loc.part as usize)),
            None => {
                let main = Cache::front_key(&meta.path, meta.hash);
                let part = Cache::front_part_key(&meta.path, meta.hash);
                (store.index.binary_search_by_key(&main, |e| e.key).ok()?, store.index.binary_search_by_key(&part, |e| e.key).ok())
            }
        };
        let (loc, img) = front_file_entry_in(batch, store, main, store.index.get(main)?.key)?;
        lap(0);
        let mut pf = match self.indexes.and_then(|ix| ix.directories.get(f)).filter(|dir| dir.is_valid()) {
            Some(dir) => crate::front::restore_from_dir(meta, img, dir, self.certified_roots)?,
            None => crate::front::restore_certified_with_tree(meta, img, self.certified_roots)?,
        };
        pf.image = Some(loc);
        pf.sink = self.sink.clone();
        lap(1);
        if let Some(i) = part {
            // Only a collected index pins the main and part entries together.
            // Legacy, verification and unindexed restores keep their eager checks.
            if self.defer_parts && self.indexes.is_some_and(|ix| f < ix.files.len()) {
                if !front_run::defer_part(&mut pf, store, i) { return None; }
            } else {
                let (loc, img) = front_file_entry_in(batch, store, i, store.index.get(i)?.key)?;
                if !crate::front::apply_part(&meta.path, &mut pf, img, cfg, true) { return None; }
                pf.part.get_mut()?.image = Some(loc);
            }
        }
        lap(2);
        Some(pf)
    }

    /// Every file of `metas` (its crate, its metadata), in their order. Fewer than
    /// `parallel_from` files are restored here, one by one; else chunks of `FILE_CHUNK` files
    /// on the pool's threads, each with its own run-store batch (a run store is opened once per
    /// thread, and no lock is taken per file). A file that does not restore stops them all.
    fn all(&self, crates: &[crate::program::CrateInfo], mut metas: Vec<(u32, crate::crate_image::FileMeta)>, parallel_from: usize) -> RestoredFiles {
        let n = metas.len();
        let mut out = RestoredFiles::default();
        let not_restored = |path: &str| if crate::preload::trace() { eprintln!("relax collected: file not restored: {path}"); };
        if n < parallel_from {
            let mut batch = front_run::ResolveBatch::new(self.dir);
            let mut files = Vec::with_capacity(n);
            for (f, (k, meta)) in metas.iter_mut().enumerate() {
                match self.one(&mut batch, f, *k, &crates[*k as usize].cfg, meta, &mut out.times) {
                    Some(pf) => files.push(Arc::new(pf)),
                    None => {
                        not_restored(&meta.path);
                        out.failed = Some(meta.path.to_string());
                        return out;
                    }
                }
            }
            out.files = Some(files);
            return out;
        }
        let chunks = n.div_ceil(FILE_CHUNK);
        let work = relax_session::sync::Mutex::new(metas.chunks_mut(FILE_CHUNK).enumerate());
        let stop = std::sync::atomic::AtomicBool::new(false);
        let parts: Vec<Option<RestoredPart>> = crate::pool::scope(|scope| {
            let handles: Vec<_> = (0..crate::preload::jobs().min(chunks).max(1)).map(|_| {
                let (work, stop, not_restored) = (&work, &stop, &not_restored);
                scope.spawn(move || {
                    let mut batch = front_run::ResolveBatch::new(self.dir);
                    let mut part: RestoredPart = (Vec::new(), None, Default::default());
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        let Some((c, chunk)) = work.lock().unwrap().next() else { break };
                        let mut files = Vec::with_capacity(chunk.len());
                        for (j, (k, meta)) in chunk.iter_mut().enumerate() {
                            let f = c * FILE_CHUNK + j;
                            match self.one(&mut batch, f, *k, &crates[*k as usize].cfg, meta, &mut part.2) {
                                Some(pf) => files.push(Arc::new(pf)),
                                None => {
                                    not_restored(&meta.path);
                                    part.1 = Some((f, meta.path.to_string()));
                                    stop.store(true, std::sync::atomic::Ordering::Relaxed);
                                    return part;
                                }
                            }
                        }
                        part.0.push((c, files));
                    }
                    part
                })
            }).collect();
            handles.into_iter().map(|h| h.join().ok()).collect()
        });
        let mut by_chunk: Vec<Option<Vec<Arc<crate::parser::ParsedFile>>>> = (0..chunks).map(|_| None).collect();
        let mut failed: Option<(usize, String)> = None;
        let mut whole = true;
        for part in parts {
            // (a thread that panicked restored nothing that can be used)
            let Some((done, bad, times)) = part else { whole = false; continue };
            for (c, files) in done { by_chunk[c] = Some(files); }
            if let Some(bad) = bad {
                if failed.as_ref().is_none_or(|f| bad.0 < f.0) { failed = Some(bad); }
            }
            for (t, d) in out.times.iter_mut().zip(times) { *t += d; }
        }
        out.failed = failed.map(|(_, path)| path);
        if whole && out.failed.is_none() && by_chunk.iter().all(Option::is_some) {
            out.files = Some(by_chunk.into_iter().flatten().flatten().collect());
        }
        out
    }
}

/// RELAX_COLLECTED_TRACE: the collected encode's parts, timed.
struct Parts(Option<(std::time::Instant, String)>);
impl Parts {
    fn new() -> Self {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        Parts(ON.get_or_init(|| std::env::var_os("RELAX_COLLECTED_TRACE").is_some()).then(|| (std::time::Instant::now(), format!(" at t={:.0} ms:", crate::clock::ms_since_start()))))
    }
    fn lap(&mut self, what: &str, image: &crate::image::Writer<'_>) {
        if let Some((t, line)) = &mut self.0 {
            let (rss, _, extra) = crate::memstat::process_rss();
            line.push_str(&format!(" {what} {:.1} ms ({:.1} MB, {:.1} MB owned; rss {} MB, {});", t.elapsed().as_secs_f64() * 1e3,
                image.len() as f64 / 1048576.0, image.owned_len() as f64 / 1048576.0, rss >> 20, extra.split(';').next().unwrap_or("")));
            *t = std::time::Instant::now();
        }
    }
}
impl Drop for Parts {
    fn drop(&mut self) {
        if let Some((_, line)) = &self.0 { if line.contains(';') { eprintln!("relax collected: encode parts{line}"); } }
    }
}
/// `dirty` grown by the crates that load again with a dirty one: the ones depending on it and the
/// ones of its name (a lib and its bin share a name: collected_prefix keeps neither when one
/// changes).
fn with_dependents(pre: &[crate::preload::PreCrate], dirty: &mut [bool]) {
    loop {
        let names: std::collections::HashSet<&str> = pre.iter().zip(dirty.iter()).filter(|(_, d)| **d).map(|(c, _)| c.name.as_str()).collect();
        let mut changed = false;
        for j in 0..pre.len() {
            if !dirty[j] && (names.contains(pre[j].name.as_str()) || pre[j].image_deps.iter().any(|&k| dirty[k])) { dirty[j] = true; changed = true; }
        }
        if !changed { break; }
    }
}

/// Why an image of `fps` (the crates of `recipe`) does not match the stored graph: the crates
/// whose fingerprint differs (a file loaded after the graph was written, an input that moved).
fn fingerprint_refusal(graph: &crate::crate_image::GraphHead, recipe: &[crate::preload::CrateKey], fps: &[u128]) -> String {
    if graph.crates.len() != recipe.len() || graph.crates.len() != fps.len() || graph.crates.iter().map(|(key, _)| key).ne(recipe.iter()) {
        return format!("fingerprints: the stored graph holds {} crates, this program {} of another set", graph.crates.len(), fps.len());
    }
    let differ: Vec<&str> = graph.crates.iter().zip(fps).filter(|((_, was), now)| was != *now).map(|((key, _), _)| key.0.as_str()).collect();
    format!("fingerprints: {} of {} crates differ from the stored graph's ({})", differ.len(), fps.len(), differ.join(", "))
}

/// restore_collected's refusal of a graph certified whole whose collected image holds an older
/// version of some crate (run.rs: a check restores that image's prefix instead).
pub(crate) const GRAPH_MOVED_ON: &str = "certificate mismatch (the crate graph changed since the image)";

/// The collected program's key, scoped to the build, front layout, target, recipe and worktree.
fn key(identity: u128) -> u128 {
    let mut h = Sip128::new();
    h.str("collected-graph-v3");
    h.u128(crate::codegen_id::id()); h.u128(crate::codegen_id::front_id()); h.str(&crate::codegen_id::target_tag()); h.u128(identity);
    // the worktree: payloads still hold its absolute paths (Target B removes this per payload)
    h.u128(crate::dirs::anchors_key());
    h.finish128()
}
pub(super) fn path(dir: &std::path::Path, identity: u128) -> PathBuf {
    dir.join(format!("collected_graph-{:016x}.rcs", key(identity) as u64))
}

fn has_collected_graph(dir: &std::path::Path, identity: u128) -> bool {
    crate::store::current_existing(&path(dir, identity)).is_some()
}

/// An immutable boot, captured before a run-time crate can add declarations or intern
/// types. A definition/crate prefix alone is not enough: module compilation can demand
/// boot signatures and deferred boot files between its own additions. Keep their original
/// IDs and lazy state together, without trying to prune the live interner afterwards.
/// `'p`: the program and types sections borrow the arrays of the program they were captured
/// from (`'static` once frozen: CollectedBoot::into_owned).
#[derive(Clone)]
pub(super) struct CollectedBoot<'p> {
    recipe: GraphRecipe,
    program: Arc<crate::image::Writer<'p>>,
    types: Arc<crate::image::Writer<'p>>,
    definitions: Arc<crate::image::Writer<'static>>,
    files: Vec<(u32, String, u128, u32)>,
    interfaces: Vec<MappedKey>,
    check_extras: Vec<u8>,
    crate_facts: Vec<u8>,
}

impl CollectedBoot<'_> {
    /// The boot with its borrowed arrays copied: it outlives the program's locks. None: `stop`
    /// said yes between two copies (image::Writer::into_owned).
    fn into_owned(self, stop: &dyn Fn() -> bool) -> Option<CollectedBoot<'static>> {
        let own = |w: Arc<crate::image::Writer<'_>>| Some(Arc::new(Arc::unwrap_or_clone(w).into_owned(stop)?));
        Some(CollectedBoot { recipe: self.recipe, program: own(self.program)?, types: own(self.types)?,
            definitions: self.definitions, files: self.files, interfaces: self.interfaces, check_extras: self.check_extras, crate_facts: self.crate_facts })
    }
}

/// Independent per-crate reads, joined in graph order for deterministic prefix decisions.
fn map_crates<T: Send>(n: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    // (the image workers: the boot's cores are free while it waits for the restore)
    let jobs = crate::cache::image_workers().min(n);
    if jobs <= 1 { return (0..n).map(f).collect(); }
    let chunk = n.div_ceil(jobs);
    crate::pool::scope(|scope| {
        let f = &f;
        let workers: Vec<_> = (0..n).step_by(chunk).map(|start| {
            scope.spawn(move || (start..n.min(start + chunk)).map(f).collect::<Vec<_>>())
        }).collect();
        workers.into_iter().flat_map(|w| w.join().expect("front store reader")).collect()
    })
}

impl FrontImages {
    /// `GraphRecipe::new(pre)`, memoised for the last crate list: keyed by a fingerprint of
    /// everything the recipe is made of (each crate's name, root, edition, cfg values, kind,
    /// dependencies and image dependencies, and its parse options; the lazy setting), which takes
    /// no anchoring, sort or key copies.
    pub(crate) fn recipe(&self, pre: &[crate::preload::PreCrate]) -> GraphRecipe {
        let mut h = crate::sip::Sip128::new();
        h.str("graph-recipe-memo");
        h.u8(relax_front::parser::lazy_auto() as u8);
        h.u32(pre.len() as u32);
        // (the parse options of each distinct session, worked out once per call)
        let mut sessions: Vec<(*const crate::Session, u128)> = Vec::new();
        for c in pre {
            h.str(&c.name); h.str(&c.root); h.u32(c.edition as u32); h.u8(c.proc_macro as u8);
            let sp = std::sync::Arc::as_ptr(&c.cfg.session);
            let po = match sessions.iter().find(|(p, _)| *p == sp) {
                Some(&(_, po)) => po,
                None => { let po = crate::crate_image::parse_options(&c.cfg.session.options); sessions.push((sp, po)); po }
            };
            h.u128(po);
            h.u32(c.cfg.set.len() as u32);
            for v in &c.cfg.set { h.str(v); }
            h.u32(c.deps.len() as u32);
            for (alias, name) in &c.deps { h.str(alias); h.str(name); }
            h.u32(c.image_deps.len() as u32);
            for d in &c.image_deps { h.u32(*d as u32); }
            h.u32(c.image_dep_names.len() as u32);
            for (alias, name) in &c.image_dep_names { h.str(alias); h.str(name); }
        }
        let key = h.finish128();
        if let Some((k, r)) = self.cached_recipe.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            if *k == key { return r.clone(); }
        }
        let r = GraphRecipe::new(pre);
        *self.cached_recipe.lock().unwrap_or_else(|e| e.into_inner()) = Some((key, r.clone()));
        r
    }

    /// Each graph crate's demand selection and the immutable store whose ledger proved it.
    /// An image can offer stores from an older graph with the same crate order.
    fn prefix_records(&self, graph: &crate::crate_image::GraphHead, pre: &[crate::preload::PreCrate],
        opened: Option<&[Arc<Store>]>, late: &LateInputMemo) -> Option<Vec<PrefixRecord>> {
        let recipe = self.recipe(pre);
        if graph.identity != recipe.identity || graph.crates.len() != pre.len()
            || graph.crates.iter().zip(&recipe.crates).any(|((key, _), want)| key != want) { return None; }
        let present = pre.iter().map(|c| c.name.clone()).collect();
        let hashes = self.hashes.lock().unwrap().clone().unwrap_or_default();
        let probes = self.probes.lock().unwrap().clone().unwrap_or_default();
        Some(map_crates(pre.len(), |i| {
            let c = &pre[i];
            let path = self.dir.join(front_store_name(&c.cfg.session.options, &c.name, graph.crates[i].1));
            let store = opened.and_then(|stores| stores.get(i)).filter(|s| s.path == path).cloned()
                .or_else(|| legacy_mapped(Store::open(&path)).map(Arc::new));
            let mut ledger = None;
            let selection = (|| {
                let store = store.as_ref().ok_or("store")?;
                if self.reloads(&c.name, &c.root) { return Err("reloaded (a checked crate)"); }
                let bytes = store.sized_header(front_crate_key(&c.name, &c.root), KIND_FRONT_CRATE).ok_or("record")?;
                let rec = crate::crate_image::decode_record_head(&bytes).ok_or("record")?;
                if !rec.inputs.iter().chain(&rec.files).all(|(p, h)| {
                    hashes.get(p).copied().unwrap_or_else(|| self.memo_input_hash(p)) == Some(*h)
                }) || !rec.probes.iter().all(|(p, e)| probes.get(p).map_or_else(|| self.probe_current(p, *e), |v| v == e)) {
                    return Err("inputs");
                }
                ledger = Some(validate_and_read_ledger(store, &present, late).ok_or("inputs")?);
                Ok((rec.demand_plan, rec.deferred))
            })();
            PrefixRecord { selection, store, ledger }
        }))
    }

    /// The demand plan `graph` recorded, when this load can take it as it is (DemandPlan::carried):
    /// for these crates, it selected every file of the last crate (it deferred nothing: the load
    /// takes every crate in full, which is always sound), and its module probes hold. Edits of
    /// file contents do not plan again; a module file that comes or goes does (a selection can
    /// become partial again only after such a change or a load without a plan). A reordered load
    /// (`base`: the stored graph's crates in its order, load_order) takes the plan with its crate
    /// positions moved to this load's: a plan names crates by position only (its files, its
    /// reached set, its parts; DemandPart::read takes a part at any position).
    pub(super) fn carried_demand(&self, stored: Option<Arc<crate::preload::DemandImage>>, pre: &[crate::preload::PreCrate], base: Option<&[crate::preload::PreCrate]>) -> Option<Arc<crate::preload::DemandImage>> {
        let no = |why: &str| { if crate::preload::trace() { eprintln!("relax front: demand plan not carried: {why}"); } None };
        if pre.iter().any(|c| c.cfg.session.runtime.lazy_verify) { return no("verify"); }
        let Some(stored) = stored else { return no("no stored plan") };
        let last = pre.len().checked_sub(1)?;
        if stored.graph != crate::preload::demand_recipe_identity(base.unwrap_or(pre)) || stored.parts.len() != pre.len() { return no("another graph"); }
        let image = match base {
            None => stored,
            Some(base) => {
                // this load's crate k is the stored plan's crate from[k]
                if base.len() != pre.len() { return no("another graph"); }
                let at: FxHashMap<(&str, &str), usize> = base.iter().enumerate().map(|(j, c)| ((c.name.as_str(), c.root.as_str()), j)).collect();
                let Some(from) = pre.iter().map(|c| at.get(&(c.name.as_str(), c.root.as_str())).copied()).collect::<Option<Vec<usize>>>() else { return no("another crate set") };
                let mut to = vec![0; from.len()];
                for (k, &j) in from.iter().enumerate() { to[j] = k; }
                let mut image = (*stored).clone();
                image.graph = crate::preload::demand_recipe_identity(pre);
                for f in &mut image.files { f.ci = to[f.ci]; }
                image.files.sort_by_key(|f| f.ci);
                image.reached = stored.reached.iter().map(|(ci, p)| (to[*ci], p.clone())).collect();
                image.parts = from.iter().map(|&j| stored.parts[j].clone()).collect();
                Arc::new(image)
            }
        };
        if !image.files.iter().filter(|f| f.ci == last).all(|f| image.reached.contains(&(last, f.path.clone()))) { return no("the last crate was selected in part"); }
        // the module files it chose between are as they were: no module came or went
        if !image.probes.iter().all(|(p, e)| self.probe_current(p, *e)) { return no("a module probe changed"); }
        if crate::preload::trace() && base.is_some() { eprintln!("relax collected: demand plan carried into the reordered load"); }
        Some(image)
    }

    // An edit normally invalidates a leaf or a dependent suffix. Keep the complete
    // certified prefix resident, including its resolved imports and collected types.
    // `selection(ci)`: this load's demand selection of crate ci, None while it is not known yet.
    // Ok((prefix, unknown)): `unknown` when the prefix ends at a crate whose selection is not
    // known yet (a later look may find it longer). `trace`: RELAX_BOOT_TRACE names the prefix.
    fn collected_prefix(pre: &[crate::preload::PreCrate], records: &[Selection],
        selection: &dyn Fn(usize) -> Option<(u128, Vec<String>)>, trace: bool) -> Option<(usize, bool)> {
        let mut dirty = Vec::new();
        let mut unknown = false;
        let mut first_why = "";
        for (ci, c) in pre.iter().enumerate() {
            let why = match &records[ci] {
                Err(why) => Some(*why),
                Ok(recorded) => match selection(ci) {
                    None => Some("selection not known yet"),
                    Some(now) => (now != *recorded).then_some("demand selection"),
                },
            };
            let dep_dirty = c.image_deps.iter().any(|d| dirty.get(*d).copied().unwrap_or(true));
            if (why.is_some() || dep_dirty) && first_why.is_empty() {
                first_why = why.unwrap_or("a dependency");
                unknown = why == Some("selection not known yet");
            }
            dirty.push(why.is_some() || dep_dirty);
        }
        let mut first = dirty.iter().position(|d| *d)?;
        // A package's lib and bin share their name (cargo names both after the package), and the
        // macro table keys its per-crate state by name (the bin's load moves the lib's modules to
        // `<name>\u{1}lib` and replaces the rest): a retained crate named as a collected-again one
        // cannot be told apart from it there, so the suffix starts at the first such crate (an app
        // edit in its bin collects its lib again too, not every crate below it).
        while let Some(i) = pre[..first].iter().position(|c| pre[first..].iter().any(|d| d.name == c.name)) { first = i; }
        if trace {
            eprintln!("relax collected: prefix {} of {} crates, ends at {} ({}{})", first, pre.len(), pre[dirty.iter().position(|d| *d)?].name, first_why, if unknown { "; waiting" } else { "" });
        }
        // Every crate from the first changed one on is collected again: changed ones parse,
        // clean ones load from their crate images (proc-macro and build crates load after the
        // app's, so an app edit leaves clean crates behind it). The std crates may depend on
        // one another despite their load order: a change there uses the ordinary path.
        (first >= crate::std_pre_crates(&pre[0].cfg.session, false, false).len()).then_some((first, unknown))
    }

    /// collected_prefix as a count: every crate when no record or selection refuses one, none
    /// when the std crates would load again.
    fn clean_prefix_of(pre: &[crate::preload::PreCrate], records: &[Selection], selection: &dyn Fn(usize) -> Option<(u128, Vec<String>)>) -> usize {
        match Self::collected_prefix(pre, records, selection, false) {
            Some((prefix, _)) => prefix,
            None if records.iter().enumerate().all(|(ci, r)| r.as_ref().is_ok_and(|recorded| selection(ci).as_ref() == Some(recorded))) => pre.len(),
            None => 0,
        }
    }

    /// How many leading crates of `pre` a restore keeps when every record holds but the
    /// reloaded crates' (reload_crates): collected_prefix with only those refused, so the crates
    /// depending on them and the ones named as them load again too.
    pub fn reload_prefix(&self, pre: &[crate::preload::PreCrate]) -> usize {
        let records: Vec<Selection> = pre.iter().map(|c| if self.reloads(&c.name, &c.root) { Err("reloaded (a checked crate)") } else { Ok((0, Vec::new())) }).collect();
        match Self::collected_prefix(pre, &records, &|_| Some((0, Vec::new())), false) {
            Some((prefix, _)) => prefix,
            // (nothing loads again, or the std crates would)
            None if !records.iter().any(Result::is_err) => pre.len(),
            None => 0,
        }
    }

    /// True when all the crates kept out of the collected image for test lints are current.
    /// Only after checking the shared prefix can a one-shot test restrict fresh parses to
    /// its subject. The other targets then use the usual validated crate and file images.
    pub(crate) fn prepare_test_suffix(&self, pre: &[crate::preload::PreCrate], restored: usize, subject: Option<usize>) -> bool {
        if !self.reload_current() || restored != self.reload_prefix(pre) { return false; }
        if let Some(i) = subject {
            let c = &pre[i];
            self.reload_crates(vec![(c.name.clone(), c.root.clone())]);
        }
        true
    }

    /// The load order for `pre` (std first, every crate after its dependencies), as positions
    /// in `pre`: the order the last collected image of these crates was recorded in, with the
    /// crates whose records no longer hold, the crates of their names and every crate depending
    /// on them moved to its end (in that order). The restore keeps every crate before them
    /// (restore_collected, BaseOrder), and the next edit of the same crates finds them last
    /// already: an edit of a library collects it and its dependents again, not every crate a
    /// dependency order happened to put after it. With no stored order, a check's reloaded crates
    /// and their dependents last (reload_crates). None: `pre`'s own order.
    pub fn load_order(&self, pre: &[crate::preload::PreCrate], std_count: usize) -> Option<Vec<usize>> {
        self.reordered.store(false, std::sync::atomic::Ordering::Relaxed);
        let recipe = self.recipe(pre);
        let Some(stored) = read_front_order(&self.dir, recipe.set) else {
            return self.cold_reload_order(pre, std_count);
        };
        let at: FxHashMap<_, usize> = pre.iter().enumerate().map(|(i, c)| (c.key(), i)).collect();
        let order: Vec<usize> = stored.iter().map(|key| at.get(key).copied()).collect::<Option<_>>()?;
        if !order.iter().copied().take(std_count).eq(0..std_count) { return None; }
        let base = crate::preload::reorder(pre, &order)?;
        self.begin_load(&base);
        if self.certificate.lock().unwrap().is_some() && !self.reloading() { return Some(order); }
        let graph = self.graph_read.lock().unwrap().clone()?;
        let records = self.prefix_records(&graph, &base, None, &LateInputMemo::default())?;
        let mut dirty: Vec<bool> = records.iter().map(|r| r.selection.is_err()).collect();
        with_dependents(&base, &mut dirty);
        let moved: Vec<usize> = (0..base.len()).filter(|&j| !dirty[j]).chain((0..base.len()).filter(|&j| dirty[j])).collect();
        let common = moved.iter().enumerate().take_while(|(j, k)| j == *k).count();
        if common == base.len() {
            *self.records.lock().unwrap() = Some((graph.identity, records));
            return Some(order);
        }
        let reordered: Vec<usize> = moved.iter().map(|&j| order[j]).collect();
        let identity = self.recipe(&crate::preload::reorder(pre, &reordered)?).identity;
        if crate::preload::trace() {
            eprintln!("relax collected: load order keeps {} of {} crates in place, {} changed or dependent ones last ({})", common, base.len(), dirty.iter().filter(|d| **d).count(),
                (0..base.len()).filter(|&j| dirty[j]).map(|j| base[j].name.as_str()).collect::<Vec<_>>().join(" "));
        }
        // A fast exit may have written the reordered front graph alone. Its collected prefix
        // still comes from the last order with a collected image.
        if has_collected_graph(&self.dir, identity) && read_front_graph(&self.dir, identity).is_some() {
            return Some(reordered);
        }
        *self.records.lock().unwrap() = Some((graph.identity, records));
        *self.base.lock().unwrap() = Some(BaseOrder { set: recipe.set, identity: graph.identity, pre: base, common });
        // An existing reordered front graph needs its own validation for early replay.
        if crate::store::current_existing(&front_graph_path(&self.dir, identity)).is_none() {
            *self.begun.lock().unwrap() = Some(identity);
        }
        self.reordered.store(true, std::sync::atomic::Ordering::Relaxed);
        Some(reordered)
    }

    pub(crate) fn cold_reload_order(&self, pre: &[crate::preload::PreCrate], std_count: usize) -> Option<Vec<usize>> {
        // a first check: the crates that load again at every check (the reloaded ones and
        // the ones depending on them) go last from the start, so the image it records is
        // the one the next check restores
        if !self.reloading() { return None; }
        let mut dirty: Vec<bool> = pre.iter().map(|c| self.reloads(&c.name, &c.root)).collect();
        with_dependents(pre, &mut dirty);
        let moved: Vec<usize> = (0..pre.len()).filter(|&j| !dirty[j]).chain((0..pre.len()).filter(|&j| dirty[j])).collect();
        (moved.iter().take(std_count).copied().eq(0..std_count) && moved.iter().enumerate().any(|(j, k)| j != *k)).then_some(moved)
    }

    /// The stored graph a load of `pre` restores from, the crates in its order and how many
    /// leading ones of `pre` it describes: `pre`'s own, else a reordered load's base (load_order).
    fn graph_for(&self, pre: &[crate::preload::PreCrate]) -> Option<(Arc<StoredFrontGraph>, Option<(Vec<crate::preload::PreCrate>, usize)>)> {
        let recipe = self.recipe(pre);
        if has_collected_graph(&self.dir, recipe.identity) {
            if let Some(g) = self.front_graph(recipe.identity) { return Some((g, None)); }
        }
        let base = self.base.lock().unwrap();
        let base = base.as_ref().filter(|b| b.set == recipe.set)?;
        Some((self.front_graph(base.identity)?, Some((base.pre.clone(), base.common))))
    }

    /// The program and type context restored from the collected image of `pre`'s graph. Err:
    /// which check refused it (the settle rebuild's deferral line and the boot's trace name it).
    pub fn restore_collected(&self, session: &Arc<crate::Session>, pre: &[crate::preload::PreCrate]) -> Result<(Program, Tcx, Option<CollectedCache>), String> {
        self.restore_collected_with_progress(session, pre, &|_| {})
    }

    pub fn restore_collected_with_progress(
        &self, session: &Arc<crate::Session>, pre: &[crate::preload::PreCrate], on_phase: &(dyn Fn(&str) + Sync),
    ) -> Result<(Program, Tcx, Option<CollectedCache>), String> {
        let _profile = crate::load_profile::span(session.runtime.profile, "front-collected-restore", "main");
        // This handoff is scoped to one immutable load, never a later edit.
        self.pending_plan.lock().unwrap().take();
        let mut why = "symbol perturbation on";
        // (the crate or file the refusing check was about)
        let mut detail = String::new();
        let started = std::time::Instant::now();
        let phase = |name: &str| if crate::preload::trace() {
            eprintln!("relax collected: {} at {:.1} ms", name, started.elapsed().as_secs_f64() * 1e3);
        };
        self.reload_current.store(false, std::sync::atomic::Ordering::Relaxed);
        self.clean_prefix.store(0, std::sync::atomic::Ordering::Relaxed);
        let restored = (|| {
        if crate::syms::perturb(&session.options) != 0 { return None; }
        self.begin_load(pre);
        why = "certificate lock poisoned";
        let cert = self.certificate.lock().ok()?;
        let stale;
        // a reordered load's base graph: its crates in its order, of which `common` lead `pre` too
        let mut base = None;
        let mut plan = None;
        // the prefix whose contexts' prescans the plan worker releases once it is done
        let release_after: Arc<relax_session::sync::Mutex<Option<usize>>> = Arc::default();
        // the stored graph validated whole (every crate restores), else its crate records, for the
        // prefix once the image says which crates it holds as they are (no demand plan)
        let mut validated = false;
        // the prefix the records alone give (clean_prefix): the image may hold fewer
        let mut clean = pre.len();
        // (crates to load again: the prefix before them, as for an edit)
        let by_records = self.by_records.load(std::sync::atomic::Ordering::Relaxed);
        let (graph, mut prefix) = match cert.as_ref().filter(|g| !self.reloading() && !by_records && has_collected_graph(&self.dir, g.identity)) {
            Some(graph) => { validated = true; (graph, pre.len()) }
            None => {
                why = "no stored graph of this crate set";
                let (graph, b) = self.graph_for(pre)?;
                stale = graph;
                base = b;
                if !session.options.source_eager && session.options.rs_lazy {
                    let contexts = crate::source_context::Context::for_crates(pre, Arc::default(), session);
                    if let Some(image) = self.carried_demand(stale.demand_image(), pre, base.as_ref().map(|(p, _)| p.as_slice())) {
                        plan = Some(Arc::new(crate::preload::DemandPlan::carried(pre, contexts, image)));
                    } else {
                        // Restore the immutable Program/Tcx while the demand worker
                        // computes the new selection. Nothing is retained or exposed
                        // to collection until that selection has been validated.
                        let pending = Arc::new(crate::preload::DemandPlan::new(pre, contexts, Some(self), true));
                        *self.pending_plan.lock().unwrap() = Some((self.recipe(pre).identity, pending.clone()));
                        let worker = pending.clone();
                        let in_world = crate::macro_reg::in_world();
                        let release = release_after.clone();
                        // (detached: the restore takes its prefix as soon as the plan's early
                        // selection covers it, and the load goes on while the plan completes)
                        why = "demand worker not started";
                        crate::run_threads::spawn("run-demand", move || {
                            crate::macro_reg::set_in_world(in_world);
                            worker.complete();
                            let mut r = release.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(prefix) = r.take() { for context in &worker.contexts()[..prefix] { context.release_prescan(); } }
                        }).ok()?;
                        plan = Some(pending);
                    }
                }
                (&stale, 0)
            }
        };
        let (rpre, common) = base.as_ref().map_or((pre, pre.len()), |(p, n)| (p.as_slice(), *n));
        phase("validated");
        why = "collected store missing or unreadable";
        let st = Arc::new(legacy_mapped(Store::open(&path(&self.dir, graph.identity)))?);
        // Like a front image: structure only here (bounds; the image reader checks every
        // section), the payload proven by Store::get_at (its epoch, or a check at its first
        // read), so a warm boot reads only the pages of the tables it uses, not the whole image.
        why = "no collected entry in its store";
        let at = st.index.binary_search_by(|e| { let k = e.key; k.cmp(&key(graph.identity)) }).ok()?;
        why = "collected entry unreadable";
        let (kind, bytes) = legacy_read(st.get_mapped_at(at, key(graph.identity)))?;
        why = "collected entry of another kind";
        if kind != KIND_COLLECTED { return None; }
        pin_front(&st);
        // The checked, immutable mapping is pinned for the Program's mapped definition arena.
        let bytes: &'static [u8] = unsafe { std::slice::from_raw_parts(bytes.as_ptr(), bytes.len()) };
        why = "collected image header";
        let image = crate::image::Reader::new(bytes)?;
        why = "collected image sections (format)";
        if !matches!(image.len(), 7 | 8 | 9) { return None; }
        why = "interface count differs from the graph's crates";
        let ifaces: &[MappedKey] = image.slice(5, 5)?;
        if ifaces.len() != graph.crates.len() { return None; }
        why = "crate fingerprint count differs from the graph's crates";
        let image_fps: &[MappedKey] = image.slice(6, 6)?;
        if image_fps.len() != graph.crates.len() { return None; }
        // The image certifies its crates one by one. With the stored graph as the image recorded
        // it (section 0), every crate holds; else the graph moved on since (a check that restored
        // a prefix writes its graph, not the image again): the crates whose fingerprint (name,
        // root, edition, cfg with its features, files, demand selection and the dependencies'
        // fingerprints) is still the graph's, up to the first one whose is not -- collected_prefix
        // keeps them downward closed, and their records hold their inputs to the files now. The
        // graph's identity, the image's key, covers every crate's cfg, edition and dependencies.
        let whole = image.bytes(0, 0)? == graph.fingerprint.to_le_bytes();
        // a load of crates again (reload_crates) whose graph is certified whole, all its inputs as
        // they were, and whose image was recorded of that graph: what it loads again is what the
        // image holds (the run records nothing again, run.rs COLLECTED_CURRENT)
        if self.reloading() && cert.as_ref().is_some_and(|c| image.bytes(0, 0) == Some(&c.fingerprint.to_le_bytes()[..])) {
            self.reload_current.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let moved: Vec<bool> = graph.crates.iter().zip(image_fps).map(|((_, fp), k)| *fp != k.get()).collect();
        why = GRAPH_MOVED_ON;
        if !whole && validated { return None; }
        if !whole && crate::preload::trace() {
            eprintln!("relax collected: the graph moved on since the image: {} of {} crates changed ({})", moved.iter().filter(|m| **m).count(), moved.len(),
                graph.crates.iter().zip(&moved).filter(|(_, m)| **m).map(|(((name, _, _), _), _)| name.as_str()).collect::<Vec<_>>().join(" "));
        }
        why = "collected image sections (format)";
        let program = image.bytes(1, 1)?;
        let types = image.bytes(2, 2)?;
        let definitions = image.bytes(3, 3)?;
        phase("mapped");
        let options = crate::crate_image::parse_options(&session.options);
        // the image's files are in the stores of the crate versions it holds
        on_phase("crate stores");
        let store_paths: Vec<PathBuf> = graph.crates.iter().zip(image_fps)
            .map(|(((name, _, _), _), fp)| self.dir.join(front_store_name_with(options, name, fp.get()))).collect();
        let stashed = self.records.lock().unwrap().take().filter(|(id, _)| *id == graph.identity).map(|(_, r)| r);
        let opened: FxHashMap<_, _> = stashed.iter().flatten().filter_map(|r| r.store.as_ref()).map(|s| (s.path.as_path(), s)).collect();
        let indexes = MappedIndexes::read(image.bytes(4, 4)?, &self.dir, &opened).filter(|ix| {
            ix.stores.len() == graph.crates.len()
                && ix.stores.iter().zip(&store_paths).all(|(s, path)| s.path.as_os_str() == path.as_os_str())
        });
        let stores = match &indexes {
            Some(ix) => ix.stores.clone(),
            None => {
                why = "crate store missing or unreadable";
                map_crates(store_paths.len(), |i| {
                    let path = &store_paths[i];
                    opened.get(path.as_path()).map(|s| Arc::clone(s)).or_else(|| legacy_mapped(Store::open(path)).map(Arc::new))
                }).into_iter().enumerate().map(|(i, s)| {
                    if s.is_none() { detail = graph.crates[i].0.0.clone(); }
                    s
                }).collect::<Option<Vec<_>>>()?
            }
        };
        let late = LateInputMemo::default();
        let records = match stashed {
            None if !validated => {
                why = "the graph's crate records";
                self.prefix_records(graph, rpre, Some(&stores), &late)?
            }
            records => records.unwrap_or_default(),
        };
        let mut image_dirty = vec![false; rpre.len()];
        let mut selections = Vec::with_capacity(records.len());
        let mut ledgers: Vec<_> = records.into_iter().enumerate().map(|(i, r)| {
            image_dirty[i] = moved[i] || r.selection.is_err();
            selections.push(if i < common { r.selection } else { Err("load order") });
            // A decoded ledger belongs to this exact mapping. A different path (a moved
            // crate), or a new generation opened for the index, needs its own validation.
            r.ledger.filter(|_| r.store.as_ref().is_some_and(|s| s.path == store_paths[i] && Arc::ptr_eq(s, &stores[i])))
        }).collect();
        ledgers.resize_with(stores.len(), || None);
        let mut held = Vec::new();
        if !validated {
            held = selections.clone();
            for (record, &changed) in selections.iter_mut().zip(&moved) {
                if changed { *record = Err("changed since the collected image"); }
            }
            if plan.is_none() {
                why = "the graph's crate records";
                clean = Self::clean_prefix_of(rpre, &held, &|_| Some((0, Vec::new())));
                prefix = Self::collected_prefix(rpre, &selections, &|_| Some((0, Vec::new())), crate::preload::trace())?.0;
            }
        }
        phase("crate stores");
        on_phase("Program");
        why = "Program";
        // (the run stores the files' references name: each opened once per thread that restores)
        let certified_roots = if validated && whole { self.certified_roots(graph) } else { &[] };
        let defer_parts = validated && whole && PoolBackendMode::selected() == PoolBackendMode::PoolV2 && !crate::front::verify();
        let files = FileRestore { certified_roots, defer_parts, stores: &stores, indexes: indexes.as_ref(), sink: self.sink(), dir: &self.dir, timed: crate::preload::trace() };
        let mut restored_files = RestoredFiles::default();
        let prog = Program::restore_collected_batch(session, program, rpre, |crates, metas| {
            restored_files = files.all(crates, metas, PARALLEL_FILES);
            restored_files.files.take()
        });
        let RestoredFiles { failed: failed_file, times: file_times, .. } = restored_files;
        let Some(mut prog) = prog else {
            if let Some(f) = failed_file {
                why = "a file's front image did not restore";
                detail = f;
            }
            return None;
        };
        if crate::preload::trace() {
            eprintln!("relax collected: files (summed over their threads) lookup {:.1}, restore {:.1}, parts {:.1} ms",
                file_times[0].as_secs_f64() * 1e3, file_times[1].as_secs_f64() * 1e3, file_times[2].as_secs_f64() * 1e3);
        }
        phase("Program");
        prog.front_sink = self.sink();
        why = "crate count differs from the graph's";
        if prog.crates.len() != graph.crates.len() { return None; }
        why = "crate identity differs from the graph's";
        if let Some(c) = prog.crates.iter().zip(&graph.crates)
            .find(|(c, (key, _))| crate::preload::crate_key(prog.syms.str(c.name), c.root_path(), &c.cfg) != *key) {
            detail = prog.syms.str(c.0.name).to_string();
            return None;
        }
        on_phase("Tcx");
        why = "type context (Tcx)";
        let mut tcx = Tcx::restore_collected(types, prog.files.len(), prog.crates.len(), prog.ptr_bytes)?;
        phase("Tcx");
        on_phase("prefix records");
        if let Some(plan) = plan.as_deref() {
            why = "demand selection";
            phase("prefix records");
            // the plan's selection where it is complete, else its early prefix (crates selected
            // in full: identity 0, nothing deferred; preload resolve_images reads it the same way)
            prefix = loop {
                let (ready, seen) = (plan.ready(), plan.early_prefix());
                let selection = |ci: usize| match ready {
                    Some(r) => Some((r.selection_identity(ci), r.deferred(ci))),
                    None => (ci < seen).then(Vec::new).map(|d| (0, d)),
                };
                let (p, unknown) = Self::collected_prefix(rpre, &selections, &selection, crate::preload::trace())?;
                // (every held record's selection is known up to the same crate: the count below
                // would stop there too, short of what the complete plan gives)
                let clean_unknown = !unknown && ready.is_none()
                    && Self::collected_prefix(rpre, &held, &selection, false).is_some_and(|(cp, u)| u && cp == p);
                if (!unknown && !clean_unknown) || ready.is_some() {
                    clean = Self::clean_prefix_of(rpre, &held, &selection);
                    break p;
                }
                plan.wait_progress(seen);
            };
            phase("prefix chosen");
        }
        let image_clean = if validated {
            vec![true; pre.len()]
        } else if plan.is_some() {
            (0..pre.len()).map(|i| i < prefix).collect()
        } else {
            with_dependents(rpre, &mut image_dirty);
            if base.is_some() {
                let at: FxHashMap<_, usize> = rpre.iter().enumerate().map(|(j, c)| (c.key(), j)).collect();
                pre.iter().map(|c| at.get(&c.key()).is_some_and(|&j| !image_dirty[j])).collect()
            } else {
                image_dirty.into_iter().map(|d| !d).collect()
            }
        };
        why = "a kept crate changed since the collected image";
        if moved.iter().take(prefix).any(|m| *m) { return None; }
        why = "late inputs changed (crate ledger)";
        let present = graph.crates.iter().map(|((name, _, _), _)| name.clone()).collect();
        let missing: Vec<_> = (0..prefix).filter(|&i| ledgers[i].is_none()).collect();
        let read = map_crates(missing.len(), |j| validate_and_read_ledger(&stores[missing[j]], &present, &late));
        for (i, ledger) in missing.into_iter().zip(read) {
            detail = graph.crates[i].0.0.clone();
            ledgers[i] = Some(ledger?);
        }
        why = "front ledger replay";
        for (i, ledger) in ledgers[..prefix].iter().enumerate() {
            detail = graph.crates[i].0.0.clone();
            replay_parsed_ledger(ledger.as_ref()?)?;
        }
        detail.clear();
        phase("ledger replayed");
        prog.front_graph = Some(GraphRecipe { base: base.is_some().then_some(graph.identity), ..self.recipe(pre) });
        on_phase("definitions");
        let image_defs = prog.defs.len();
        let mut kept = None;
        if prefix != pre.len() {
            why = "retain prefix";
            let first = prog.retain_collected_prefix(prefix)?;
            kept = Some((prefix, first));
            phase("Program prefix retained");
            tcx.retain_collected_prefix(first);
            phase("Tcx prefix retained");
            if session.options.verbose { eprintln!("relax collected: retained {} crates; rebuilding {} changed/dependent crates", prefix, pre.len() - prefix); }
            // the crates loaded after them find these as their dependencies (full_deps)
            *self.retained.lock().unwrap() = graph.crates[..prefix].iter().map(|((name, _, _), fp)| (name.clone(), *fp)).collect();
            *self.retained_proc.lock().unwrap() = graph.crates[..prefix].iter().enumerate().filter(|(k, _)| prog.crates.get(*k).is_some_and(|c| c.proc_macro))
                .map(|(_, ((name, _, _), fp))| (name.clone(), *fp)).collect();
        }
        if let Some(plan) = plan {
            self.pending_plan.lock().unwrap().take();
            // Parsing the remaining crates reuses these exact source snapshots,
            // lowerings and full-graph selection (including retained dependencies).
            why = "demand contexts";
            {
                // the retained crates' prescans go once the plan no longer reads them
                let mut r = release_after.lock().unwrap_or_else(|e| e.into_inner());
                if plan.ready().is_some() { for context in &plan.contexts()[..prefix] { context.release_prescan(); } } else { *r = Some(prefix); }
            }
            prog.sources = plan.contexts().first()?.sources().clone();
            prog.demand_plan = Some(plan);
        }
        if image.len() >= 8 {
            let bytes = image.bytes(7, 7)?;
            if !bytes.is_empty() {
                let mut extras: Vec<(u128, Option<u128>)> = crate::crate_image::decode(bytes)?;
                if kept.is_none() {
                    if extras.len() != prog.crates.len() { return None; }
                    let _ = prog.boot_check_extras.set(extras);
                } else if extras.len() >= prog.crates.len() {
                    extras.truncate(prog.crates.len());
                    let _ = prog.boot_check_extras_prefix.set(extras);
                }
            }
        }
        if image.len() >= 9 {
            let bytes = image.bytes(8, 8)?;
            if !bytes.is_empty() {
                let mut facts: Vec<(u128, Vec<u8>)> = crate::crate_image::decode(bytes)?;
                if facts.len() >= prog.crates.len() {
                    facts.truncate(prog.crates.len());
                    *prog.boot_crate_facts.lock().unwrap() = facts;
                }
            }
        }
        let mut front_stores = stores;
        if let Some((prefix, _)) = kept { front_stores.truncate(prefix); }
        let cache = Some(CollectedCache {
            image_clean,
            indexes: indexes.filter(|_| kept.is_none()), stores: front_stores, definitions, fps: graph.crates.iter().map(|(_, fp)| *fp).collect(),
            ifaces: ifaces.iter().map(|k| k.get()).collect(),
            defs: if kept.is_some() { image_defs } else { prog.defs.len() }, files: prog.files.len(), kept,
            late_hashes: Arc::new(late.lock().unwrap().iter().filter_map(|(k, cell)| cell.get().map(|h| (k.clone(), *h))).collect()),
            front_ledgers_verified: vec![true; prefix],
        });
        phase("demand contexts");
        jit_obs().inc_crates_visited(graph.crates.len() as u64);
        jit_obs().inc_crates_deserialized(prog.crates.len() as u64);
        drop(cert);
        self.end_load();
        // the graph store this restore's graph replaced, which no run reads any more, goes now:
        // a check that restores everything ends before the cache opens (Cache::open_collected).
        // A hydration owes it instead
        if mode_from_env(&session.options) == Some(Mode::On) { retire_idle_graphs(&self.dir); }
        phase("restored");
        self.clean_prefix.store(clean, std::sync::atomic::Ordering::Relaxed);
        if session.options.verbose {
            eprintln!("relax collected: restored {} crates, {} definitions, {} types", prog.crates.len(), prog.defs.len(), tcx.tys.len());
        }
        Some((prog, tcx, cache))
        })();
        restored.ok_or_else(|| {
            let why = if detail.is_empty() { why.to_string() } else { format!("{why} ({detail})") };
            if crate::preload::trace() || session.runtime.profile {
                eprintln!("relax collected: not restored: {}; demand plan retained={}", why, self.pending_plan.lock().unwrap().is_some());
            }
            why
        })
    }

}

/// Boot-time `Tcx` snapshot captured right after cold load (before body compilation interns
/// millions of post-boot inference/monomorphization types into `tcx.tys`). Reused by
/// `Encoder::capture_boot` whenever the program's declaration tables have not grown since boot,
/// keeping `collected_graph` compact (~235 MB instead of 1.2+ GB) while `settle_rebuild` and
/// `adopt_collected` top up any post-boot types in place.
#[derive(Clone)]
pub(super) struct CollectedBootTypes {
    shape: Shape,
    types: Arc<crate::image::Writer<'static>>,
}

/// What the collected encode reads of a Cache: `Cache::encoder` borrows the cache's own fields
/// (the owner's records), `CollectedInputs::encoder` an owned copy of them.
struct Encoder<'a> {
    mode: Mode,
    dir: &'a std::path::Path,
    fps: &'a [u128],
    iface_plain: &'a [u128],
    crate_path: &'a [PathBuf],
    crate_ident: &'a [u128],
    boot: Option<&'a CollectedBoot<'static>>,
    boot_types: Option<&'a CollectedBootTypes>,
    committed: bool,
    /// the definition tables the cache restored, with the definition count they were restored for
    mapped: Option<(&'a MappedDefinitions, usize)>,
    /// the graph the image is of when it is not the program's own (crates added at run time:
    /// CollectedInputs::with_added)
    recipe: Option<&'a GraphRecipe>,
}



/// The cache fields the collected encode reads, copied in one owner request: the settle rebuild
/// (jit settle_rebuild.rs) then encodes the program on its own thread under a front read. The
/// owner may `take()` the cache meanwhile.
pub(crate) struct CollectedInputs {
    mode: Mode,
    dir: PathBuf,
    fps: Vec<u128>,
    iface_plain: Vec<u128>,
    crate_path: Vec<PathBuf>,
    crate_ident: Vec<u128>,
    mapped: Option<(MappedDefinitions, usize)>,
    recipe: Option<GraphRecipe>,
    /// the run's record as the cache holds it (collected_record_inputs): its frozen boot
    /// snapshot, and whether this program's image is committed already
    boot: Option<CollectedBoot<'static>>,
    boot_types: Option<CollectedBootTypes>,
    committed: bool,
}

impl CollectedInputs {
    /// The run's collected record, as `Cache::encode_collected` makes it, off the owner thread
    /// (run.rs record_collected, under the caller's front read): Current when this program's
    /// image is committed, the frozen boot snapshot when the run has one, else the program
    /// captured now. The image owns its arrays: its store write needs no lock.
    pub(crate) fn encode_record(&self, prog: &Program, tcx: &Tcx, stop: &(dyn Fn() -> bool + Sync)) -> CollectedRecord<'static> {
        self.encoder().encode_as(prog, tcx, stop, false, |boot| boot.into_owned(stop))
    }

    /// Whether the definition tables are done before `stop` ends them.
    #[cfg(test)]
    pub(super) fn keys_definitions(&self, prog: &Program, tcx: &Tcx, stop: &(dyn Fn() -> bool + Sync)) -> bool {
        Encoder::definitions(None, &self.crate_ident, prog, tcx, stop, &AtomicBool::new(false)).is_some()
    }

    fn encoder(&self) -> Encoder<'_> {
        Encoder { mode: self.mode, dir: &self.dir, fps: &self.fps, iface_plain: &self.iface_plain,
            crate_path: &self.crate_path, crate_ident: &self.crate_ident, boot: self.boot.as_ref(), boot_types: self.boot_types.as_ref(), committed: self.committed,
            mapped: self.mapped.as_ref().map(|(m, n)| (m, *n)), recipe: None }
    }

    /// Keep a runtime addition out of the boot image. Capture under a worker's
    /// front read, then move the owned image into the cache at publication.
    pub(crate) fn freeze_boot(&self, prog: &Program, tcx: &Tcx) -> impl FnOnce(&mut Cache) {
        let boot = self.encoder().capture_boot(prog, tcx, &|| false, &mut "recipe").and_then(|b| b.into_owned(&|| false));
        move |cache| {
            if !cache.collected_committed && cache.collected_boot.is_none() { cache.collected_boot = boot; }
        }
    }

    /// The crate count a record of these inputs covers (verbose).
    pub(crate) fn crates(&self, prog: &Program) -> usize {
        self.boot.as_ref().map_or(prog.crates.len(), |boot| boot.recipe.crates.len())
    }

    /// `encode_record` under the caller's front read, with the shape guard: the program's tables
    /// and the type context's declarations change only under the front write, so the read holds
    /// them while the image copies them. A count that differs after the copy means a table
    /// changed without it: the image is dropped (Err says what changed) and nothing is written.
    /// The interners (types, late names) grow under a shared reference and are not compared:
    /// each is encoded after everything that can name it.
    pub(crate) fn capture(&self, prog: &Program, tcx: &Tcx, stop: &(dyn Fn() -> bool + Sync)) -> Result<CollectedRecord<'static>, String> {
        let before = Shape::of(prog, tcx);
        let record = self.encode_record(prog, tcx, stop);
        #[allow(unused_mut)]
        let mut after = Shape::of(prog, tcx);
        // (a test's definition added without the front write)
        #[cfg(test)]
        if SHAPE_CHANGED.with(|c| c.take()) { after.0[0] += 1; }
        if before != after {
            return Err(format!("the program changed without the front write while it was captured: {before:?} -> {after:?}"));
        }
        Ok(record)
    }
}

#[cfg(test)]
thread_local! {
    /// (tests) the next capture finds a definition added while it ran
    pub(super) static SHAPE_CHANGED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The table counts a capture compares (CollectedInputs::capture): definitions, files, crates,
/// modules, imports, impls, traits, variants, symbols; the type context's ADTs, impl selves, impl
/// traits and trait impls.
#[derive(PartialEq, Debug, Clone)]
struct Shape([usize; 13]);

impl Shape {
    fn of(prog: &Program, tcx: &Tcx) -> Shape {
        Shape([prog.defs.len(), prog.files.len(), prog.crates.len(), prog.mods.len(), prog.imports.len(), prog.impls.len(),
            prog.traits.len(), prog.variants.len(), prog.syms.len(), tcx.adts.len(), tcx.impls.len(), tcx.impls.iter().filter(|(_, r)| r.trait_def().is_some()).count(),
            tcx.trait_impls.len()])
    }
}

impl CollectedInputs {

    /// The collected image of the program as it is now: neither a committed mark nor a frozen
    /// boot snapshot short-circuits it, so the image covers every type, definition and file
    /// added since the first encode (the settle rebuild restores from it, and compares the counts).
    /// It borrows the program's arrays: commit it while the caller's front read holds them.
    pub(crate) fn encode_now<'p>(&self, prog: &'p Program, tcx: &'p Tcx, stop: &(dyn Fn() -> bool + Sync)) -> CollectedRecord<'p> {
        Encoder { mode: self.mode, dir: &self.dir, fps: &self.fps, iface_plain: &self.iface_plain,
            crate_path: &self.crate_path, crate_ident: &self.crate_ident, boot: None, boot_types: None, committed: false,
            mapped: self.mapped.as_ref().map(|(m, n)| (m, *n)), recipe: self.recipe.as_ref() }
            .encode_as(prog, tcx, stop, true, Some)
    }

    /// These inputs for a program whose crates from `boot` on were added at run time
    /// (modules::add_crates: an app domain's), described by `pre`: the image covers them too.
    /// Their fingerprints and interfaces are computed as a boot's (from their files only), their
    /// stores and the graph of `pre` written (record_added_crates). The cache's own tables stay
    /// the boot's (the crate identities: definition keys are the ones it computes). Under the
    /// caller's front read.
    pub(crate) fn with_added(&self, prog: &Program, pre: &[crate::preload::PreCrate], boot: usize) -> Result<CollectedInputs, String> {
        // A domain's registration extends the open cache over its crates (Cache::extend_crates):
        // the boot's crates lead its tables, and only that prefix is taken as the boot's. The
        // crate identities stay whole: a fresh open over the grown program makes the same ones.
        if self.fps.len() < boot || self.iface_plain.len() < boot || self.crate_path.len() < boot
            || pre.len() != prog.crates.len() || boot > pre.len() {
            return Err("the cache does not describe the boot's crates".into());
        }
        let fps = crate::stable::crate_fingerprints_from(prog, &self.fps[..boot]);
        let want: Vec<usize> = (0..prog.files.len()).filter(|&f| prog.file_crate.get(f).is_some_and(|&k| k as usize >= boot)).collect();
        let mut digests = vec![None; prog.files.len()];
        super::items::file_digests_of(prog, &want, &mut digests);
        let iface_plain = super::items::crate_ifaces_from(prog, &fps, &digests, &self.iface_plain[..boot]);
        let recipe = GraphRecipe::new(pre);
        let fps = record_added_crates(prog, &self.dir, &GraphRecipe::new(&pre[..boot]), &recipe, &fps)?;
        let crate_path = self.crate_path[..boot].iter().cloned().chain((boot..pre.len())
            .map(|ci| self.dir.join(front_store_name(&prog.session.options, &pre[ci].name, fps[ci])))).collect();
        Ok(CollectedInputs { mode: self.mode, dir: self.dir.clone(), fps, iface_plain, crate_path, crate_ident: self.crate_ident.clone(),
            mapped: self.mapped.clone(), recipe: Some(recipe), boot: None, boot_types: None, committed: false })
    }
}

impl Cache {
    pub(crate) fn collected_inputs(&self) -> CollectedInputs {
        CollectedInputs { mode: self.mode, dir: self.dir.clone(), fps: self.fps.clone(), iface_plain: self.iface_plain.clone(),
            crate_path: self.crate_path.clone(), crate_ident: self.crate_ident.clone(),
            mapped: self.mapped_definitions.clone().map(|m| (m, self.crate_defs_n)), recipe: None, boot: None, boot_types: None, committed: false }
    }

    pub(crate) fn boot_inputs(&self) -> Option<CollectedInputs> {
        (!self.collected_committed && self.collected_boot.is_none() && self.mode != Mode::ReadOnly)
            .then(|| self.collected_record_inputs())
    }

    /// `collected_inputs` with the run's record state (its frozen boot snapshot, its commit), for
    /// the collected record made off the owner thread (CollectedInputs::encode_record).
    pub(crate) fn collected_record_inputs(&self) -> CollectedInputs {
        CollectedInputs { boot: self.collected_boot.clone(), boot_types: self.collected_boot_types.clone(), committed: self.collected_committed, ..self.collected_inputs() }
    }

    fn encoder(&self) -> Encoder<'_> {
        Encoder { mode: self.mode, dir: &self.dir, fps: &self.fps, iface_plain: &self.iface_plain,
            crate_path: &self.crate_path, crate_ident: &self.crate_ident, boot: self.collected_boot.as_ref(),
            boot_types: self.collected_boot_types.as_ref(),
            committed: self.collected_committed, mapped: self.mapped_definitions.as_ref().map(|m| (m, self.crate_defs_n)), recipe: None }
    }

    /// Captures the boot-time `Tcx` right after a cold load, before body compilation populates
    /// `tcx.tys` with millions of post-boot inference/monomorphization types. Kept until
    /// `finish_collected` drops it off the owner thread.
    pub(crate) fn preserve_collected_boot_types(&mut self, prog: &Program, tcx: &Tcx) {
        if self.collected_committed || self.collected_boot.is_some() || self.collected_boot_types.is_some()
            || self.mode == Mode::ReadOnly || prog.has_edit_versions() { return; }
        let started = std::time::Instant::now();
        let Some(mut w) = tcx.collected_writer_with(&|| false) else { return };
        if w.share_equal_sections(&|| false).is_none() { return; }
        let Some(owned) = w.into_owned(&|| false) else { return };
        let len = owned.len();
        self.collected_boot_types = Some(CollectedBootTypes { shape: Shape::of(prog, tcx), types: Arc::new(owned) });
        if crate::preload::trace() {
            eprintln!("relax collected: boot Tcx snapshot {} types, {} bytes in {:.1} ms", tcx.tys.len(), len, started.elapsed().as_secs_f64() * 1e3);
        }
    }


    /// Both the unit and front-end write locks are held. This only encodes metadata:
    /// crate stores, the graph certificate and the collected store are still published
    /// by the ordinary post-present/exit writer. Repeated module loads reuse the snapshot.
    pub(crate) fn preserve_collected_boot(&mut self, prog: &Program, tcx: &Tcx) {
        if self.collected_committed || self.collected_boot.is_some() || self.mode == Mode::ReadOnly { return; }
        let started = std::time::Instant::now();
        let mut why = "recipe";
        self.collected_boot = self.encoder().capture_boot(prog, tcx, &|| false, &mut why).and_then(|boot| boot.into_owned(&|| false));
        if crate::preload::trace() {
            match &self.collected_boot {
                Some(boot) => eprintln!("relax collected: boot snapshot {} crates, {} definitions, {} types, {} files, {} bytes in {:.1} ms",
                    boot.recipe.crates.len(), prog.defs.len(), tcx.tys.len(), boot.files.len(),
                    boot.program.len() + boot.types.len() + boot.definitions.len(), started.elapsed().as_secs_f64() * 1e3),
                None => eprintln!("relax collected: boot snapshot unavailable: {}", why),
            }
        }
    }

    pub(crate) fn collected_crates(&self, prog: &Program) -> usize {
        self.collected_boot.as_ref().map_or(prog.crates.len(), |boot| boot.recipe.crates.len())
    }

    pub(super) fn restore_collected_definitions(&mut self, prog: &Program, bytes: &'static [u8]) -> bool {
        let Some(mapped) = MappedDefinitions::read(bytes, prog.defs.len(), prog.crates.len(), None) else { return false; };
        self.mapped_definitions = Some(mapped);
        self.crate_defs_n = prog.defs.len();
        true
    }

    /// A partial restore's definition tables: those of the `crates` crates it kept, for their
    /// definitions below `defs` (an image of `image_defs` definitions and `image_crates` crates).
    pub(super) fn restore_kept_definitions(&mut self, prog: &Program, bytes: &'static [u8], image_defs: usize, image_crates: usize, crates: usize, defs: usize) -> bool {
        let Some(mapped) = MappedDefinitions::read(bytes, image_defs, image_crates, Some((crates, defs))) else { return false; };
        self.mapped_definitions = Some(mapped);
        self.crate_defs_n = prog.defs.len();
        true
    }

    /// Seal a target-only unit before checking bodies can extend its tables.
    /// Its own cache slot must stay empty for target snapshot generation.
    pub fn record_target_front(unit: &Unit, root: PathBuf, manifest_root: u32) -> Result<(), String> {
        if !unit.cache_target_only || unit.cache.is_some() || !unit.prog.record_front
            || crate::codegen_id::front_id() != crate::codegen_id::FRONT_ID_FULL {
            return Err("target front requires a fresh, layout-compatible cache-only unit".into());
        }
        let mut cache = Self::open_in_collected_with_manifest(unit, Mode::On, root, None, manifest_root)?;
        cache.record_collected_checked(&unit.prog, &unit.tcx)
    }

    /// Called with compilation quiescent. Never performs collection or forces a lazy query.
    /// Per-crate file images are flushed first, then the complete graph is committed last.
    pub fn record_collected(&mut self, prog: &Program, tcx: &Tcx) -> Option<()> {
        self.record_collected_checked(prog, tcx).ok()
    }

    /// Record the collected front, reporting the stage that prevented a durable image.
    pub fn record_collected_checked(&mut self, prog: &Program, tcx: &Tcx) -> Result<(), String> {
        // Committed under the caller's quiescence: the image borrows the program's arrays.
        if let Some((dest, payload)) = self.encoder().encode_as_checked(prog, tcx, &|| false, false, Some)? {
            let report = prog.session.options.verbose.then(|| self.collected_crates(prog));
            Self::commit_collected_checked(report, dest, payload, &|| false)?;
        }
        drop(self.finish_collected());
        Ok(())
    }

    /// Mark success before taking the snapshot: later runtime modules must never cause
    /// its boot-only state to be recaptured. The caller drops these bytes outside locks.
    pub(crate) fn finish_collected(&mut self) -> impl Send + 'static {
        self.collected_committed = true;
        (self.collected_boot.take(), self.collected_boot_types.take())
    }

    /// The collected program's image, encoded under the unit and front-end locks (the caller's).
    /// `stop` is asked between parts and every 1024 definitions: when it says yes (a program
    /// request waits for the owner) the encode is dropped and Yielded comes back, so the record
    /// never holds a frame or a live edit up; the caller retries later. The image owns its arrays: the
    /// store write (commit_collected) needs no lock.
    pub fn encode_collected(&self, prog: &Program, tcx: &Tcx, stop: &(dyn Fn() -> bool + Sync)) -> CollectedRecord<'static> {
        self.encoder().encode_as(prog, tcx, stop, false, |boot| boot.into_owned(stop))
    }
}

impl Encoder<'_> {
    fn capture_boot<'p>(&self, prog: &'p Program, tcx: &'p Tcx, stop: &(dyn Fn() -> bool + Sync), why: &mut &'static str) -> Option<CollectedBoot<'p>> {
        // a live edit's versions (a refused or undone one's too, with their definitions) are in
        // the tables: they are no boot's (a boot captured before them still is: preserve_collected_boot)
        *why = "the program holds a live edit's file versions";
        if prog.has_edit_versions() { return None; }
        *why = "the program has errors";
        if !prog.errors.is_empty() { return None; }
        *why = "recipe";
        let recipe = self.recipe.or(prog.front_graph.as_ref())?;
        if recipe.crates.len() != prog.crates.len() || recipe.crates.iter().zip(&prog.crates)
            .any(|(key, c)| crate::preload::crate_key(prog.syms.str(c.name), c.root_path(), &c.cfg) != *key) { return None; }
        let mut parts = Parts::new();
        *why = "Tcx";
        crate::run::yield_section("collected Tcx");
        let types = match self.boot_types.filter(|bt| bt.shape == Shape::of(prog, tcx)) {
            Some(bt) => bt.types.clone(),
            None => {
                let mut types = tcx.collected_writer_with(stop)?;
                types.share_equal_sections(stop)?;
                Arc::new(types)
            }
        };
        parts.lap("Tcx", &types);
        // keying interns erased types: after the Tcx's tables, beside the Program's
        let stopped = AtomicBool::new(false);
        let (program, definitions) = crate::pool::scope(|scope| {
            let (mapped, crate_ident, stopped) = (self.mapped, self.crate_ident, &stopped);
            let definitions = scope.spawn(move || Self::definitions(mapped, crate_ident, prog, tcx, stop, stopped));
            let program = (|| {
                if stop() { return None; }
                *why = "Program";
                crate::run::yield_section("collected Program");
                let mut program = prog.collected_writer_with(stop)?;
                program.share_equal_sections(stop)?;
                parts.lap("Program", &program);
                (!stop()).then_some(program)
            })();
            if program.is_none() { stopped.store(true, Ordering::Relaxed); }
            Some((Arc::new(program?), Arc::new(definitions.join().unwrap()?)))
        })?;
        parts.lap("definitions", &definitions);
        if stop() { return None; }
        *why = "interfaces";
        if self.iface_plain.len() != recipe.crates.len() { return None; }
        crate::run::yield_section("collected files");
        let interfaces = self.iface_plain.iter().map(|&k| MappedKey::new(k)).collect();
        let files = prog.files.iter().enumerate().map(|(f, file)| {
            let path = prog.file_paths.get(f)?;
            Some((*prog.file_crate.get(f)?, path.clone(), file.source_hash(path), file.src_len))
        }).collect::<Option<Vec<_>>>()?;
        let check_extras = prog.boot_check_extras.get().filter(|v| v.len() == prog.crates.len())
            .map(crate::crate_image::encode).unwrap_or_default();
        let crate_facts = {
            let guard = prog.boot_crate_facts.lock().unwrap();
            if guard.len() == prog.crates.len() && guard.iter().any(|(_, b)| !b.is_empty()) {
                crate::crate_image::encode(&*guard)
            } else {
                Vec::new()
            }
        };
        Some(CollectedBoot { recipe: recipe.clone(), program, types, definitions, files, interfaces, check_extras, crate_facts })
    }

    /// The definition tables, keyed on pool workers in blocks (each with its own memos). The
    /// workers ask `stop` themselves: the Program written beside them can be done long before.
    fn definitions(mapped: Option<(&MappedDefinitions, usize)>, crate_ident: &[u128], prog: &Program, tcx: &Tcx,
        stop: &(dyn Fn() -> bool + Sync), stopped: &AtomicBool) -> Option<crate::image::Writer<'static>> {
        const BLOCK: usize = 4096;
        let stopping = || stopped.load(Ordering::Relaxed) || stop() && { stopped.store(true, Ordering::Relaxed); true };
        // The keys the cache restored hold while the program has the definitions they were
        // restored for (Cache::def_key): taken as they are below `dk` (a partial restore's kept
        // definitions); only the definitions after them are keyed here.
        let reuse = mapped.filter(|(m, n)| *n == prog.defs.len() && m.keys.len() <= prog.defs.len()).map(|(m, _)| m);
        let dk = reuse.map_or(0, |m| m.defs());
        let mut keys: Vec<MappedKey> = Vec::with_capacity(prog.defs.len());
        if let Some(m) = reuse { keys.extend_from_slice(&m.keys[..dk]); }
        let blocks = super::items::interface_pass_until((prog.defs.len() - dk).div_ceil(BLOCK), stopped, |b| {
            let (mut memo, mut files) = (FxHashMap::default(), FxHashMap::default());
            let from = dk + b * BLOCK;
            (from..prog.defs.len().min(from + BLOCK)).map_while(|i| ((i - from) % 128 != 0 || !stopping())
                .then(|| MappedKey::new(def_key_in(prog, tcx, crate_ident, &mut memo, &mut files, DefId(i as u32))))).collect::<Vec<_>>()
        });
        if stopping() { return None; }
        for block in blocks { keys.extend(block); }
        MappedDefinitions::write(&keys, prog.crates.len(), |d| prog.def(d).krate, &stopping)
    }

    /// `keep`: what a boot captured now becomes before the image takes it (CollectedBoot::into_owned
    /// for an image that outlives the program's locks; as it is for one committed under them).
    /// None: it stopped for `stop`.
    fn encode_as<'p, 'b>(&self, prog: &'p Program, tcx: &'p Tcx, stop: &(dyn Fn() -> bool + Sync), fresh: bool,
        keep: impl FnOnce(CollectedBoot<'p>) -> Option<CollectedBoot<'b>>) -> CollectedRecord<'b> {
        match self.encode_as_checked(prog, tcx, stop, fresh, keep) {
            Ok(Some((dest, image))) => CollectedRecord::Ready(dest, image),
            Ok(None) => CollectedRecord::Current,
            Err(why) if why == "yielded" => CollectedRecord::Yielded,
            Err(why) => {
                if prog.session.options.verbose || crate::preload::trace() {
                    eprintln!("relax collected: not recorded: {} (errors {})", why, prog.errors.len());
                }
                CollectedRecord::Failed
            }
        }
    }

    /// A current image needs no write. Otherwise return its destination and sections.
    fn encode_as_checked<'p, 'b>(&self, prog: &'p Program, tcx: &'p Tcx, stop: &(dyn Fn() -> bool + Sync), fresh: bool,
        keep: impl FnOnce(CollectedBoot<'p>) -> Option<CollectedBoot<'b>>) -> Result<Option<(CollectedDest, crate::image::Writer<'b>)>, String> {
        if self.mode == Mode::ReadOnly { return Err("readonly".into()); }
        if self.committed && !fresh { return Ok(None); }
        let frozen = self.boot.filter(|_| !fresh);
        let recipe = frozen.map(|boot| &boot.recipe).or(self.recipe).or(prog.front_graph.as_ref()).ok_or("recipe")?;
        let graph = read_front_graph(self.dir, recipe.identity).ok_or("graph certificate")?;
        // the recipe's crates lead the cache's tables: those an app domain added since (the
        // cache took them on: register_for_domain) are no part of a boot frozen before them
        let (fps, crate_path) = (self.fps.get(..recipe.crates.len()).unwrap_or(self.fps), self.crate_path.get(..recipe.crates.len()).unwrap_or(self.crate_path));
        if graph.crates.iter().map(|(key, _)| key).ne(recipe.crates.iter())
            || graph.crates.iter().map(|(_, fp)| fp).ne(fps.iter()) {
            return Err(fingerprint_refusal(&graph, &recipe.crates, fps));
        }
        let captured;
        let boot: &CollectedBoot<'b> = match frozen {
            Some(boot) => boot,
            None => {
                let mut why = "recipe";
                let boot = self.capture_boot(prog, tcx, stop, &mut why)
                    .ok_or_else(|| if stop() { "yielded" } else { why })?;
                crate::run::yield_section("collected copy");
                captured = keep(boot).ok_or("yielded")?;
                &captured
            }
        };
        if stop() { return Err("yielded".into()); }
        crate::run::yield_section("collected image");
        let mut image = crate::image::Writer::default();
        image.add_bytes(0, graph.fingerprint.to_le_bytes().to_vec());
        image.add_image(1, boot.program.clone()); image.add_image(2, boot.types.clone());
        image.add_image(3, boot.definitions.clone());
        image.add_bytes(4, MappedIndexes::record(self.dir, crate_path, &boot.files).map_err(|detail| format!("index snapshot: {detail}"))?);
        image.add_owned(5, &boot.interfaces);
        // each crate's fingerprint: a restore after the graph moved on keeps the crates it holds
        // as they are (restore_collected)
        let fps: Vec<MappedKey> = graph.crates.iter().map(|(_, fp)| MappedKey::new(*fp)).collect();
        image.add_owned(6, &fps);
        if !boot.check_extras.is_empty() || !boot.crate_facts.is_empty() {
            image.add_owned(7, &boot.check_extras);
        }
        if !boot.crate_facts.is_empty() {
            image.add_owned(8, &boot.crate_facts);
        }
        if stop() { return Err("yielded".into()); }
        let payload = image;
        let dest = path(self.dir, recipe.identity);
        let options = crate::crate_image::parse_options(&prog.session.options);
        let stores = graph.crates.iter().map(|(key, fp)| format!("{}\n", front_store_name_with(options, &key.0, *fp))).collect();
        Ok(Some((CollectedDest { dest, key: key(recipe.identity), recipe: recipe.clone(), stores }, payload)))
    }
}

impl Cache {
    /// `report`: the crate count to print (verbose). `stop` is asked every few MB of the image
    /// (its write holds the caller's locks when it borrows the program): yes drops the write
    /// and None comes back. The entry as the store now holds it.
    pub fn commit_collected(report: Option<usize>, dest: CollectedDest, payload: crate::image::Writer<'_>, stop: &dyn Fn() -> bool) -> Option<CollectedWritten> {
        Self::commit_collected_checked(report, dest, payload, stop).map_err(|e| {
            if report.is_some() || crate::preload::trace() { eprintln!("relax collected: not recorded: {e}"); }
        }).ok()
    }

    fn commit_collected_checked(report: Option<usize>, CollectedDest { dest, key, recipe, stores }: CollectedDest, payload: crate::image::Writer<'_>, stop: &dyn Fn() -> bool) -> Result<CollectedWritten, String> {
        front_run::commit_marks(&front_run::run_marks()).map_err(|e| format!("commit_marks: {e}"))?;
        // The image streams from its sections twice, for the sum and into the store: neither
        // pass assembles it.
        let (len, sum) = crate::store::entry_sum(&CollectedEntry { key, payload: &payload, stop }).ok_or("entry_sum")?;
        let written = CollectedWritten { dest: dest.clone(), key, len, sum };
        // the next start of these crates loads in this order (load_order)
        // (and a graph store this one replaced, which nothing reads any more, goes: retire_idle_graphs)
        let order = |written| { if let Some(dir) = dest.parent() { write_front_order(dir, &recipe); retire_idle_graphs(dir); } Ok(written) };
        let names_key = demand_stores_key(recipe.identity);
        if let Some(current) = legacy_mapped(Store::open(&dest)).filter(|s| s.matches_sum(key, KIND_COLLECTED, len, sum)) {
            if current.get(names_key).is_some_and(|(kind, bytes)|
                kind == KIND_DEMAND_STORES && bytes.as_ref() == stores.as_bytes()) {
                return order(written);
            }
        } else {
            legacy_written(crate::store::append(&dest, vec![CollectedEntry { key, payload: &payload, stop }], true))
                .map_err(|e| format!("store::append: {e}"))?;
        }
        // A retry also repairs a missing list when the image itself was already committed.
        let named = NewEntry { key: names_key, kind: KIND_DEMAND_STORES, payload: stores.into_bytes() };
        legacy_written(crate::store::append(&dest, vec![named], false)).map_err(|e| format!("store::append: {e}"))?;
        if let Some(n) = report { eprintln!("relax collected: recorded {} crates", n); }
        order(written)
    }

    /// The running program's collected tables become views of the image this run wrote
    /// (`written`): a cold run holds what a warm restore would map. Tables that were mutated
    /// since the image was encoded stay as they are. The freed heap tables go to `retired`
    /// (drop them outside the compiler locks); `note` hears each table's outcome. Both the
    /// unit and the front-end write locks are held. None: the image on disk is not the one
    /// written (or unreadable), nothing was changed.
    pub(crate) fn adopt_collected(&self, prog: &mut Program, tcx: &mut Tcx, written: &CollectedWritten,
        retired: &mut Vec<Box<dyn Send>>, mut note: impl FnMut(&'static str, crate::collected::Adopt)) -> Option<()> {
        let st = Arc::new(legacy_mapped(Store::open(&written.dest))?);
        let at = st.index.binary_search_by(|e| { let k = e.key; k.cmp(&written.key) }).ok()?;
        let ix = st.index[at];
        if { ix.len } != written.len || { ix.sum } != written.sum || { ix.kind } != KIND_COLLECTED { return None; }
        let (_, bytes) = legacy_read(st.get_mapped_at(at, written.key))?;
        // the mapping is pinned for the rest of the process: the tables point into it
        pin_front(&st);
        let bytes: &'static [u8] = unsafe { std::slice::from_raw_parts(bytes.as_ptr(), bytes.len()) };
        let image = crate::image::Reader::new(bytes)?;
        if !matches!(image.len(), 7 | 8 | 9) { return None; }
        let (program, types) = (image.bytes(1, 1)?, image.bytes(2, 2)?);
        prog.adopt_collected(program, retired, &mut note)?;
        tcx.adopt_collected(types, retired, &mut note)?;
        Some(())
    }
}

/// The collected store entry a run wrote: where, and its length and checksum there.
#[derive(Clone)]
pub struct CollectedWritten {
    dest: PathBuf,
    key: u128,
    len: u32,
    sum: u64,
}

/// Where a collected image goes, and the graph recipe whose load order it is recorded in.
pub struct CollectedDest {
    dest: PathBuf,
    key: u128,
    recipe: GraphRecipe,
    /// the crate stores the image's files are in, one name per line
    stores: String,
}

/// `'p`: what the image borrows (`'static`: nothing; else commit it under the program's locks).
pub enum CollectedRecord<'p> {
    /// encoded; commit_collected writes it
    Ready(CollectedDest, crate::image::Writer<'p>),
    /// the store already holds this exact image
    Current,
    /// stopped for a waiting request: try again later
    Yielded,
    Failed,
}

const DEFS_MAGIC: u32 = 0x4445_4653;
const DEFS_VERSION: u32 = 2;
const MAX_DEF_BUCKETS: usize = 4096;

/// The top bits of the full key select one of `count` power-of-two buckets.
fn definition_bucket(high_word: u64, count: usize) -> usize {
    (high_word >> (u64::BITS - count.trailing_zeros())) as usize
}

/// Rows a pass over the definitions takes between two asks whether to stop.
const STOP_ROWS: usize = 4096;

/// `rows` in order, for a total order in which equal rows are the same. None once `stop` says so:
/// it is asked before every sorted run and every STOP_ROWS merged rows.
fn sort_until<T: Ord + Copy>(mut rows: Vec<T>, stop: &dyn Fn() -> bool) -> Option<Vec<T>> {
    const RUN: usize = 4 * STOP_ROWS;
    for run in rows.chunks_mut(RUN) {
        if stop() { return None; }
        run.sort_unstable();
    }
    let (mut width, mut merged) = (RUN, Vec::new());
    while width < rows.len() {
        merged.clear();
        merged.reserve_exact(rows.len());
        for pair in rows.chunks(2 * width) {
            let (mut a, mut b) = pair.split_at(width.min(pair.len()));
            for _ in 0..pair.len() {
                if merged.len() % STOP_ROWS == 0 && stop() { return None; }
                let least = if b.is_empty() || a.first().is_some_and(|a| *a <= b[0]) { &mut a } else { &mut b };
                merged.push(least[0]);
                *least = &least[1..];
            }
        }
        std::mem::swap(&mut rows, &mut merged);
        width *= 2;
    }
    Some(rows)
}

/// Tables covered by the collected store checksum and input certificate. The per-crate
/// section directory, bucket offsets, definition IDs and keys all stay in the mapped image.
#[derive(Clone)]
pub(super) struct MappedDefinitions {
    crates: Arc<[(&'static [u32], &'static [u32])]>,
    keys: &'static [MappedKey],
    /// a partial restore's: the tables hold for the definitions below `.1` of the first `.0`
    /// crates only (the others go by the maps the cache builds)
    kept: Option<(usize, usize)>,
}
impl MappedDefinitions {
    fn write(keys: &[MappedKey], crates: usize, krate: impl Fn(DefId) -> u32, stop: &dyn Fn() -> bool) -> Option<crate::image::Writer<'static>> {
        let mut maps: Vec<Vec<(u128, u32)>> = vec![Vec::new(); crates];
        for (i, key) in keys.iter().enumerate() {
            if i % STOP_ROWS == STOP_ROWS - 1 && stop() { return None; }
            maps[krate(DefId(i as u32)) as usize].push((key.get(), i as u32));
        }
        let mut image = crate::image::Writer::default();
        image.add(0, &[DEFS_MAGIC, DEFS_VERSION]);
        image.add_owned(1, keys);
        for (c, map) in maps.into_iter().enumerate() {
            let map = sort_until(map, stop)?;
            let unique = |i: usize| (i == 0 || map[i - 1].0 != map[i].0) && map.get(i + 1).is_none_or(|n| n.0 != map[i].0);
            let mut defs: Vec<u32> = Vec::new();
            for i in 0..map.len() {
                if i % STOP_ROWS == 0 && stop() { return None; }
                if unique(i) { defs.push(map[i].1); }
            }
            let mut buckets = Vec::new();
            if defs.len() >= 256 {
                let count = (defs.len() / 8).next_power_of_two().clamp(16, MAX_DEF_BUCKETS);
                buckets.reserve_exact(count + 1);
                for (i, &d) in defs.iter().enumerate() {
                    if i % STOP_ROWS == 0 && stop() { return None; }
                    // IDs are sorted by key. Empty buckets start at the next occupied bucket.
                    let bucket = definition_bucket(keys[d as usize].hi, count);
                    buckets.resize(bucket + 1, i as u32);
                }
                buckets.resize(count + 1, defs.len() as u32);
            }
            let section = 2 + c as u32 * 2;
            image.add_owned(section, &defs);
            image.add_owned(section + 1, &buckets);
        }
        Some(image)
    }

    fn crate_tables(image: &crate::image::Reader, c: usize) -> Option<(&'static [u32], &'static [u32])> {
        let section = c.checked_add(1)?.checked_mul(2)?;
        Some((image.slice(section, section as u32)?, image.slice(section + 1, section as u32 + 1)?))
    }

    fn read(bytes: &'static [u8], defs: usize, crates: usize, kept: Option<(usize, usize)>) -> Option<Self> {
        let image = crate::image::Reader::new(bytes)?;
        if image.len() != crates.checked_mul(2)?.checked_add(2)? || image.slice::<u32>(0, 0)? != [DEFS_MAGIC, DEFS_VERSION] {
            return None;
        }
        let keys: &[MappedKey] = image.slice(1, 1)?;
        if keys.len() != defs { return None; }
        let mut tables = Vec::with_capacity(crates);
        for c in 0..crates {
            let (ds, buckets) = Self::crate_tables(&image, c)?;
            if let Some((&end, starts)) = buckets.split_last() {
                if !(16..=MAX_DEF_BUCKETS).contains(&starts.len()) || !starts.len().is_power_of_two()
                    || starts[0] != 0 || end as usize != ds.len() || !buckets.is_sorted() {
                    return None;
                }
            }
            tables.push((ds, buckets));
        }
        Some(Self { crates: tables.into(), keys, kept })
    }
    pub(super) fn partial(&self) -> bool { self.kept.is_some() }
    /// the definitions below this hold (all of them but in a partial restore)
    fn defs(&self) -> usize { self.kept.map_or(self.keys.len(), |(_, d)| d) }
    /// whether crate `c`'s table holds (its definitions below `defs()` are found there)
    pub(super) fn has_crate(&self, c: u32) -> bool { self.kept.is_none_or(|(n, _)| (c as usize) < n) }
    pub(super) fn key(&self, d: DefId) -> Option<u128> { if (d.0 as usize) < self.defs() { self.keys.get(d.0 as usize).map(|k| k.get()) } else { None } }
    /// None also for a definition past `defs()` (a kept crate's on-demand tail: its map has it)
    pub(super) fn definition(&self, c: u32, key: u128) -> Option<DefId> {
        if !self.has_crate(c) { return None; }
        let (ds, buckets) = *self.crates.get(c as usize)?;
        let (mut lo, mut hi) = if buckets.is_empty() {
            (0, ds.len())
        } else {
            let b = definition_bucket((key >> 64) as u64, buckets.len() - 1);
            (buckets[b] as usize, buckets[b + 1] as usize)
        };
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let d = ds[mid];
            match self.keys.get(d as usize)?.get().cmp(&key) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return ((d as usize) < self.defs()).then_some(DefId(d)),
            }
        }
        None
    }
}

/// `key`'s position in `keys` (sorted; definition keys are hashes, so evenly spread): a few
/// interpolation steps on the top 64 bits narrow the range, a binary search ends it -- ~4 probes
/// near the key instead of ~16 spread over the table (one per prelinked definition at the start).
fn find_key(keys: &[MappedKey], key: u128) -> Option<usize> {
    let (mut lo, mut hi) = (0usize, keys.len());
    let k = (key >> 64) as u64;
    for _ in 0..4 {
        if hi - lo <= 16 { break; }
        let a = (keys[lo].get() >> 64) as u64;
        let b = (keys[hi - 1].get() >> 64) as u64;
        if k < a || k > b { return None; }
        if a == b { break; }
        let g = lo + ((k - a) as u128 * (hi - 1 - lo) as u128 / (b - a) as u128) as usize;
        match keys[g].get().cmp(&key) {
            std::cmp::Ordering::Equal => return Some(g),
            std::cmp::Ordering::Less => lo = g + 1,
            std::cmp::Ordering::Greater => hi = g,
        }
    }
    keys[lo..hi].binary_search_by_key(&key, |k| k.get()).ok().map(|i| lo + i)
}

// The containing image/store guarantees 8-byte alignment, including on x86 where u128
// itself requires 16. Store the two words without padding and compare as an integer.
#[derive(Clone, Copy)]
#[repr(C)]
struct MappedKey { lo: u64, hi: u64 }
unsafe impl crate::image::Pod for MappedKey {}
impl MappedKey {
    fn new(k: u128) -> Self { Self { lo: k as u64, hi: (k >> 64) as u64 } }
    fn get(self) -> u128 { self.lo as u128 | ((self.hi as u128) << 64) }
}

#[derive(Clone, Copy)]
#[repr(C)]
struct Location { store: u32, entry: u32 }
unsafe impl crate::image::Pod for Location {}

/// A program file's entries in its crate store's index snapshot (part: u32::MAX if none).
#[derive(Clone, Copy)]
#[repr(C)]
struct FileLocation { main: u32, part: u32 }
unsafe impl crate::image::Pod for FileLocation {}

#[derive(Clone)]
pub(super) struct MappedIndexes {
    pub(super) stores: Vec<Arc<Store>>,
    keys: &'static [MappedKey],
    locations: &'static [Location],
    files: &'static [FileLocation],
    directories: &'static [crate::front::FileDir],
}
impl MappedIndexes {
    fn record(dir: &std::path::Path, paths: &[PathBuf], files: &[(u32, String, u128, u32)]) -> Result<Vec<u8>, String> {
        let mut image = crate::image::Writer::default();
        let mut metadata = Vec::new();
        let mut entries = std::collections::BTreeMap::new();
        let mut opened = Vec::with_capacity(paths.len());
        paths.len().put(&mut metadata);
        for (si, path) in paths.iter().enumerate() {
            let store = legacy_mapped(Store::open(path)).ok_or_else(|| format!("store open failed: {}", path.display()))?;
            if !store.is_active_slot() { return Err(format!("inactive slot: {}", path.display())); }
            path.file_name().and_then(|n| n.to_str()).ok_or_else(|| format!("invalid store name: {}", path.display()))?.to_string().put(&mut metadata);
            store.generation.put(&mut metadata);
            image.add_owned(si as u32, &store.index);
            for (ei, e) in store.index.iter().enumerate() {
                if matches!(e.logical_kind(), KIND_FRONT | KIND_FRONT_REF | KIND_FRONT_CRATE | KIND_LINK_META) {
                    entries.insert(e.key, Location { store: si as u32, entry: ei as u32 });
                }
            }
            opened.push(Arc::new(store));
        }
        let (keys, locations): (Vec<_>, Vec<_>) = entries.into_iter().map(|(k, loc)| (MappedKey::new(k), loc)).unzip();
        let find = |store: &Store, key: u128| store.index.binary_search_by_key(&key, |e| e.key).ok()
            .filter(|&i| store.index[i].logical_kind() == KIND_FRONT_REF).map(|i| i as u32);
        let mut batch = front_run::ResolveBatch::new(dir);
        let mut file_locations = Vec::with_capacity(files.len());
        let mut directories = Vec::with_capacity(files.len());
        for (krate, path, hash, src_len) in files {
            let store = opened.get(*krate as usize).ok_or_else(|| format!("missing store for crate {krate} (file {path})"))?;
            let key = Cache::front_key(path, *hash);
            let main = find(store, key).ok_or_else(|| format!("missing KIND_FRONT_REF for crate {krate} file {path}"))?;
            let directory = front_file_entry_in(&mut batch, store, main as usize, key)
                .and_then(|(_, img)| crate::front::extract_file_dir(path, *hash, img))
                .filter(|dir| dir.accepts_src_len(*src_len))
                .unwrap_or_else(crate::front::FileDir::fallback);
            directories.push(directory);
            file_locations.push(FileLocation { main, part: find(store, Cache::front_part_key(path, *hash)).unwrap_or(u32::MAX) });
        }
        image.add_bytes(paths.len() as u32, metadata);
        image.add_owned(paths.len() as u32 + 1, &keys);
        image.add_owned(paths.len() as u32 + 2, &locations);
        image.add_owned(paths.len() as u32 + 3, &file_locations);
        image.add_owned(paths.len() as u32 + 4, &directories);
        Ok(image.finish())
    }
    fn read(bytes: &'static [u8], dir: &std::path::Path, opened: &FxHashMap<&std::path::Path, &Arc<Store>>) -> Option<Self> {
        let image = crate::image::Reader::new(bytes)?;
        let n = image.len().checked_sub(5)?;
        let mut r = crate::crate_image::Decode::new(image.bytes(n, n as u32)?);
        if usize::get(&mut r)? != n { return None; }
        let mut expected = Vec::with_capacity(n);
        for i in 0..n {
            let name = String::get(&mut r)?;
            if !crate::store::name_ours(&name) { return None; }
            expected.push((dir.join(name), u64::get(&mut r)?, image.slice(i, i as u32)?));
        }
        let keys: &[MappedKey] = image.slice(n + 1, n as u32 + 1)?;
        let locations: &[Location] = image.slice(n + 2, n as u32 + 2)?;
        let files: &[FileLocation] = image.slice(n + 3, n as u32 + 3)?;
        let directories = image.slice(n + 4, n as u32 + 4)?;
        if !r.bytes.is_empty() || keys.len() != locations.len() || files.len() != directories.len() { return None; }
        let stores = map_crates(n, |i| {
            let (path, generation, index) = &expected[i];
            opened.get(path.as_path()).filter(|s| s.is_certified_match(path, index, *generation))
                .map(|s| Arc::clone(s)).or_else(|| Store::open_certified(path, index, *generation).map(Arc::new))
        }).into_iter().collect::<Option<_>>()?;
        Some(Self { stores, keys, locations, files, directories })
    }
    pub(super) fn get(&self, key: u128) -> Option<(u32, u32)> {
        let loc = self.locations.get(find_key(self.keys, key)?)?;
        // (an entry of a store the cache does not open: CollectedCache::boot_crates)
        ((loc.store as usize) < self.stores.len()).then_some((loc.store, loc.entry))
    }
    pub(super) fn len(&self) -> usize { self.keys.len() }
}

struct CollectedEntry<'a, 'p> {
    key: u128,
    payload: &'a crate::image::Writer<'p>,
    stop: &'a dyn Fn() -> bool,
}
impl crate::store::Entry for CollectedEntry<'_, '_> {
    fn key(&self) -> u128 { self.key }
    fn kind(&self) -> u32 { KIND_COLLECTED }
    fn write_payload(&self, out: &mut dyn std::io::Write) -> std::io::Result<()> {
        self.payload.write_to(&mut Stoppable { out, stop: self.stop, since: 0 })
    }
}

/// A write that asks `stop` every STOP_EVERY bytes: yes fails it.
struct Stoppable<'a> {
    out: &'a mut dyn std::io::Write,
    stop: &'a dyn Fn() -> bool,
    since: usize,
}
const STOP_EVERY: usize = 4 << 20;
impl std::io::Write for Stoppable<'_> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if self.since >= STOP_EVERY {
            self.since = 0;
            if (self.stop)() { return Err(std::io::Error::other("the collected image write gave way")); }
        }
        let n = self.out.write(&b[..b.len().min(STOP_EVERY)])?;
        self.since += n;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> { self.out.flush() }
}

#[cfg(test)]
mod store_tests {
    use super::*;

    #[test]
    fn early_replay_registers_pass_and_live_when_stamp_is_fresh() {
        isolated_test!(early_replay_registers_pass_and_live_when_stamp_is_fresh);
        const SIBLING: &str = "RELAX_TEST_PRUNE_SIBLING";
        const NAME: &str = "sample-0000000000000001.rcs";
        if let Some(root) = std::env::var_os(SIBLING).map(PathBuf::from) {
            let dir = root.join("cache");
            let live = crate::store::live();
            assert!(!live.contains(&dir.join(NAME)));
            assert!(crate::store::pass_lists(&crate::store::running_passes(&dir)).contains(NAME));
            prune(&root, &live, &HashSet::new(), &[], Some(u64::MAX));
            assert!(dir.join(NAME).exists(), "the sibling sees the active pass's store");
            assert!(!dir.join("unused-0000000000000002.rcs").exists(), "disk pressure evicted the control");
            return;
        }
        std::env::set_var("RELAX_CHECK_GROUP", format!("stamp-{}", std::process::id()));
        let root = std::env::temp_dir().join(format!("relax-stamp-pass-{}", std::process::id()));
        let dir = root.join("cache");
        std::fs::create_dir_all(&dir).unwrap();
        let seed = root.join(NAME);
        crate::store::append(&seed, vec![NewEntry { key: 1, kind: 1, payload: vec![1] }], false).unwrap();
        let store = dir.join(NAME);
        std::fs::copy(&seed, &store).unwrap();
        let marker = dir.join("early.stamp");
        crate::store::touch_stamp_marker(&marker);
        let hour = std::time::Duration::from_secs(3600);
        std::fs::File::options().write(true).open(&store).unwrap().set_modified(std::time::SystemTime::now() - 2 * hour).unwrap();
        let modified = || std::fs::metadata(&store).unwrap().modified().unwrap();
        let old = modified();
        assert!(!crate::store::live().contains(&store));
        assert!(!crate::store::stamp_used_throttled(std::slice::from_ref(&store), &marker, hour));
        assert_eq!(modified(), old);
        assert!(crate::store::live().contains(&store));
        assert!(crate::store::pass_lists(&crate::store::running_passes(&dir)).contains(NAME));
        prune(&root, &crate::store::live(), &HashSet::new(), &[], Some(u64::MAX));
        assert!(store.exists());
        std::fs::copy(&seed, dir.join("unused-0000000000000002.rcs")).unwrap();
        let out = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "cache::collected::store_tests::early_replay_registers_pass_and_live_when_stamp_is_fresh", "--nocapture"])
            .env(SIBLING, &root));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && stdout.contains("1 passed"), "{stdout}\n{}", String::from_utf8_lossy(&out.stderr));
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_boot_snapshot_survives_load_skipped_of_and_retains_prefix() {
        isolated_test!(test_boot_snapshot_survives_load_skipped_of_and_retains_prefix);
        std::env::set_var("RELAX_LAZY_DEFER", "dep/deferred.rs");
        let mut session = crate::Session::default();
        session.options.rs_lazy = true;
        let sess = &Arc::new(session);
        let dir = std::env::temp_dir().join(format!("relax-test-boot-prefix-{}", std::process::id()));
        let store = dir.join("cache");
        std::fs::create_dir_all(&dir).unwrap();
        pack::ensure_private_dir(&store).unwrap();
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let mut pre = Vec::new();
        // The front keeps the standard-library prefix below any reloadable crate.
        for name in ["pad0", "pad1", "pad2", "dep", "subject", "sibling"] {
            let krate = dir.join(name);
            std::fs::create_dir(&krate).unwrap();
            let root = krate.join("lib.rs");
            let mut source = String::new();
            if name == "dep" {
                source.push_str("mod deferred;");
                std::fs::write(krate.join("deferred.rs"), "pub fn late() -> u32 { 2 }").unwrap();
            }
            source.push_str("pub fn value() -> u32 { 1 }");
            std::fs::write(&root, source).unwrap();
            pre.push(crate::preload::PreCrate {
                is_bin: false, harness: matches!(name, "subject" | "sibling"), name: name.into(), root: root.to_string_lossy().into_owned(), edition: 2021,
                cfg: cfg.clone(), deps: vec![], proc_macro: false, image_deps: vec![], image_dep_names: vec![],
            });
        }
        let images = FrontImages { dir: store.clone(), ..Default::default() };
        let mut prog = Program::new(sess);
        prog.record_front = true;
        prog.front_sink = Some(FrontSink::for_dir(&store));
        prog.preload_images(pre.clone(), Some(&images));
        for c in &pre { prog.load_crate(&c.name, &c.root, c.edition, cfg.clone(), vec![]).unwrap(); }
        prog.resolve_imports();
        ColdFront::default().finish_in(&mut prog, store.clone());
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let mut c = Cache::open_in(&u, Mode::On, dir.join("collected")).unwrap();
        c.dir = store.clone();
        c.crate_path = pre.iter().enumerate().map(|(i, k)| store.join(front_store_name(&sess.options, &k.name, c.fps[i]))).collect();
        c.preserve_collected_boot(&u.prog, &u.tcx);
        let n = u.prog.files.len();
        unsafe { crate::jit::load_skipped_of(&mut *u, &[3]); }
        assert!(u.prog.file_crate[n..].contains(&3), "dependency file loaded after subject");
        c.record_collected(&u.prog, &u.tcx).expect("record the cold test's boot");
        let restore = || {
            images.reload_crates(pre[4..].iter().map(|c| (c.name.clone(), c.root.clone())).collect());
            let (restored, _, _) = images.restore_collected(sess, &pre).expect("restore the shared prefix");
            assert_eq!(restored.crates.len(), 4);
            restored
        };
        let restored = restore();
        assert!(images.prepare_test_suffix(&pre, restored.crates.len(), None), "the warm run can skip exit recording");
        assert!(pre[4..].iter().all(|c| images.crate_image(c, &[]).is_none()), "a live group reloads every target");
        for (subject, sibling) in [(4, 5), (5, 4)] {
            let restored = restore();
            assert!(images.prepare_test_suffix(&pre, restored.crates.len(), Some(subject)));
            assert!(images.crate_image(&pre[subject], &[]).is_none());
            assert!(images.previous_files(&pre[subject], Some(&[]), &[]).is_none());
            assert!(images.crate_image(&pre[sibling], &[]).is_some_and(|image| !image.fp_only));
        }
        std::fs::write(&pre[5].root, "mod missing_sibling_file;").unwrap();
        let mut restored = restore();
        assert!(!images.prepare_test_suffix(&pre, restored.crates.len(), Some(4)));
        let plan = restored.demand_plan.take();
        restored.preload_images_bounded(pre[4..].to_vec(), Some(&images), false, plan);
        let load = |p: &mut Program, c: &crate::preload::PreCrate| p.load_crate(&c.name, &c.root, c.edition, cfg.clone(), vec![]);
        load(&mut restored, &pre[4]).unwrap();
        let error = load(&mut restored, &pre[5]).unwrap_err();
        assert!(error.contains("missing_sibling_file"), "{error}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn mapped_image(image: crate::image::Writer<'_>) -> &'static [u8] {
        // Match the store's alignment. Every byte pattern is valid in the backing u64s.
        let words = vec![0u64; image.len() / 8].leak();
        let bytes = unsafe { words.align_to_mut::<u8>().1 };
        image.write_to(&mut &mut bytes[..]).unwrap();
        bytes
    }

    #[test]
    fn deferred_part_first_demand_and_checked_fallbacks() {
        isolated_test!(deferred_part_first_demand_and_checked_fallbacks);
        use crate::parser::{ImageLoc, LAZY_PARSED};
        use crate::front::{PART_DEMANDS, PART_FALLBACKS, PARTS_MAPPED};
        use std::sync::atomic::Ordering::Relaxed;

        let dir = std::env::temp_dir().join(format!("relax-deferred-{}", pack::nonce()));
        pack::ensure_private_dir(&dir).unwrap();
        let owner = dir.join("sample-0000000000000001.rcs");
        let sess = Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(&sess, &[]);
        let path = "sample.rs";
        let parse = |src: &[u8]| {
            let ctx = crate::builtins::FileCtx::new("sample", path, "sample", &cfg);
            let scope = crate::macros::MacroScope::new(Arc::new(crate::macros::MacroTable::default()));
            let (mut f, used) = crate::parser::parse_owned_ctx(&sess, src.to_vec(), None, 2021, Some(scope),
                "sample", Some(std::rc::Rc::new(ctx)), true).unwrap();
            let prep = crate::program::prepare_file(&mut f, &cfg);
            let meta = crate::crate_image::file_meta(path, "sample", &f, &used.unwrap(), &prep, false);
            (f, meta)
        };
        let (fresh, meta) = parse(b"fn a() { let f = |x| x + 1; f(5); } fn b() { let g = || line!(); g(); }");
        let hash = fresh.source_hash(path);
        let main = Cache::front_key(path, hash);
        let part = Cache::front_part_key(path, hash);
        let write = |base, bytes: &[u8]| {
            let run = crate::store::RunStore::create(&dir, "front_run", 2).unwrap();
            let crate::store::Appended::Done(key, _) = run.append(base, KIND_FRONT, bytes.len(), &|out| out.write_all(bytes))
                else { panic!("append image") };
            run.commit().unwrap();
            ImageLoc { store: run.name.clone(), key }
        };
        let main_loc = write(main, &crate::front::encode(&fresh));
        let fp = fresh.part(&cfg).unwrap();
        assert_eq!(fp.bodies.len(), 2);
        assert!(!fp.exp_map.is_empty());
        let bytes = crate::front::encode_part(&fresh).unwrap();
        let record = |loc: &ImageLoc| {
            let entries = [(main, &main_loc), (part, loc)].map(|(key, loc)| NewEntry {
                key, kind: KIND_FRONT_REF, payload: front_run::encode_ref(loc),
            });
            crate::store::append(&owner, entries.into(), true).unwrap();
            let ix = MappedIndexes::record(&dir, std::slice::from_ref(&owner), &[(0, path.into(), hash, fresh.src_len)]).unwrap();
            MappedIndexes::read(ix.leak(), &dir, &FxHashMap::default()).unwrap()
        };
        let restore = |ix: &MappedIndexes, defer_parts| {
            let files = FileRestore { certified_roots: &[], stores: &ix.stores, indexes: Some(ix), defer_parts, sink: None, dir: &dir, timed: false };
            let mut meta = crate::crate_image::decode(&meta).unwrap();
            files.one(&mut front_run::ResolveBatch::new(&dir), 0, 0, &cfg, &mut meta, &mut Default::default()).unwrap()
        };
        let counts = || [PART_DEMANDS.load(Relaxed), PARTS_MAPPED.load(Relaxed), PART_FALLBACKS.load(Relaxed),
            LAZY_PARSED[0].load(Relaxed), LAZY_PARSED[1].load(Relaxed)];
        let loc = write(part, &bytes);
        let ix = record(&loc);
        // Even the run store itself can be absent until first demand.
        let run = dir.join(&*loc.store);
        let held = dir.join("held");
        std::fs::rename(&run, &held).unwrap();
        let before = counts();
        let warm = restore(&ix, true);
        assert_eq!(counts(), before);
        assert!(warm.part.get().is_none() && warm.ast.part.get().is_none());
        std::fs::rename(&held, &run).unwrap();
        let eager = restore(&ix, false);
        assert_eq!(eager.part.get().unwrap().image.as_ref(), Some(&loc));
        let before = counts();
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|s| {
            let workers: Vec<_> = (0..4).map(|_| s.spawn(|| {
                start.wait();
                // Demand the later item first. The earlier closure must still get the first IDs.
                let body = warm.lazy_body(crate::ast::ItemId(1), &cfg).unwrap().unwrap();
                (warm.part.get().unwrap().as_ref(), warm.ast.part.get().unwrap().as_ref(), body)
            })).collect();
            for w in workers {
                let (p, a, body) = w.join().unwrap();
                assert!(std::ptr::eq(p, warm.part(&cfg).unwrap()) && std::ptr::eq(a, &**warm.ast.part.get().unwrap()));
                assert_eq!(p.image.as_ref(), Some(&loc));
                assert_eq!(Some(Ok(body)), fp.bodies.get(1));
                assert_eq!(a.exprs.iter().filter(|e| matches!(e.kind(), crate::ast::ExprKind::Closure(_))).count(), 2);
            }
        });
        assert_eq!(counts(), [before[0]+1, before[1]+1, before[2], before[3], before[4]]);
        assert_eq!(warm.numbering(), eager.numbering());
        crate::front::verify_file(&warm, &eager);
        crate::front::verify_file(&warm, &fresh);

        for fault in ["missing", "corrupt", "truncated", "generation"] {
            let loc = write(part, &bytes);
            let ix = record(&loc);
            let file = restore(&ix, true);
            let run = dir.join(&*loc.store);
            match fault {
                "missing" => std::fs::remove_file(run).unwrap(),
                "corrupt" => {
                    let mut data = std::fs::read(&run).unwrap();
                    *data.last_mut().unwrap() ^= 1;
                    std::fs::write(run, data).unwrap();
                }
                "truncated" => std::fs::OpenOptions::new().write(true).open(run).unwrap().set_len(1).unwrap(),
                _ => crate::store::append(&owner, vec![NewEntry { key: 42, kind: KIND_FRONT, payload: vec![1] }], false).unwrap(),
            }
            let before = counts();
            assert!(file.part(&cfg).unwrap().image.is_none(), "{fault}");
            assert!(file.lazy_body(crate::ast::ItemId(0), &cfg).unwrap().is_ok());
            assert_eq!(counts(), [before[0]+1, before[1], before[2]+1, before[3]+1, before[4]+2], "{fault}");
            assert_eq!(file.numbering(), fresh.numbering());
            crate::front::verify_file(&file, &fresh);
        }

        let mut retired = restore(&record(&loc), true);
        let (mut edited, _) = parse(b"fn a() { let f = |x| x + 2; f(5); } fn b() { let g = || line!(); g(); }");
        assert_ne!(edited.source_hash(path), hash);
        // Even moving a stale pending cell onto the replacement cannot reuse the old pair.
        std::mem::swap(&mut retired.part, &mut edited.part);
        let before = counts();
        assert!(edited.part(&cfg).unwrap().image.is_none());
        assert_eq!(counts(), [before[0]+1, before[1], before[2]+1, before[3]+1, before[4]+2]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn mapped_definitions_small_and_bucketed_roundtrip() {
        // Use alternate buckets, with many distinct keys sharing the same high word.
        let key = |n: u128| ((n % 64) << 122) | ((n + 1) * 2);
        let mut rows = vec![(3, key(17))];
        for (c, count) in [(1, 50), (2, 1000)] {
            for n in (0..count).rev() {
                rows.push((c, key(if n == 1 { 0 } else { n })));
            }
        }
        let keys: Vec<_> = rows.iter().map(|&(_, k)| MappedKey::new(k)).collect();
        let asked = std::cell::Cell::new(0);
        let write = |last: usize| {
            asked.set(0);
            MappedDefinitions::write(&keys, 4, |d| rows[d.0 as usize].0, &|| { asked.set(asked.get() + 1); asked.get() > last })
        };
        let bytes = mapped_image(write(usize::MAX).unwrap());
        for last in 0..asked.get() {
            assert!(write(last).is_none());
            assert_eq!(asked.get(), last + 1, "it went on after it was stopped");
        }
        let mapped = MappedDefinitions::read(bytes, keys.len(), 4, None).unwrap();
        let image = crate::image::Reader::new(bytes).unwrap();
        for (c, (ids, offsets)) in [(0, 0), (48, 0), (998, 129), (1, 0)].into_iter().enumerate() {
            let (ds, buckets) = MappedDefinitions::crate_tables(&image, c).unwrap();
            assert_eq!((ds.len(), buckets.len()), (ids, offsets), "crate {c} section sizes");
            for (bucket, range) in buckets.windows(2).enumerate() {
                for &d in &ds[range[0] as usize..range[1] as usize] {
                    assert_eq!((keys[d as usize].get() >> 121) as usize, bucket, "ID in wrong bucket");
                }
            }
        }
        for (i, &(c, k)) in rows.iter().enumerate() {
            let d = DefId(i as u32);
            assert_eq!(mapped.key(d), Some(k), "global key for {d:?}");
            assert_eq!(mapped.definition(c, k), (k != key(0)).then_some(d), "crate-local uniqueness for {d:?}");
        }
        for c in [0, 1, 2, 3, 4, u32::MAX] {
            for missing in [0, u128::MAX, key(17) + 1, 1 << 121] {
                assert_eq!(mapped.definition(c, missing), None, "crate {c}, missing {missing:x}");
            }
        }
        assert_eq!(mapped.definition(0, key(17)), None);
        assert_eq!(mapped.key(DefId(keys.len() as u32)), None);

        let cut = 551; // Inside crate 2. Crate 3 owns ID zero and is outside the crate prefix.
        let kept = MappedDefinitions::read(bytes, keys.len(), 4, Some((3, cut))).unwrap();
        assert_eq!(kept.definition(3, key(17)), None);
        for i in [cut - 1, cut] {
            let (c, k) = rows[i];
            assert_eq!(kept.definition(c, k), (i < cut).then_some(DefId(i as u32)));
            assert_eq!(kept.key(DefId(i as u32)), (i < cut).then_some(k));
        }
    }

    /// One crate of several sorted runs, the last one short, with keys that are not unique.
    #[test]
    fn a_large_crates_definitions_stop_in_every_pass() {
        const ROWS: usize = 11 * STOP_ROWS + 500;
        let keys: Vec<_> = (0..ROWS as u64).map(|i| {
            let i = if i % 1000 == 999 { i / 2 } else { i };
            MappedKey { lo: i, hi: i.wrapping_mul(0x9e37_79b9_7f4a_7c15) }
        }).collect();
        let asked = std::cell::Cell::new(0);
        let write = |last: usize| {
            asked.set(0);
            MappedDefinitions::write(&keys, 1, |_| 0, &|| { asked.set(asked.get() + 1); asked.get() > last })
        };
        let bytes = mapped_image(write(usize::MAX).unwrap());
        // 11 while grouping, 3 for the runs, then 12 in each of two merges, deduplication and buckets
        let asks = asked.get();
        assert_eq!(asks, 11 + 3 + 4 * 12);
        for last in 0..asks {
            assert!(write(last).is_none());
            assert_eq!(asked.get(), last + 1, "it went on after it was stopped");
        }

        let mut rows: Vec<_> = keys.iter().enumerate().map(|(i, k)| (k.get(), i as u32)).collect();
        rows.sort();
        let expected: Vec<_> = rows.chunk_by(|a, b| a.0 == b.0).filter(|same| same.len() == 1).map(|same| same[0].1).collect();
        assert!(expected.len() < ROWS);
        let image = crate::image::Reader::new(bytes).unwrap();
        let (defs, buckets) = MappedDefinitions::crate_tables(&image, 0).unwrap();
        assert!(defs == expected);
        let starts: Vec<_> = (0..buckets.len()).map(|b| expected.partition_point(|&d| {
            definition_bucket(keys[d as usize].hi, buckets.len() - 1) < b
        }) as u32).collect();
        assert!(buckets == starts);
    }

    #[test]
    fn mapped_definitions_rejects_v1_and_corrupt_headers() {
        let keys = [MappedKey::new(42)];
        let mut v1 = crate::image::Writer::default();
        v1.add(0, &keys);
        v1.add(1, &keys);
        v1.add(2, &[0u32]);
        assert!(MappedDefinitions::read(mapped_image(v1), 1, 1, None).is_none());

        let read = |header: &[u32], ds: &[u32], buckets: &[u32]| {
            let mut image = crate::image::Writer::default();
            image.add(0, header);
            image.add(1, &keys);
            image.add(2, ds);
            image.add(3, buckets);
            MappedDefinitions::read(mapped_image(image), 1, 1, None)
        };
        let header = [DEFS_MAGIC, DEFS_VERSION];
        assert!(read(&[0, DEFS_VERSION], &[0], &[]).is_none(), "bad magic");
        assert!(read(&[DEFS_MAGIC, 1], &[0], &[]).is_none(), "bad version");
        assert!(read(&header, &[], &[0; 18]).is_none(), "17 buckets");
        assert!(read(&header, &[0], &[0; 17]).is_none(), "wrong final offset");
        let mut buckets = [0; 17];
        buckets[16] = 1;
        buckets[2] = 1;
        assert!(read(&header, &[0], &buckets).is_none(), "descending offsets");

        let mapped = read(&header, &[u32::MAX], &[]).expect("IDs are checked on lookup");
        assert_eq!(mapped.definition(0, 42), None);
    }

    /// A reordered load (load_order) takes the stored plan with its crate positions moved: files,
    /// reached set and parts follow each crate to its new position; a plan whose new last crate was
    /// selected in part is not carried.
    #[test]
    fn reordered_load_carries_demand_plan() {
        let sess = std::sync::Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(&sess, &[]);
        let krate = |name: &str| crate::preload::PreCrate { is_bin: false, harness: false, name: name.into(), root: format!("/w/{name}/lib.rs"), edition: 2021, cfg: cfg.clone(),
            deps: Vec::new(), proc_macro: false, image_deps: Vec::new(), image_dep_names: Vec::new() };
        let base = vec![krate("a"), krate("b"), krate("c")];
        let pre = vec![krate("a"), krate("c"), krate("b")];
        let file = |ci: usize, path: &str| crate::preload::FileIndex { ci, path: path.into(), module: String::new(), names: Default::default(),
            glob_names: Default::default(), impls: Vec::new(), blankets: Default::default(), force: false };
        let files = vec![file(0, "/w/a/lib.rs"), file(1, "/w/b/lib.rs"), file(1, "/w/b/x.rs"), file(2, "/w/c/lib.rs")];
        let part = |key: u128| { let mut p = crate::preload::DemandPart::default(); p.key = key; Arc::new(p) };
        let stored = |reached: &[(usize, &str)]| {
            let mut image = crate::preload::DemandImage::default();
            image.graph = crate::preload::demand_recipe_identity(&base);
            image.files = files.clone();
            image.reached = reached.iter().map(|(ci, p)| (*ci, p.to_string())).collect();
            image.eager_prefix = 2;
            image.parts = vec![part(10), part(11), part(12)];
            Some(Arc::new(image))
        };
        let images = FrontImages::default();
        let all = [(0, "/w/a/lib.rs"), (1, "/w/b/lib.rs"), (1, "/w/b/x.rs"), (2, "/w/c/lib.rs")];
        let image = images.carried_demand(stored(&all), &pre, Some(&base)).expect("a full selection is carried");
        assert_eq!(image.graph, crate::preload::demand_recipe_identity(&pre));
        let at: Vec<(usize, &str)> = image.files.iter().map(|f| (f.ci, f.path.as_str())).collect();
        assert_eq!(at, [(0, "/w/a/lib.rs"), (1, "/w/c/lib.rs"), (2, "/w/b/lib.rs"), (2, "/w/b/x.rs")]);
        assert!(image.reached.contains(&(2, "/w/b/x.rs".to_string())) && image.reached.contains(&(1, "/w/c/lib.rs".to_string())));
        assert_eq!(image.parts.iter().map(|p| p.key).collect::<Vec<_>>(), [10, 12, 11]);
        // `b` (last now) had a file the stored plan deferred: the load plans again
        let partial = [(0, "/w/a/lib.rs"), (1, "/w/b/lib.rs"), (2, "/w/c/lib.rs")];
        assert!(images.carried_demand(stored(&partial), &pre, Some(&base)).is_none());
        // the stored order itself: carried as it is
        assert!(images.carried_demand(stored(&all), &base, None).is_some_and(|i| i.files.iter().map(|f| f.ci).eq([0, 1, 1, 2])));
    }

    /// A collected restore of `PARALLEL_FILES` files or more restores them in chunks on the
    /// pool's threads (`FileRestore::all`): the same files, in the same order, as one by one, and
    /// no program when a single file's image is missing.
    #[test]
    fn restore_collected_batch_restores_many_files_in_order_on_the_pool() {
        isolated_test!(restore_collected_batch_restores_many_files_in_order_on_the_pool);
        crate::store::set_epoch(0xa1);
        // (every module file is loaded with its crate, used or not)
        let mut session = crate::Session::default();
        session.options.source_eager = true;
        let sess = &Arc::new(session);
        let dir = std::env::temp_dir().join(format!("relax-collected-batch-{}-{}", std::process::id(), crate::clock::wall_ns()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        // three padding crates stand where std's are; two crates of 80 module files each after them
        const MODS: usize = 80;
        let names = ["pad0", "pad1", "pad2", "wide_a", "wide_b"];
        let mut pre = Vec::new();
        for (i, name) in names.iter().enumerate() {
            let package = dir.join(name);
            std::fs::create_dir(&package).unwrap();
            let root = package.join("lib.rs").to_string_lossy().into_owned();
            let wide = name.starts_with("wide");
            let deps: Vec<usize> = if *name == "wide_b" { vec![3] } else { vec![] };
            if wide {
                for j in 0..MODS {
                    let body = if deps.is_empty() { format!("{j}") } else { format!("wide_a::m{j}::f{j}() + 1") };
                    std::fs::write(package.join(format!("m{j}.rs")), format!("pub fn f{j}() -> u32 {{ {body} }}\n")).unwrap();
                }
                std::fs::write(&root, (0..MODS).map(|j| format!("pub mod m{j};\n")).collect::<String>()).unwrap();
            } else {
                std::fs::write(&root, format!("pub fn f{i}() -> u32 {{ {i} }}")).unwrap();
            }
            pre.push(crate::preload::PreCrate { is_bin: false, harness: false, name: name.to_string(), root, edition: 2021, cfg: cfg.clone(),
                deps: deps.iter().map(|&d| (names[d].to_string(), names[d].to_string())).collect(), proc_macro: false,
                image_deps: deps.clone(), image_dep_names: deps.iter().map(|&d| (names[d].to_string(), names[d].to_string())).collect() });
        }
        let store = dir.join("cache");
        pack::ensure_private_dir(&store).unwrap();
        let images = FrontImages { dir: store.clone(), ..Default::default() };
        let load = || {
            let mut prog = Program::new(sess);
            prog.record_front = true;
            prog.front_sink = Some(FrontSink::for_dir(&store));
            prog.preload_images(pre.clone(), Some(&images));
            for c in &pre {
                let deps = c.image_deps.iter().map(|&d| (prog.syms.intern(names[d]), d as u32)).collect();
                prog.load_crate(&c.name, &c.root, c.edition, c.cfg.clone(), deps).unwrap();
            }
            prog.resolve_imports();
            assert!(prog.errors.is_empty(), "{:?}", prog.errors);
            prog
        };
        // a load that writes its crate records and its graph, then a run that records the image
        ColdFront::default().finish_in(&mut load(), store.clone());
        let prog = load();
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        let unit = Unit::new(prog, tcx, 0);
        let mut cache = Cache::open_in(&unit, Mode::On, dir.join("collected")).unwrap();
        cache.dir = store.clone();
        cache.crate_path = unit.prog.crates.iter().enumerate().map(|(i, c)|
            store.join(front_store_name(&sess.options, unit.prog.syms.str(c.name), cache.fps[i]))).collect();
        cache.record_collected(&unit.prog, &unit.tcx).expect("record collected graph");

        // the whole restore: on the pool, as its file count says
        let (whole, _, proof) = images.restore_collected(sess, &pre).expect("unchanged sources restore");
        let n = whole.files.len();
        assert!(n >= 2 * MODS + names.len() && n >= PARALLEL_FILES && n > 2 * FILE_CHUNK, "{n} files: more than two chunks");
        let proof = proof.expect("a whole restore gives its stores");
        let dirs = proof.indexes.as_ref().expect("certified index snapshot").directories;
        assert_eq!(dirs.len(), n);
        assert!(dirs.iter().all(|dir| dir.is_valid()), "every module restores from its recorded directory");
        // the files of the same image again, one by one and on the pool
        let identity = whole.front_graph.as_ref().unwrap().identity;
        let st = Arc::new(Store::open(&path(&store, identity)).expect("the collected store"));
        pin_front(&st);
        let (kind, bytes) = st.get_mapped(key(identity)).expect("the collected entry");
        assert_eq!(kind, KIND_COLLECTED);
        // (pinned above: mapped for the rest of the process)
        let bytes: &'static [u8] = unsafe { std::slice::from_raw_parts(bytes.as_ptr(), bytes.len()) };
        let program = crate::image::Reader::new(bytes).unwrap().bytes(1, 1).unwrap();
        let restore = |stores: &[Arc<Store>], indexes: Option<&MappedIndexes>, parallel_from: usize| {
            let files = FileRestore { certified_roots: &[], defer_parts: false, stores, indexes, sink: None, dir: &store, timed: false };
            let mut out = RestoredFiles::default();
            let prog = Program::restore_collected_batch(sess, program, &pre, |crates, metas| {
                out = files.all(crates, metas, parallel_from);
                let mut files = out.files.take()?;
                // Front images have their own seed. Exercise the collected metadata's seed
                // independently, as for a file provider returning a fresh parse.
                for file in &mut files { Arc::get_mut(file).unwrap().numbering.take(); }
                Some(files)
            });
            (prog, out.failed)
        };
        let (one_by_one, failed) = restore(&proof.stores, proof.indexes.as_ref(), usize::MAX);
        assert_eq!(failed, None);
        let mut one_by_one = one_by_one.expect("the files restore one by one");
        let (pooled, failed) = restore(&proof.stores, proof.indexes.as_ref(), PARALLEL_FILES);
        assert_eq!(failed, None);
        let mut pooled = pooled.expect("the files restore on the pool");
        assert_eq!((one_by_one.files.len(), pooled.files.len()), (n, n));
        let mut modules = 0;
        for (i, reference) in one_by_one.files.iter_mut().enumerate() {
            let path = &one_by_one.file_paths[i];
            let reference = Arc::get_mut(reference).unwrap();
            let serial_seed = reference.numbering.take();
            let computed = reference.numbering();
            assert_eq!(serial_seed, Some(computed), "{path}: serial restore seeds the AST numbering");
            for (how, other) in [("the pool", &pooled.files[i]), ("the whole restore", &whole.files[i])] {
                assert_eq!(other.numbering.get(), Some(&computed), "{path}: {how} seeds the numbering before its first read");
                assert!(reference.src[..] == other.src[..], "{path}: its text, restored on {how}");
                assert_eq!(reference.image, other.image, "{path}: its image, restored on {how}");
                assert_eq!((reference.src_len, reference.edition, reference.toks.len(), reference.numbering()), (other.src_len, other.edition, other.toks.len(), other.numbering()), "{path}: restored on {how}");
            }
            assert!(reference.image.is_some(), "{path}: restored from its image");
            // file i is the file of path i: a module file holds its own function
            if let Some(j) = std::path::Path::new(path.as_str()).file_stem().and_then(|s| s.to_str()).and_then(|s| s.strip_prefix('m')) {
                assert!(String::from_utf8_lossy(&reference.src).contains(&format!("fn f{j}()")), "{path} holds f{j}");
                modules += 1;
            }
        }
        assert_eq!(modules, 2 * MODS);
        assert_eq!(pooled.file_paths, whole.file_paths);

        {
            let _whole = crate::store::tests::whole_file_commits();
            crate::store::set_epoch(0xb1);
            // A new boot has no in-memory certificate or already-open crate stores.
            let images = FrontImages { dir: store.clone(), ..Default::default() };
            let checks = crate::store::tests::first_read_checks();
            assert!(images.certified(&pre), "the previous boot's graph is current");
            let (reopened, _, proof) = images.restore_collected(sess, &pre).expect("earlier boot restores");
            assert!(proof.is_some());
            assert_eq!(reopened.files.len(), n);
            assert_eq!(crate::store::tests::first_read_checks(), checks, "no suspect payload checks on the pool");
        }

        // one crate's store is another's: its files are found by key (no index snapshot), and
        // the first of them is missing. No program, one by one or on the pool.
        let mut stores = proof.stores.clone();
        stores[4] = stores[0].clone();
        let first_missing = one_by_one.file_crate.iter().position(|&c| c == 4).unwrap();
        let (prog, failed) = restore(&stores, None, usize::MAX);
        assert!(prog.is_none(), "a missing file gives no program");
        assert_eq!(failed.as_deref(), Some(one_by_one.file_paths[first_missing].as_str()), "one by one, the first missing file is named");
        let (prog, failed) = restore(&stores, None, PARALLEL_FILES);
        assert!(prog.is_none(), "a missing file gives no program on the pool");
        let failed = failed.expect("the pool names a file that did not restore");
        assert!(one_by_one.file_paths.iter().zip(&one_by_one.file_crate).any(|(p, &c)| c == 4 && p.as_str() == failed), "{failed} is a file of the crate whose store is missing");
        // (found by key, the right stores restore them all)
        assert!(restore(&proof.stores, None, PARALLEL_FILES).0.is_some());
        let mut unit = unit;
        assert_eq!(unit.prog.file_paths, pooled.file_paths, "file IDs compare the same ordered paths");
        cache.ensure_file_ids(&unit);
        let original = std::mem::take(&mut cache.file_ids);
        assert_eq!(original.len(), n, "each original file has a distinct identity");
        cache.file_ids_n = 0;
        std::mem::swap(&mut unit.prog, &mut pooled);
        cache.ensure_file_ids(&unit);
        assert_eq!(cache.file_ids, original, "collected numbering reproduces the recording program's file identities");
        std::mem::swap(&mut unit.prog, &mut pooled);
        std::mem::forget(unit);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
