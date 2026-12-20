use super::super::{
    guard_write, io_err, make_ref, normalized, system_read_only, vault,
    EntryV1, FsErr, FsProvider, ProcessV1, ProviderCaps, ProviderId, ReplaceWriter,
};
use crate::PathRef;
use makepad_file_trash::{RestoreConflictPolicy, TrashContext, TrashEntry, TrashReceipt, TrashStore};
use std::fs::{self, File, FileType, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::{AtomicBool, AtomicU64, Ordering}};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

/// Host and MakepadOS share the std filesystem and the platform TrashStore.
#[derive(Clone)]
pub struct LocalFsProvider {
    id: ProviderId,
    epoch: Arc<AtomicU64>,
    store: Result<TrashStore, FsErr>,
    quarantine: fn(&Path) -> bool,
}

impl Default for LocalFsProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalFsProvider {
    pub fn new() -> Self {
        Self::from_store(TrashStore::system())
    }

    pub fn with_trash(store: TrashStore) -> Self {
        Self::from_store(Ok(store))
    }

    fn from_store(store: Result<TrashStore, FsErr>) -> Self {
        Self {
            id: ProviderId::new(),
            epoch: Arc::new(AtomicU64::new(1)),
            store,
            quarantine: |_| false,
        }
    }

    /// The embedding platform can supply its extended-attribute reader.
    pub fn with_quarantine(mut self, reader: fn(&Path) -> bool) -> Self {
        self.quarantine = reader;
        self
    }

    /// Invalidate outstanding references when the mount table changes.
    pub fn remount(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
    }

    fn trash_store(&self) -> Result<&TrashStore, FsErr> {
        self.store.as_ref().map_err(Clone::clone)
    }

    fn item(&self, path: &Path, resolved: &Path, meta: Option<&Metadata>) -> PathRef {
        let read_only = system_read_only(resolved) || system_read_only(path)
            || meta.is_some_and(|m| m.permissions().readonly());
        let mut item = make_ref(self.id(), self.mount_epoch(), path, read_only);
        item.quarantined = (self.quarantine)(resolved);
        item
    }

    fn entry(&self, path: &Path, resolved: &Path, ty: FileType, meta: Option<&Metadata>) -> Result<EntryV1, FsErr> {
        let kind = if ty.is_file() { "file" } else if ty.is_dir() { "dir" }
            else if ty.is_symlink() { "symlink" } else { "other" };
        let link_target = if ty.is_symlink() {
            Some(fs::read_link(path).map_err(|e| io_err(path, e))?)
        } else {
            None
        };
        #[cfg(unix)]
        let mode = meta.map(|m| m.mode() & 0o7777);
        #[cfg(not(unix))]
        let mode = None;
        Ok(EntryV1 {
            path: self.item(path, resolved, meta),
            kind,
            size: meta.filter(|m| !m.is_dir()).map(|m| m.len()),
            modified: meta.and_then(|m| m.modified().ok())
                .map(|t| match t.duration_since(UNIX_EPOCH) {
                    Ok(d) => d.as_secs() as i64,
                    Err(e) => -(e.duration().as_secs() as i64),
                }),
            mode,
            link_target,
        })
    }
}

// Check the submitted namespace and aliases, including an as-yet nonexistent
// suffix. Never follow a dangling link when creating a file or directory.
fn resolve(path: &Path, write: bool) -> Result<PathBuf, FsErr> {
    let absolute = std::path::absolute(path).map_err(|e| io_err(path, e))?;
    let lexical = normalized(&absolute);
    if vault(&absolute) || vault(&lexical) {
        return Err(FsErr::VaultRequiresShred(path.into()));
    }
    if write {
        guard_write(&lexical)?;
    }
    for ancestor in absolute.ancestors() {
        let base = match fs::canonicalize(ancestor) {
            Ok(base) => base,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if let Ok(link) = fs::read_link(ancestor) {
                    let target = normalized(&ancestor.with_file_name(link));
                    if vault(&target) {
                        return Err(FsErr::VaultRequiresShred(path.into()));
                    }
                    return Err(FsErr::ProtectedPath(path.into()));
                }
                continue;
            }
            Err(e) => return Err(io_err(path, e)),
        };
        let suffix = absolute.strip_prefix(ancestor).map_err(|_| FsErr::ProtectedPath(path.into()))?;
        if suffix.components().any(|c| c == std::path::Component::ParentDir) {
            return Err(FsErr::NotFound(path.into()));
        }
        let resolved = if suffix.as_os_str().is_empty() { base } else { normalized(&base.join(suffix)) };
        if vault(&resolved) {
            return Err(FsErr::VaultRequiresShred(path.into()));
        }
        if write {
            guard_write(&resolved)?;
            if fs::metadata(&resolved).is_ok_and(|m| m.permissions().readonly()) {
                return Err(FsErr::ReadOnlyVolume(path.into()));
            }
        }
        return Ok(resolved);
    }
    Err(FsErr::NotFound(path.into()))
}

// For operations on directory entries, resolve the parent but keep the final
// link itself. Follow the link for policy checks before acting on its name.
fn writable_entry(path: &Path) -> Result<PathBuf, FsErr> {
    resolve(path, true)?;
    let parent = path.parent().ok_or_else(|| FsErr::ProtectedPath(path.into()))?;
    let parent = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
    let entry = resolve(parent, false)?.join(path.file_name().ok_or_else(|| FsErr::ProtectedPath(path.into()))?);
    guard_write(&entry)?;
    Ok(entry)
}

impl FsProvider for LocalFsProvider {
    fn id(&self) -> ProviderId { self.id }
    fn label(&self) -> &str { "local" }
    fn mount_epoch(&self) -> u64 { self.epoch.load(Ordering::Acquire) }

    fn capabilities(&self, path: &Path) -> ProviderCaps {
        let target = resolve(path, false);
        let read_only = target.as_ref().map(|p| {
            system_read_only(p) || system_read_only(path) || fs::metadata(p).is_ok_and(|m| m.permissions().readonly())
        }).unwrap_or(true);
        ProviderCaps {
            read_only,
            trash_supported: !read_only && self.store.is_ok(),
            persistent: true,
            is_vault: matches!(target, Err(FsErr::VaultRequiresShred(_))),
        }
    }

    fn same_file(&self, a: &Path, b: &Path) -> bool {
        let (Ok(a), Ok(b)) = (resolve(a, false), resolve(b, false)) else { return false };
        if a == b { return true }
        #[cfg(unix)]
        if let (Ok(x), Ok(y)) = (fs::metadata(a), fs::metadata(b)) {
            return x.dev() == y.dev() && x.ino() == y.ino();
        }
        false
    }

    fn path_ref(&self, path: &Path) -> Result<PathRef, FsErr> {
        let resolved = resolve(path, false)?;
        Ok(self.item(path, &resolved, fs::metadata(&resolved).ok().as_ref()))
    }

    fn list_dir(&self, path: &Path, need_meta: bool, cancel: &AtomicBool) -> Result<Vec<EntryV1>, FsErr> {
        let base = resolve(path, false)?;
        let mut rows = Vec::new();
        for entry in fs::read_dir(&base).map_err(|e| io_err(path, e))? {
            if cancel.load(Ordering::Acquire) { break }
            let entry = entry.map_err(|e| io_err(path, e))?;
            let actual = entry.path();
            if vault(&actual) { continue }
            let child = path.join(entry.file_name());
            let ty = entry.file_type().map_err(|e| io_err(&actual, e))?;
            let resolved = if ty.is_symlink() {
                match resolve(&actual, false) {
                    Ok(p) => p,
                    Err(FsErr::VaultRequiresShred(_) | FsErr::ProtectedPath(_)) => continue,
                    Err(e) => return Err(e),
                }
            } else {
                actual
            };
            let meta = if need_meta {
                match entry.metadata() {
                    Ok(m) => Some(m),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(io_err(&child, e)),
                }
            } else {
                None
            };
            rows.push(self.entry(&child, &resolved, ty, meta.as_ref())?);
        }
        Ok(rows)
    }

    fn stat(&self, path: &Path) -> Result<EntryV1, FsErr> {
        let resolved = resolve(path, false)?;
        let meta = fs::symlink_metadata(path).map_err(|e| io_err(path, e))?;
        self.entry(path, &resolved, meta.file_type(), Some(&meta))
    }

    fn open_read(&self, path: &Path) -> Result<Box<dyn Read + Send>, FsErr> {
        let file = File::open(resolve(path, false)?).map_err(|e| io_err(path, e))?;
        Ok(Box::new(file))
    }

    fn open_write_exclusive(&self, path: &Path) -> Result<Box<dyn Write + Send>, FsErr> {
        Ok(Box::new(File::create_new(writable_entry(path)?).map_err(|e| io_err(path, e))?))
    }

    fn open_append(&self, path: &Path) -> Result<Box<dyn Write + Send>, FsErr> {
        let target = resolve(path, true)?;
        Ok(Box::new(OpenOptions::new().append(true).create(true).open(target).map_err(|e| io_err(path, e))?))
    }

    fn open_replace(&self, path: &Path) -> Result<Box<dyn ReplaceWriter>, FsErr> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let target = writable_entry(path)?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        loop {
            let seq = NEXT.fetch_add(1, Ordering::Relaxed);
            let tmp = target.with_file_name(format!(".msh-{}-{seq}", std::process::id()));
            if tmp == target { continue }
            match options.open(&tmp) {
                Ok(file) => return Ok(Box::new(Replacement {
                    tmp: Some(tmp),
                    file,
                    target,
                    epoch: self.mount_epoch(),
                    provider: self.clone(),
                })),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(io_err(path, e)),
            }
        }
    }

    fn rename_noreplace(&self, src: &Path, dst: &Path) -> Result<(), FsErr> {
        let src = writable_entry(src)?;
        let dst = writable_entry(dst)?;
        // Claim the destination before rename, including for a dangling link.
        let dir = fs::symlink_metadata(&src).map_err(|e| io_err(&src, e))?.is_dir();
        #[cfg(windows)]
        if dir {
            return fs::rename(src, &dst).map_err(|e| io_err(&dst, e));
        }
        if dir {
            fs::create_dir(&dst).map_err(|e| io_err(&dst, e))?;
        } else {
            File::create_new(&dst).map_err(|e| io_err(&dst, e))?;
        }
        if let Err(e) = fs::rename(src, &dst) {
            if dir { fs::remove_dir(&dst) } else { fs::remove_file(&dst) }
                .map_err(|cleanup| io_err(&dst, cleanup))?;
            return Err(io_err(&dst, e));
        }
        Ok(())
    }

    fn mkdir(&self, path: &Path, parents: bool) -> Result<(), FsErr> {
        let target = resolve(path, true)?;
        if parents { fs::create_dir_all(target) } else { fs::create_dir(target) }
            .map_err(|e| io_err(path, e))
    }

    fn touch(&self, path: &Path) -> Result<(), FsErr> {
        let target = resolve(path, true)?;
        OpenOptions::new().append(true).create(true).open(target)
            .and_then(|f| f.set_modified(SystemTime::now())).map_err(|e| io_err(path, e))
    }

    fn trash(&self, path: &Path) -> Result<TrashReceipt, FsErr> {
        let entry = writable_entry(path)?;
        self.trash_store()?.trash(entry, TrashContext { source_surface: "msh", desktop_pos: None })
    }

    fn trash_list(&self) -> Result<Vec<TrashEntry>, FsErr> {
        let mut entries = self.trash_store()?.list()?;
        entries.retain(|entry| resolve(&entry.original_path, false).is_ok());
        Ok(entries)
    }

    fn trash_restore(&self, id: &str) -> Result<PathBuf, FsErr> {
        let store = self.trash_store()?;
        let entry = store.list()?.into_iter().find(|e| e.id == id).ok_or_else(|| FsErr::NotFound(id.into()))?;
        writable_entry(&entry.original_path)?;
        store.put_back(id, RestoreConflictPolicy::Fail).map(|(path, _)| path)
    }

    fn trash_empty(&self, ids: &[String], cancel: &AtomicBool) -> Result<(), FsErr> {
        let store = self.trash_store()?;
        let mut selected = Vec::new();
        for entry in store.list()? {
            if ids.is_empty() || ids.contains(&entry.id) {
                resolve(&entry.original_path, false)?;
                selected.push(entry.id);
            }
        }
        store.empty_trash(Some(&selected), cancel, &mut |_| {})
    }

    fn remove_permanent(&self, path: &Path, recursive: bool) -> Result<(), FsErr> {
        let target = writable_entry(path)?;
        let meta = fs::symlink_metadata(&target).map_err(|e| io_err(path, e))?;
        if recursive && meta.is_dir() {
            fs::remove_dir_all(target)
        } else {
            fs::remove_file(target)
        }.map_err(|e| io_err(path, e))
    }

    fn list_processes(&self) -> Result<Vec<ProcessV1>, FsErr> {
        super::process::list()
    }

    fn signal_process(&self, pid: u32, sig: i32) -> Result<(), FsErr> {
        super::process::signal(pid, sig)
    }
}

struct Replacement {
    tmp: Option<PathBuf>,
    file: File,
    target: PathBuf,
    epoch: u64,
    provider: LocalFsProvider,
}

impl Replacement {
    fn owns(&self, tmp: &Path) -> bool {
        if !resolve(tmp, false).is_ok_and(|resolved| resolved == tmp) { return false }
        let Ok(current) = fs::symlink_metadata(tmp) else { return false };
        if !current.is_file() { return false }
        #[cfg(unix)]
        {
            self.file.metadata().is_ok_and(|original| original.dev() == current.dev() && original.ino() == current.ino())
        }
        #[cfg(not(unix))]
        { true }
    }
}

impl Write for Replacement {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> { self.file.write(data) }
    fn flush(&mut self) -> io::Result<()> { self.file.flush() }
}

impl ReplaceWriter for Replacement {
    fn commit(mut self: Box<Self>) -> Result<(), FsErr> {
        let Some(tmp) = &self.tmp else { return Err(FsErr::ProtectedPath(self.target.clone())) };
        if self.epoch != self.provider.mount_epoch() || writable_entry(&self.target)? != self.target
            || !self.owns(tmp)
        {
            return Err(FsErr::ProtectedPath(self.target.clone()));
        }
        self.file.sync_all().and_then(|_| fs::rename(tmp, &self.target)).map_err(|e| io_err(&self.target, e))?;
        self.tmp = None;
        Ok(())
    }
}

impl Drop for Replacement {
    fn drop(&mut self) {
        if let Some(tmp) = &self.tmp {
            if self.owns(tmp) {
                let _ = fs::remove_file(tmp);
            }
        }
    }
}
