use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

/// Optional placement and origin of a move to Trash.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TrashContext {
    pub desktop_pos: Option<(f64, f64)>,
    pub source_surface: &'static str,
}

/// A single top-level payload. Directory counts include the directory itself.
#[derive(Clone, Debug, PartialEq)]
pub struct TrashEntry {
    pub id: String,
    pub display_name: String,
    pub original_path: PathBuf,
    pub trashed_path: PathBuf,
    pub trashed_at_unix: i64,
    pub size_bytes: u64,
    pub item_count: u64,
    pub is_dir: bool,
    pub source_mount_id: u64,
    pub volume_label: String,
    pub desktop_pos: Option<(f64, f64)>,
}

/// The entry to retain in an undo journal.
#[derive(Clone, Debug, PartialEq)]
pub struct TrashReceipt {
    pub entry: TrashEntry,
}

/// What to do when the original path has been occupied since deletion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestoreConflictPolicy {
    Fail,
    KeepBoth,
    /// Trash the occupant so both versions remain recoverable.
    ReplaceSafely,
}

/// Cumulative totals after deleting a top-level entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmptyProgress {
    pub deleted_items: u64,
    pub total_items: u64,
    pub reclaimed_bytes: u64,
    pub current_name: String,
}

/// Top-level entry count and logical bytes across their trees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrashSummary {
    pub item_count: u64,
    pub total_bytes: u64,
    pub is_empty: bool,
}

/// Failures that a file worker can present or ask the caller to resolve.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrashError {
    NotFound(PathBuf),
    ProtectedPath(PathBuf),
    VaultRequiresShred(PathBuf),
    ReadOnlyVolume(PathBuf),
    AlreadyInTrash(PathBuf),
    VolumeTrashUnavailable(PathBuf),
    DestinationExists(PathBuf),
    Io { path: PathBuf, message: String },
}

impl TrashError {
    pub(crate) fn io(path: &Path, error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::NotFound => Self::NotFound(path.into()),
            io::ErrorKind::ReadOnlyFilesystem => Self::ReadOnlyVolume(path.into()),
            io::ErrorKind::CrossesDevices => Self::VolumeTrashUnavailable(path.into()),
            _ => Self::Io { path: path.into(), message: error.to_string() },
        }
    }

    pub(crate) fn invalid(path: &Path, message: &str) -> Self {
        Self::Io { path: path.into(), message: message.into() }
    }
}

impl fmt::Display for TrashError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (path, message) = match self {
            Self::NotFound(path) => (path, "Item not found"),
            Self::ProtectedPath(path) => (path, "Protected path"),
            Self::VaultRequiresShred(path) => (path, "Vault items require shredding"),
            Self::ReadOnlyVolume(path) => (path, "Read-only volume"),
            Self::AlreadyInTrash(path) => (path, "Already in Trash"),
            Self::VolumeTrashUnavailable(path) => (path, "Trash unavailable on this volume"),
            Self::DestinationExists(path) => (path, "Destination already exists"),
            Self::Io { path, message } => (path, message.as_str()),
        };
        write!(f, "{} ({})", message, path.display())
    }
}

impl std::error::Error for TrashError {}
