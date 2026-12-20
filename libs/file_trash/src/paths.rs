use crate::host::Volume;
use crate::quarantine;
use crate::TrashError;
use std::fs::{self, Metadata, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt};

fn guard(path: &Path) -> Result<(), TrashError> {
    if path.starts_with("/secrets") {
        return Err(TrashError::VaultRequiresShred(path.into()));
    }
    if path.file_name().is_none() || path.parent() == Some(Path::new("/mnt"))
        || ["/home", "/sys", "/boot", "/std", "/dev", "/proc", "/mnt", "/src",
            "/overlay", "/home/.makepad"].iter().any(|root| path == Path::new(root))
    {
        return Err(TrashError::ProtectedPath(path.into()));
    }
    for part in path.ancestors() {
        if part.file_name().is_some_and(|s| s.to_string_lossy().starts_with(".Trash")) {
            return if part == path {
                Err(TrashError::ProtectedPath(path.into()))
            } else {
                Err(TrashError::AlreadyInTrash(path.into()))
            };
        }
    }
    if path.starts_with("/std") || path.starts_with("/src") {
        return Err(TrashError::ReadOnlyVolume(path.into()));
    }
    Ok(())
}

/// Resolve aliases in the parent only. A dangling final symlink is a valid payload.
pub(crate) fn source(path: &Path) -> Result<PathBuf, TrashError> {
    guard(path)?;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let parent = fs::canonicalize(parent).map_err(|e| TrashError::io(path, e))?;
    Ok(parent.join(path.file_name().ok_or_else(|| TrashError::ProtectedPath(path.into()))?))
}

impl Volume {
    pub fn guard(&self, path: &Path) -> Result<(), TrashError> {
        guard(path)?;
        let root = std::path::absolute(&self.root).map_err(|e| TrashError::io(&self.root, e))?;
        let root = resolve_missing(&root)?;
        if root.starts_with(path) {
            return Err(TrashError::ProtectedPath(path.into()));
        }
        if path.starts_with(&root) {
            return Err(TrashError::AlreadyInTrash(path.into()));
        }
        Ok(())
    }

    /// Reject redirected restore parents before creating any missing components.
    pub fn restore_parent(&self, path: &Path) -> Result<(), TrashError> {
        self.guard(path)?;
        let parent = path.parent().ok_or_else(|| TrashError::ProtectedPath(path.into()))?;
        if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir)
            || resolve_missing(parent)? != parent
        {
            return Err(TrashError::ProtectedPath(path.into()));
        }
        create_dirs(parent, false)
    }

    /// Never traverse a substituted payload or metadata directory during recovery or deletion.
    pub fn directories(&self, create: bool) -> Result<bool, TrashError> {
        let files = self.files();
        let info = self.info();
        if let Some(parent) = self.root.parent().filter(|p| p.ends_with(".Trashes")) {
            if !directory(parent, create)? {
                return Ok(false);
            }
        }
        if !directory(&self.root, create)? || !directory(&info, create)? {
            return Ok(false);
        }
        if files != self.root {
            directory(&files, create)?;
        }
        Ok(true)
    }
}

/// Canonicalize through the last existing ancestor, preserving the missing suffix.
fn resolve_missing(path: &Path) -> Result<PathBuf, TrashError> {
    for ancestor in path.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(_) => {
                let base = fs::canonicalize(ancestor).map_err(|e| TrashError::io(ancestor, e))?;
                let suffix = path.strip_prefix(ancestor).map_err(|_| TrashError::ProtectedPath(path.into()))?;
                return Ok(base.join(suffix));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(TrashError::io(ancestor, e)),
        }
    }
    Err(TrashError::NotFound(path.into()))
}

// Flush each new directory entry before relying on its children for recovery.
fn create_dirs(path: &Path, private: bool) -> Result<(), TrashError> {
    let mut missing = Vec::new();
    for ancestor in path.ancestors() {
        if ancestor.as_os_str().is_empty() || ancestor.try_exists().map_err(|e| TrashError::io(ancestor, e))? {
            break;
        }
        missing.push(ancestor);
    }
    let mut builder = fs::DirBuilder::new();
    if private {
        #[cfg(unix)]
        builder.mode(0o700);
    }
    builder.recursive(true).create(path).map_err(|e| TrashError::io(path, e))?;
    for dir in missing {
        if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
            sync_dir(parent)?;
        }
    }
    Ok(())
}

fn directory(path: &Path, create: bool) -> Result<bool, TrashError> {
    if create {
        create_dirs(path, true).map_err(|e| match e {
            TrashError::ReadOnlyVolume(_) => e,
            _ => TrashError::VolumeTrashUnavailable(path.into()),
        })?;
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Err(e) if !create && e.kind() == io::ErrorKind::NotFound => Ok(false),
        _ => Err(TrashError::VolumeTrashUnavailable(path.into())),
    }
}

pub(crate) fn metadata(path: &Path) -> Result<Metadata, TrashError> {
    fs::symlink_metadata(path).map_err(|e| TrashError::io(path, e))
}

/// Count logical bytes without descending through links or mounted subtrees.
pub(crate) fn measure(path: &Path, meta: &Metadata) -> Result<(u64, u64), TrashError> {
    if !meta.is_dir() {
        return Ok((meta.len(), 1));
    }
    let mut pending = vec![path.to_owned()];
    let (mut bytes, mut count) = (0, 1);
    while let Some(dir) = pending.pop() {
        let entries = fs::read_dir(&dir).map_err(|e| TrashError::io(&dir, e))?;
        for entry in entries {
            let item = entry.map_err(|e| TrashError::io(&dir, e))?.path();
            let child = metadata(&item)?;
            #[cfg(unix)]
            if child.dev() != meta.dev() {
                return Err(TrashError::ProtectedPath(item));
            }
            count += 1;
            if child.is_dir() {
                pending.push(item);
            } else {
                bytes += child.len();
            }
        }
    }
    Ok((bytes, count))
}

pub(crate) fn sync_dir(path: &Path) -> Result<(), TrashError> {
    #[cfg(unix)]
    fs::File::open(path).and_then(|f| f.sync_all()).map_err(|e| TrashError::io(path, e))?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Claim the destination exclusively before the atomic rename. On Windows a
/// directory rename already fails on an occupied destination, even an empty one.
/// The download provenance sidecar moves with the payload.
pub(crate) fn move_exclusive(from: &Path, to: &Path, is_dir: bool) -> io::Result<()> {
    let claim = !(cfg!(windows) && is_dir);
    if !claim {
        match fs::symlink_metadata(to) {
            Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    } else if is_dir {
        fs::create_dir(to)?;
    } else {
        OpenOptions::new().write(true).create_new(true).open(to)?;
    }
    if let Err(e) = quarantine::carry(from, to).and_then(|()| fs::rename(from, to)) {
        quarantine::discard(to);
        if claim && is_dir {
            fs::remove_dir(to)?;
        } else if claim {
            fs::remove_file(to)?;
        }
        return Err(e);
    }
    quarantine::discard(from);
    Ok(())
}

pub(crate) fn with_suffix(name: &str, suffix: &str) -> String {
    let path = Path::new(name);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    match path.extension().and_then(|s| s.to_str()) {
        Some(ext) => format!("{stem} {suffix}.{ext}"),
        None => format!("{stem} {suffix}"),
    }
}
