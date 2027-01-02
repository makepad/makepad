//! Files in RAM and their write-back to the store.

use super::*;

/// A file in RAM.
pub(super) struct RamFile {
    pub(super) bytes: Lock<Vec<u8>>,
    // A file renamed into the store can still have open RAM descriptors.
    pub(super) renamed_ino: AtomicU64,
    pub(super) write_gen: AtomicU64,
    pub(super) source: AtomicBool,
    /// Persisted directly or through a source overlay or vault.
    pub(super) persist: AtomicBool,
    /// Written since its bytes last went to the store.
    pub(super) dirty: AtomicBool,
    /// Only home records have an envelope. Lock after bytes when taking a snapshot.
    pub(super) metadata: Lock<Option<Box<Metadata>>>,
    /// Nanoseconds since the epoch of the last mutation or explicit stamp.
    pub(super) mtime: AtomicI64,
    /// Optional explicit store KV key (e.g. `/overlay/src/<rel>` for a `/src/<rel>` edit);
    /// when empty, the file's VFS path is used directly.
    pub(super) store_key: Vec<u8>,
}

impl RamFile {
    pub(super) fn new(bytes: Vec<u8>, persist: bool, dirty: bool) -> Arc<RamFile> {
        Self::new_with_key(bytes, persist, dirty, Vec::new())
    }

    pub(super) fn new_with_key(bytes: Vec<u8>, persist: bool, dirty: bool, store_key: Vec<u8>) -> Arc<RamFile> {
        let mtime = if dirty { next_ram_mtime() } else { 0 };
        Arc::new(RamFile {
            bytes: Lock::new(bytes),
            renamed_ino: AtomicU64::new(0),
            write_gen: AtomicU64::new(0),
            source: AtomicBool::new(false),
            persist: AtomicBool::new(persist),
            dirty: AtomicBool::new(dirty),
            metadata: Lock::new(None),
            mtime: AtomicI64::new(mtime),
            store_key,
        })
    }

    pub(super) fn home(meta: Metadata, bytes: Vec<u8>, dirty: bool) -> Arc<Self> {
        let file = Self::new(bytes, true, dirty);
        file.mtime.store(meta.header.mtime_ns, Ordering::Relaxed);
        *file.metadata.lock() = Some(Box::new(meta));
        file
    }

    pub(super) fn snapshot(&self, path: &[u8]) -> Result<(Vec<u8>, u64), i32> {
        let bytes = self.bytes.lock();
        let data = if is_home(path) {
            let mut meta = self.metadata.lock();
            let meta = meta.get_or_insert_with(|| Box::new(Metadata::new(Kind::InlineFile, 0o644)));
            meta.header.mtime_ns = self.mtime.load(Ordering::Relaxed);
            meta.encode(&bytes)?
        } else { bytes.clone() };
        Ok((data, self.write_gen.load(Ordering::Acquire)))
    }

    // Called with bytes locked, including the generation bump and metadata publication.
    pub(super) fn mark_written(&self) {
        self.write_gen.fetch_add(1, Ordering::Release);
        self.mtime.store(next_ram_mtime(), Ordering::Relaxed);
        if self.source.load(Ordering::Acquire) { source_changed(); }
        if self.persist.load(Ordering::Relaxed) {
            self.dirty.store(true, Ordering::Release);
        }
    }

    pub(super) fn ino(&self, path: &[u8]) -> u64 {
        match self.renamed_ino.load(Ordering::Acquire) {
            0 => fs_store_lazy::ino(path, 0),
            ino => ino,
        }
    }

    /// The modification time it shows.
    pub(super) fn mtime(&self) -> i64 {
        match self.mtime.load(Ordering::Relaxed) {
            0 if self.metadata.lock().is_some() => 0,
            0 if self.persist.load(Ordering::Relaxed) => boot_secs().saturating_mul(NS_PER_SEC),
            0 => FILE_TIME * NS_PER_SEC,
            t => t,
        }
    }
}

/// Writes `file`'s bytes to the store under its store key when it changed since.
pub(super) fn write_back(file: &Arc<RamFile>, path: &[u8]) -> Result<bool, i32> {
    if !file.persist.load(Ordering::Acquire) || !file.dirty.swap(false, Ordering::AcqRel) {
        return Ok(false);
    }
    let key = if !file.store_key.is_empty() && is_src_overlay_file(path) { &file.store_key } else { path };
    // A copy, so the file's lock is not held across the store's commit. A copy of a secret's
    // plaintext is wiped before it goes back to the allocator.
    let (mut bytes, _) = file.snapshot(key).inspect_err(|_| file.dirty.store(true, Ordering::Release))?;
    WRITE_BACKS.note(bytes.len());
    let result = if vault_fs::contains(key) {
        let sealed = vault_fs::seal_put(key, &bytes);
        makepad_os_core::aead::wipe_bytes(&mut bytes);
        sealed
    } else {
        persist_put(key, &bytes)
    };
    result.map(|_| true).inspect_err(|_| file.dirty.store(true, Ordering::Release))
}

/// The path `file` has in RAM now (a rename since its open moved it), if it has one.
pub(super) fn current_path(file: &Arc<RamFile>, opened: &[u8]) -> Option<Vec<u8>> {
    let fs = FS.lock();
    if matches!(fs.ram.get(opened), Some(RamNode::File(f)) if Arc::ptr_eq(f, file)) { return Some(opened.to_vec()); }
    fs.ram.iter().find(|(_, node)| matches!(node, RamNode::File(f) if Arc::ptr_eq(f, file))).map(|(path, _)| path.clone())
}

/// Writes every persistent file (including `/src` overlays) that changed since it was last written back to the store.
/// The number written back; `Err` with the first error (the others are still tried).
pub fn flush_persistent_cache() -> Result<usize, i32> {
    let dirty: Vec<(Vec<u8>, Arc<RamFile>)> = {
        let _ns = PERSIST_NS.lock();
        let fs = FS.lock();
        fs.ram
            .iter()
            .filter_map(|(path, node)| match node {
                RamNode::File(f) if f.persist.load(Ordering::Acquire) && f.dirty.load(Ordering::Acquire) => Some((path.clone(), f.clone())),
                _ => None,
            })
            .collect()
    };
    let retry = vault_fs::flush_pending();
    let mut written = retry.unwrap_or(0);
    let mut first_err = retry.err();
    for (path, file) in dirty {
        let _guard = vault_fs::serialize(&path);
        let _ns = (!vault_fs::contains(&path)).then(|| PERSIST_NS.lock());
        if !matches!(FS.lock().ram.get(&path), Some(RamNode::File(f)) if Arc::ptr_eq(f, &file)) { continue; }
        match write_back(&file, &path) {
            Ok(true) => written += 1,
            Ok(false) => {}
            Err(e) => {
                first_err.get_or_insert(e);
            }
        }
    }
    // The folder stamps `touch_parent` left in RAM.
    let stamped: Vec<Vec<u8>> = FS.lock().dir_mtimes.keys().filter(|path| is_home(path)).cloned().collect();
    for path in stamped {
        let _ns = PERSIST_NS.lock();
        if let Err(e) = sync_dir_stamp(&path) { first_err.get_or_insert(e); }
    }
    if let Err(e) = mnt::flush_all() { first_err.get_or_insert(e); }
    match first_err {
        Some(e) => Err(e),
        None => Ok(written),
    }
}

/// Forgets the file in RAM at `path`, if there is one, so that the store's value under that
/// key is what the path names: after a `store_put` the next open reads what was put.
pub fn invalidate_ram_path(path: &str) {
    let _guard = vault_fs::serialize(path.as_bytes());
    let _ns = (is_persistent(path.as_bytes()) && _guard.is_none()).then(|| PERSIST_NS.lock());
    let removed = {
        let mut fs = FS.lock();
        let removed = fs.ram.remove(path.as_bytes());
        if removed.is_some() { fs.namespace_changed(path.as_bytes()); }
        removed
    };
    if _guard.is_some() { vault_fs::revoke(removed); }
}
