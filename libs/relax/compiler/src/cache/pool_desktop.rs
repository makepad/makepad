//! The desktop backend of the global function pool (relax_pool_wire): [`DesktopPool`] reads,
//! stages into and publishes one private pool root (pool_io.rs layout). Every process of one trust
//! scope opens the same root. Leases and stages are files their owners hold locked, so a collector
//! sees which generations and staged files are in use; collection itself is not here.

use super::pool_io::{self, check_cancel, check_writable, compare_stream, parts_len, pool_error, read_selector, staged_len, PoolLayout, SelectorLock, Step};
use super::pool_index::is_paged;
use super::pool_delta;
use super::pool_identity::CrateLogicalId;
use super::pool_pack::{digest, WireSha};
use super::pool_publish::{write_parts, StageFill, StageWriter};
use super::pool_runtime::desktop_key_for_root;
use super::{CacheView, Mode, PoolBackendMode};
use crate::codedb::{AppRecipe, CrateIdentity, Error as InputError, Input};
use relax_pool_wire::recipe::AppSeal;
use relax_pool_wire::{page::Catalog, recipe::AppKey, checked_range, to_usize, index::{Index, Section}, Cancel, NeverCancel, PoolError, PoolFile, PoolFileKind, PoolLease, PoolPublisher, PoolReader, PoolStager, PublishOutcome,
    SelectorV2, SourceFence, StageOutcome, WireError};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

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
    uncertain: AtomicBool,
    /// the `<seq>` of the next lease or stage name
    next_seq: AtomicU64,
    /// the only app its reader asks for (None: any): what pin_open opens
    app: Option<AppKey>,
}

impl DesktopPool {
    /// The pool at `root`. Mode::On makes its folders (owner-only); read-only and verify make
    /// nothing, and a missing root is a cold store. Err(reason): the root is not this user's
    /// private folder, or cannot be made.
    pub fn open(root: &Path, mode: Mode) -> Result<DesktopPool, String> {
        let layout = PoolLayout::new(root);
        if mode == Mode::On {
            let dirs = layout.dirs();
            let fresh = dirs.iter().any(|d| !d.is_dir());
            for d in &dirs {
                crate::pack::ensure_private_dir(d)?;
            }
            if fresh {
                pool_io::sync_dir(root).map_err(|e| format!("{}: {e}", root.display()))?;
            }
        } else if root.exists() {
            crate::pack::ensure_private_dir(root)?;
        }
        Ok(DesktopPool { layout, mode, source_sequence: Arc::default(), uncertain: AtomicBool::new(false), next_seq: AtomicU64::new(0), app: None })
    }

    /// Reconciliation changes write authority, while outstanding watchers
    /// and batches must continue to refer to the same mutation sequence.
    pub(super) fn remount(&self) -> Result<Self, String> {
        let mut fresh = Self::open(self.layout.root(), self.mode)?;
        fresh.source_sequence = self.source_sequence.clone();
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
    /// its handle. Work scales with the packs the generations name.
    fn pin_open(&self) -> Result<Option<DesktopLease>, PoolError> {
        let Some(_lock) = SelectorLock::shared_readonly(&self.layout)? else { return Ok(None) };
        let Some(selector) = read_selector(&self.layout)? else { return Ok(None) };
        let lease = DesktopLease { selector, layout: self.layout.clone(), path: None, owner: None, open: RwLock::default() };
        for (tuple, current) in [(Some(selector.current), true), (selector.previous, false)] {
            let Some(tuple) = tuple else { continue };
            let file = PoolFile { kind: PoolFileKind::Index, id: tuple.index_id };
            let held = (|| {
                let mut root = vec![0; to_usize(self.file_len(&lease, file)?, "root length")?];
                self.read_at(&lease, file, 0, &mut root)?;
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

    /// Err(ReadOnly) for a read-only or verify cache, and once a publish ended Unknown.
    pub(super) fn check_writes(&self) -> Result<(), PoolError> {
        check_writable(self.mode)?;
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

    /// Stage the `len` bytes `fill` writes through a single claim and durable link. The claim may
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
        pool_io::order(f).and_then(|()| pool_io::after(Step::StageSync)).map_err(pool_error)?;
        check_cancel(cancel)?;
        // a link never replaces a name: the create-exclusive step
        match std::fs::hard_link(claim, target).and_then(|()| pool_io::after(Step::StageLink)) {
            Ok(()) => {}
            // another stage linked it first
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return compare_stream(target, len, fill, cancel)?.ok_or(PoolError::NotFound),
            Err(e) => return Err(pool_error(e)),
        }
        pool_io::order_dir(&self.layout.kind_dir(file.kind)).and_then(|()| pool_io::after(Step::StageDirSync)).map_err(pool_error)?;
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
    open: RwLock<HashMap<PoolFile, Arc<OpenFile>>>,
}

/// A pool file a lease opened, and its length: a pool file never changes.
pub(super) struct OpenFile {
    file: File,
    len: u64,
    delta: Option<pool_delta::Delta>,
}

impl OpenFile {
    pub(super) fn open(layout: &PoolLayout, key: PoolFile) -> Result<Self, PoolError> {
        let file = File::open(layout.file(key)).map_err(pool_error)?;
        let len = file.metadata().map_err(pool_error)?.len();
        let delta = if key.kind == PoolFileKind::Index { pool_delta::Delta::open(layout, &file, len)? } else { None };
        Ok(Self { len: delta.as_ref().map_or(len, |d| d.len), file, delta })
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

    fn open_file(&self, file: PoolFile) -> Result<Arc<OpenFile>, PoolError> {
        if let Some(f) = self.open.read().unwrap_or_else(|e| e.into_inner()).get(&file) {
            return Ok(f.clone());
        }
        let opened = OpenFile::open(&self.layout, file)?;
        let mut open = self.open.write().unwrap_or_else(|e| e.into_inner());
        Ok(open.entry(file).or_insert_with(|| Arc::new(opened)).clone())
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

impl relax_pool_wire::MappedBytes for crate::pack::Bytes {}

impl PoolReader for DesktopPool {
    type Lease = DesktopLease;

    /// The selector, read and decoded under the shared selector lock, and a lease registered before
    /// the lock is released, so no collection runs in between. A read-only or verify pool writes
    /// nothing and pins through its open files (pin_open).
    fn pin_generation(&self) -> Result<Option<DesktopLease>, PoolError> {
        if self.mode != Mode::On { return self.pin_open(); }
        let _lock = SelectorLock::shared(&self.layout)?;
        let Some(selector) = read_selector(&self.layout)? else { return Ok(None) };
        let dir = self.layout.leases();
        if let Err(e) = pool_io::create_private_dir(&dir) {
            if e.kind() != io::ErrorKind::AlreadyExists {
                return Err(pool_error(e));
            }
        }
        let (path, mut file) = self.create_unique(&dir, ".lease", crate::os::proc::create_private)?;
        let mut lease = DesktopLease { selector, layout: self.layout.clone(), path: Some(path), owner: None, open: RwLock::default() };
        file.lock_shared().map_err(pool_error)?;
        file.write_all(&selector.encode()?).map_err(pool_error)?;
        lease.owner = Some(file);
        Ok(Some(lease))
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
}

impl Drop for DesktopStage {
    fn drop(&mut self) {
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
        self.check_writes()?;
        let (dir, ()) = self.create_unique(&self.layout.staging(), "", pool_io::create_private_dir)?;
        let mut stage = DesktopStage { layout: self.layout.clone(), dir, owner: None };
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
    fn claim(&self, stage: &DesktopStage, claim: &Path, cancel: &dyn Cancel) -> Result<Option<File>, PoolError> {
        self.check_writes()?;
        check_cancel(cancel)?;
        if self.layout != stage.layout { return Err(WireError::Invalid { field: "foreign pool stage" }.into()); }
        // Even an existing stage may claim an orphan. Register before a collector
        // scans claims or after it sweeps, then write without the selector lock.
        let _lock = SelectorLock::shared(&self.layout)?;
        self.check_writes()?;
        match crate::os::proc::create_private(claim) {
            Ok(f) => Ok(Some(f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(None),
            Err(e) => Err(pool_error(e)),
        }
    }

    /// The binding table is ready before the cold tables or page header.
    /// Its claim stays private until the regular stage sync and atomic link.
    pub(super) fn stage_span<'a>(&self, stage: &DesktopStage, file: PoolFile, offset: u64, bytes: &'a [u8],
        cancel: &dyn Cancel) -> Result<Option<IndexSpan<'a>>, PoolError> {
        if file.kind != PoolFileKind::Index { return Err(invalid_index_offset()); }
        let path = stage.dir.join(pool_io::file_name(file));
        let Some(file) = self.claim(stage, &path, cancel)? else { return Ok(None) };
        IndexSpan { path, file, written: Vec::new() }.append(offset, bytes, cancel).map(Some)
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
    /// the file whole, and the write is flushed before its link names it in the pool. A failure or
    /// cancel removes the claim. A file already linked stays whole.
    pub(super) fn finish_stream(&self, stage: &DesktopStage, file: PoolFile, len: u64, fill: &mut StageFill<'_>,
        span: Option<IndexSpan<'_>>, cancel: &dyn Cancel) -> Result<StageOutcome, PoolError> {
        let target = self.layout.file(file);
        let claim = stage.dir.join(pool_io::file_name(file));
        let (mut f, written) = match span {
            Some(mut span) => {
                if span.path != claim || self.layout != stage.layout { return Err(invalid_index_offset()); }
                self.check_writes()?;
                span.file.rewind().map_err(pool_error)?;
                (span.file, span.written)
            }
            None => match self.claim(stage, &claim, cancel)? {
                Some(f) => (f, Vec::new()),
                None => return compare_stream(&target, len, fill, cancel)?.ok_or(PoolError::NotFound),
            }
        };
        let staged = self.stage_claimed(&mut f, &claim, file, len, fill, &written, cancel);
        if staged.is_err() {
            drop(f);
            let _ = std::fs::remove_file(&claim);
        }
        staged
    }
}

impl PoolPublisher for DesktopPool {
    /// Under the exclusive selector lock: the compare (selector, source sequence, advance), the
    /// candidate's root present at its length, then the next selector written and flushed beside
    /// the current one, renamed over it and the root folder flushed. A failure before the rename
    /// is an error with nothing selected changed; from the rename on it is Unknown, and this pool
    /// writes nothing more. The fence's seal is proved by the candidate's index, not here.
    fn compare_publish(&self, expected: Option<&SelectorV2>, source: &SourceFence, candidate: &SelectorV2) -> Result<PublishOutcome, PoolError> {
        self.check_writes()?;
        let _lock = SelectorLock::exclusive(&self.layout)?;
        self.check_writes()?;
        // a damaged selector is an error: only an explicit reset replaces it
        let observed = read_selector(&self.layout)?;
        if observed.as_ref() == Some(candidate) || observed.as_ref() != expected || source.sequence != self.source_sequence() {
            return Ok(PublishOutcome::Unchanged { observed });
        }
        SelectorV2::validate_advance(observed.as_ref(), candidate)?;
        let root = PoolFile { kind: PoolFileKind::Index, id: candidate.current.index_id };
        if std::fs::metadata(self.layout.file(root)).map_err(pool_error)?.len() != candidate.current.root_len {
            return Err(WireError::Invalid { field: "selected root length" }.into());
        }
        let bytes = candidate.encode()?;
        let tmp = self.layout.selector_tmp();
        // only a lock holder writes it: one left is a dead publisher's
        let _ = std::fs::remove_file(&tmp);
        let written = crate::os::proc::create_private(&tmp).and_then(|mut f| {
            f.write_all(&bytes)?;
            pool_io::after(Step::SelectorWrite)?;
            pool_io::order(&f)?;
            pool_io::after(Step::SelectorSync)
        });
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(pool_error(e));
        }
        let replaced = std::fs::rename(&tmp, self.layout.selector())
            .and_then(|()| pool_io::after(Step::SelectorRename))
            .and_then(|()| pool_io::order_dir(self.layout.root()))
            .and_then(|()| pool_io::after(Step::SelectorDirSync));
        if replaced.is_err() {
            self.uncertain.store(true, Ordering::Release);
            return Ok(PublishOutcome::Unknown);
        }
        Ok(PublishOutcome::Committed { generation: candidate.current.generation })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use relax_pool_wire::{Digest32, FileId16, GenTuple, NeverCancel};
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
        let mut recipe = AppRecipe { root: 0, crates: vec![krate], order: FrontOrder { set: 1, identity: 2, common: 0 }, provided_host: None };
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
        let root = bytes(n, 100 + n as usize);
        assert_eq!(pool.stage_immutable(stage, index(n), &root, &NeverCancel), Ok(StageOutcome::Written));
        GenTuple { generation: g, index_id: index(n).id, root_len: root.len() as u64, root_sha256: Digest32([n; 32]) }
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
            assert!(matches!(ro.pin_generation(), Err(PoolError::Wire(_))), "{mode:?} pinned a root that is no index");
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

    /// Two publishers on one root race from the same expectation: one commits, the other is
    /// Unchanged and sees the winner. Moved-source, repeated, stale and rollback publishes change
    /// nothing, nor does a candidate whose root is not staged whole.
    #[test]
    fn pool_desktop_lost_race_and_refused_publishes() {
        let root = TempRoot::new("race");
        let (a, b) = (DesktopPool::open(&root.0, Mode::On).unwrap(), DesktopPool::open(&root.0, Mode::On).unwrap());
        let mut stage = a.begin_stage().unwrap();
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
        let short = g2.advance(GenTuple { root_len: 99, ..stage_root(&a, &mut stage, 3, 6) }).unwrap();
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
        let mut root1 = vec![0u8; 101];
        pool.read_at(&old, index(1), 0, &mut root1).unwrap();
        assert_eq!(root1, bytes(1, 101));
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

    /// Staging cut after each write, flush and link: an error, and the pool holds the file whole
    /// or not at all; no claim stays; staging it again settles.
    #[test]
    fn pool_desktop_staging_cut_at_every_step() {
        let root = TempRoot::new("cut-stage");
        let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
        let mut stage = pool.begin_stage().unwrap();
        for (n, step) in [(21, Step::StageWrite), (22, Step::StageSync), (23, Step::StageLink), (24, Step::StageDirSync)] {
            let data = bytes(n, 4000);
            pool_io::cut_after(Some(step));
            let r = pool.stage_immutable(&mut stage, pack(n), &data, &NeverCancel);
            pool_io::cut_after(None);
            assert_eq!(r, Err(PoolError::Io), "{step:?}");
            let linked = matches!(step, Step::StageLink | Step::StageDirSync);
            match std::fs::read(pool.layout.file(pack(n))) {
                Ok(found) => assert!(linked && found == data, "{step:?} left part of a file"),
                Err(e) => assert!(!linked && e.kind() == io::ErrorKind::NotFound, "{step:?} lost a linked file: {e}"),
            }
            assert!(!stage.dir.join(pool_io::file_name(pack(n))).exists(), "{step:?} left its claim");
            let again = if linked { StageOutcome::Present } else { StageOutcome::Written };
            assert_eq!(pool.stage_immutable(&mut stage, pack(n), &data, &NeverCancel), Ok(again), "{step:?}");
        }
    }

    /// Publication cut after each write, flush and rename. Before the rename: an error, the old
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
        for step in [Step::SelectorWrite, Step::SelectorSync, Step::SelectorRename, Step::SelectorDirSync] {
            pool_io::cut_after(Some(step));
            let r = pool.compare_publish(Some(&selected), &fence(&pool), &next);
            pool_io::cut_after(None);
            assert!(!pool.layout.selector_tmp().exists(), "{step:?} left the temp");
            if matches!(step, Step::SelectorWrite | Step::SelectorSync) {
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
