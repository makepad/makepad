//! The desktop backend of the global function pool (relax_pool_wire): [`DesktopPool`] reads,
//! stages into and publishes one private pool root (pool_io.rs layout). Every process of one trust
//! scope opens the same root. Leases and stages are files their owners hold locked, so a collector
//! sees which generations and staged files are in use; collection itself is in pool_gc.rs, and a
//! publication that leaves many superseded files starts one.

use super::pool_io::{self, check_cancel, check_writable, compare_stream, parts_len, pool_error, read_selector, staged_len, PoolLayout, SelectorLock, Step};
use super::pool_index::{check_page, is_paged, parallel};
use super::pool_delta;
use super::pool_identity::CrateLogicalId;
use super::pool_pack::{digest, read_root, PoolOpError, WireSha};
use super::pool_publish::{slab_build, write_parts, StageFill, StageWriter};
use super::pool_runtime::desktop_key_for_root;
use super::{CacheView, Mode, PoolBackendMode};
use crate::codedb::{AppRecipe, CrateIdentity, Error as InputError, Input};
use relax_pool_wire::recipe::AppSeal;
use relax_pool_wire::{page::{Catalog, PageEntry}, recipe::AppKey, checked_range, to_usize, index::{Index, PackEntry, Section}, Cancel, Digest32, FileId16, GenTuple, NeverCancel, PoolError, PoolFile, PoolFileKind, PoolLease, PoolPublisher, PoolReader, PoolStager, PublishOutcome,
    SelectorV2, SourceFence, StageOutcome, WireError};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

/// Where to look before opening a cache or constructing a Program. A hit locates a candidate
/// whose recorded inputs and launch ABI still have to check.
pub struct DesktopLookup {
    pub partition: PathBuf,
    pub key: AppKey,
    root: CrateLogicalId,
}

impl DesktopLookup {
    /// Resolve the same physical checkout and trust policy as the desktop runner. A cold probe
    /// makes no folders. The logical root can come from the resolver or the recorded recipe.
    pub fn probe(workspace: &str, app: &str, mode: &str, root: CrateLogicalId, options: &relax_session::Options) -> Result<Option<Self>, String> {
        if root.0.is_zero() { return Err("unmeasured desktop root".into()); }
        let partition = match crate::run::desktop_pool_root(workspace, false) {
            Ok(path) => path,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("desktop pool: {e}")),
        };
        Ok(Some(Self { partition, key: desktop_key_for_root(app, mode, root, options), root }))
    }

    /// Revalidate the recipe authenticated with this seal. Supply the effective bytes from one
    /// source snapshot, including per-crate environment and build outputs. Only a proven absence
    /// is Ok(None). Pass through read errors and recheck the returned fence before entry.
    pub fn verify_inputs(&self, seal: &AppSeal, recipe: &AppRecipe, sequence: impl Fn() -> u64,
        read: impl Fn(&CrateIdentity, &Input) -> Result<Option<Arc<[u8]>>, InputError>) -> Result<SourceFence, InputError> {
        if seal.key != self.key || seal.source_seal.is_zero()
            || recipe.crates.get(recipe.root as usize).map(|c| c.id.logical) != Some(self.root.0) {
            return Err(InputError::Incompatible);
        }
        let fence = SourceFence { sequence: sequence(), seal: seal.source_seal };
        recipe.verify_inputs(
            |id, input| Ok(read(id, input)?.as_deref().map(digest)),
            |id, late| {
                let bytes = read(id, &late.input)?;
                Ok((bytes.as_deref().map(digest), crate::sip::late_hash(bytes.as_deref())))
            },
        )?;
        if sequence() != fence.sequence { return Err(InputError::Stale); }
        Ok(fence)
    }
}

/// A pool root on this machine's file system. The root is the trust scope: every process that
/// opens it runs the code it holds, so a caller opens one root per scope. It is made owner-only,
/// and refused when another user owns it or others can write it.
pub struct DesktopPool {
    layout: PoolLayout,
    mode: Mode,
    /// what SourceFence::sequence is checked against; note_source_mutation advances it
    source_sequence: Arc<AtomicU64>,
    /// a publish ended Unknown: this pool writes nothing more (reopening reads the selection again)
    uncertain: Arc<AtomicBool>,
    /// the `<seq>` of the next lease or stage name
    next_seq: AtomicU64,
    /// the only app its reader asks for (None: any): what pin_open opens
    app: Option<AppKey>,
    /// the epoch in which a reader last checked an unsettled pool, what the pool selected then, and
    /// what was whole of that
    judged: Mutex<Option<(u64, Result<Option<SelectorV2>, PoolError>, Option<SelectorV2>)>>,
    /// what its live stages wrote or compared. Files of several stages can make one generation
    staged: Arc<Mutex<Staged>>,
    collector: Arc<super::pool_gc::AutoCollect>,
}

/// The files a pool staged under one mark of a known epoch (pool_io::mark), by the folder of the stage
/// that claims them: while it does, each is there with the bytes it was given.
#[derive(Default)]
struct Staged {
    mark: Option<u64>,
    files: HashMap<PathBuf, HashSet<PoolFile>>,
}

impl Staged {
    fn note(&mut self, mark: Option<u64>, stage: &Path, file: PoolFile) {
        if self.mark != mark { *self = Staged { mark, files: HashMap::new() }; }
        if mark.is_some() { self.files.entry(stage.to_path_buf()).or_default().insert(file); }
    }
}

/// A file a generation names, with the digests that prove it.
enum Named {
    /// (and the page whose bytes it shares)
    Page(PageEntry, Option<FileId16>),
    Pack(PackEntry),
}

impl Named {
    /// The stored files its bytes are in.
    fn stored(&self) -> impl Iterator<Item = PoolFile> {
        let index = |id| PoolFile { kind: PoolFileKind::Index, id };
        let (file, base) = match self {
            Named::Page(p, base) => (index(p.file), base.map(index)),
            Named::Pack(p) => (PoolFile { kind: PoolFileKind::Pack, id: p.pack_id }, None),
        };
        [file].into_iter().chain(base)
    }
}

type OpenFiles = RwLock<HashMap<PoolFile, Arc<OpenFile>>>;

/// The files found whole (true) or damaged so far, by their digests.
type Seen = HashMap<(FileId16, Digest32), bool>;

impl DesktopPool {
    /// The pool at `root`. Mode::On makes its folders (owner-only); read-only and verify make
    /// nothing, and a missing root is a cold store. Err(reason): the root is not this user's
    /// private folder, or cannot be made, or what an earlier epoch left in it cannot be settled.
    pub fn open(root: &Path, mode: Mode) -> Result<DesktopPool, String> {
        let layout = PoolLayout::new(root);
        if mode == Mode::On {
            for d in &layout.dirs() {
                crate::pack::ensure_private_dir(d)?;
            }
        } else if root.exists() {
            crate::pack::ensure_private_dir(root)?;
        }
        let pool = DesktopPool { layout, mode, source_sequence: Arc::default(), uncertain: Arc::default(), next_seq: AtomicU64::new(0), app: None,
            judged: Mutex::default(), staged: Arc::default(), collector: Arc::default() };
        if mode == Mode::On { pool.settle().map_err(|e| format!("{} cannot be settled after a restart: {e}", root.display()))?; }
        Ok(pool)
    }

    /// Whether every read of the pool returns what was written: it was checked in the epoch `now`.
    /// The mark alone says so, and is read each time: another process may have ended the epoch since.
    fn trusted(&self, now: u64) -> bool { pool_io::checked_in(&self.layout, now) }

    /// Settles a pool whose epoch is known. Where it is not, each pin and each publication checks what
    /// it uses (pin_whole, compare_publish), and the first of them ends the epoch before: should that
    /// one come back, its mark vouches for nothing written meanwhile.
    fn settle_known(&self) -> Result<(), PoolError> {
        let done = match pool_io::epoch(self.layout.root()) {
            Some(now) => self.trusted(now),
            None => self.layout.epoch().try_exists().is_ok_and(|marked| !marked),
        };
        if done { Ok(()) } else { self.settle() }
    }

    /// What the pool selects in the epoch `now`, of a pool that is not settled what settling it would
    /// select. The caller holds the selector lock, whose open file keeps the mount.
    fn selected(&self, now: u64) -> Result<Option<SelectorV2>, PoolError> {
        if self.trusted(now) { return read_selector(&self.layout); }
        let found = read_selector(&self.layout);
        let mut judged = self.judged.lock().unwrap_or_else(|e| e.into_inner());
        Ok(match &*judged {
            Some((at, of, whole)) if *at == now && *of == found => *whole,
            _ => judged.insert((now, found, self.newest_whole(None, &mut Seen::new()))).2,
        })
    }

    /// No write of the pool waits on the disk, so after a power loss any file can be missing, short
    /// or full of zeros. The first writable open of an epoch reads all that the selector names. It
    /// selects the newest generation that is whole, or none, and drops the slabs, which no digest
    /// covers and the pool can build again. Its mark goes last: a check cut short starts over.
    fn settle(&self) -> Result<(), PoolError> {
        let trusted = |now: Option<u64>| now.is_some_and(|now| self.trusted(now));
        if trusted(pool_io::epoch(self.layout.root())) { return Ok(()); }
        let start = std::time::Instant::now();
        // (the order in which a writer of slabs takes the two)
        let _slabs = slab_build::hold(self.layout.root())?;
        let _lock = SelectorLock::exclusive(&self.layout)?;
        // (read before the check: one that a new mount overtakes marks the epoch that ended)
        let now = pool_io::epoch(self.layout.root());
        if trusted(now) { return Ok(()); }
        let found = read_selector(&self.layout);
        let whole = self.newest_whole(None, &mut Seen::new());
        slab_build::clear(self.layout.root())?;
        self.reselect(&found, &whole)?;
        *self.staged.lock().unwrap_or_else(|e| e.into_inner()) = Staged::default();
        if now.is_none() { self.unmark()?; }
        if let Some(now) = now {
            let tmp = self.layout.epoch().with_extension("tmp");
            let _ = std::fs::remove_file(&tmp);
            crate::os::proc::create_private(&tmp).and_then(|mut f| f.write_all(&pool_io::new_mark(now))).and_then(|()| pool_io::after(Step::EpochWrite))
                .and_then(|()| std::fs::rename(&tmp, self.layout.epoch()))
                .map_err(|e| { let _ = std::fs::remove_file(&tmp); pool_error(e) })?;
        }
        if crate::run::VERBOSE.load(Ordering::Relaxed) && found != Ok(None) {
            let what = if found == Ok(whole) { "whole" } else if whole.is_some() { "back to its last whole generation" } else { "damaged: starting empty" };
            eprintln!("relax pool: checked after a restart in {:.1} ms, {what}", start.elapsed().as_secs_f64() * 1e3);
        }
        Ok(())
    }

    /// Selects `whole` where the selector was `found`. The caller holds the exclusive selector lock.
    fn reselect(&self, found: &Result<Option<SelectorV2>, PoolError>, whole: &Option<SelectorV2>) -> Result<(), PoolError> {
        if found.as_ref() == Ok(whole) { return Ok(()); }
        match whole {
            Some(selector) => self.write_selector(selector).and_then(|()| std::fs::rename(self.layout.selector_tmp(), self.layout.selector())),
            None => std::fs::remove_file(self.layout.selector()),
        }.map_err(pool_error)
    }

    /// What is written from here on is of no epoch that the mark could name.
    fn unmark(&self) -> Result<(), PoolError> {
        match std::fs::remove_file(self.layout.epoch()) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(pool_error(e)),
            _ => Ok(()),
        }
    }

    /// What the pool selects in an epoch that is not known. The files are read through the handles the
    /// lease keeps: one opened again could be another mount's.
    fn pin_whole(&self) -> Option<DesktopLease> {
        let open = OpenFiles::default();
        let selector = self.newest_whole(Some(&open), &mut Seen::new())?;
        let mut lease = self.unregistered(selector);
        lease.open = open;
        lease.checked = true;
        Some(lease)
    }

    /// The newest generation of which every file is there with the bytes its digests name. The
    /// selector before the current one counts too: the current one may be lost, or name only one.
    /// `keep` takes the handles of the files read.
    fn newest_whole(&self, keep: Option<&OpenFiles>, seen: &mut Seen) -> Option<SelectorV2> {
        for path in [self.layout.selector(), self.layout.selector_old()] {
            let Ok(Some(s)) = pool_io::read_selector_at(&path) else { continue };
            let previous = s.previous.filter(|&t| self.is_whole(keep, t, seen));
            if self.is_whole(keep, s.current, seen) { return SelectorV2::new(s.current, previous).ok(); }
            if let Some(t) = previous { return SelectorV2::new(t, None).ok(); }
        }
        None
    }

    /// Any failure counts as damage: what cannot be read now cannot be run either.
    fn is_whole(&self, keep: Option<&OpenFiles>, tuple: GenTuple, seen: &mut Seen) -> bool {
        self.names(keep, tuple).is_ok_and(|files| self.are_whole(keep, tuple, files, seen))
    }

    /// Whether these `files` of the generation `tuple` are.
    fn are_whole(&self, keep: Option<&OpenFiles>, tuple: GenTuple, mut files: Vec<Named>, seen: &mut Seen) -> bool {
        let key = |f: &Named| match f { Named::Page(p, _) => (p.file, p.head_sha256), Named::Pack(p) => (p.pack_id, p.sha256) };
        if files.iter().any(|f| seen.get(&key(f)) == Some(&false)) { return false; }
        files.retain(|f| !seen.contains_key(&key(f)));
        // the longest first: one file is one worker's
        files.sort_by_key(|f| std::cmp::Reverse(match f { Named::Page(p, _) => p.file_len, Named::Pack(p) => p.file_len }));
        let whole = parallel(files.len(), super::image_workers(), |i| self.check_file(keep, tuple, &files[i]).is_ok());
        seen.extend(files.iter().map(key).zip(whole.iter().copied()));
        whole.into_iter().all(|w| w)
    }

    fn opened(&self, keep: Option<&OpenFiles>, file: PoolFile) -> Result<Arc<OpenFile>, PoolError> {
        match keep {
            Some(open) => open_in(open, &self.layout, file),
            None => OpenFile::open(&self.layout, file).map(Arc::new),
        }
    }

    /// A lease that reads `file` through this handle.
    fn through(&self, of: GenTuple, file: PoolFile, opened: Arc<OpenFile>) -> Result<DesktopLease, PoolError> {
        let mut lease = self.unregistered(SelectorV2::new(of, None)?);
        lease.open = RwLock::new([(file, opened)].into());
        Ok(lease)
    }

    /// What the generation's root names. The root itself is read against its digest.
    fn names(&self, keep: Option<&OpenFiles>, tuple: GenTuple) -> Result<Vec<Named>, PoolOpError> {
        let file = PoolFile { kind: PoolFileKind::Index, id: tuple.index_id };
        let lease = self.through(tuple, file, self.opened(keep, file)?)?;
        let root = read_root(self, &lease, tuple, &NeverCancel)?;
        let mut files = Vec::new();
        if is_paged(&root) {
            let catalog = Catalog::decode(&root, tuple, &WireSha)?;
            for i in 0..catalog.page_count() { files.push(Named::Page(catalog.page(i)?, catalog.page_base(i)?)); }
            for i in 0..catalog.pack_count() { files.push(Named::Pack(catalog.pack(i)?)); }
        } else {
            let index = Index::decode_with(&root, tuple, &WireSha, &NeverCancel)?;
            for i in 0..index.count(Section::Packs) { files.push(Named::Pack(index.pack(i)?)); }
        }
        Ok(files)
    }

    fn check_file(&self, keep: Option<&OpenFiles>, of: GenTuple, named: &Named) -> Result<(), PoolOpError> {
        match named {
            Named::Page(page, _) => {
                let file = PoolFile { kind: PoolFileKind::Index, id: page.file };
                let mut opened = self.opened(keep, file)?;
                if let Some(delta) = &opened.delta {
                    // A page made from another is read through mappings, where a bad block is a
                    // signal and no error.
                    for f in [&*opened.file, &delta.base] { Self::read_through(f, None)?; }
                    // (the image made for the check does not stay with a kept handle)
                    let again = OpenFile { file: opened.file.clone(), len: opened.len, delta: Some(delta.again()) };
                    opened = Arc::new(again);
                }
                check_page(self, &self.through(of, file, opened)?, page)
            }
            Named::Pack(pack) => {
                let opened = self.opened(keep, PoolFile { kind: PoolFileKind::Pack, id: pack.pack_id })?;
                Ok(Self::read_through(&opened.file, Some((pack.file_len, pack.sha256)))?)
            }
        }
    }

    /// Reads the stored bytes of `f`, which are of this length and digest.
    fn read_through(f: &File, want: Option<(u64, Digest32)>) -> Result<(), PoolError> {
        let len = f.metadata().map_err(pool_error)?.len();
        if want.is_some_and(|(n, _)| n != len) { return Err(WireError::Invalid { field: "pool file length" }.into()); }
        let mut buf = vec![0; (pool_io::CHUNK as u64).min(len) as usize];
        let mut sha = makepad_core_util::sha256::Sha256::new();
        let mut at = 0;
        while at < len {
            let n = (len - at).min(buf.len() as u64) as usize;
            pool_io::read_exact_at(f, at, &mut buf[..n]).map_err(pool_error)?;
            if want.is_some() { sha.update(&buf[..n]); }
            at += n as u64;
        }
        if want.is_some_and(|(_, digest)| sha.finalize() != digest.0) { return Err(WireError::Invalid { field: "pool file digest" }.into()); }
        Ok(())
    }

    fn unregistered(&self, selector: SelectorV2) -> DesktopLease {
        DesktopLease { selector, layout: self.layout.clone(), path: None, owner: None, open: RwLock::default(), checked: false }
    }

    /// `selector` whole beside the current one, for a rename under the exclusive lock.
    fn write_selector(&self, selector: &SelectorV2) -> io::Result<()> {
        let bytes = selector.encode().map_err(|e| io::Error::other(format!("{e:?}")))?;
        let tmp = self.layout.selector_tmp();
        // only a lock holder writes it: one left is a dead publisher's
        let _ = std::fs::remove_file(&tmp);
        let written = crate::os::proc::create_private(&tmp).and_then(|mut f| f.write_all(&bytes)).and_then(|()| pool_io::after(Step::SelectorWrite));
        if written.is_err() { let _ = std::fs::remove_file(&tmp); }
        written
    }

    /// Reconciliation changes write authority, while outstanding watchers
    /// and batches must continue to refer to the same mutation sequence.
    pub(super) fn remount(&self) -> Result<Self, String> {
        let mut fresh = Self::open(self.layout.root(), self.mode)?;
        fresh.source_sequence = self.source_sequence.clone();
        // (a stage of this pool may still name files for a generation of the next, under the same mark)
        fresh.staged = self.staged.clone();
        fresh.collector = self.collector.clone();
        Ok(fresh)
    }

    /// The pool for a reader of the app `key` alone.
    pub fn reading(mut self, key: AppKey) -> DesktopPool {
        self.app = Some(key);
        self
    }

    /// The pool of `view`'s cache for the physical `checkout` the run builds, in the cache's mode:
    /// the checkout's own partition (dirs::pool_root), never a folder named by the cache alone.
    /// None while the cache serves the legacy backend, and for a read-only or verify cache whose
    /// partition no run made. Err: the partition is not this user's, or is another checkout's.
    pub fn for_cache(view: CacheView<'_>, checkout: &Path) -> Result<Option<DesktopPool>, String> {
        if view.pool_backend() != PoolBackendMode::PoolV2 {
            return Ok(None);
        }
        DesktopPool::at(view.dir(), checkout, view.mode())
    }

    /// `for_cache` of a cache folder in `mode`, before its cache is open.
    pub fn at(cache: &Path, checkout: &Path, mode: Mode) -> Result<Option<DesktopPool>, String> {
        match crate::dirs::pool_root(cache, checkout, mode == Mode::On) {
            Ok(root) => DesktopPool::open(&root, mode).map(Some),
            Err(e) if e.kind() == io::ErrorKind::NotFound && mode != Mode::On => Ok(None),
            Err(e) => Err(format!("JIT pool of {}: {e}", checkout.display())),
        }
    }

    /// The selection now, for diagnostics: no lock, no lease, no write, and no proof that the
    /// generation it names is whole.
    pub fn probe_selector(&self) -> Result<Option<SelectorV2>, PoolError> {
        read_selector(&self.layout)
    }

    /// A generation pinned without a write, for a read-only or verify pool. The open handles are
    /// the pin: every file either advertised generation names is opened under the selector lock,
    /// which a collector holds exclusively to sweep, and an unlinked file stays readable through
    /// its handle. Work scales with the packs the generations name. In a pool no writer settled in
    /// this epoch, it pins what a settled one would select.
    fn pin_open(&self) -> Result<Option<DesktopLease>, PoolError> {
        let Some(_lock) = SelectorLock::shared_readonly(&self.layout)? else { return Ok(None) };
        let Some(now) = pool_io::epoch(self.layout.root()) else { return Ok(self.pin_whole()) };
        let Some(selector) = self.selected(now)? else { return Ok(None) };
        let lease = self.unregistered(selector);
        self.open_files(&lease)?;
        Ok(Some(lease))
    }

    /// Opens every file the generations of `lease` name.
    fn open_files(&self, lease: &DesktopLease) -> Result<(), PoolError> {
        let selector = lease.selector;
        for (tuple, current) in [(Some(selector.current), true), (selector.previous, false)] {
            let Some(tuple) = tuple else { continue };
            let file = PoolFile { kind: PoolFileKind::Index, id: tuple.index_id };
            let held = (|| {
                let mut root = vec![0; to_usize(self.file_len(lease, file)?, "root length")?];
                self.read_at(lease, file, 0, &mut root)?;
                if !is_paged(&root) {
                    let index = Index::decode_with(&root, tuple, &WireSha, &NeverCancel)?;
                    for i in 0..index.count(Section::Packs) {
                        lease.open_file(PoolFile { kind: PoolFileKind::Pack, id: index.pack(i)?.pack_id })?;
                    }
                    return Ok::<_, PoolError>(());
                }
                let catalog = Catalog::decode(&root, tuple, &WireSha)?;
                for page in catalog.pages() {
                    let page = page?;
                    if self.app.is_some_and(|key| key != page.key) { continue; }
                    lease.open_file(PoolFile { kind: PoolFileKind::Index, id: page.file })?;
                    for pack in catalog.page_packs(&page) { lease.open_file(PoolFile { kind: PoolFileKind::Pack, id: pack?.pack_id })?; }
                }
                Ok(())
            })();
            // the fallback generation is no part of this launch: its damage is its next reader's
            if current { held?; }
        }
        Ok(())
    }

    /// A lease that a collector sees. `repaired`: only of a pool that is settled, else an error.
    fn pin_registered(&self, repaired: bool) -> Result<Option<DesktopLease>, PoolError> {
        let _lock = SelectorLock::shared(&self.layout)?;
        let now = pool_io::epoch(self.layout.root());
        if repaired && !now.is_some_and(|now| self.trusted(now)) { return Err(PoolError::Io); }
        let lease = match now {
            Some(now) => self.selected(now)?.map(|selector| self.unregistered(selector)),
            None => self.pin_whole(),
        };
        let Some(mut lease) = lease else { return Ok(None) };
        let dir = self.layout.leases();
        if let Err(e) = pool_io::create_private_dir(&dir) {
            if e.kind() != io::ErrorKind::AlreadyExists {
                return Err(pool_error(e));
            }
        }
        let (path, mut file) = self.create_unique(&dir, ".lease", crate::os::proc::create_private)?;
        lease.path = Some(path);
        file.lock_shared().map_err(pool_error)?;
        file.write_all(&lease.selector.encode()?).map_err(pool_error)?;
        lease.owner = Some(file);
        Ok(Some(lease))
    }

    /// A reader of `files` that does not need `lease` any more: a pool file stays readable through its
    /// handle. One that is gone fails its own reads.
    pub fn detach(&self, lease: &DesktopLease, files: &[PoolFile]) -> Result<super::pool_live::ReadFile, PoolError> {
        let mut open = HashMap::with_capacity(files.len());
        for &f in files {
            match lease.open_file(f) {
                Ok(file) => { open.insert(f, file); }
                Err(PoolError::NotFound) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(Box::new(move |file, offset, out| {
            let f = open.get(&file).ok_or(PoolError::NotFound)?;
            f.read_at(offset, out)
        }))
    }

    pub fn layout(&self) -> &PoolLayout {
        &self.layout
    }

    /// The source sequence a candidate certified now names in its SourceFence.
    pub fn source_sequence(&self) -> u64 {
        self.source_sequence.load(Ordering::Acquire)
    }

    /// The sources changed: a candidate certified before this publishes Unchanged.
    pub fn note_source_mutation(&self) {
        self.source_sequence.fetch_add(1, Ordering::Release);
    }

    /// Err(ReadOnly) for a read-only or verify cache, and once a publish ended Unknown. It may settle
    /// the pool, so the caller holds no lock of it.
    pub(super) fn check_writes(&self) -> Result<(), PoolError> {
        check_writable(self.mode)?;
        self.settle_known()?;
        self.check_certain()
    }

    /// `check_writes` again, for a caller that has taken the selector lock since. Settling would wait
    /// for that lock: a pool whose epoch ended in between fails the write. The epoch's mark, if it is known.
    pub(super) fn check_writes_locked(&self) -> Result<Option<u64>, PoolError> {
        let mark = match pool_io::epoch(self.layout.root()) {
            Some(now) => Some(pool_io::mark(&self.layout, now).ok_or(PoolError::Io)?),
            None => None,
        };
        self.check_certain()?;
        Ok(mark)
    }

    fn check_certain(&self) -> Result<(), PoolError> {
        if self.uncertain.load(Ordering::Acquire) {
            return Err(PoolError::ReadOnly);
        }
        Ok(())
    }

    /// `dir/<pid>-<seq><ext>` made by `create` at the first free name: a dead process of the same
    /// pid may have left one.
    fn create_unique<T>(&self, dir: &Path, ext: &str, create: impl Fn(&Path) -> io::Result<T>) -> Result<(PathBuf, T), PoolError> {
        loop {
            let path = dir.join(format!("{}-{}{ext}", std::process::id(), self.next_seq.fetch_add(1, Ordering::Relaxed)));
            match create(&path) {
                Ok(made) => return Ok((path, made)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(pool_error(e)),
            }
        }
    }

    /// Stage the `len` bytes `fill` writes through a single claim and link. The claim may
    /// already hold `written` spans at their offsets; their exact slices are not written again.
    fn stage_claimed(&self, f: &mut File, claim: &Path, file: PoolFile, len: u64, fill: &mut StageFill<'_>,
        written: &[(u64, &[u8])], cancel: &dyn Cancel) -> Result<StageOutcome, PoolError> {
        let target = &self.layout.file(file);
        if let Some(found) = compare_stream(target, len, fill, cancel)? {
            return Ok(found);
        }
        let mut claimed = ClaimWriter { file: BufWriter::with_capacity(pool_io::CHUNK, &mut *f), left: len, written, cancel };
        fill(&mut claimed)?;
        claimed.finish()?;
        pool_io::after(Step::StageWrite).map_err(pool_error)?;
        check_cancel(cancel)?;
        // a link never replaces a name: the create-exclusive step
        match std::fs::hard_link(claim, target).and_then(|()| pool_io::after(Step::StageLink)) {
            Ok(()) => {}
            // another stage linked it first
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return compare_stream(target, len, fill, cancel)?.ok_or(PoolError::NotFound),
            Err(e) => return Err(pool_error(e)),
        }
        Ok(StageOutcome::Written)
    }
}

/// A pinned generation of a DesktopPool. Its lease file stays, locked shared, while it lives, so a
/// collector keeps every file its selector names; the files it opened stay open. A lease that may
/// write nothing has no file: it holds every file of its generations open (DesktopPool::pin_open).
pub struct DesktopLease {
    selector: SelectorV2,
    layout: PoolLayout,
    path: Option<PathBuf>,
    /// the lease file's handle, holding its lock (None once dropped)
    owner: Option<File>,
    open: OpenFiles,
    /// `open` has every file of the generation, checked: a name is not opened again (pin_whole)
    checked: bool,
}

/// A pool file a lease opened, and its length: a pool file never changes.
pub(super) struct OpenFile {
    /// (shared with who keeps the file past the lease)
    file: Arc<File>,
    len: u64,
    delta: Option<pool_delta::Delta>,
}

impl OpenFile {
    pub(super) fn open(layout: &PoolLayout, key: PoolFile) -> Result<Self, PoolError> {
        let file = File::open(layout.file(key)).map_err(pool_error)?;
        let len = file.metadata().map_err(pool_error)?.len();
        let delta = if key.kind == PoolFileKind::Index { pool_delta::Delta::open(layout, &file, len)? } else { None };
        Ok(Self { len: delta.as_ref().map_or(len, |d| d.len), file: Arc::new(file), delta })
    }

    pub(super) fn read_at(&self, offset: u64, out: &mut [u8]) -> Result<(), PoolError> {
        let end = checked_range(offset, out.len() as u64, self.len, "pool read")?;
        if let Some(delta) = &self.delta {
            let bytes = delta.bytes(&self.file)?;
            out.copy_from_slice(&bytes.as_ref().as_ref()[offset as usize..end as usize]);
            return Ok(());
        }
        pool_io::read_exact_at(&self.file, offset, out).map_err(pool_error)
    }
}

/// `file` as `open` has it, opened if it is not there. The base of a delta goes in beside it: one
/// handle for each file, whoever reads it.
fn open_in(open: &OpenFiles, layout: &PoolLayout, file: PoolFile) -> Result<Arc<OpenFile>, PoolError> {
    if let Some(f) = open.read().unwrap_or_else(|e| e.into_inner()).get(&file) {
        return Ok(f.clone());
    }
    let mut opened = OpenFile::open(layout, file)?;
    let mut open = open.write().unwrap_or_else(|e| e.into_inner());
    if let Some(delta) = &mut opened.delta {
        let len = delta.base.metadata().map_err(pool_error)?.len();
        let base = open.entry(PoolFile { kind: PoolFileKind::Index, id: delta.base_id })
            .or_insert_with(|| Arc::new(OpenFile { file: delta.base.clone(), len, delta: None }));
        delta.base = base.file.clone();
    }
    Ok(open.entry(file).or_insert_with(|| Arc::new(opened)).clone())
}

impl DesktopLease {
    /// Full scans benefit from normal OS readahead, unlike demand linking.
    pub(super) fn map(&self, file: PoolFile, sequential: bool) -> Result<Option<Arc<dyn relax_pool_wire::MappedBytes>>, PoolError> {
        let opened = self.open_file(file)?;
        if let Some(delta) = &opened.delta { return delta.bytes(&opened.file).map(Some); }
        let Ok(len) = usize::try_from(opened.len) else { return Ok(None) };
        if len > isize::MAX as usize { return Ok(None); }
        let Some((Some(map), _)) = crate::pack::map_range(&opened.file, 0, len) else { return Ok(None) };
        if !sequential && file.kind == PoolFileKind::Index {
            #[cfg(unix)]
            {
                extern "C" { fn madvise(addr: *mut u8, len: usize, advice: i32) -> i32; }
                const MADV_RANDOM: i32 = 1;
                // SAFETY: map owns the complete page-aligned view. This hint disables
                // sequential readahead across the boundary into cold sections.
                unsafe { madvise(map.as_ptr().cast_mut(), map.len(), MADV_RANDOM); }
            }
        }
        Ok(Some(Arc::new(map)))
    }

    /// The stored file, for a reader that keeps it past the lease: through the lease's handle if it has
    /// one. The lease keeps no handle opened here.
    pub(super) fn stored_file(&self, file: PoolFile) -> Result<Arc<File>, PoolError> {
        if let Some(open) = self.open.read().unwrap_or_else(|e| e.into_inner()).get(&file) { return Ok(open.file.clone()); }
        if self.checked { return Err(PoolError::NotFound); }
        File::open(self.layout.file(file)).map(Arc::new).map_err(pool_error)
    }

    fn open_file(&self, file: PoolFile) -> Result<Arc<OpenFile>, PoolError> {
        if self.checked { return self.open.read().unwrap_or_else(|e| e.into_inner()).get(&file).cloned().ok_or(PoolError::NotFound); }
        open_in(&self.open, &self.layout, file)
    }
}

impl PoolLease for DesktopLease {
    fn selector(&self) -> &SelectorV2 {
        &self.selector
    }
}

// Keep a collector from removing an unlocked name and letting another mount reuse
// it before this drop unlinks it. On contention leave cleanup to a sweep.
fn unregister_guard(layout: &PoolLayout) -> Option<File> {
    let lock = File::open(layout.selector_lock()).ok()?;
    lock.try_lock_shared().ok()?;
    Some(lock)
}

impl Drop for DesktopLease {
    fn drop(&mut self) {
        self.open.get_mut().unwrap_or_else(|e| e.into_inner()).clear();
        let Some(path) = &self.path else { return };
        let Some(_lock) = unregister_guard(&self.layout) else { return };
        drop(self.owner.take());
        let _ = std::fs::remove_file(path);
    }
}

impl AsRef<[u8]> for crate::pack::Bytes {
    fn as_ref(&self) -> &[u8] { self }
}

impl relax_pool_wire::MappedBytes for crate::pack::Bytes {
    fn keep_resident(&self, range: std::ops::Range<usize>) { crate::pack::Bytes::keep_resident(self, range); }
}

impl PoolReader for DesktopPool {
    type Lease = DesktopLease;

    /// The selector, read and decoded under the shared selector lock, and a lease registered before
    /// the lock is released, so no collection runs in between. A read-only or verify pool writes
    /// nothing and pins through its open files (pin_open).
    fn pin_generation(&self) -> Result<Option<DesktopLease>, PoolError> {
        if self.mode != Mode::On { return self.pin_open(); }
        self.settle_known()?;
        self.pin_registered(false)
    }

    fn pin_unrepaired(&self) -> Result<Option<DesktopLease>, PoolError> {
        if self.mode != Mode::On { return self.pin_open(); }
        self.pin_registered(true)
    }

    fn file_len(&self, lease: &DesktopLease, file: PoolFile) -> Result<u64, PoolError> {
        Ok(lease.open_file(file)?.len)
    }

    fn map_file(&self, lease: &DesktopLease, file: PoolFile) -> Result<Option<Arc<dyn relax_pool_wire::MappedBytes>>, PoolError> {
        lease.map(file, false)
    }

    fn read_at(&self, lease: &DesktopLease, file: PoolFile, offset: u64, out: &mut [u8]) -> Result<(), PoolError> {
        lease.open_file(file)?.read_at(offset, out)
    }
}

/// A staging transaction of a DesktopPool: `staging/<pid>-<seq>/`, its `owner` locked shared while
/// it lives, and a claim per file staged. A collector keeps every claimed file; dropping the stage
/// removes its folder, and a staged file no published root names becomes collectable.
pub struct DesktopStage {
    layout: PoolLayout,
    dir: PathBuf,
    /// the owner file's handle, holding its lock (None once dropped)
    owner: Option<File>,
    /// its pool's
    staged: Arc<Mutex<Staged>>,
}

impl Drop for DesktopStage {
    fn drop(&mut self) {
        // (first: from here on a collector may take the files)
        self.staged.lock().unwrap_or_else(|e| e.into_inner()).files.remove(&self.dir);
        let Some(_lock) = unregister_guard(&self.layout) else { return };
        drop(self.owner.take());
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl PoolStager for DesktopPool {
    type Stage = DesktopStage;

    fn paged_index(&self) -> bool { true }

    fn begin_stage(&self) -> Result<DesktopStage, PoolError> {
        self.check_writes()?;
        // a collector never sees the stage before its owner is locked
        let _lock = SelectorLock::shared(&self.layout)?;
        self.check_writes_locked()?;
        let (dir, ()) = self.create_unique(&self.layout.staging(), "", pool_io::create_private_dir)?;
        let mut stage = DesktopStage { layout: self.layout.clone(), dir, owner: None, staged: self.staged.clone() };
        let owner = crate::os::proc::create_private(&stage.dir.join(pool_io::STAGE_OWNER)).map_err(pool_error)?;
        owner.lock_shared().map_err(pool_error)?;
        stage.owner = Some(owner);
        Ok(stage)
    }

    fn stage_immutable(&self, stage: &mut DesktopStage, file: PoolFile, bytes: &[u8], cancel: &dyn Cancel) -> Result<StageOutcome, PoolError> {
        self.stage_parts(stage, file, &[bytes], cancel)
    }
}

/// Borrow the original sections until commit. Only those exact slices
/// at their final offsets can bypass the writer.
pub struct IndexSpan<'a> {
    path: PathBuf,
    file: File,
    /// the epoch's mark at its claim
    mark: Option<u64>,
    written: Vec<(u64, &'a [u8])>,
}

impl<'a> IndexSpan<'a> {
    pub(super) fn append(mut self, offset: u64, bytes: &'a [u8], cancel: &dyn Cancel) -> Result<Self, PoolError> {
        let overlaps = self.written.last().is_some_and(|(at, prior)| *at + prior.len() as u64 > offset);
        let result = if overlaps || offset.checked_add(bytes.len() as u64).is_none() {
            Err(invalid_index_offset())
        } else {
            self.file.seek(SeekFrom::Start(offset)).map_err(pool_error)
                .and_then(|_| write_chunks(&mut self.file, bytes, cancel))
        };
        if let Err(e) = result {
            drop(self.file);
            let _ = std::fs::remove_file(self.path);
            return Err(e);
        }
        self.written.push((offset, bytes));
        Ok(self)
    }
}

fn invalid_index_offset() -> PoolError { WireError::Invalid { field: "staged index span" }.into() }

fn write_chunks(file: &mut impl Write, bytes: &[u8], cancel: &dyn Cancel) -> Result<(), PoolError> {
    for chunk in bytes.chunks(pool_io::CHUNK) {
        check_cancel(cancel)?;
        file.write_all(chunk).map_err(pool_error)?;
    }
    Ok(())
}

/// Writes a staged file into its claim in file order, gathering small writes up to a `CHUNK`. The
/// exact slices of spans already placed at their offsets are skipped.
struct ClaimWriter<'a, 'b> {
    file: BufWriter<&'a mut File>,
    left: u64,
    written: &'a [(u64, &'b [u8])],
    cancel: &'a dyn Cancel,
}

impl ClaimWriter<'_, '_> {
    fn finish(mut self) -> Result<(), PoolError> {
        if self.left != 0 { return Err(staged_len()); }
        if !self.written.is_empty() { return Err(invalid_index_offset()); }
        self.file.flush().map_err(pool_error)
    }
}

impl StageWriter for ClaimWriter<'_, '_> {
    fn write(&mut self, bytes: &[u8]) -> Result<(), PoolError> {
        if bytes.len() as u64 > self.left { return Err(staged_len()); }
        self.left -= bytes.len() as u64;
        if let Some((&(at, placed), rest)) = self.written.split_first() {
            if std::ptr::eq(placed, bytes) {
                if self.file.stream_position().map_err(pool_error)? != at { return Err(invalid_index_offset()); }
                self.file.seek(SeekFrom::Start(at + bytes.len() as u64)).map_err(pool_error)?;
                self.written = rest;
                return Ok(());
            }
        }
        write_chunks(&mut self.file, bytes, self.cancel)
    }
}

impl DesktopPool {
    /// The new claim, or None if the stage has it, and the epoch's mark now.
    fn claim(&self, stage: &DesktopStage, claim: &Path, cancel: &dyn Cancel) -> Result<(Option<File>, Option<u64>), PoolError> {
        self.check_writes()?;
        check_cancel(cancel)?;
        if self.layout != stage.layout { return Err(WireError::Invalid { field: "foreign pool stage" }.into()); }
        // Even an existing stage may claim an orphan. Register before a collector
        // scans claims or after it sweeps, then write without the selector lock.
        let _lock = SelectorLock::shared(&self.layout)?;
        let now = self.check_writes_locked()?;
        match crate::os::proc::create_private(claim) {
            Ok(f) => Ok((Some(f), now)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok((None, now)),
            Err(e) => Err(pool_error(e)),
        }
    }

    /// The binding table is ready before the cold tables or page header.
    /// Its claim stays private until the regular stage's atomic link.
    pub(super) fn stage_span<'a>(&self, stage: &DesktopStage, file: PoolFile, offset: u64, bytes: &'a [u8],
        cancel: &dyn Cancel) -> Result<Option<IndexSpan<'a>>, PoolError> {
        if file.kind != PoolFileKind::Index { return Err(invalid_index_offset()); }
        let path = stage.dir.join(pool_io::file_name(file));
        let (Some(file), mark) = self.claim(stage, &path, cancel)? else { return Ok(None) };
        IndexSpan { path, file, mark, written: Vec::new() }.append(offset, bytes, cancel).map(Some)
    }

    pub(super) fn stage_parts(&self, stage: &mut DesktopStage, file: PoolFile, parts: &[&[u8]], cancel: &dyn Cancel) -> Result<StageOutcome, PoolError> {
        self.finish_parts(stage, file, parts, None, cancel)
    }

    pub(super) fn finish_parts(&self, stage: &DesktopStage, file: PoolFile, parts: &[&[u8]], span: Option<IndexSpan<'_>>,
        cancel: &dyn Cancel) -> Result<StageOutcome, PoolError> {
        self.finish_stream(stage, file, parts_len(parts)?, &mut write_parts(parts), span, cancel)
    }

    /// The claim goes first (an empty file named as `file` in the stage), so a collector keeps a
    /// present file from the moment it is compared. `fill` writes into the claim, so no side holds
    /// the file whole, and all of it is written before its link names it in the pool. A failure or
    /// cancel removes the claim. A file already linked stays whole.
    pub(super) fn finish_stream(&self, stage: &DesktopStage, file: PoolFile, len: u64, fill: &mut StageFill<'_>,
        span: Option<IndexSpan<'_>>, cancel: &dyn Cancel) -> Result<StageOutcome, PoolError> {
        let target = self.layout.file(file);
        let claim = stage.dir.join(pool_io::file_name(file));
        let (mut f, mark, written) = match span {
            Some(mut span) => {
                if span.path != claim || self.layout != stage.layout { return Err(invalid_index_offset()); }
                self.check_writes()?;
                span.file.rewind().map_err(pool_error)?;
                (span.file, span.mark, span.written)
            }
            None => match self.claim(stage, &claim, cancel)? {
                (Some(f), mark) => (f, mark, Vec::new()),
                // (the stage vouches once the claim's owner is done: that one can still fail and remove it)
                (None, _) => return compare_stream(&target, len, fill, cancel)?.ok_or(PoolError::NotFound),
            }
        };
        match self.stage_claimed(&mut f, &claim, file, len, fill, &written, cancel) {
            Ok(outcome) => {
                stage.staged.lock().unwrap_or_else(|e| e.into_inner()).note(mark, &stage.dir, file);
                Ok(outcome)
            }
            Err(e) => {
                drop(f);
                let _ = std::fs::remove_file(&claim);
                Err(e)
            }
        }
    }
}

impl PoolPublisher for DesktopPool {
    /// Under the exclusive selector lock: the compare (selector, source sequence, advance), the
    /// candidate's root present at its length and read against its digest, as is every file it names but
    /// those a live stage of this pool holds under the same mark or the selected generation has, then the next selector written beside the current
    /// one, which is kept under another name, and renamed over it. A failure before the rename is an
    /// error with nothing selected changed; from the rename on it is Unknown, and this pool writes
    /// nothing more. The fence's seal is proved by the candidate's index, not here.
    fn compare_publish(&self, expected: Option<&SelectorV2>, source: &SourceFence, candidate: &SelectorV2) -> Result<PublishOutcome, PoolError> {
        self.check_writes()?;
        let _lock = SelectorLock::exclusive(&self.layout)?;
        let now = self.check_writes_locked()?;
        let found = read_selector(&self.layout);
        let mut seen = Seen::new();
        let observed = match now {
            // a damaged selector is an error: only an explicit reset replaces it
            Some(_) => found?,
            // No settling came before: select what a pin does (pin_whole), or `expected` never matches.
            None => {
                self.unmark()?;
                let whole = self.newest_whole(None, &mut seen);
                self.reselect(&found, &whole)?;
                whole
            }
        };
        if observed.as_ref() == Some(candidate) || observed.as_ref() != expected || source.sequence != self.source_sequence() {
            return Ok(PublishOutcome::Unchanged { observed });
        }
        SelectorV2::validate_advance(observed.as_ref(), candidate)?;
        let root = PoolFile { kind: PoolFileKind::Index, id: candidate.current.index_id };
        if std::fs::metadata(self.layout.file(root)).map_err(pool_error)?.len() != candidate.current.root_len {
            return Err(WireError::Invalid { field: "selected root length" }.into());
        }
        let damaged = || WireError::Invalid { field: "staged generation" };
        let mut files = self.names(None, candidate.current).map_err(|_| damaged())?;
        if now.is_some() {
            // Settling checked what is selected, and this pool's live stages hold what they wrote. The
            // rest may be another pool's, of an epoch before, or swept since its stage ended.
            let mut whole: HashSet<PoolFile> = observed.and_then(|s| self.names(None, s.current).ok()).unwrap_or_default().iter().flat_map(Named::stored).collect();
            let staged = self.staged.lock().unwrap_or_else(|e| e.into_inner());
            if staged.mark == now { whole.extend(staged.files.values().flatten()); }
            files.retain(|f| f.stored().any(|file| !whole.contains(&file)));
        }
        if !self.are_whole(None, candidate.current, files, &mut seen) { return Err(damaged().into()); }
        candidate.encode()?;
        self.write_selector(candidate).map_err(pool_error)?;
        // What a power loss leaves of the new selector may be nothing (newest_whole). The pool does
        // without the old one where it cannot be kept.
        let old = self.layout.selector_old();
        let _ = std::fs::remove_file(&old);
        let _ = std::fs::hard_link(self.layout.selector(), &old);
        let replaced = std::fs::rename(self.layout.selector_tmp(), self.layout.selector())
            .and_then(|()| pool_io::after(Step::SelectorRename));
        if replaced.is_err() {
            self.uncertain.store(true, Ordering::Release);
            return Ok(PublishOutcome::Unknown);
        }
        self.collector.after_publish(&self.layout, &self.uncertain);
        Ok(PublishOutcome::Committed { generation: candidate.current.generation })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn desktop_lookup_checks_every_recorded_input_and_source_movement() {
        use crate::codedb::{FrontOrder, InputKind, LateInput, LateProof, PreCrate, ScriptDelta};
        use InputKind::*;
        let seal = crate::cache::pool_pack::tests::seal(1);
        let id = CrateIdentity { logical: Digest32([1; 32]), revision: Digest32([2; 32]) };
        let lookup = DesktopLookup { partition: PathBuf::new(), key: seal.key, root: CrateLogicalId(id.logical) };
        let input = |kind, name: &str| Input { kind, name: name.into() };
        let recorded = [
            input(Source, "main.rs"), input(Module, "mod.rs"), input(Module, "absent.rs"),
            input(Include, "items.rs"), input(IncludeStr, "text"), input(IncludeBytes, "bytes"),
            input(Manifest, "Cargo.toml"), input(Lockfile, "Cargo.lock"), input(BuildScript, "build.rs"),
            input(ProcMacro, "derive.rs"), input(ConfigEnvironment, "CFG"), input(Directory, "src"),
        ];
        let output = input(OutDir, "output.rs");
        let late = LateInput { input: input(Environment, "FEATURE"), in_hole: true, in_items: false };
        let bytes = |i: &Input| (i.name != "absent.rs").then(|| Arc::<[u8]>::from(i.name.as_bytes()));
        let proof = LateProof { content: bytes(&late.input).as_deref().map(digest),
            ledger_hash: crate::sip::late_hash(bytes(&late.input).as_deref()), include_sites: Default::default() };
        let mut script = ScriptDelta::default();
        script.out_dir.insert(output.name.clone(), digest(&bytes(&output).unwrap()));
        let krate = PreCrate {
            id, name: "binary".into(), root: "main.rs".into(), edition: 2021, cfg: Default::default(),
            deps: vec![], proc_macro: false, is_bin: true, harness: false, image_deps: vec![], image_dep_names: vec![],
            script, probes: recorded.iter().map(|i| (i.clone(), bytes(i).as_deref().map(digest))).collect(),
            late: [(late.clone(), proof)].into(),
        };
        let mut recipe = AppRecipe { root: 0, crates: vec![krate], order: FrontOrder { set: 1, identity: 2, common: 0 }, provided_host: None, interfaces: Default::default() };
        let read = |owner: &CrateIdentity, i: &Input| { assert_eq!(owner, &id); Ok(bytes(i)) };
        assert_eq!(lookup.verify_inputs(&seal, &recipe, || 5, read), Ok(SourceFence { sequence: 5, seal: seal.source_seal }));
        for bad in [crate::cache::pool_pack::tests::seal(2), AppSeal { source_seal: Digest32::ZERO, ..seal }] {
            assert_eq!(lookup.verify_inputs(&bad, &recipe, || 5, read), Err(InputError::Incompatible));
        }
        for changed in recorded.iter().chain([&output, &late.input]) {
            let result = lookup.verify_inputs(&seal, &recipe, || 5, |owner, i| {
                if i == changed { Ok(Some(Arc::from(&b""[..]))) } else { read(owner, i) }
            });
            assert_eq!(result, Err(InputError::Stale), "{changed:?}");
        }
        let denied = lookup.verify_inputs(&seal, &recipe, || 5, |owner, i| {
            if i.name == "absent.rs" { Err(InputError::Storage) } else { read(owner, i) }
        });
        assert_eq!(denied, Err(InputError::Storage));
        let sequence = Cell::new(5);
        let moved = lookup.verify_inputs(&seal, &recipe, || sequence.get(), |owner, i| { sequence.set(6); read(owner, i) });
        assert_eq!(moved, Err(InputError::Stale));
        recipe.crates[0].late.get_mut(&late).unwrap().ledger_hash ^= 1;
        assert_eq!(lookup.verify_inputs(&seal, &recipe, || 5, read), Err(InputError::Stale));
        recipe.crates[0].id.logical = Digest32([3; 32]);
        assert_eq!(lookup.verify_inputs(&seal, &recipe, || 5, read), Err(InputError::Incompatible));
    }

    /// A fresh pool root under the temp folder, removed when dropped.
    pub(in crate::cache) struct TempRoot(pub(in crate::cache) PathBuf);

    impl TempRoot {
        fn new(name: &str) -> TempRoot {
            TempRoot(std::env::temp_dir().join(format!("relax-pool-{name}-{}-{}", std::process::id(), crate::pack::nonce())))
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn pack(n: u8) -> PoolFile {
        PoolFile { kind: PoolFileKind::Pack, id: FileId16([n; 16]) }
    }

    fn index(n: u8) -> PoolFile {
        PoolFile { kind: PoolFileKind::Index, id: FileId16([n; 16]) }
    }

    /// `len` bytes of file `n`'s own pattern.
    fn bytes(n: u8, len: usize) -> Vec<u8> {
        (0..len).map(|i| (i as u8).wrapping_mul(31) ^ (i >> 8) as u8 ^ n).collect()
    }

    /// Stages index `n` as generation `g`'s root; its tuple.
    fn stage_root(pool: &DesktopPool, stage: &mut DesktopStage, g: u64, n: u8) -> GenTuple {
        let root = empty_root(g);
        assert_eq!(pool.stage_immutable(stage, index(n), &root, &NeverCancel), Ok(StageOutcome::Written));
        GenTuple { generation: g, index_id: index(n).id, root_len: root.len() as u64, root_sha256: digest(&root) }
    }

    /// A root that names no file.
    fn empty_root(g: u64) -> Vec<u8> {
        let mut root = Vec::new();
        relax_pool_wire::page::encode_catalog(g, &[], &[], &[], &mut root).unwrap();
        root
    }

    fn fence(pool: &DesktopPool) -> SourceFence {
        SourceFence { sequence: pool.source_sequence(), seal: Digest32([7; 32]) }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
        v.sort();
        v
    }

    /// Cancelled from its `at`th poll on.
    struct CancelAt {
        polls: Cell<u32>,
        at: u32,
    }

    impl Cancel for CancelAt {
        fn cancelled(&self) -> bool {
            self.polls.set(self.polls.get() + 1);
            self.polls.get() >= self.at
        }
    }

    /// No selector is a cold store. A selector whose bytes do not decode is an error, never cold:
    /// it pins nothing and no publish replaces it. A read-only pool makes no root; a root others
    /// can write is refused.
    #[test]
    fn pool_desktop_cold_store_and_damaged_selector() {
        let root = TempRoot::new("cold");
        let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
        assert!(pool.pin_generation().unwrap().is_none());
        assert!(names(&pool.layout.leases()).is_empty(), "a cold store registered a lease");
        let mut stage = pool.begin_stage().unwrap();
        let g1 = SelectorV2::new(stage_root(&pool, &mut stage, 1, 1), None).unwrap();
        let good = g1.encode().unwrap();
        let mut crc = good;
        crc[191] ^= 1;
        let mut long = good.to_vec();
        long.push(0);
        for bad in [&[][..], &good[..191], &crc[..], &long[..]] {
            std::fs::write(pool.layout.selector(), bad).unwrap();
            assert!(matches!(pool.pin_generation(), Err(PoolError::Wire(_))), "a {}-byte selector pinned", bad.len());
            assert!(matches!(pool.compare_publish(None, &fence(&pool), &g1), Err(PoolError::Wire(_))));
            assert_eq!(std::fs::read(pool.layout.selector()).unwrap(), bad, "a publish replaced a damaged selector");
        }
        assert!(names(&pool.layout.leases()).is_empty(), "a damaged selector registered a lease");
        let missing = root.0.join("never");
        for mode in [Mode::ReadOnly, Mode::Verify] {
            let ro = DesktopPool::open(&missing, mode).unwrap();
            assert!(ro.pin_generation().unwrap().is_none());
            assert!(!missing.exists(), "{mode:?} made the root");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for d in pool.layout.dirs().iter().chain([&stage.dir]) {
                assert_eq!(std::fs::metadata(d).unwrap().permissions().mode() & 0o077, 0, "{} is not owner-only", d.display());
            }
            std::fs::set_permissions(&root.0, std::fs::Permissions::from_mode(0o770)).unwrap();
            for mode in [Mode::On, Mode::ReadOnly] {
                let e = DesktopPool::open(&root.0, mode).err().unwrap();
                assert!(e.contains("writable by group or others"), "{mode:?} opened a shared root: {e}");
            }
        }
    }

    /// A published generation pins, registering a live lease that holds its selector; its files
    /// read through one lease from many threads, never past their end; the lease goes when dropped.
    #[test]
    fn pool_desktop_publish_pin_and_read_from_many_threads() {
        let root = TempRoot::new("read");
        let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
        let data = bytes(9, 3 << 16);
        let mut stage = pool.begin_stage().unwrap();
        assert_eq!(pool.stage_immutable(&mut stage, pack(9), &data, &NeverCancel), Ok(StageOutcome::Written));
        let g1 = SelectorV2::new(stage_root(&pool, &mut stage, 1, 1), None).unwrap();
        assert_eq!(pool.compare_publish(None, &fence(&pool), &g1), Ok(PublishOutcome::Committed { generation: 1 }));
        drop(stage);
        let lease = pool.pin_generation().unwrap().unwrap();
        assert_eq!(*lease.selector(), g1);
        // what a collector sees: the lease's selector, held by a live owner
        assert_eq!(std::fs::read(lease.path.as_ref().unwrap()).unwrap(), g1.encode().unwrap());
        assert!(File::open(lease.path.as_ref().unwrap()).unwrap().try_lock().is_err(), "a live lease could be taken");
        assert_eq!(pool.file_len(&lease, pack(9)), Ok(data.len() as u64));
        std::thread::scope(|s| {
            for t in 0..4usize {
                let (pool, lease, data) = (&pool, &lease, &data);
                s.spawn(move || {
                    let mut buf = vec![0u8; 1000];
                    for i in 0..64usize {
                        let (offset, len) = ((t * 4099 + i * 2731) % (data.len() - 1000), 1 + (t * 7 + i * 13) % 1000);
                        pool.read_at(lease, pack(9), offset as u64, &mut buf[..len]).unwrap();
                        assert_eq!(&buf[..len], &data[offset..offset + len], "thread {t} read {i}");
                    }
                });
            }
        });
        let mut buf = [0u8; 2];
        assert_eq!(pool.read_at(&lease, pack(9), data.len() as u64 - 1, &mut buf), Err(PoolError::Wire(WireError::OutOfBounds { field: "pool read" })));
        assert_eq!(pool.read_at(&lease, pack(9), u64::MAX, &mut buf), Err(PoolError::Wire(WireError::Overflow { field: "pool read" })));
        assert_eq!(pool.file_len(&lease, pack(8)), Err(PoolError::NotFound));
        let path = lease.path.clone().unwrap();
        drop(lease);
        assert!(!path.exists() && names(&pool.layout.leases()).is_empty(), "a dropped lease stayed");
    }

    /// A staged file is never replaced: the same bytes again are Present (in the same stage or
    /// another), other bytes are Exists and leave the file as it was; a stage holds its owner and
    /// claims, live, until dropped.
    #[test]
    fn pool_desktop_stage_is_create_exclusive() {
        let root = TempRoot::new("stage");
        let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
        let (data, other) = (bytes(3, 5000), bytes(4, 5000));
        let mut a = pool.begin_stage().unwrap();
        let foreign = TempRoot::new("other-stage");
        let other_pool = DesktopPool::open(&foreign.0, Mode::On).unwrap();
        assert!(matches!(other_pool.stage_immutable(&mut a, pack(3), &data, &NeverCancel), Err(PoolError::Wire(_))));
        assert!(!other_pool.layout.file(pack(3)).exists());
        assert_eq!(pool.stage_immutable(&mut a, pack(3), &data, &NeverCancel), Ok(StageOutcome::Written));
        assert_eq!(pool.stage_immutable(&mut a, pack(3), &data, &NeverCancel), Ok(StageOutcome::Present));
        let mut b = pool.begin_stage().unwrap();
        assert_eq!(pool.stage_immutable(&mut b, pack(3), &data, &NeverCancel), Ok(StageOutcome::Present));
        assert_eq!(pool.stage_immutable(&mut b, pack(3), &other, &NeverCancel), Err(PoolError::Exists));
        let mut c = pool.begin_stage().unwrap();
        assert_eq!(pool.stage_immutable(&mut c, pack(3), &other, &NeverCancel), Err(PoolError::Exists));
        assert_eq!(pool.stage_immutable(&mut c, pack(3), &data[..4999], &NeverCancel), Err(PoolError::Exists));
        assert_eq!(std::fs::read(pool.layout.file(pack(3))).unwrap(), data, "a collision touched the file");
        let name = pool_io::file_name(pack(3));
        assert_eq!(names(&a.dir), [name.as_str(), pool_io::STAGE_OWNER]);
        assert_eq!(names(&c.dir), [pool_io::STAGE_OWNER], "a refused file kept its claim");
        assert_eq!(names(&pool.layout.staging()).len(), 3);
        assert!(File::open(a.dir.join(pool_io::STAGE_OWNER)).unwrap().try_lock().is_err(), "a live stage could be taken");
        drop((a, b, c));
        assert!(names(&pool.layout.staging()).is_empty(), "a dropped stage stayed");
        assert_eq!(names(&pool.layout.kind_dir(PoolFileKind::Pack)), [name]);
        let mut d = pool.begin_stage().unwrap();
        assert_eq!(pool.stage_immutable(&mut d, index(3), &other, &NeverCancel), Ok(StageOutcome::Written));
        assert_eq!(std::fs::read(pool.layout.file(index(3))).unwrap(), other);
    }

    #[test]
    fn pool_desktop_stages_parts_as_one_file() {
        let root = TempRoot::new("parts");
        let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
        let mut stage = pool.begin_stage().unwrap();
        let data = bytes(3, pool_io::CHUNK + 17);
        let parts = [&data[..3], &[], &data[3..]];
        let file = index(7);
        let cancel = CancelAt { polls: Cell::new(0), at: 4 };
        assert_eq!(pool.stage_parts(&mut stage, file, &parts, &cancel), Err(PoolError::Cancelled));
        assert_eq!(names(&stage.dir), [pool_io::STAGE_OWNER]);
        assert!(!pool.layout.file(file).exists());
        assert_eq!(pool.stage_parts(&mut stage, file, &parts, &NeverCancel), Ok(StageOutcome::Written));
        assert_eq!(pool.stage_immutable(&mut stage, file, &data, &NeverCancel), Ok(StageOutcome::Present));
        let mut other = pool.begin_stage().unwrap();
        let end = data.len() - 1;
        let changed = [data[end] ^ 1];
        assert_eq!(pool.stage_parts(&mut other, file, &[&data[..end], &changed], &NeverCancel), Err(PoolError::Exists));
        assert_eq!(names(&other.dir), [pool_io::STAGE_OWNER]);
        assert_eq!(pool.stage_parts(&mut other, file, &[&data[..end], &data[end..]], &NeverCancel), Ok(StageOutcome::Present));
        assert_eq!(std::fs::read(pool.layout.file(file)).unwrap(), data);
    }

    /// A streamed page goes straight into its claim in the fill's own small writes. The fill
    /// runs once to write and once per compare; a short or long fill stages nothing.
    #[test]
    fn pool_desktop_streams_a_page_into_its_claim() {
        use crate::cache::pool_publish::PoolBackend;
        let root = TempRoot::new("stream");
        let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
        let mut stage = pool.begin_stage().unwrap();
        let data = bytes(9, 2 * pool_io::CHUNK + 5);
        let (file, len) = (index(9), data.len() as u64);
        let runs = Cell::new(0);
        let stream = |pool: &DesktopPool, stage: &mut DesktopStage, data: &[u8], len: u64| {
            let mut fill = |w: &mut dyn StageWriter| {
                runs.set(runs.get() + 1);
                data.chunks(48).try_for_each(|row| w.write(row))
            };
            pool.stage_page_stream(stage, file, len, &mut fill, &NeverCancel)
        };
        let mut long = data.clone();
        long.push(0);
        assert_eq!(stream(&pool, &mut stage, &data[1..], len), Err(staged_len()));
        assert_eq!(stream(&pool, &mut stage, &long, len), Err(staged_len()));
        assert_eq!(names(&stage.dir), [pool_io::STAGE_OWNER]);
        assert!(!pool.layout.file(file).exists());
        runs.set(0);
        assert_eq!(stream(&pool, &mut stage, &data, len), Ok(StageOutcome::Written));
        assert_eq!(stream(&pool, &mut stage, &data, len), Ok(StageOutcome::Present));
        assert_eq!(std::fs::read(pool.layout.file(file)).unwrap(), data);
        let mut other = pool.begin_stage().unwrap();
        let mut changed = data.clone();
        changed[pool_io::CHUNK + 1] ^= 1;
        assert_eq!(stream(&pool, &mut other, &changed, len), Err(PoolError::Exists));
        assert_eq!(names(&other.dir), [pool_io::STAGE_OWNER], "a refused stream kept its claim");
        assert_eq!(stream(&pool, &mut other, &data, len), Ok(StageOutcome::Present));
        assert_eq!(runs.get(), 4, "a fresh stream must not compare first");
        assert_eq!(std::fs::read(pool.layout.file(file)).unwrap(), data);
    }

    #[test]
    fn prefilled_index_checks_the_exact_section_before_linking() {
        let root = TempRoot::new("index-span");
        let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
        let stage = pool.begin_stage().unwrap();
        let data = bytes(12, pool_io::CHUNK + 25);
        let parts = [&data[..8], &data[8..data.len() - 3], &data[data.len() - 3..]];
        let file = index(7);
        let prefill = |off| pool.stage_span(&stage, file, off, parts[1], &NeverCancel).unwrap().unwrap();
        assert_eq!(pool.finish_parts(&stage, file, &parts, Some(prefill(9)), &NeverCancel), Err(invalid_index_offset()));
        let mut other = parts[1].to_vec();
        other[0] ^= 1;
        assert_eq!(pool.finish_parts(&stage, file, &[parts[0], &other, parts[2]], Some(prefill(8)), &NeverCancel),
            Err(invalid_index_offset()));
        let cancel = CancelAt { polls: Cell::new(0), at: 2 };
        assert!(matches!(pool.stage_span(&stage, file, 8, parts[1], &cancel), Err(PoolError::Cancelled)));
        assert_eq!(names(&stage.dir), [pool_io::STAGE_OWNER]);
        let tail = (data.len() - 3) as u64;
        assert_eq!(prefill(8).append(tail - 1, parts[2], &NeverCancel).err(), Some(invalid_index_offset()));
        let span = prefill(8).append(tail + 1, parts[2], &NeverCancel).unwrap();
        assert_eq!(pool.finish_parts(&stage, file, &parts, Some(span), &NeverCancel), Err(invalid_index_offset()));
        let span = prefill(8).append(tail, parts[2], &NeverCancel).unwrap();
        assert!(!pool.layout.file(file).exists());
        assert_eq!(pool.finish_parts(&stage, file, &parts, Some(span), &NeverCancel), Ok(StageOutcome::Written));
        assert_eq!(std::fs::read(pool.layout.file(file)).unwrap(), data);
    }

    /// A stage cancelled before it starts, midway through its writes, or written but not yet
    /// linked is Cancelled and leaves no file, claim or temp.
    #[test]
    fn pool_desktop_cancelled_stage_leaves_nothing() {
        let root = TempRoot::new("cancel");
        let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
        let data = bytes(5, 3 * pool_io::CHUNK + 17);
        let mut stage = pool.begin_stage().unwrap();
        // polls: the start, one per chunk (4), before the link
        for at in [1, 3, 6] {
            let cancel = CancelAt { polls: Cell::new(0), at };
            assert_eq!(pool.stage_immutable(&mut stage, pack(5), &data, &cancel), Err(PoolError::Cancelled), "cancelled at poll {at}");
            assert_eq!(cancel.polls.get(), at);
            assert_eq!(names(&stage.dir), [pool_io::STAGE_OWNER], "cancelled at poll {at}");
            assert!(names(&pool.layout.kind_dir(PoolFileKind::Pack)).is_empty(), "cancelled at poll {at}");
        }
        assert_eq!(pool.stage_immutable(&mut stage, pack(5), &data, &CancelAt { polls: Cell::new(0), at: 7 }), Ok(StageOutcome::Written));
        drop(stage);
        assert!(names(&pool.layout.staging()).is_empty());
    }

    /// Read-only and verify pools refuse stage and publish with ReadOnly before touching a file,
    /// and still pin and read.
    #[test]
    fn pool_desktop_read_only_and_verify_refuse_writes() {
        let root = TempRoot::new("readonly");
        let missing = root.0.join("never");
        let tuple = |g, n: u8| GenTuple { generation: g, index_id: index(n).id, root_len: 1, root_sha256: Digest32::ZERO };
        for mode in [Mode::ReadOnly, Mode::Verify] {
            let ro = DesktopPool::open(&missing, mode).unwrap();
            assert_eq!(ro.begin_stage().err(), Some(PoolError::ReadOnly));
            assert_eq!(ro.compare_publish(None, &fence(&ro), &SelectorV2::new(tuple(1, 1), None).unwrap()), Err(PoolError::ReadOnly));
            assert!(!missing.exists(), "{mode:?} made the root");
        }
        let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
        let mut stage = pool.begin_stage().unwrap();
        let g1 = SelectorV2::new(stage_root(&pool, &mut stage, 1, 1), None).unwrap();
        assert_eq!(pool.compare_publish(None, &fence(&pool), &g1), Ok(PublishOutcome::Committed { generation: 1 }));
        let g2 = g1.advance(stage_root(&pool, &mut stage, 2, 2)).unwrap();
        for mode in [Mode::ReadOnly, Mode::Verify] {
            let ro = DesktopPool::open(&root.0, mode).unwrap();
            assert_eq!(ro.stage_immutable(&mut stage, pack(6), &bytes(6, 10), &NeverCancel), Err(PoolError::ReadOnly));
            assert_eq!(ro.compare_publish(Some(&g1), &fence(&ro), &g2), Err(PoolError::ReadOnly));
            assert!(!pool.layout.file(pack(6)).exists(), "{mode:?} staged");
            assert_eq!(read_selector(&pool.layout), Ok(Some(g1)), "{mode:?} published");
            assert_eq!(ro.probe_selector(), Ok(Some(g1)));
            assert_eq!(*ro.pin_generation().unwrap().unwrap().selector(), g1);
            let root = pool.layout.file(index(1));
            let whole = std::fs::read(&root).unwrap();
            std::fs::write(&root, bytes(1, whole.len())).unwrap();
            assert!(matches!(ro.pin_generation(), Err(PoolError::Wire(_))), "{mode:?} pinned a root that is no index");
            std::fs::write(&root, whole).unwrap();
        }
        assert_eq!(names(&stage.dir).len(), 3, "a refused stage left a claim");
    }

    /// A read-only or verify pin writes nothing, from the first open to the last read, and holds
    /// both advertised generations through its open files: a collection unlinks them and every
    /// byte still reads.
    #[test]
    fn pool_desktop_read_only_pin_writes_nothing_and_outlives_a_collection() {
        use crate::cache::pool_gc::{collect, GcPolicy};
        use crate::cache::pool_pack::{publish_merge, tests::{check_closure, committed, install, prove_fixture, shared_cert, small_goals, writer, Bodies}, FileIds, MergeBatch, MutationGate};
        use relax_pool_wire::TierRank;
        // every path under the root with its length, change stamp and link count
        fn tree(root: &Path) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
            let (mut out, mut todo) = (Vec::new(), vec![root.to_path_buf()]);
            while let Some(dir) = todo.pop() {
                for e in std::fs::read_dir(&dir).unwrap() {
                    let e = e.unwrap();
                    let m = e.metadata().unwrap();
                    if m.is_dir() { todo.push(e.path()); }
                    out.push((e.path(), m.len(), m.modified().unwrap()));
                }
            }
            out.push((root.to_path_buf(), 0, std::fs::metadata(root).unwrap().modified().unwrap()));
            out.sort();
            out
        }
        let root = TempRoot::new("ropin");
        let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
        let (gate, ids) = (MutationGate::new(), FileIds::seeded(31));
        let publish = |app: u32, f: u32| {
            let source = SourceFence { sequence: pool.source_sequence(), seal: crate::cache::pool_pack::tests::seal(app).source_seal };
            let proof = || source;
            let w = writer(&gate, &ids, &proof);
            let mut b = Bodies::default();
            b.add(f, shared_cert(f, 1), TierRank::O1, 4096);
            let batch = MergeBatch { functions: b.candidates(), data: vec![], apps: vec![install(app, &[f], 1, &[])] };
            committed(publish_merge(&pool, &w, &batch, &mut prove_fixture, &small_goals()).unwrap()).0
        };
        publish(1, 0);
        let pinned = publish(1, 1);
        assert!(pinned.previous.is_some());
        let before = tree(&root.0);
        let readers: Vec<_> = [Mode::ReadOnly, Mode::Verify].into_iter().map(|mode| {
            let ro = DesktopPool::open(&root.0, mode).unwrap();
            let (selector, model) = check_closure(&ro);
            assert_eq!(selector, pinned);
            let lease = ro.pin_generation().unwrap().unwrap();
            let files: Vec<PoolFile> = lease.open.read().unwrap().keys().copied().collect();
            assert!(files.len() >= model.packs.len() + 2, "{mode:?} left a file of its generations unopened");
            let bytes: Vec<Vec<u8>> = files.iter().map(|&f| std::fs::read(pool.layout.file(f)).unwrap()).collect();
            (ro, lease, files, bytes)
        }).collect();
        assert_eq!(tree(&root.0), before, "a read-only pin changed the pool");
        for f in 2..5 { publish(1, f); }
        let swept = collect(&pool, &gate, &GcPolicy { sweep: true, measure_dead: false }, &NeverCancel).unwrap();
        for (ro, lease, files, bytes) in &readers {
            assert!(files.iter().any(|f| swept.removed.contains(f)), "the collection kept the pinned files: {:?}", swept.removed);
            for (&f, want) in files.iter().zip(bytes) {
                let mut got = vec![0; ro.file_len(lease, f).unwrap() as usize];
                ro.read_at(lease, f, 0, &mut got).unwrap();
                assert_eq!(&got, want);
            }
        }
        let after = tree(&root.0);
        drop(readers);
        assert_eq!(tree(&root.0), after, "dropping a read-only pin changed the pool");
    }

    /// Publishes function `f` for app 1 as the next generation of `pool`.
    fn publish_next(pool: &DesktopPool, ids: &crate::cache::pool_pack::FileIds, f: u32) -> SelectorV2 {
        use crate::cache::pool_pack::{publish_merge, tests::{committed, install, prove_fixture, shared_cert, small_goals, writer, Bodies}, MergeBatch, MutationGate};
        let gate = MutationGate::new();
        let source = SourceFence { sequence: pool.source_sequence(), seal: crate::cache::pool_pack::tests::seal(1).source_seal };
        let proof = || source;
        let mut b = Bodies::default();
        b.add(f, shared_cert(f, 1), relax_pool_wire::TierRank::O1, 4096);
        let batch = MergeBatch { functions: b.candidates(), data: vec![], apps: vec![install(1, &[f], 1, &[])] };
        committed(publish_merge(pool, &writer(&gate, ids, &proof), &batch, &mut prove_fixture, &small_goals()).unwrap()).0
    }

    /// The pool files of `layout`.
    fn stored(layout: &PoolLayout) -> Vec<PathBuf> {
        [PoolFileKind::Pack, PoolFileKind::Index].iter().flat_map(|&k| names(&layout.kind_dir(k)).into_iter().map(move |n| layout.kind_dir(k).join(n))).collect()
    }

    const LOSSES: [fn(&Path); 5] = [
        |p| std::fs::remove_file(p).unwrap(),
        |p| std::fs::write(p, b"").unwrap(),
        |p| { let b = std::fs::read(p).unwrap(); std::fs::write(p, &b[..b.len() / 2]).unwrap() },
        |p| { let b = std::fs::read(p).unwrap(); std::fs::write(p, vec![0; b.len()]).unwrap() },
        |p| { let mut b = std::fs::read(p).unwrap(); *b.last_mut().unwrap() ^= 1; std::fs::write(p, b).unwrap() },
    ];

    /// A power loss that took any file of the newest generation: the next epoch selects the one
    /// before it, whole, for a reader that writes nothing too, and the pool publishes on from there.
    #[test]
    fn pool_desktop_power_loss_falls_back_to_the_last_whole_generation() {
        use crate::cache::pool_pack::{tests::check_closure, FileIds};
        let mut lost = 0;
        for at in 0.. {
            let mut damaged = false;
            for loss in LOSSES {
                let root = TempRoot::new("power");
                pool_io::set_epoch(&root.0, Some(5));
                let ids = FileIds::seeded(77);
                let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
                let g1 = publish_next(&pool, &ids, 0);
                let before = stored(&pool.layout);
                let g2 = publish_next(&pool, &ids, 1);
                assert_eq!(g2.previous, Some(g1.current));
                let Some(file) = stored(&pool.layout).into_iter().filter(|f| !before.contains(f)).nth(at) else { break };
                damaged = true;
                drop(pool);
                loss(&file);
                std::fs::write(PoolLayout::new(&root.0).epoch(), [0; 8]).unwrap();
                let ro = DesktopPool::open(&root.0, Mode::ReadOnly).unwrap();
                for _ in 0..2 { assert_eq!(check_closure(&ro).0.current, g1.current, "{}", file.display()); }
                assert_eq!(read_selector(&ro.layout), Ok(Some(g2)), "a reader changed the pool");
                let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
                assert_eq!(check_closure(&pool).0, SelectorV2::new(g1.current, None).unwrap(), "{}", file.display());
                assert_eq!(check_closure(&ro).0.current, g1.current);
                assert_eq!(publish_next(&pool, &ids, 2).previous, Some(g1.current));
                check_closure(&pool);
                lost += 1;
            }
            if !damaged { break; }
        }
        assert!(lost >= 3 * LOSSES.len(), "a generation is a root, a page and a pack: {lost}");
    }

    /// A lost selector gives way to the one it replaced. With nothing whole left the pool is a cold
    /// store, never an error. An intact pool stays as it is, whatever its mark says. So it is too where
    /// the epoch is not known, and no mark is left.
    #[test]
    fn pool_desktop_power_loss_of_the_selector_or_of_everything() {
        use crate::cache::pool_pack::{tests::check_closure, FileIds};
        for (loss, epoch) in LOSSES.into_iter().flat_map(|l| [(l, Some(5)), (l, None)]) {
            let root = TempRoot::new("power-all");
            pool_io::set_epoch(&root.0, epoch);
            let ids = FileIds::seeded(78);
            let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
            let layout = pool.layout.clone();
            let marked = || epoch.is_some_and(|e| pool_io::checked_in(&layout, e));
            let unmark = || { let _ = std::fs::remove_file(layout.epoch()); };
            let g1 = publish_next(&pool, &ids, 0);
            let g2 = publish_next(&pool, &ids, 1);
            for mark in [&[][..], &[1; 7], &[2; 8]] {
                std::fs::write(layout.epoch(), mark).unwrap();
                assert_eq!(check_closure(&DesktopPool::open(&root.0, Mode::On).unwrap()).0, g2);
                assert_eq!(marked(), epoch.is_some());
            }
            loss(&layout.selector());
            unmark();
            assert_eq!(check_closure(&DesktopPool::open(&root.0, Mode::ReadOnly).unwrap()).0, g1);
            assert_eq!(check_closure(&DesktopPool::open(&root.0, Mode::On).unwrap()).0, g1);
            for file in stored(&layout) { loss(&file); }
            unmark();
            assert!(DesktopPool::open(&root.0, Mode::Verify).unwrap().pin_generation().unwrap().is_none());
            let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
            assert!(pool.pin_generation().unwrap().is_none());
            assert_eq!(publish_next(&pool, &ids, 3).current.generation, 1);
            check_closure(&pool);
        }
    }

    /// A publisher that outlives its epoch trusts the pool no more. While the damage a new epoch finds
    /// cannot be settled, neither it nor a new open gives out the pool; then both have what is whole.
    #[test]
    fn a_retained_publisher_is_settled_again_in_a_new_epoch() {
        use crate::cache::pool_pack::FileIds;
        let root = TempRoot::new("retained");
        pool_io::set_epoch(&root.0, Some(1));
        let ids = FileIds::seeded(79);
        let writer = DesktopPool::open(&root.0, Mode::On).unwrap();
        let g1 = publish_next(&writer, &ids, 0);
        let before = stored(&writer.layout);
        let g2 = publish_next(&writer, &ids, 1);
        let kept = crate::store::desktop_pool(&root.0).unwrap();
        let selected = || kept.pin_generation().map(|pin| *pin.unwrap().selector());
        assert_eq!(selected(), Ok(g2));
        let slab = root.0.join(slab_build::FOLDER).join(slab_build::launch_name(&Digest32([7; 32])));
        std::fs::write(&slab, b"damaged").unwrap();
        let lost = stored(&writer.layout).into_iter().find(|f| !before.contains(f)).unwrap();
        std::fs::remove_file(lost).unwrap();

        pool_io::set_epoch(&root.0, Some(2));
        assert_eq!(writer.check_writes_locked(), Err(PoolError::Io), "a writer under the selector lock");
        pool_io::cut_after(Some(Step::EpochWrite));
        let (opened, pinned) = (crate::store::desktop_pool(&root.0).map(|_| ()), selected());
        pool_io::cut_after(None);
        assert!(opened.is_err() && pinned == Err(PoolError::Io), "{opened:?} {pinned:?}");
        assert!(pool_io::checked_in(&writer.layout, 1) && !writer.layout.epoch().with_extension("tmp").exists());
        let back = SelectorV2::new(g1.current, None).unwrap();
        assert!(Arc::ptr_eq(&crate::store::desktop_pool(&root.0).unwrap(), &kept));
        assert_eq!(selected(), Ok(back));
        assert!(pool_io::checked_in(&writer.layout, 2) && !slab.exists());
        assert_eq!(writer.check_writes(), Ok(()));

        // With no open in between, the publisher settles the pool itself.
        std::fs::write(&slab, b"damaged").unwrap();
        pool_io::set_epoch(&root.0, Some(3));
        assert_eq!(selected(), Ok(back));
        assert!(pool_io::checked_in(&writer.layout, 3) && !slab.exists());

        // In an epoch that is not known no check vouches for the next pin, of a publisher or of a
        // reader that writes nothing, and the slabs are no launch's.
        pool_io::set_epoch(&root.0, None);
        let reader = DesktopPool::open(&root.0, Mode::ReadOnly).unwrap();
        std::fs::write(&slab, b"new").unwrap();
        let named = stored(&writer.layout).into_iter().find(|f| before.contains(f)).unwrap();
        let bytes = std::fs::read(&named).unwrap();
        for _ in 0..2 {
            assert_eq!(selected(), Ok(back));
            assert_eq!(*reader.pin_generation().unwrap().unwrap().selector(), back);
            std::fs::write(&named, vec![0; bytes.len()]).unwrap();
            assert!(kept.pin_generation().unwrap().is_none() && reader.pin_generation().unwrap().is_none());
            std::fs::write(&named, &bytes).unwrap();
        }
        assert!(writer.pin_unrepaired().is_err_and(|e| e == PoolError::Io));
        assert_eq!(pool_io::settled_epoch(&root.0), None);
        assert!(Arc::ptr_eq(&crate::store::desktop_pool(&root.0).unwrap(), &kept));
        assert!(!slab.exists() && !writer.layout.epoch().exists());
        // A pin in one holds every file it checked.
        let pin = writer.pin_generation().unwrap().unwrap();
        assert!(pin.open.read().unwrap().keys().any(|&f| writer.layout.file(f) == named));
    }

    /// What was staged in an earlier epoch, or in one that is not known, is published only once all of
    /// it is read whole.
    #[test]
    fn a_generation_staged_before_the_epoch_ended_is_published_only_whole() {
        use crate::cache::pool_pack::tests::check_closure;
        for (staged, now) in [(Some(1), Some(2)), (Some(1), None), (None, None), (None, Some(2))] {
            for lose in [None].into_iter().chain(LOSSES.map(Some)) {
                let (root, from) = (TempRoot::new("staged"), TempRoot::new("staged-from"));
                pool_io::set_epoch(&root.0, staged);
                let source = DesktopPool::open(&from.0, Mode::On).unwrap();
                let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
                let mut stage = pool.begin_stage().unwrap();
                let (g1, g2, next) = stage_second(&source, &pool, &mut stage);
                let pack = next.iter().find(|f| f.extension().is_some_and(|e| e == "pack")).unwrap();

                pool_io::set_epoch(&root.0, now);
                if let Some(lose) = lose { lose(pack); }
                let published = pool.compare_publish(Some(&g1), &fence(&pool), &g2);
                if lose.is_none() {
                    assert_eq!(published, Ok(PublishOutcome::Committed { generation: 2 }), "{staged:?} {now:?}");
                    assert_eq!(check_closure(&pool).0, g2);
                } else {
                    assert_eq!(published, Err(PoolError::Wire(WireError::Invalid { field: "staged generation" })), "{staged:?} {now:?}");
                    assert_eq!(check_closure(&pool).0, g1);
                }
            }
        }
    }

    /// The files of generation 2 that `from` published, as `to` stages them beside generation 1.
    fn stage_second(from: &DesktopPool, to: &DesktopPool, stage: &mut DesktopStage) -> (SelectorV2, SelectorV2, Vec<PathBuf>) {
        let ids = crate::cache::pool_pack::FileIds::seeded(82);
        let g1 = publish_next(from, &ids, 0);
        let first = stored(&from.layout);
        let g2 = publish_next(from, &ids, 1);
        let mut put = |path: &PathBuf| {
            let file = crate::cache::pool_gc::parse_file_name(path.file_name().unwrap().to_str().unwrap()).unwrap();
            to.stage_immutable(stage, file, &std::fs::read(path).unwrap(), &NeverCancel).unwrap();
            to.layout.file(file)
        };
        first.iter().for_each(|path| { put(path); });
        assert_eq!(to.compare_publish(None, &fence(to), &g1), Ok(PublishOutcome::Committed { generation: 1 }));
        (g1, g2, stored(&from.layout).iter().filter(|f| !first.contains(f)).map(&mut put).collect())
    }

    /// A stage vouches for the files it staged, and for no other pool's: what another one staged before
    /// the epoch ended is read, whatever this one staged since.
    #[test]
    fn a_stage_does_not_vouch_for_the_files_of_another_pool() {
        use crate::cache::pool_pack::tests::check_closure;
        for lose in [None].into_iter().chain(LOSSES.map(Some)) {
            let (root, from) = (TempRoot::new("vouch"), TempRoot::new("vouch-from"));
            pool_io::set_epoch(&root.0, Some(1));
            let (source, a) = (DesktopPool::open(&from.0, Mode::On).unwrap(), DesktopPool::open(&root.0, Mode::On).unwrap());
            let mut stage = a.begin_stage().unwrap();
            let (g1, g2, next) = stage_second(&source, &a, &mut stage);
            pool_io::set_epoch(&root.0, Some(2));
            if let Some(lose) = lose { lose(next.iter().find(|f| f.extension().is_some_and(|e| e == "pack")).unwrap()); }
            let b = DesktopPool::open(&root.0, Mode::On).unwrap();
            let mut own = b.begin_stage().unwrap();
            b.stage_immutable(&mut own, pack(9), &bytes(9, 100), &NeverCancel).unwrap();
            let published = b.compare_publish(Some(&g1), &fence(&b), &g2);
            if lose.is_none() {
                assert_eq!(published, Ok(PublishOutcome::Committed { generation: 2 }));
            } else {
                assert_eq!(published, Err(PoolError::Wire(WireError::Invalid { field: "staged generation" })));
            }
            assert_eq!(check_closure(&b).0, if lose.is_none() { g2 } else { g1 });
        }
    }

    /// An epoch that comes back after one that was not known vouches for nothing written in between,
    /// whoever wrote it, and no slab of before is left.
    #[test]
    fn an_epoch_that_comes_back_is_checked_again() {
        use crate::cache::pool_pack::{tests::check_closure, FileIds};
        let root = TempRoot::new("back");
        let ids = FileIds::seeded(83);
        let (epoch, slab) = (root.0.join("epoch"), root.0.join(slab_build::FOLDER).join(slab_build::launch_name(&Digest32([7; 32]))));
        pool_io::set_epoch(&root.0, Some(1));
        let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
        let g1 = publish_next(&pool, &ids, 0);
        std::fs::write(&slab, b"before").unwrap();
        pool_io::set_epoch(&root.0, None);
        assert_eq!(*pool.pin_generation().unwrap().unwrap().selector(), g1);
        assert!(!epoch.exists() && !slab.exists());
        // (settled once: a pin after it leaves the slabs' folder alone)
        std::fs::write(&slab, b"since").unwrap();
        assert_eq!(*pool.pin_generation().unwrap().unwrap().selector(), g1);
        assert!(slab.exists());
        // A mark that is there all the same is gone before the selector changes.
        std::fs::write(&epoch, 1u64.to_le_bytes()).unwrap();
        let before = stored(&pool.layout);
        publish_next(&pool, &ids, 1);
        assert!(!epoch.exists());
        let new = stored(&pool.layout).into_iter().find(|f| !before.contains(f)).unwrap();
        std::fs::write(new, b"").unwrap();
        pool_io::set_epoch(&root.0, Some(1));
        assert_eq!(check_closure(&pool).0.current, g1.current);
        assert!(pool_io::checked_in(&pool.layout, 1) && !slab.exists());
    }

    /// A publisher that is not used while the epoch is not known learns from the mark alone that
    /// another one wrote the pool meanwhile.
    #[test]
    fn an_epoch_another_publisher_ended_is_checked_again() {
        use crate::cache::pool_pack::{tests::check_closure, FileIds};
        let root = TempRoot::new("ended");
        let ids = FileIds::seeded(86);
        pool_io::set_epoch(&root.0, Some(1));
        let a = DesktopPool::open(&root.0, Mode::On).unwrap();
        let g1 = publish_next(&a, &ids, 0);
        let before = stored(&a.layout);
        pool_io::set_epoch(&root.0, None);
        publish_next(&DesktopPool::open(&root.0, Mode::On).unwrap(), &ids, 1);
        std::fs::write(stored(&a.layout).into_iter().find(|f| !before.contains(f)).unwrap(), b"").unwrap();
        pool_io::set_epoch(&root.0, Some(1));
        assert_eq!(a.check_writes_locked(), Err(PoolError::Io), "a writer under the selector lock");
        assert_eq!(check_closure(&a).0, SelectorV2::new(g1.current, None).unwrap());
        assert!(pool_io::checked_in(&a.layout, 1));
        assert_eq!(publish_next(&a, &ids, 2).previous, Some(g1.current));
    }

    /// Nor does what a publisher staged count once another one ended the epoch, also where that one
    /// checked the pool again in the same epoch since, or the publisher is opened again.
    #[test]
    fn a_stage_vouches_only_under_the_mark_it_staged_in() {
        for again in [false, true] {
            let (root, from) = (TempRoot::new("mark"), TempRoot::new("mark-from"));
            pool_io::set_epoch(&root.0, Some(1));
            let (source, mut a) = (DesktopPool::open(&from.0, Mode::On).unwrap(), DesktopPool::open(&root.0, Mode::On).unwrap());
            let mut stage = a.begin_stage().unwrap();
            let (g1, g2, next) = stage_second(&source, &a, &mut stage);
            let mark = pool_io::settled_epoch(&root.0).unwrap();
            std::fs::remove_file(a.layout.epoch()).unwrap();
            let lost = next.iter().find(|f| f.extension().is_some_and(|e| e == "pack")).unwrap();
            let whole = std::fs::read(lost).unwrap();
            std::fs::write(lost, vec![0; whole.len()]).unwrap();
            DesktopPool::open(&root.0, Mode::On).unwrap();
            assert!(pool_io::settled_epoch(&root.0).is_some_and(|now| now != mark));
            if again { a = a.remount().unwrap(); }
            assert_eq!(a.compare_publish(Some(&g1), &fence(&a), &g2), Err(PoolError::Wire(WireError::Invalid { field: "staged generation" })));
            std::fs::write(lost, &whole).unwrap();
            assert_eq!(a.compare_publish(Some(&g1), &fence(&a), &g2), Ok(PublishOutcome::Committed { generation: 2 }));
        }
    }

    /// A file staged while a span of the same stage holds its claim is vouched for only once the span is
    /// done: one that fails removes the claim.
    #[test]
    fn a_stage_vouches_only_for_claims_it_finished() {
        let root = TempRoot::new("claims");
        let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
        let data = bytes(3, 100);
        let (mut other, mut stage) = (pool.begin_stage().unwrap(), pool.begin_stage().unwrap());
        pool.stage_immutable(&mut other, index(3), &data, &NeverCancel).unwrap();
        let vouched = |stage: &DesktopStage| pool.staged.lock().unwrap().files.get(&stage.dir).is_some_and(|files| files.contains(&index(3)));
        let span = pool.stage_span(&stage, index(3), 0, &data[..10], &NeverCancel).unwrap().unwrap();
        assert_eq!(pool.stage_immutable(&mut stage, index(3), &data, &NeverCancel), Ok(StageOutcome::Present));
        assert!(vouched(&other) && !vouched(&stage));
        assert!(span.append(5, &data[5..], &NeverCancel).is_err());
        assert!(!vouched(&stage) && !stage.dir.join(pool_io::file_name(index(3))).exists());
        assert_eq!(pool.stage_immutable(&mut stage, index(3), &data, &NeverCancel), Ok(StageOutcome::Present));
        assert!(vouched(&stage));
    }

    /// The base of a delta is read through the one handle the lease has of it, and a lease that checked
    /// its files opens no other.
    #[test]
    fn a_checked_lease_has_the_base_of_a_delta_and_opens_no_name() {
        let root = TempRoot::new("base");
        let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
        let base = bytes(1, 4096);
        std::fs::write(pool.layout.file(index(1)), &base).unwrap();
        let delta = [&b"RLXDIFF1"[..], &index(1).id.0, &4096u64.to_le_bytes()].concat();
        std::fs::write(pool.layout.file(index(2)), &delta).unwrap();
        std::fs::write(pool.layout.file(pack(4)), &base).unwrap();
        let mut lease = pool.unregistered(SelectorV2::new(GenTuple { generation: 1, index_id: index(2).id, root_len: 1, root_sha256: Digest32([1; 32]) }, None).unwrap());
        let opened = lease.open_file(index(2)).unwrap();
        lease.checked = true;
        std::fs::rename(pool.layout.file(index(1)), root.0.join("aside")).unwrap();
        std::fs::write(pool.layout.file(index(1)), vec![0; 4096]).unwrap();
        let kept = lease.stored_file(index(1)).unwrap();
        assert!(Arc::ptr_eq(&kept, &opened.delta.as_ref().unwrap().base));
        let mut got = vec![0; 4096];
        pool_io::read_exact_at(&kept, 0, &mut got).unwrap();
        assert!(got == base);
        assert!(matches!(lease.stored_file(pack(4)), Err(PoolError::NotFound)));
        assert_eq!(pool.file_len(&lease, pack(4)), Err(PoolError::NotFound));
    }

    /// A stage vouches for its files only while it lives, also for the pool opened after its own: what
    /// a collector swept since is no part of a publication.
    #[test]
    fn a_stage_that_ended_vouches_for_nothing() {
        use crate::cache::{pool_gc::{collect, GcPolicy}, pool_pack::{tests::check_closure, MutationGate}};
        let (root, from) = (TempRoot::new("swept"), TempRoot::new("swept-from"));
        let (source, pool) = (DesktopPool::open(&from.0, Mode::On).unwrap(), DesktopPool::open(&root.0, Mode::On).unwrap());
        let mut stage = pool.begin_stage().unwrap();
        let (g1, g2, next) = stage_second(&source, &pool, &mut stage);
        let pool = pool.remount().unwrap();
        assert!(!pool.staged.lock().unwrap().files.is_empty());
        drop(stage);
        assert!(pool.staged.lock().unwrap().files.is_empty());
        collect(&pool, &MutationGate::new(), &GcPolicy { sweep: true, measure_dead: false }, &NeverCancel).unwrap();
        assert!(next.iter().all(|f| !f.exists()));
        // Its root and page are staged again, its pack is not.
        let mut stage = pool.begin_stage().unwrap();
        let put = |stage: &mut DesktopStage, path: &PathBuf| {
            let file = crate::cache::pool_gc::parse_file_name(path.file_name().unwrap().to_str().unwrap()).unwrap();
            pool.stage_immutable(stage, file, &std::fs::read(source.layout.file(file)).unwrap(), &NeverCancel).unwrap();
        };
        let (packs, rest): (Vec<_>, Vec<_>) = next.iter().partition(|f| f.extension().is_some_and(|e| e == "pack"));
        for path in rest { put(&mut stage, path); }
        assert_eq!(pool.compare_publish(Some(&g1), &fence(&pool), &g2), Err(PoolError::Wire(WireError::Invalid { field: "staged generation" })));
        assert_eq!(check_closure(&pool).0, g1);
        for path in packs { put(&mut stage, path); }
        assert_eq!(pool.compare_publish(Some(&g1), &fence(&pool), &g2), Ok(PublishOutcome::Committed { generation: 2 }));
        assert_eq!(check_closure(&pool).0, g2);
    }

    /// Where the epoch is not known a pin falls back past a damaged selection, and the publication that
    /// follows starts from the same generation.
    #[test]
    fn a_publication_past_a_damaged_selection_starts_from_what_was_pinned() {
        use crate::cache::pool_pack::{tests::check_closure, FileIds};
        for (at, loss) in (0..2).flat_map(|at| LOSSES.map(|l| (at, l))) {
            let root = TempRoot::new("reconcile");
            pool_io::set_epoch(&root.0, None);
            let ids = FileIds::seeded(84);
            let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
            let g1 = publish_next(&pool, &ids, 0);
            let before = stored(&pool.layout);
            publish_next(&pool, &ids, 1);
            match at {
                0 => loss(&pool.layout.selector()),
                _ => loss(&stored(&pool.layout).into_iter().find(|f| !before.contains(f)).unwrap()),
            }
            assert_eq!(pool.pin_generation().unwrap().unwrap().selector().current, g1.current);
            assert_eq!(publish_next(&pool, &ids, 2).previous, Some(g1.current));
            check_closure(&pool);
        }
    }

    /// Where the epoch is not known a lease reads through the handles that were checked: other files
    /// under the same names, as another mount would have, do not reach it.
    #[test]
    fn a_pin_reads_the_files_it_checked() {
        let root = TempRoot::new("handles");
        pool_io::set_epoch(&root.0, None);
        let ids = crate::cache::pool_pack::FileIds::seeded(85);
        let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
        publish_next(&pool, &ids, 0);
        publish_next(&pool, &ids, 1);
        let reader = DesktopPool::open(&root.0, Mode::ReadOnly).unwrap();
        let pins = [&pool, &reader].map(|p| p.pin_generation().unwrap().unwrap());
        let files: Vec<_> = stored(&pool.layout).into_iter().map(|p| (std::fs::read(&p).unwrap(), p)).collect();
        for (whole, path) in &files {
            std::fs::remove_file(path).unwrap();
            std::fs::write(path, vec![0; whole.len()]).unwrap();
        }
        for (whole, path) in &files {
            let file = crate::cache::pool_gc::parse_file_name(path.file_name().unwrap().to_str().unwrap()).unwrap();
            for pin in &pins {
                let mut got = vec![0; whole.len()];
                pool_io::read_exact_at(&pin.open_file(file).unwrap().file, 0, &mut got).unwrap();
                assert!(got == *whole, "{}", path.display());
            }
        }
    }

    /// A file kept past its lease is the one that lease checked, neither what has its name now nor what
    /// a lease before kept.
    #[test]
    fn a_file_kept_past_its_lease_is_the_one_the_lease_checked() {
        use crate::cache::pool_publish::PoolPublisher;
        let root = TempRoot::new("kept");
        pool_io::set_epoch(&root.0, None);
        let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
        publish_next(&pool, &crate::cache::pool_pack::FileIds::seeded(87), 0);
        let path = stored(&pool.layout).into_iter().find(|f| f.extension().is_some_and(|e| e == "pack")).unwrap();
        let file = crate::cache::pool_gc::parse_file_name(path.file_name().unwrap().to_str().unwrap()).unwrap();
        let whole = std::fs::read(&path).unwrap();
        let read = |f: &File| { let mut got = vec![0; whole.len()]; pool_io::read_exact_at(f, 0, &mut got).unwrap(); got };
        let pool = PoolPublisher::new(pool);
        let asides = [1, 2].map(|n| root.0.join(format!("aside{n}")));

        let first = pool.pin_generation().unwrap().unwrap();
        std::fs::rename(&path, &asides[0]).unwrap();
        std::fs::write(&path, vec![0; whole.len()]).unwrap();
        let kept = pool.pin_file(&first, file).unwrap();
        assert!(read(&kept) == whole, "the file that has its name now");

        std::fs::write(&path, &whole).unwrap();
        let second = pool.pin_generation().unwrap().unwrap();
        std::fs::rename(&path, &asides[1]).unwrap();
        std::fs::write(&path, vec![0; whole.len()]).unwrap();
        std::fs::write(&asides[0], vec![0; whole.len()]).unwrap();
        let again = pool.pin_file(&second, file).unwrap();
        drop((first, second));
        assert!(read(&kept) != whole && read(&again) == whole, "what an earlier lease kept");
    }

    /// Two publishers on one root race from the same expectation: one commits, the other is
    /// Unchanged and sees the winner. Moved-source, repeated, stale and rollback publishes change
    /// nothing, nor does a candidate whose root is not staged whole.
    #[test]
    fn pool_desktop_lost_race_and_refused_publishes() {
        let root = TempRoot::new("race");
        let (a, b) = (DesktopPool::open(&root.0, Mode::On).unwrap(), DesktopPool::open(&root.0, Mode::On).unwrap());
        let (mut stage, _staged) = (a.begin_stage().unwrap(), b.begin_stage().unwrap());
        let ca = SelectorV2::new(stage_root(&a, &mut stage, 1, 1), None).unwrap();
        let cb = SelectorV2::new(stage_root(&a, &mut stage, 1, 2), None).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let (ra, rb) = std::thread::scope(|s| {
            let ta = s.spawn(|| {
                barrier.wait();
                a.compare_publish(None, &fence(&a), &ca)
            });
            let tb = s.spawn(|| {
                barrier.wait();
                b.compare_publish(None, &fence(&b), &cb)
            });
            (ta.join().unwrap(), tb.join().unwrap())
        });
        let won = match (ra, rb) {
            (Ok(PublishOutcome::Committed { generation: 1 }), Ok(PublishOutcome::Unchanged { observed: Some(w) })) if w == ca => ca,
            (Ok(PublishOutcome::Unchanged { observed: Some(w) }), Ok(PublishOutcome::Committed { generation: 1 })) if w == cb => cb,
            r => panic!("not one winner: {r:?}"),
        };
        assert_eq!(read_selector(&a.layout), Ok(Some(won)));
        let g2 = won.advance(stage_root(&a, &mut stage, 2, 3)).unwrap();
        b.note_source_mutation();
        let stale_source = SourceFence { sequence: 0, ..fence(&b) };
        assert_eq!(b.compare_publish(Some(&won), &stale_source, &g2), Ok(PublishOutcome::Unchanged { observed: Some(won) }), "the source moved");
        assert_eq!(b.compare_publish(Some(&won), &fence(&b), &g2), Ok(PublishOutcome::Committed { generation: 2 }));
        assert_eq!(a.compare_publish(Some(&won), &fence(&a), &g2), Ok(PublishOutcome::Unchanged { observed: Some(g2) }), "a republish");
        let other = won.advance(GenTuple { index_id: index(4).id, ..g2.current }).unwrap();
        assert_eq!(a.compare_publish(Some(&won), &fence(&a), &other), Ok(PublishOutcome::Unchanged { observed: Some(g2) }), "a stale writer");
        assert_eq!(a.compare_publish(Some(&g2), &fence(&a), &won), Err(PoolError::Wire(WireError::Stale { current: 2, proposed: 1 })), "a rollback");
        let unstaged = g2.advance(GenTuple { generation: 3, index_id: index(5).id, root_len: 10, root_sha256: Digest32([5; 32]) }).unwrap();
        assert_eq!(a.compare_publish(Some(&g2), &fence(&a), &unstaged), Err(PoolError::NotFound));
        let short = g2.advance(GenTuple { root_len: 9, ..stage_root(&a, &mut stage, 3, 6) }).unwrap();
        assert_eq!(a.compare_publish(Some(&g2), &fence(&a), &short), Err(PoolError::Wire(WireError::Invalid { field: "selected root length" })));
        assert_eq!(read_selector(&a.layout), Ok(Some(g2)));
        assert!(!a.layout.selector_tmp().exists());
    }

    /// A reader that pinned generation 1 reads it whole while generation 2 publishes, a pack it
    /// never opened before included; the next pin gets 2 advertising 1; each lease holds its own
    /// selector until dropped.
    #[test]
    fn pool_desktop_pinned_reader_survives_the_next_publish() {
        let root = TempRoot::new("pinned");
        let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
        let (p1, p2) = (bytes(11, 7000), bytes(12, 9000));
        let mut stage = pool.begin_stage().unwrap();
        assert_eq!(pool.stage_immutable(&mut stage, pack(11), &p1, &NeverCancel), Ok(StageOutcome::Written));
        let g1 = SelectorV2::new(stage_root(&pool, &mut stage, 1, 1), None).unwrap();
        assert_eq!(pool.compare_publish(None, &fence(&pool), &g1), Ok(PublishOutcome::Committed { generation: 1 }));
        drop(stage);
        let old = pool.pin_generation().unwrap().unwrap();
        let mut root1 = vec![0u8; empty_root(1).len()];
        pool.read_at(&old, index(1), 0, &mut root1).unwrap();
        assert_eq!(root1, empty_root(1));
        let mut stage = pool.begin_stage().unwrap();
        assert_eq!(pool.stage_immutable(&mut stage, pack(12), &p2, &NeverCancel), Ok(StageOutcome::Written));
        let g2 = g1.advance(stage_root(&pool, &mut stage, 2, 2)).unwrap();
        assert_eq!(pool.compare_publish(Some(&g1), &fence(&pool), &g2), Ok(PublishOutcome::Committed { generation: 2 }));
        assert_eq!(*old.selector(), g1);
        let mut got = vec![0u8; p1.len()];
        pool.read_at(&old, pack(11), 0, &mut got).unwrap();
        assert_eq!(got, p1);
        let new = pool.pin_generation().unwrap().unwrap();
        assert_eq!((new.selector().current, new.selector().previous), (g2.current, Some(g1.current)));
        let mut held: Vec<Vec<u8>> = names(&pool.layout.leases()).iter().map(|n| std::fs::read(pool.layout.leases().join(n)).unwrap()).collect();
        held.sort();
        let mut want = vec![g1.encode().unwrap().to_vec(), g2.encode().unwrap().to_vec()];
        want.sort();
        assert_eq!(held, want);
        drop(old);
        assert_eq!(names(&pool.layout.leases()).len(), 1);
        drop(new);
        assert!(names(&pool.layout.leases()).is_empty());
    }

    /// Staging cut after each write and link: an error, and the pool holds the file whole
    /// or not at all; no claim stays; staging it again settles.
    #[test]
    fn pool_desktop_staging_cut_at_every_step() {
        let root = TempRoot::new("cut-stage");
        let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
        let mut stage = pool.begin_stage().unwrap();
        for (n, step) in [(21, Step::StageWrite), (22, Step::StageLink)] {
            let data = bytes(n, 4000);
            pool_io::cut_after(Some(step));
            let r = pool.stage_immutable(&mut stage, pack(n), &data, &NeverCancel);
            pool_io::cut_after(None);
            assert_eq!(r, Err(PoolError::Io), "{step:?}");
            let linked = step == Step::StageLink;
            match std::fs::read(pool.layout.file(pack(n))) {
                Ok(found) => assert!(linked && found == data, "{step:?} left part of a file"),
                Err(e) => assert!(!linked && e.kind() == io::ErrorKind::NotFound, "{step:?} lost a linked file: {e}"),
            }
            assert!(!stage.dir.join(pool_io::file_name(pack(n))).exists(), "{step:?} left its claim");
            let again = if linked { StageOutcome::Present } else { StageOutcome::Written };
            assert_eq!(pool.stage_immutable(&mut stage, pack(n), &data, &NeverCancel), Ok(again), "{step:?}");
        }
    }

    /// Publication cut after each write and rename. Before the rename: an error, the old
    /// selector, no temp. From it on: Unknown, a whole selector on disk (the new one here, never
    /// a mix), and no more writes from that pool; reopening reads what was selected.
    #[test]
    fn pool_desktop_publish_cut_at_every_step() {
        let root = TempRoot::new("cut-publish");
        let mut pool = DesktopPool::open(&root.0, Mode::On).unwrap();
        let mut stage = pool.begin_stage().unwrap();
        let mut selected = SelectorV2::new(stage_root(&pool, &mut stage, 1, 1), None).unwrap();
        assert_eq!(pool.compare_publish(None, &fence(&pool), &selected), Ok(PublishOutcome::Committed { generation: 1 }));
        let mut next = selected.advance(stage_root(&pool, &mut stage, 2, 2)).unwrap();
        for step in [Step::SelectorWrite, Step::SelectorRename] {
            pool_io::cut_after(Some(step));
            let r = pool.compare_publish(Some(&selected), &fence(&pool), &next);
            pool_io::cut_after(None);
            assert!(!pool.layout.selector_tmp().exists(), "{step:?} left the temp");
            if step == Step::SelectorWrite {
                assert_eq!(r, Err(PoolError::Io), "{step:?}");
                assert_eq!(read_selector(&pool.layout), Ok(Some(selected)), "{step:?}");
                continue;
            }
            assert_eq!(r, Ok(PublishOutcome::Unknown), "{step:?}");
            assert_eq!(read_selector(&pool.layout), Ok(Some(next)), "{step:?}");
            assert_eq!(pool.begin_stage().err(), Some(PoolError::ReadOnly), "{step:?}: an uncertain pool staged");
            assert_eq!(pool.compare_publish(Some(&next), &fence(&pool), &next), Err(PoolError::ReadOnly), "{step:?}");
            drop(stage);
            pool = DesktopPool::open(&root.0, Mode::On).unwrap();
            selected = *pool.pin_generation().unwrap().unwrap().selector();
            assert_eq!(selected, next);
            stage = pool.begin_stage().unwrap();
            let (g, n) = (selected.current.generation + 1, selected.current.generation as u8 + 1);
            next = selected.advance(stage_root(&pool, &mut stage, g, n)).unwrap();
        }
    }
}
