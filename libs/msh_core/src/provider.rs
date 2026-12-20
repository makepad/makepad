//! Worker-side filesystem boundary. A remembered path carries the issuing
//! provider and mount generation. Revalidate it before using the pathname.
use crate::PathRef;
pub use makepad_file_trash::TrashError as FsErr;
use makepad_file_trash::{TrashEntry, TrashError, TrashReceipt};
use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[path = "providers/mod.rs"]
mod providers;
pub use providers::{LocalFsProvider, MockFsProvider};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProviderId(pub u64);

impl ProviderId {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

impl Default for ProviderId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderCaps {
    pub read_only: bool,
    pub trash_supported: bool,
    pub persistent: bool,
    pub is_vault: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EntryV1 {
    pub path: PathRef,
    pub kind: &'static str,
    pub size: Option<u64>,
    pub modified: Option<i64>,
    pub mode: Option<u32>,
    pub link_target: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessV1 {
    pub pid: u32,
    pub name: String,
}

/// A replacement is published only on successful commit. Dropping it aborts.
pub trait ReplaceWriter: Write + Send {
    fn commit(self: Box<Self>) -> Result<(), FsErr>;
}

pub trait FsProvider: Send + Sync {
    fn id(&self) -> ProviderId;
    fn label(&self) -> &str;
    fn mount_epoch(&self) -> u64 { 1 }
    fn capabilities(&self, path: &Path) -> ProviderCaps;
    fn same_file(&self, a: &Path, b: &Path) -> bool { a == b }

    fn is_protected_vault(&self, path: &Path) -> bool {
        self.capabilities(path).is_vault
    }

    fn path_ref(&self, path: &Path) -> Result<PathRef, FsErr> {
        let caps = self.capabilities(path);
        if caps.is_vault {
            return Err(FsErr::VaultRequiresShred(path.into()));
        }
        Ok(make_ref(self.id(), self.mount_epoch(), path, caps.read_only))
    }

    fn validate(&self, item: &PathRef, write: bool) -> Result<(), FsErr> {
        if item.provider != self.id() || item.mount_epoch != self.mount_epoch() {
            return Err(FsErr::ProtectedPath(item.path.clone()));
        }
        let current = self.path_ref(&item.path)?;
        if write && (item.read_only || current.read_only) {
            return Err(FsErr::ReadOnlyVolume(item.path.clone()));
        }
        Ok(())
    }

    fn list_dir(&self, path: &Path, need_meta: bool, cancel: &AtomicBool) -> Result<Vec<EntryV1>, FsErr>;
    fn stat(&self, path: &Path) -> Result<EntryV1, FsErr>;
    fn open_read(&self, path: &Path) -> Result<Box<dyn Read + Send>, FsErr>;
    fn open_write_exclusive(&self, path: &Path) -> Result<Box<dyn Write + Send>, FsErr>;
    fn open_append(&self, path: &Path) -> Result<Box<dyn Write + Send>, FsErr> {
        Err(io_err(path, io::ErrorKind::Unsupported.into()))
    }
    fn open_replace(&self, path: &Path) -> Result<Box<dyn ReplaceWriter>, FsErr> {
        Err(io_err(path, io::ErrorKind::Unsupported.into()))
    }
    fn rename_noreplace(&self, src: &Path, dst: &Path) -> Result<(), FsErr>;
    fn mkdir(&self, path: &Path, parents: bool) -> Result<(), FsErr>;
    fn touch(&self, path: &Path) -> Result<(), FsErr> {
        Err(io_err(path, io::ErrorKind::Unsupported.into()))
    }
    fn trash(&self, path: &Path) -> Result<TrashReceipt, TrashError>;
    fn trash_list(&self) -> Result<Vec<TrashEntry>, FsErr> {
        Err(FsErr::VolumeTrashUnavailable(self.label().into()))
    }
    fn trash_restore(&self, _id: &str) -> Result<PathBuf, FsErr> {
        Err(FsErr::VolumeTrashUnavailable(self.label().into()))
    }
    fn trash_empty(&self, _ids: &[String], _cancel: &AtomicBool) -> Result<(), FsErr> {
        Err(FsErr::VolumeTrashUnavailable(self.label().into()))
    }
    fn remove_permanent(&self, path: &Path, recursive: bool) -> Result<(), FsErr>;
    fn list_processes(&self) -> Result<Vec<ProcessV1>, FsErr>;
    fn signal_process(&self, pid: u32, sig: i32) -> Result<(), FsErr>;
}

fn display_name(path: &Path) -> String {
    let name = path.file_name().unwrap_or(path.as_os_str());
    if let Some(text) = name.to_str() { return text.to_owned() }
    let mut out = String::new();
    for chunk in name.as_encoded_bytes().utf8_chunks() {
        out.push_str(chunk.valid());
        for byte in chunk.invalid() {
            let _ = write!(out, "\\x{byte:02x}");
        }
    }
    out
}

fn make_ref(provider: ProviderId, mount_epoch: u64, path: &Path, read_only: bool) -> PathRef {
    PathRef {
        provider,
        mount_epoch,
        path: path.into(),
        display_name: display_name(path),
        quarantined: false,
        read_only,
    }
}

fn io_err(path: &Path, e: io::Error) -> FsErr {
    match e.kind() {
        io::ErrorKind::AlreadyExists => FsErr::DestinationExists(path.into()),
        io::ErrorKind::NotFound => FsErr::NotFound(path.into()),
        io::ErrorKind::ReadOnlyFilesystem => FsErr::ReadOnlyVolume(path.into()),
        _ => FsErr::Io { path: path.into(), message: e.to_string() },
    }
}

fn vault(path: &Path) -> bool {
    let mut names = path.components().filter_map(|part| match part {
        Component::Normal(name) => Some(name),
        _ => None,
    });
    let Some(name) = names.next() else { return false };
    name.as_encoded_bytes().eq_ignore_ascii_case(b"secrets") || name.as_encoded_bytes().eq_ignore_ascii_case(b"vault_fs")
        || (name.as_encoded_bytes().eq_ignore_ascii_case(b"mnt")
            && names.next().is_some_and(|s| s.as_encoded_bytes().eq_ignore_ascii_case(b"vault_fs")))
}

fn normalized(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => { out.pop(); }
            _ => out.push(part.as_os_str()),
        }
    }
    out
}

fn system_read_only(path: &Path) -> bool {
    ["/std", "/proc", "/dev", "/sys"].iter().any(|root| path.starts_with(root))
}

fn guard_write(path: &Path) -> Result<(), FsErr> {
    if vault(path) {
        return Err(FsErr::VaultRequiresShred(path.into()));
    }
    if system_read_only(path) {
        return Err(FsErr::ReadOnlyVolume(path.into()));
    }
    if path.file_name().is_none() || path.parent() == Some(Path::new("/mnt"))
        || ["/home", "/mnt", "/src", "/boot", "/overlay", "/home/.makepad"].iter().any(|p| path == Path::new(p))
    {
        return Err(FsErr::ProtectedPath(path.into()));
    }
    Ok(())
}
