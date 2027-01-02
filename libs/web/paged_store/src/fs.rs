//! Storage operations relative to a private profile directory.

use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

pub const MAX_REL_PATH_BYTES: usize = 80;

pub(crate) fn root_bytes(root: &Path) -> usize {
    root.as_os_str().len()
}

/// The backend protocol for making a namespace change persistent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamespaceDurability {
    PosixDirSync,
    WindowsWriteThrough,
    /// Each name change commits its own store transaction (flush, superblock, flush)
    /// before it returns, a file sync writes the whole file in one, and a directory
    /// rename is journaled. A directory sync then has nothing left to write.
    MakepadOsStoreJournal,
}

/// Only a verified directory barrier permits strict power-loss durability.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FsCaps {
    pub positional_io_concurrent: bool,
    pub whole_file_sync_fallback: bool,
    pub namespace_durability: NamespaceDurability,
    pub strict_dir_ordering_verified: bool,
    pub max_abs_path_bytes: usize,
}

impl Default for FsCaps {
    fn default() -> Self {
        Self {
            positional_io_concurrent: true,
            whole_file_sync_fallback: false,
            namespace_durability: NamespaceDurability::PosixDirSync,
            strict_dir_ordering_verified: true,
            max_abs_path_bytes: if cfg!(target_vendor = "apple") { 1024 } else { 4096 },
        }
    }
}

impl FsCaps {
    pub fn windows() -> Self {
        Self {
            positional_io_concurrent: false,
            namespace_durability: NamespaceDurability::WindowsWriteThrough,
            strict_dir_ordering_verified: false,
            max_abs_path_bytes: 32_767,
            ..Self::default()
        }
    }

    /// Changes reach the disk in program order. A file rename puts the new name
    /// before it deletes the old one, so a power cut between them leaves an orphan
    /// temporary, which recovery removes as it would an unrenamed one.
    pub fn makepad_store() -> Self {
        Self {
            whole_file_sync_fallback: true,
            namespace_durability: NamespaceDurability::MakepadOsStoreJournal,
            strict_dir_ordering_verified: true,
            max_abs_path_bytes: 192,
            ..Self::default()
        }
    }
}

/// A positioned file handle. Implementations never open in append mode.
pub trait PageFile: Send + Sync {
    /// Coalesce WAL I/O for backends that authenticate whole sectors.
    fn prefers_full_blocks(&self) -> bool { false }
    /// File offset between consecutive logical pages, including sector padding.
    fn block_stride(&self) -> u64 { crate::format::BLOCK }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()>;
    /// False means the redundant slot did not authenticate. I/O failures
    /// propagate even when the other slot holds valid metadata.
    fn read_anchor(&self, slot: u8, buf: &mut crate::Page) -> io::Result<bool> {
        self.read_exact_at(buf, u64::from(slot) * crate::format::BLOCK)?;
        Ok(true)
    }
    fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()>;
    fn len(&self) -> io::Result<u64>;
    fn is_empty(&self) -> io::Result<bool> {
        Ok(self.len()? == 0)
    }
    fn set_len(&self, len: u64) -> io::Result<()>;
    /// Reserve an empty main file. Only the unused second anchor needs
    /// to read back as zeroes before the first transaction is written.
    fn reserve_main(&self, len: u64) -> io::Result<()> { self.set_len(len) }
    fn sync_data(&self) -> io::Result<()>;
    fn sync_all(&self) -> io::Result<()>;
    fn durable_sync(&self) -> io::Result<()> {
        if cfg!(any(target_vendor = "apple", windows)) {
            self.sync_all()
        } else {
            self.sync_data()
        }
    }
}

/// The exclusive lock lasts until the owner drops the guard.
pub trait LockGuard: Send + Sync {}

/// All names are slash-separated relative paths. The empty path denotes the root.
pub trait StorageFs: Send + Sync {
    fn caps(&self) -> FsCaps;
    fn abs_root_len(&self) -> usize;
    fn open_page_file(&self, rel: &str, create: bool) -> io::Result<Arc<dyn PageFile>>;
    /// Bind the temporary file to its name after promotion.
    fn create_staged(&self, rel: &str, _target: &str) -> io::Result<Arc<dyn PageFile>> {
        self.open_page_file(rel, true)
    }
    fn open_read_only(&self, rel: &str) -> io::Result<Arc<dyn PageFile>>;
    fn create_dir_private(&self, rel: &str) -> io::Result<()>;
    fn list_dir(&self, rel: &str) -> io::Result<Vec<String>>;
    fn rename_file(&self, from: &str, to: &str) -> io::Result<()>;
    fn rename_dir(&self, from: &str, to: &str) -> io::Result<()>;
    fn remove_file(&self, rel: &str) -> io::Result<()>;
    fn remove_dir(&self, rel: &str) -> io::Result<()>;
    fn remove_dir_all(&self, rel: &str) -> io::Result<()>;
    /// Flushes the named directory itself.
    fn sync_dir(&self, rel: &str) -> io::Result<()>;
    fn try_lock_exclusive(&self, rel: &str) -> io::Result<Box<dyn LockGuard>>;

    fn validate_root(&self) -> io::Result<()> {
        let needed = self.abs_root_len().checked_add(1 + MAX_REL_PATH_BYTES);
        if needed.is_none_or(|n| n > self.caps().max_abs_path_bytes) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!(
                "storage root exceeds path budget ({} root bytes + separator + {MAX_REL_PATH_BYTES} relative bytes, limit {})",
                self.abs_root_len(), self.caps().max_abs_path_bytes)));
        }
        Ok(())
    }

    /// Reissue barriers on retry even if a failed attempt already created a directory.
    fn ensure_durable_dir_chain(&self, rel: &str) -> io::Result<()> {
        self.validate_root()?;
        validate_path(rel, true)?;
        let mut dirs = vec![""];
        for (i, _) in rel.match_indices('/') {
            dirs.push(&rel[..i]);
        }
        if !rel.is_empty() {
            dirs.push(rel);
        }
        for dir in &dirs[1..] {
            self.create_dir_private(dir)?;
        }
        for dir in dirs.iter().rev() {
            self.sync_dir(dir)?;
        }
        Ok(())
    }
}

pub(crate) fn validate_path(rel: &str, allow_root: bool) -> io::Result<()> {
    if rel.is_empty() && allow_root {
        return Ok(());
    }
    if rel.len() > MAX_REL_PATH_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "relative path too long"));
    }
    validate_components(rel)
}

/// Creates `dir` and its missing ancestors, private to the user, each on disk before anything is
/// put in it. So a directory with something in it is there to stay, and opening it syncs nothing.
#[cfg(unix)]
fn create_root(dir: &Path) -> io::Result<()> {
    match fs::read_dir(dir) {
        Ok(mut entries) => if entries.next().is_some() { return Ok(()) },
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = dir.parent() { create_root(parent)?; }
            let mut builder = fs::DirBuilder::new();
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            match builder.create(dir) {
                Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
                _ => {}
            }
        }
        Err(error) => return Err(error),
    }
    // An empty one may be left by a process that ended before this.
    dir.parent().map_or(Ok(()), |parent| File::open(parent)?.sync_all())
}

#[cfg(not(unix))]
fn create_root(dir: &Path) -> io::Result<()> { fs::create_dir_all(dir) }

fn validate_components(rel: &str) -> io::Result<()> {
    if rel.contains(['\0', '\\', ':'])
        || rel.split('/').any(|s| s.is_empty() || s.ends_with(['.', ' ']))
    {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid relative storage path"));
    }
    Ok(())
}

/// Native file operations with explicit namespace capabilities.
pub struct StdFs {
    root: PathBuf,
    caps: FsCaps,
    existing: bool,
    #[cfg(not(target_arch = "wasm32"))]
    encryption: Option<crate::encryption::Binding>,
}

pub type PosixFs = StdFs;

impl StdFs {
    fn native_caps() -> FsCaps {
        if cfg!(makepad_os) {
            FsCaps::makepad_store()
        } else if cfg!(unix) {
            FsCaps::default()
        } else {
            FsCaps::windows()
        }
    }

    pub fn new(root: impl AsRef<Path>) -> io::Result<Self> {
        Self::open(root.as_ref(), Self::native_caps())
    }

    /// Access an existing namespace with filenames predating the compact
    /// profile layout. Check each actual absolute path against the host limit.
    pub fn existing(root: impl AsRef<Path>) -> io::Result<Self> {
        let root = std::path::absolute(root)?;
        if !root.metadata()?.is_dir() { return Err(io::ErrorKind::NotADirectory.into()) }
        Ok(Self {
            #[cfg(not(target_arch = "wasm32"))]
            encryption: crate::encryption::Binding::lookup(&root)?,
            root, caps: Self::native_caps(), existing: true,
        })
    }

    /// Use only for a mounted volume with POSIX directory sync and rename semantics.
    #[cfg(makepad_os)]
    pub fn mounted_volume(root: impl AsRef<Path>) -> io::Result<Self> {
        Self::open(root.as_ref(), FsCaps::default())
    }

    fn open(root: &Path, caps: FsCaps) -> io::Result<Self> {
        let store = Self::prepare(root, caps)?;
        #[cfg(not(target_arch = "wasm32"))]
        let store = Self { encryption: crate::encryption::Binding::lookup(&store.root)?, ..store };
        Ok(store)
    }

    fn prepare(root: &Path, caps: FsCaps) -> io::Result<Self> {
        let store = Self {
            root: std::path::absolute(root)?, caps, existing: false,
            #[cfg(not(target_arch = "wasm32"))]
            encryption: None,
        };
        store.validate_root()?;
        create_root(&store.root)?;
        Ok(store)
    }

    fn path(&self, rel: &str) -> io::Result<PathBuf> {
        if self.existing {
            validate_components(rel)?;
            if self.abs_root_len() + 1 + rel.len() > self.caps.max_abs_path_bytes {
                return Err(io::ErrorKind::InvalidInput.into())
            }
        } else {
            validate_path(rel, false)?;
        }
        Ok(self.root.join(rel))
    }

    fn directory(&self, rel: &str) -> io::Result<PathBuf> {
        if rel.is_empty() { Ok(self.root.clone()) } else { self.path(rel) }
    }

    fn writable(&self, rel: &str, create: bool) -> io::Result<File> {
        let mut options = OpenOptions::new();
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.read(true).write(true).create(create).open(self.path(rel)?)
    }

    fn page_file(&self, file: File, _identity: &str) -> io::Result<Arc<dyn PageFile>> {
        let native = NativeFile::new(file);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(binding) = &self.encryption {
            return Ok(Arc::new(binding.bind(native, _identity)));
        }
        Ok(Arc::new(native))
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn for_migration(root: &Path) -> io::Result<(Self, Box<dyn LockGuard>)> {
        let store = Self::prepare(root, Self::native_caps())?;
        let guard = store.lock("lock")?;
        Ok((store, guard))
    }

    fn lock(&self, rel: &str) -> io::Result<Box<dyn LockGuard>> {
        let file = self.writable(rel, true)?;
        match file.try_lock() {
            Ok(()) => Ok(Box::new(file)),
            Err(TryLockError::WouldBlock) => Err(io::ErrorKind::WouldBlock.into()),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }
}

impl LockGuard for File {}

impl StorageFs for StdFs {
    fn caps(&self) -> FsCaps {
        self.caps
    }

    fn abs_root_len(&self) -> usize {
        root_bytes(&self.root)
    }

    fn open_page_file(&self, rel: &str, create: bool) -> io::Result<Arc<dyn PageFile>> {
        self.page_file(self.writable(rel, create)?, rel)
    }

    fn create_staged(&self, rel: &str, target: &str) -> io::Result<Arc<dyn PageFile>> {
        self.page_file(self.writable(rel, true)?, target)
    }

    fn open_read_only(&self, rel: &str) -> io::Result<Arc<dyn PageFile>> {
        self.page_file(File::open(self.path(rel)?)?, rel)
    }

    fn create_dir_private(&self, rel: &str) -> io::Result<()> {
        let path = self.path(rel)?;
        #[cfg(unix)]
        let result = std::os::unix::fs::DirBuilderExt::mode(&mut fs::DirBuilder::new(), 0o700)
            .create(&path);
        #[cfg(not(unix))]
        let result = fs::create_dir(&path);
        match result {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.symlink_metadata()?.is_dir() => Ok(()),
            result => result,
        }
    }

    fn list_dir(&self, rel: &str) -> io::Result<Vec<String>> {
        fs::read_dir(self.directory(rel)?)?.map(|entry| {
            entry?.file_name().into_string().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid directory entry name")
            })
        }).collect()
    }

    fn rename_file(&self, from: &str, to: &str) -> io::Result<()> {
        fs::rename(self.path(from)?, self.path(to)?)
    }

    fn rename_dir(&self, from: &str, to: &str) -> io::Result<()> {
        fs::rename(self.path(from)?, self.path(to)?)
    }

    fn remove_file(&self, rel: &str) -> io::Result<()> {
        fs::remove_file(self.path(rel)?)
    }

    fn remove_dir(&self, rel: &str) -> io::Result<()> {
        fs::remove_dir(self.path(rel)?)
    }

    fn remove_dir_all(&self, rel: &str) -> io::Result<()> {
        fs::remove_dir_all(self.path(rel)?)
    }

    fn sync_dir(&self, rel: &str) -> io::Result<()> {
        let dir = self.directory(rel)?;
        #[cfg(unix)]
        File::open(dir)?.sync_all()?;
        #[cfg(not(unix))]
        if !dir.metadata()?.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        Ok(())
    }

    fn try_lock_exclusive(&self, rel: &str) -> io::Result<Box<dyn LockGuard>> {
        let guard = self.lock(rel)?;
        // A different process may have upgraded the store after new().
        #[cfg(not(target_arch = "wasm32"))]
        if rel == "lock" && self.encryption.is_none() &&
            crate::encryption::Binding::lookup(&self.root)?.is_some() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(guard)
    }
}

pub(crate) struct NativeFile {
    file: File,
    #[cfg(not(unix))]
    cursor: std::sync::Mutex<()>,
}

impl NativeFile {
    pub(crate) fn new(file: File) -> Self {
        Self {
            file,
            #[cfg(not(unix))]
            cursor: std::sync::Mutex::new(()),
        }
    }

    #[cfg(not(unix))]
    fn positioned(&self, offset: u64, op: impl FnOnce(&mut &File) -> io::Result<()>) -> io::Result<()> {
        use io::{Seek, SeekFrom};
        let _guard = self.cursor.lock().map_err(|_| io::Error::other("poisoned file cursor"))?;
        let mut file = &self.file;
        let saved = file.stream_position()?;
        let result = file.seek(SeekFrom::Start(offset)).and_then(|_| op(&mut file));
        let restore = file.seek(SeekFrom::Start(saved));
        result.and(restore.map(|_| ()))
    }
}

impl PageFile for NativeFile {
    #[cfg(unix)]
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        std::os::unix::fs::FileExt::read_exact_at(&self.file, buf, offset)
    }

    #[cfg(unix)]
    fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        std::os::unix::fs::FileExt::write_all_at(&self.file, buf, offset)
    }

    #[cfg(not(unix))]
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.positioned(offset, |file| io::Read::read_exact(file, buf))
    }

    #[cfg(not(unix))]
    fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.positioned(offset, |file| io::Write::write_all(file, buf))
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        #[cfg(unix)]
        { self.file.set_len(len) }
        #[cfg(not(unix))]
        { self.positioned(0, |file| file.set_len(len)) }
    }

    fn sync_data(&self) -> io::Result<()> {
        self.file.sync_data()
    }

    fn sync_all(&self) -> io::Result<()> {
        self.file.sync_all()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FaultInjectingFs;

    #[test]
    fn path_budget_and_namespace_profiles() {
        let caps = FsCaps::makepad_store();
        assert_eq!(caps.max_abs_path_bytes, 192);
        assert!(caps.whole_file_sync_fallback);
        assert!(caps.strict_dir_ordering_verified);
        assert!(!FsCaps::windows().strict_dir_ordering_verified);
        assert!(FaultInjectingFs::with_caps(caps, 111).validate_root().is_ok());
        for too_long in [112, usize::MAX] {
            let fs = FaultInjectingFs::with_caps(caps, too_long);
            assert_eq!(fs.validate_root().unwrap_err().kind(), io::ErrorKind::InvalidInput);
        }
        for path in ["..", "./m", "d//m", "/w", "d/../m", "d\\m", "C:m", "m\0x", &"a".repeat(81)] {
            assert!(validate_path(path, true).is_err());
        }
    }

    #[cfg(all(any(unix, windows), not(makepad_os)))]
    #[test]
    fn native_positioned_repair_and_lock_lifetime() -> io::Result<()> {
        let mut nonce = [0; 16];
        makepad_network::os_random(&mut nonce)?;
        let base = std::env::temp_dir().join(format!("paged-{}", crate::base32(&nonce)));
        fs::create_dir(&base)?;
        let store = StdFs::new(base.join("profile"))?;
        store.ensure_durable_dir_chain("a/d")?;
        let guard = store.try_lock_exclusive("lock")?;
        assert!(matches!(store.try_lock_exclusive("lock"), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
        drop(guard);
        drop(store.try_lock_exclusive("lock")?);
        let file = store.open_page_file("a/d/tmp", true)?;
        file.write_all_at(b"01234567", 0)?;
        file.durable_sync()?;
        drop(file);
        store.rename_file("a/d/tmp", "a/d/m")?;
        store.sync_dir("a/d")?;
        let file = store.open_page_file("a/d/m", false)?;
        file.write_all_at(b"ab", 2)?;
        file.set_len(6)?;
        file.sync_all()?;
        let mut buf = [0; 6];
        file.read_exact_at(&mut buf, 0)?;
        assert_eq!(&buf, b"01ab45");
        assert_eq!(file.len()?, 6);
        drop(file);
        fs::remove_dir_all(base)
    }

    #[cfg(all(unix, not(makepad_os)))]
    #[test]
    fn a_new_root_is_private_and_one_in_use_opens_without_a_barrier() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let mut nonce = [0; 16];
        makepad_network::os_random(&mut nonce)?;
        let base = std::env::temp_dir().join(format!("paged-{}", crate::base32(&nonce)));
        fs::create_dir(&base)?;
        let (parent, root) = (base.join("a"), base.join("a/profile"));
        StdFs::new(&root)?;
        for dir in [&parent, &root] { assert_eq!(fs::metadata(dir)?.permissions().mode() & 0o777, 0o700); }
        fs::write(root.join("used"), b"x")?;
        // A parent that cannot be read cannot be synced either.
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o300))?;
        let reopened = create_root(&root);
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700))?;
        fs::remove_dir_all(base)?;
        reopened
    }
}
